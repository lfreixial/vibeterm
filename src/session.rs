//! One PTY owner, one byte stream, bounded input, coalesced UI notifications.
//! A reactor thread owns all PTY I/O; a parser thread applies output in order.
use crate::config::{Config, CursorShape};
use crate::shell::{self, History, Tracked};
use alacritty_terminal::{
    event::{Event, EventListener},
    grid::Dimensions,
    sync::FairMutex,
    term::{self, Term},
    vte::ansi::{self, Processor},
};
use anyhow::{Context, Result, bail};
use portable_pty::{CommandBuilder, PtySize};
use std::{
    ffi::OsString,
    io::{Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub const MAX_INPUT: usize = 256 * 1024;
/// Largest OSC 52 copy accepted from a program.
const MAX_CLIPBOARD: usize = 1024 * 1024;
/// Largest PTY read batch handed to the parser thread.
const OUTPUT_CHUNK: usize = 64 * 1024;
/// Batches queued for parsing before the reactor stops reading (512 KiB in total).
const OUTPUT_CHUNKS: usize = 8;
/// Bytes parsed per terminal lock, bounding how long the renderer can wait.
const MAX_LOCKED_PARSE: usize = 16 * 1024;
pub type Terminal = Term<Listener>;
pub type Wake = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub columns: usize,
    pub rows: usize,
    pub cell_width: u16,
    pub cell_height: u16,
}
impl Dimensions for Size {
    fn columns(&self) -> usize {
        self.columns
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn total_lines(&self) -> usize {
        self.rows
    }
}
impl Size {
    fn pty(self) -> PtySize {
        PtySize {
            rows: self.rows as u16,
            cols: self.columns as u16,
            pixel_width: (self.columns as u16).saturating_mul(self.cell_width),
            pixel_height: (self.rows as u16).saturating_mul(self.cell_height),
        }
    }
}

pub struct Shared {
    pub revision: Arc<AtomicU64>,
    pub dirty: AtomicBool,
    pub completed: AtomicBool,
    pub exited: AtomicBool,
    pub title: Mutex<String>,
    pub error: Mutex<Option<String>>,
    /// Latest OSC 52 copy request per clipboard: `[clipboard, primary selection]`.
    pub clipboard: Mutex<[Option<String>; 2]>,
    pub commands: Mutex<History>,
    /// Latest requested geometry, independent of the bounded input queue.
    resize: Mutex<Option<Size>>,
    stop: AtomicBool,
    wake: Wake,
}
impl Shared {
    pub fn notify(&self) {
        if !self.dirty.swap(true, Ordering::AcqRel) {
            (self.wake)();
        }
    }
    fn fail(&self, message: impl Into<String>) {
        *self.error.lock().unwrap() = Some(message.into());
        self.notify();
    }
}

enum Command {
    Input(Vec<u8>),
}

#[derive(Clone)]
pub struct Listener {
    tx: SyncSender<Command>,
    signal: Arc<UnixStream>,
    shared: Arc<Shared>,
}
impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        match event {
            Event::PtyWrite(text) => {
                if self.tx.try_send(Command::Input(text.into_bytes())).is_err() {
                    self.shared.fail(
                        "PTY reply queue full; session stopped to avoid protocol desynchronization",
                    );
                    self.shared.stop.store(true, Ordering::Release);
                }
                signal(&self.signal);
            }
            Event::Title(title) => {
                *self.shared.title.lock().unwrap() = title
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(256)
                    .collect()
            }
            Event::ResetTitle => *self.shared.title.lock().unwrap() = "vibeterm".into(),
            // Programs such as tmux and nvim copy through OSC 52. Copying only: reads
            // stay disabled so programs cannot snoop on the clipboard.
            Event::ClipboardStore(kind, text) if text.len() <= MAX_CLIPBOARD => {
                let slot = usize::from(matches!(kind, term::ClipboardType::Selection));
                self.shared.clipboard.lock().unwrap()[slot] = Some(text);
                // Bypass damage coalescing so a pane in a hidden tab can still copy.
                (self.shared.wake)();
            }
            Event::ClipboardStore(..) => self.shared.fail("Clipboard copy over 1 MiB ignored"),
            _ => (),
        }
    }
}

pub struct Session {
    pub terminal: Arc<FairMutex<Terminal>>,
    pub shared: Arc<Shared>,
    tx: SyncSender<Command>,
    signal: Arc<UnixStream>,
    pid: i32,
    explicit_command: bool,
    worker: Option<JoinHandle<()>>,
    _shell_files: Option<tempfile::TempDir>,
}

pub fn engine_config(config: &Config) -> term::Config {
    term::Config {
        scrolling_history: config.scrollback,
        default_cursor_style: ansi::CursorStyle {
            shape: match config.cursor_shape {
                CursorShape::Block => ansi::CursorShape::Block,
                CursorShape::Beam => ansi::CursorShape::Beam,
                CursorShape::Underline => ansi::CursorShape::Underline,
            },
            blinking: config.cursor_blink,
        },
        kitty_keyboard: false,
        osc52: term::Osc52::OnlyCopy,
        ..Default::default()
    }
}

fn signal(stream: &UnixStream) {
    let _ = (&*stream).write(&[1]);
}

impl Session {
    pub fn spawn(
        config: &Config,
        size: Size,
        command: &[OsString],
        cwd: Option<&Path>,
        wake: Wake,
    ) -> Result<Self> {
        let pair = portable_pty::native_pty_system()
            .openpty(size.pty())
            .context("Create PTY")?;
        let mut shell_files = None;
        let mut cmd = if let Some(program) = command.first() {
            let mut cmd = CommandBuilder::new(program);
            cmd.args(&command[1..]);
            cmd
        } else {
            let program = config
                .shell
                .clone()
                .map(OsString::from)
                .or_else(|| std::env::var_os("SHELL"))
                .unwrap_or_else(|| "/bin/sh".into());
            let mut cmd = CommandBuilder::new(&program);
            if config.shell_integration {
                shell_files =
                    shell::prepare(&mut cmd, &program).context("Prepare shell integration")?;
            }
            cmd
        };
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "vibeterm");
        cmd.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
        cmd.cwd(
            cwd.map(std::path::PathBuf::from)
                .unwrap_or(std::env::current_dir()?),
        );
        let (mut signal_tx, mut signal_rx) = UnixStream::pair()?;
        signal_tx.set_nonblocking(true)?;
        signal_rx.set_nonblocking(true)?;
        // Fail before spawning a child if the host sandbox prohibits wake-channel I/O.
        signal_tx
            .write_all(&[0])
            .context("PTY wake channel is blocked by the host sandbox")?;
        signal_rx
            .read_exact(&mut [0])
            .context("Read PTY wake channel")?;
        let signal_tx = Arc::new(signal_tx);
        let fd = pair
            .master
            .as_raw_fd()
            .context("Linux PTY has no file descriptor")?;
        // SAFETY: fd is owned by master for the lifetime of the reactor; flags are preserved.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        let mut child = pair
            .slave
            .spawn_command(cmd)
            .context("Launch shell/command")?;
        drop(pair.slave);
        let pid = child.process_id().context("Missing child PID")? as i32;
        let (tx, rx) = mpsc::sync_channel(32);
        let shared = Arc::new(Shared {
            revision: Arc::new(AtomicU64::new(0)),
            dirty: AtomicBool::new(false),
            completed: AtomicBool::new(false),
            exited: AtomicBool::new(false),
            resize: Mutex::new(None),
            stop: AtomicBool::new(false),
            title: Mutex::new("vibeterm".into()),
            error: Mutex::new(None),
            clipboard: Mutex::new([None, None]),
            commands: Mutex::new(History::default()),
            wake,
        });
        let listener = Listener {
            tx: tx.clone(),
            signal: signal_tx.clone(),
            shared: shared.clone(),
        };
        let terminal = Arc::new(FairMutex::new(Term::new(
            engine_config(config),
            &size,
            listener,
        )));
        let term = terminal.clone();
        let state = shared.clone();
        let child_done = Arc::new(AtomicBool::new(false));
        let done = child_done.clone();
        let child_signal = signal_tx.clone();
        let waiter = thread::spawn(move || {
            // Observe exit without reaping. The reactor retains the child PID until
            // cleanup, so a concurrent close can never signal a reused process ID.
            let result = loop {
                let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
                // SAFETY: waitid initializes siginfo on success; WNOWAIT retains ownership.
                let result = unsafe {
                    libc::waitid(
                        libc::P_PID,
                        pid as _,
                        info.as_mut_ptr(),
                        libc::WEXITED | libc::WNOWAIT,
                    )
                };
                if result == 0 {
                    break Ok(());
                }
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::Interrupted {
                    break Err(error);
                }
            };
            done.store(true, Ordering::Release);
            signal(&child_signal);
            result
        });
        // Output pipeline: the reactor below only moves bytes and a parser thread applies
        // them, so kernel TTY reads overlap parsing instead of alternating with it.
        let (output_tx, output_rx) = mpsc::sync_channel::<Vec<u8>>(OUTPUT_CHUNKS);
        let parse_term = terminal.clone();
        let parse_state = shared.clone();
        let integration = config.shell_integration;
        let parser_thread = thread::spawn(move || {
            let (term, state) = (parse_term, parse_state);
            let mut parser = Processor::<ansi::StdSyncHandler>::new();
            loop {
                let deadline = parser.sync_timeout().sync_timeout();
                let chunk = match deadline {
                    Some(deadline) => match output_rx
                        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    {
                        Ok(chunk) => Some(chunk),
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    },
                    None => match output_rx.recv() {
                        Ok(chunk) => Some(chunk),
                        Err(_) => break,
                    },
                };
                let mut completed = false;
                for slice in chunk
                    .iter()
                    .flat_map(|chunk| chunk.chunks(MAX_LOCKED_PARSE))
                {
                    let mut terminal = term.lock();
                    if integration {
                        let mut history = state.commands.lock().unwrap();
                        parser.advance(
                            &mut Tracked {
                                term: &mut *terminal,
                                history: &mut history,
                            },
                            slice,
                        );
                        completed |= std::mem::take(&mut history.completed);
                    } else {
                        parser.advance(&mut *terminal, slice);
                    }
                    state.revision.fetch_add(1, Ordering::Release);
                }
                // Steady output must not postpone an expired synchronized update.
                if deadline.is_some_and(|deadline| deadline <= Instant::now()) {
                    let mut terminal = term.lock();
                    if integration {
                        let mut history = state.commands.lock().unwrap();
                        parser.stop_sync(&mut Tracked {
                            term: &mut *terminal,
                            history: &mut history,
                        });
                        completed |= std::mem::take(&mut history.completed);
                    } else {
                        parser.stop_sync(&mut *terminal);
                    }
                    state.revision.fetch_add(1, Ordering::Release);
                }
                // Hidden panes retain dirty damage; completions still need a wake.
                if completed && !state.completed.swap(true, Ordering::AcqRel) {
                    state.dirty.store(true, Ordering::Release);
                    (state.wake)();
                } else {
                    state.notify();
                }
            }
            let mut terminal = term.lock();
            if integration {
                parser.stop_sync(&mut Tracked {
                    term: &mut *terminal,
                    history: &mut state.commands.lock().unwrap(),
                });
            } else {
                parser.stop_sync(&mut *terminal);
            }
            state.revision.fetch_add(1, Ordering::Release);
        });
        let worker = thread::spawn(move || {
            let master = pair.master;
            let mut pending = Vec::new();
            let mut offset = 0;
            let mut wake = [0u8; 64];
            let mut last_size = size;
            loop {
                if state.stop.load(Ordering::Acquire) {
                    break;
                }
                // Never hold the request mutex while waiting for the terminal lock.
                let resize = state.resize.lock().unwrap().take();
                if let Some(size) = resize {
                    let mut terminal = term.lock();
                    // A renderer/parser lock may have delayed us: discard stale geometry.
                    let size = state.resize.lock().unwrap().take().unwrap_or(size);
                    if size != last_size {
                        terminal.resize(size);
                        if size.columns != last_size.columns || size.rows != last_size.rows {
                            state.commands.lock().unwrap().resized();
                        }
                        state.revision.fetch_add(1, Ordering::Release);
                        drop(terminal);
                        if let Err(error) = master.resize(size.pty()) {
                            state.fail(format!("PTY resize: {error}"));
                        } else {
                            last_size = size;
                        }
                        state.notify();
                    }
                }
                if pending.is_empty() {
                    // Cap work per iteration so input cannot starve output.
                    for _ in 0..32 {
                        match rx.try_recv() {
                            Ok(Command::Input(data)) => {
                                pending = data;
                                offset = 0;
                                if !pending.is_empty() {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }
                let timeout = if child_done.load(Ordering::Acquire) {
                    0
                } else {
                    -1
                };
                let mut fds = [
                    libc::pollfd {
                        fd,
                        events: libc::POLLIN | if pending.is_empty() { 0 } else { libc::POLLOUT },
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: signal_rx.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                // SAFETY: poll receives two live descriptors and the array's exact length.
                let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
                if ready < 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    state.fail("PTY poll failed");
                    break;
                }
                if fds[1].revents & libc::POLLIN != 0 {
                    // SAFETY: valid writable buffer and live wake descriptor.
                    while unsafe {
                        libc::read(signal_rx.as_raw_fd(), wake.as_mut_ptr().cast(), wake.len())
                    } > 0
                    {}
                }
                if fds[0].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
                    // Drain what is available, up to one chunk; a keystroke echo is sent on
                    // as soon as the PTY runs dry, so batching adds no interactive latency.
                    let mut chunk = Vec::with_capacity(OUTPUT_CHUNK);
                    let mut closed = false;
                    while chunk.len() < OUTPUT_CHUNK {
                        let spare = chunk.spare_capacity_mut();
                        // SAFETY: the master outlives this read and `spare` is writable
                        // for its full length; only the bytes read are marked initialised.
                        let count =
                            unsafe { libc::read(fd, spare.as_mut_ptr().cast(), spare.len()) };
                        let error = std::io::Error::last_os_error();
                        if count > 0 {
                            // SAFETY: the kernel initialised exactly `count` spare bytes.
                            unsafe { chunk.set_len(chunk.len() + count as usize) };
                        } else if count == 0 || error.raw_os_error() == Some(libc::EIO) {
                            closed = true;
                            break;
                        } else if error.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        } else {
                            if error.kind() != std::io::ErrorKind::WouldBlock {
                                state.fail("PTY read failed");
                                closed = true;
                            }
                            break;
                        }
                    }
                    // A full queue blocks here: backpressure, so output is never dropped.
                    if !chunk.is_empty() && output_tx.send(chunk).is_err() {
                        break;
                    }
                    if closed {
                        break;
                    }
                } else if child_done.load(Ordering::Acquire) {
                    break;
                }
                if fds[0].revents & libc::POLLOUT != 0 && !pending.is_empty() {
                    let end = (offset + 16384).min(pending.len());
                    // SAFETY: this slice is readable and the master descriptor is live.
                    let count = unsafe {
                        libc::write(fd, pending[offset..end].as_ptr().cast(), end - offset)
                    };
                    if count > 0 {
                        offset += count as usize;
                        if offset == pending.len() {
                            pending.clear();
                        }
                    } else if count < 0
                        && !matches!(
                            std::io::Error::last_os_error().kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                        )
                    {
                        state.fail("PTY write failed");
                        break;
                    }
                }
            }
            // All output read so far is parsed before exit is reported.
            drop(output_tx);
            let _ = parser_thread.join();
            if !child_done.load(Ordering::Acquire) {
                // Closing a session hangs up the foreground process group and shell.
                // SAFETY: positive IDs originate from this PTY; never signal our own group.
                unsafe {
                    if let Some(group) = master
                        .process_group_leader()
                        .filter(|g| *g > 1 && *g != libc::getpgrp())
                    {
                        libc::kill(-group, libc::SIGHUP);
                    }
                    libc::kill(pid, libc::SIGHUP);
                }
                let deadline = Instant::now() + Duration::from_millis(200);
                while !child_done.load(Ordering::Acquire) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(10));
                }
                if !child_done.load(Ordering::Acquire) {
                    // SAFETY: the owned child has not been reaped; SIGKILL bounds shutdown.
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                    }
                }
            }
            drop(master);
            if let Ok(Err(error)) = waiter.join() {
                state.fail(format!("Observe child exit: {error}"));
            }
            if let Err(error) = child.wait() {
                state.fail(format!("Wait for child: {error}"));
            }
            state.exited.store(true, Ordering::Release);
            // Exit must wake the UI even when a hidden pane already has pending damage.
            (state.wake)();
        });
        Ok(Self {
            terminal,
            shared,
            tx,
            signal: signal_tx,
            pid,
            explicit_command: !command.is_empty(),
            worker: Some(worker),
            _shell_files: shell_files,
        })
    }

    pub fn input(&self, data: Vec<u8>) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if data.len() > MAX_INPUT {
            bail!("Input exceeds the 256 KiB paste limit");
        }
        self.tx.try_send(Command::Input(data)).map_err(|_| {
            anyhow::anyhow!("Input queue full or session closed; input was not sent")
        })?;
        signal(&self.signal);
        Ok(())
    }

    /// Best-effort close guard for explicit commands and foreground jobs.
    pub fn busy(&self) -> bool {
        if self.shared.exited.load(Ordering::Acquire) {
            return false;
        }
        if self.explicit_command || self.shared.commands.lock().unwrap().running() {
            return true;
        }
        // /proc stat field 8 is the foreground process group. The process name can contain ')'.
        std::fs::read_to_string(format!("/proc/{}/stat", self.pid))
            .ok()
            .and_then(|stat| {
                stat.rsplit_once(") ")?
                    .1
                    .split_whitespace()
                    .nth(5)?
                    .parse::<i32>()
                    .ok()
            })
            .is_some_and(|group| group > 0 && group != self.pid)
    }
    /// The child's current directory, read from procfs. The reactor keeps the child
    /// unreaped until `exited` is set, so the PID cannot belong to another process here.
    pub fn cwd(&self) -> Option<std::path::PathBuf> {
        if self.shared.exited.load(Ordering::Acquire) {
            return None;
        }
        std::fs::read_link(format!("/proc/{}/cwd", self.pid))
            .ok()
            .filter(|dir| dir.is_dir())
    }

    pub fn configure(&self, config: &Config) {
        let mut terminal = self.terminal.lock();
        terminal.set_options(engine_config(config));
        self.shared.revision.fetch_add(1, Ordering::Release);
    }

    pub fn resize(&self, size: Size) -> Result<()> {
        anyhow::ensure!(
            !self.shared.stop.load(Ordering::Acquire)
                && !self.shared.exited.load(Ordering::Acquire),
            "Session closed"
        );
        let previous = self.shared.resize.lock().unwrap().replace(size);
        if previous.is_none() {
            signal(&self.signal);
        }
        Ok(())
    }

    pub fn close(&self) {
        self.shared.stop.store(true, Ordering::Release);
        signal(&self.signal);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
