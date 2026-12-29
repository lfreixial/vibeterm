use crate::Args;
use alacritty_terminal::{
    grid::{Dimensions, Scroll},
    index::{Column, Line, Point, Side},
    selection::{Selection, SelectionType},
    term::TermMode,
    vi_mode::ViMotion,
};
use anyhow::{Context, Result};
use arboard::{Clipboard, GetExtLinux, LinuxClipboardKind, SetExtLinux};
use glyphon::FontSystem;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::Ordering,
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant},
};
use vibeterm::{
    actions::{self, ACTIONS, Action},
    attachments,
    config::Config,
    input, links,
    render::{
        CellMetrics, Overlay, Palette, PaneFrame, Renderer, Snapshot, TabLabel, measure_cell,
        window_cells,
    },
    search::{self, SearchWorker},
    session::Session,
    shell,
    watch::ConfigWatcher,
    workspace::{Axis, Divider, MAX_PANES, MAX_TABS, PaneId, Rect, SavedLayout, Workspace},
};
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    keyboard::{Key, ModifiersState, NamedKey},
    platform::{
        modifier_supplement::KeyEventExtModifierSupplement, wayland::EventLoopBuilderExtWayland,
        x11::EventLoopBuilderExtX11,
    },
    window::{CursorIcon, Window, WindowId},
};

enum Event {
    Wake(PaneId),
    Git(PaneId, Option<String>),
    Spawned {
        id: PaneId,
        origin: PaneId,
        axis: Option<Axis>,
        size: vibeterm::session::Size,
        result: std::result::Result<Session, String>,
    },
    Paste(PaneId, std::result::Result<String, String>),
    Notice(String),
    Flash(String),
    Config(std::result::Result<Config, String>),
    Search(search::Response),
}
enum ClipboardCommand {
    Copy(String, bool),
    Paste(PaneId, bool),
}

fn clipboard_worker(proxy: EventLoopProxy<Event>) -> SyncSender<ClipboardCommand> {
    let (tx, rx) = mpsc::sync_channel(8);
    std::thread::spawn(move || {
        let mut clipboard = Clipboard::new();
        for request in rx {
            if clipboard.is_err() {
                clipboard = Clipboard::new();
            }
            let clipboard = match clipboard.as_mut() {
                Ok(clipboard) => clipboard,
                Err(error) => {
                    let _ =
                        proxy.send_event(Event::Notice(format!("Clipboard unavailable: {error}")));
                    continue;
                }
            };
            match request {
                ClipboardCommand::Copy(text, primary) => {
                    let kind = if primary {
                        LinuxClipboardKind::Primary
                    } else {
                        LinuxClipboardKind::Clipboard
                    };
                    if let Err(error) = clipboard.set().clipboard(kind).text(text) {
                        let _ = proxy.send_event(Event::Notice(format!("Copy failed: {error}")));
                    }
                }
                ClipboardCommand::Paste(id, primary) => {
                    let kind = if primary {
                        LinuxClipboardKind::Primary
                    } else {
                        LinuxClipboardKind::Clipboard
                    };
                    let result = if !primary {
                        match clipboard.get_image() {
                            Ok(image) => attachments::save_image(image)
                                .map_err(|e| format!("Image paste failed: {e:#}")),
                            Err(arboard::Error::ContentNotAvailable) => clipboard
                                .get_text()
                                .map_err(|e| format!("Paste failed: {e}")),
                            Err(e) => Err(format!("Image paste failed: {e}")),
                        }
                    } else {
                        clipboard
                            .get()
                            .clipboard(kind)
                            .text()
                            .map_err(|e| format!("Paste failed: {e}"))
                    };
                    let _ = proxy.send_event(Event::Paste(id, result));
                }
            }
        }
    });
    tx
}

struct SearchUi {
    all: bool,
    remaining: Vec<PaneId>,
    backward: bool,
    query: String,
    status: String,
    token: u64,
    matched: Option<search::Match>,
}

struct Pane {
    unread: bool,
    last_status: Option<(u8, Duration)>,
    git: Option<String>,
    session: Session,
    size: vibeterm::session::Size,
    /// Points added to the window-wide font size for this pane only.
    zoom: f32,
    metrics: CellMetrics,
    /// Last rendered cells, refreshed from engine damage each frame.
    snapshot: Snapshot,
}

struct LinkPress {
    pane: PaneId,
    link: links::Link,
    point: Point,
    side: Side,
    gesture: input::ClickGesture,
}

enum Picker {
    Actions,
    History(Vec<shell::Entry>),
    Panes(Vec<(PaneId, String)>, Option<String>),
    Themes,
    Rename,
    Paste(PaneId, String),
    Close(Option<PaneId>),
}
struct State {
    // While one lookup runs, retain only the newest request.
    git_pending: bool,
    git_next: Option<(PaneId, PathBuf)>,
    git_enabled: bool,
    discard_git_result: bool,
    bindings: actions::Bindings,
    layout_path: PathBuf,
    tab_drag: bool,
    last_divider: Option<(Divider, Instant)>,

    renderer: Renderer,
    panes: BTreeMap<PaneId, Pane>,
    workspace: Workspace,
    next_id: PaneId,
    spawning: bool,
    proxy: EventLoopProxy<Event>,
    directory: PathBuf,
    config_path: PathBuf,
    palette: Option<(String, usize, Picker)>,
    search: Option<SearchUi>,
    search_worker: SearchWorker,
    _watcher: Option<ConfigWatcher>,
    clipboard: SyncSender<ClipboardCommand>,
    modifiers: ModifiersState,
    mouse: PhysicalPosition<f64>,
    pressed: Option<MouseButton>,
    last_click: Option<(Instant, (usize, usize), u8)>,
    selecting: bool,
    /// Next selection autoscroll step while dragging beyond the pane edge.
    autoscroll: Option<Instant>,
    drag: Option<Divider>,
    /// Coalesce pointer motion into one pane resize per rendered frame.
    pane_resize_pending: bool,
    cursor_icon: CursorIcon,
    hovered_link: Option<(PaneId, links::Link)>,
    link_press: Option<LinkPress>,
    /// Font size from the configuration file; zoom changes `Config::font_size` only.
    configured_font_size: f32,
    preedit: String,
    composing: bool,
    focused: bool,
    occluded: bool,
    blink_on: bool,
    next_blink: Instant,
    retry: Option<Instant>,
    notice: Option<String>,
    notice_until: Option<Instant>,
    reload_pending: bool,
    wheel_pixels: f64,
    wheel_lines: input::ScrollAccumulator,
    title: String,
    ime_position: Option<(usize, usize)>,
}
impl State {
    fn session(&self) -> &Session {
        &self.panes[&self.workspace.active()].session
    }
    fn refresh_git(&mut self) {
        let Some(dir) = self.session().cwd() else {
            return;
        };
        self.lookup_git(self.workspace.active(), dir);
    }
    fn lookup_git(&mut self, id: PaneId, dir: PathBuf) {
        if self.git_pending {
            self.git_next = Some((id, dir));
            return;
        }
        self.discard_git_result = false;
        self.git_pending = true;
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let _ = proxy.send_event(Event::Git(id, crate::git_status::lookup(&dir)));
        });
    }
    fn metrics(&self) -> CellMetrics {
        self.panes[&self.workspace.active()].metrics
    }
    /// Recompute every pane's cell size after a font, scale or pane-zoom change.
    fn remeasure(&mut self, config: &Config) {
        for pane in self.panes.values_mut() {
            let size = (config.font_size + pane.zoom).clamp(6.0, 72.0);
            pane.metrics = self.renderer.measure(config, size);
        }
        self.resize();
    }
    fn placements(&self) -> Vec<(PaneId, Rect)> {
        self.workspace.placements(
            self.renderer.content_rect(self.workspace.tabs.len()),
            self.gap(),
        )
    }
    fn gap(&self) -> f32 {
        6.0 * self.renderer.scale
    }
    fn divider(&self) -> Option<Divider> {
        self.workspace.divider_at(
            self.renderer.content_rect(self.workspace.tabs.len()),
            self.gap(),
            self.mouse.x as f32,
            self.mouse.y as f32,
            6.0 * self.renderer.scale,
        )
    }
    fn link_at_mouse(&self, wait: bool, single_click: bool) -> Option<(PaneId, links::Link)> {
        if (!self.modifiers.control_key() && !single_click)
            || self.modifiers.shift_key()
            || self.modifiers.alt_key()
            || self.modifiers.super_key()
            || self.palette.is_some()
            || self.search.is_some()
            || self.drag.is_some()
            || self.selecting
        {
            return None;
        }
        let (id, rect) = self
            .placements()
            .into_iter()
            .find(|(_, rect)| rect.contains(self.mouse.x as f32, self.mouse.y as f32))?;
        let pane = &self.panes[&id];
        let x = self.mouse.x as f32 - rect.x - self.renderer.padding;
        let y = self.mouse.y as f32 - rect.y - self.renderer.padding;
        if x < 0.0 || y < 0.0 {
            return None;
        }
        let col = (x / pane.metrics.cell_width) as usize;
        let row = (y / pane.metrics.cell_height) as usize;
        let terminal = if wait {
            Some(pane.session.terminal.lock())
        } else {
            pane.session.terminal.try_lock_unfair()
        }?;
        if (!self.modifiers.control_key() && terminal.mode().intersects(TermMode::MOUSE_MODE))
            || col >= terminal.columns()
            || row >= terminal.screen_lines()
        {
            return None;
        }
        let point = Point::new(
            Line(row as i32 - terminal.grid().display_offset() as i32),
            Column(col),
        );
        links::at(&terminal, point).map(|link| (id, link))
    }
    fn open_link(&self, id: PaneId, link: links::Link, config: &Config) {
        let cwd = self.panes[&id]
            .session
            .cwd()
            .unwrap_or_else(|| self.directory.clone());
        let editor = config.link_editor.clone();
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let result = (|| -> Result<()> {
                let status = links::command(&link.target, &cwd, &editor)?
                    .status()
                    .context("Cannot launch link opener")?;
                anyhow::ensure!(status.success(), "Link opener exited with {status}");
                Ok(())
            })();
            if let Err(error) = result {
                let _ = proxy.send_event(Event::Notice(format!("Open failed: {error:#}")));
            }
        });
    }
    fn set_cursor_icon(&mut self, icon: CursorIcon) {
        if self.cursor_icon != icon {
            self.cursor_icon = icon;
            self.renderer.window.set_cursor(icon);
        }
    }
    /// Pixels to scroll the selection by while the pointer is above (positive) or
    /// below (negative) the active pane's text area.
    fn overscroll(&self) -> f32 {
        let rect = self.active_rect();
        let y = self.mouse.y as f32;
        let top = rect.y + self.renderer.padding;
        let bottom = rect.y + rect.height - self.renderer.padding;
        if y < top {
            top - y
        } else if y > bottom {
            bottom - y
        } else {
            0.0
        }
    }
    fn autoscroll_step(&mut self) {
        let distance = self.overscroll();
        if !self.selecting || distance == 0.0 {
            self.autoscroll = None;
            return;
        }
        // Speed up with distance from the edge, at most ten lines per step.
        let lines = (1.0 + distance.abs() / self.metrics().cell_height).min(10.0) as i32;
        self.session()
            .terminal
            .lock()
            .scroll_display(Scroll::Delta(lines * distance.signum() as i32));
        let (point, side) = self.point();
        if let Some(selection) = self.session().terminal.lock().selection.as_mut() {
            selection.update(point, side);
        }
        self.autoscroll = Some(Instant::now() + Duration::from_millis(50));
        self.redraw();
    }
    fn active_rect(&self) -> Rect {
        self.placements()
            .into_iter()
            .find(|(id, _)| *id == self.workspace.active())
            .map(|(_, r)| r)
            .unwrap_or_default()
    }
    fn redraw(&self) {
        if !self.occluded {
            self.renderer.window.request_redraw();
        }
    }
    fn notice(&mut self, message: impl Into<String>) {
        self.notice_until = None;
        self.notice = Some(message.into());
        self.redraw();
    }
    fn flash(&mut self, message: impl Into<String>) {
        self.notice(message);
        self.notice_until = Some(Instant::now() + Duration::from_millis(1500));
    }
    fn clear_flash(&mut self) {
        if self.notice_until.take().is_some() {
            self.notice = None;
            self.redraw();
        }
    }
    fn send(&mut self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        self.clear_flash();
        if let Err(error) = self.session().input(bytes) {
            self.notice(error.to_string());
            return;
        }
        let mut term = self.session().terminal.lock();
        term.scroll_display(Scroll::Bottom);
        term.selection = None;
        drop(term);
        self.blink_on = true;
        self.next_blink = Instant::now() + Duration::from_millis(600);
        self.redraw();
    }
    fn report(&mut self, bytes: Vec<u8>) {
        if let Err(error) = self.session().input(bytes) {
            self.notice(error.to_string());
        }
    }
    fn mode(&self) -> TermMode {
        *self.session().terminal.lock().mode()
    }
    fn cell(&self) -> (usize, usize) {
        let term = self.session().terminal.lock();
        let rect = self.active_rect();
        let metrics = self.metrics();
        let col = ((self.mouse.x as f32 - rect.x - self.renderer.padding).max(0.0)
            / metrics.cell_width) as usize;
        let row = ((self.mouse.y as f32 - rect.y - self.renderer.padding).max(0.0)
            / metrics.cell_height) as usize;
        (
            col.min(term.columns() - 1),
            row.min(term.screen_lines() - 1),
        )
    }
    fn point(&self) -> (Point, Side) {
        let (col, row) = self.cell();
        let offset = self.session().terminal.lock().grid().display_offset();
        let fraction = ((self.mouse.x as f32 - self.active_rect().x - self.renderer.padding)
            / self.metrics().cell_width)
            .fract();
        (
            Point::new(Line(row as i32 - offset as i32), Column(col)),
            if fraction < 0.5 {
                Side::Left
            } else {
                Side::Right
            },
        )
    }
    fn clipboard(&mut self, command: ClipboardCommand) {
        if self.clipboard.try_send(command).is_err() {
            self.notice("Clipboard busy; try again");
        }
    }
    fn paste(&mut self, id: PaneId, text: &str) {
        if let Some(pane) = self.panes.get(&id) {
            let bracketed = pane
                .session
                .terminal
                .lock()
                .mode()
                .contains(TermMode::BRACKETED_PASTE);
            if let Err(e) = pane.session.input(input::paste(text, bracketed)) {
                self.notice(e.to_string());
            } else {
                let mut term = pane.session.terminal.lock();
                term.scroll_display(Scroll::Bottom);
                term.selection = None;
                drop(term);
                self.redraw();
            }
        }
    }
    fn copy(&mut self, primary: bool) {
        let selection = self.session().terminal.lock().selection_to_string();
        if let Some(text) = selection {
            self.clipboard(ClipboardCommand::Copy(text, primary));
        }
    }
    fn finish_keyboard_selection(&mut self) {
        let mut term = self.session().terminal.lock();
        if term.mode().contains(TermMode::VI) {
            term.toggle_vi_mode();
            term.selection = None;
            drop(term);
            self.notice = None;
            self.redraw();
        }
    }

    fn extend_keyboard_selection(&mut self, key: &Key) {
        let mut term = self.session().terminal.lock();
        let motion = match key.as_ref() {
            Key::Named(NamedKey::ArrowLeft) | Key::Character("h") => ViMotion::Left,
            Key::Named(NamedKey::ArrowRight) | Key::Character("l") => ViMotion::Right,
            Key::Named(NamedKey::ArrowUp) | Key::Character("k") => ViMotion::Up,
            Key::Named(NamedKey::ArrowDown) | Key::Character("j") => ViMotion::Down,
            Key::Named(NamedKey::Home) | Key::Character("0") => ViMotion::First,
            Key::Named(NamedKey::End) | Key::Character("$") => ViMotion::Last,
            Key::Character(brace @ ("{" | "}")) => {
                let previous = brace == "{";
                let boundary = self
                    .session()
                    .shared
                    .commands
                    .lock()
                    .unwrap()
                    .copy_boundary(&term, previous);
                if let Some(point) = boundary {
                    term.vi_goto_point(point);
                    drop(term);
                    self.redraw();
                    return;
                }
                if previous {
                    ViMotion::ParagraphUp
                } else {
                    ViMotion::ParagraphDown
                }
            }
            Key::Character("w") => ViMotion::WordRight,
            Key::Character("b") => ViMotion::WordLeft,
            key => {
                let mut point = term.vi_mode_cursor.point;
                let page = term.screen_lines() as i32;
                point.line = match key {
                    Key::Named(NamedKey::PageUp) => (point.line - page).max(term.topmost_line()),
                    Key::Named(NamedKey::PageDown) => {
                        (point.line + page).min(term.bottommost_line())
                    }
                    Key::Character("g") => term.topmost_line(),
                    Key::Character("G") => term.bottommost_line(),
                    _ => return,
                };
                term.vi_goto_point(point);
                drop(term);
                self.redraw();
                return;
            }
        };
        term.vi_motion(motion);
        drop(term);
        self.redraw();
    }

    fn scroll(&mut self, scroll: Scroll) {
        self.session().terminal.lock().scroll_display(scroll);
        self.redraw();
    }
    fn reporting(&self) -> bool {
        !self.modifiers.shift_key() && self.mode().intersects(TermMode::MOUSE_MODE)
    }
    fn resize(&mut self) {
        let size = self.renderer.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        if self.renderer.surface_size() != (size.width, size.height) {
            self.renderer.resize();
        }
        self.resize_panes();
        self.redraw();
    }
    fn resize_panes(&mut self) {
        self.pane_resize_pending = false;
        self.ime_position = None;
        for (id, rect) in self.placements() {
            let pane = self.panes.get_mut(&id).unwrap();
            let size = self.renderer.pane_size(rect, pane.metrics);
            if pane.size != size {
                if let Err(error) = pane.session.resize(size) {
                    self.notice_until = None;
                    self.notice = Some(error.to_string());
                } else {
                    pane.size = size;
                }
            }
        }
    }
    fn sync_focus(&mut self) {
        let active = self.workspace.active();
        for (id, pane) in &self.panes {
            let mut term = pane.session.terminal.lock();
            let focused = *id == active && self.focused;
            if term.is_focused != focused && term.mode().contains(TermMode::FOCUS_IN_OUT) {
                let _ = pane.session.input(if focused {
                    b"\x1b[I".to_vec()
                } else {
                    b"\x1b[O".to_vec()
                });
            }
            term.is_focused = focused;
        }
    }
    fn refocus(&mut self) {
        self.clear_flash();
        if self.git_enabled {
            self.refresh_git();
        }
        self.tab_drag = false;
        self.panes.get_mut(&self.workspace.active()).unwrap().unread = false;
        self.sync_focus();
        self.wheel_lines = input::ScrollAccumulator::default();
        self.link_press = None;
        self.selecting = false;
        self.autoscroll = None;
        self.drag = None;
        self.pressed = None;
        self.composing = false;
        self.preedit.clear();
        self.palette = None;
        self.search = None;
        self.search_worker.cancel();
        self.ime_position = None;
        self.blink_on = true;
        self.resize();
    }
    /// Background lifecycle changes need layout/focus updates, not interaction resets.
    fn refresh_layout(&mut self, previous: PaneId) {
        if self.workspace.active() != previous {
            self.refocus();
        } else {
            self.sync_focus();
            self.resize();
        }
    }
    fn close_pane(&mut self, id: PaneId) {
        let previous = self.workspace.active();
        if let Some(pane) = self.panes.remove(&id) {
            pane.session.close();
            std::thread::spawn(move || drop(pane));
        }
        self.workspace.close(id);
        if !self.workspace.tabs.is_empty() {
            self.refresh_layout(previous);
        }
    }
    fn enabled(&self, action: Action) -> bool {
        match action {
            Action::NewTab => {
                !self.spawning
                    && self.workspace.tabs.len() < MAX_TABS
                    && self.panes.len() < MAX_PANES
            }
            Action::SplitColumns | Action::SplitRows => {
                !self.spawning && self.panes.len() < MAX_PANES && {
                    let r = self.active_rect();
                    let metrics = self.metrics();
                    if action == Action::SplitColumns {
                        r.width
                            >= 4.0 * self.renderer.padding
                                + 8.0 * metrics.cell_width
                                + 6.0 * self.renderer.scale
                    } else {
                        r.height
                            >= 4.0 * self.renderer.padding
                                + 4.0 * metrics.cell_height
                                + 6.0 * self.renderer.scale
                    }
                }
            }
            Action::NextTab | Action::PreviousTab => self.workspace.tabs.len() > 1,
            Action::MaximizePane | Action::NextPane | Action::PreviousPane => {
                self.workspace.tabs[self.workspace.active_tab].ids().len() > 1
            }
            Action::SendSelection if self.panes.len() < 2 => false,
            Action::SendSelection | Action::Copy => self
                .session()
                .terminal
                .lock()
                .selection_to_string()
                .is_some(),
            Action::Reload => !self.reload_pending,
            _ => true,
        }
    }
    fn palette_items(&self) -> Vec<(Action, &'static str)> {
        let query = self
            .palette
            .as_ref()
            .map(|(q, _, _)| q.to_lowercase())
            .unwrap_or_default();
        ACTIONS
            .iter()
            .filter(|(_, label, _)| label.to_lowercase().contains(&query))
            .map(|(a, l, _)| (*a, *l))
            .collect()
    }
    fn action(&mut self, action: Action, config: &mut Config) {
        if !self.enabled(action) {
            self.flash("Action unavailable in the current layout");
            return;
        }
        match action {
            Action::NewTab | Action::SplitColumns | Action::SplitRows => {
                self.spawning = true;
                let id = self.next_id;
                self.next_id += 1;
                let origin = self.workspace.active();
                let axis = match action {
                    Action::SplitColumns => Some(Axis::Columns),
                    Action::SplitRows => Some(Axis::Rows),
                    _ => None,
                };
                let config = config.clone();
                // Follow the focused shell's directory; fall back to the launch directory.
                let cwd = self
                    .session()
                    .cwd()
                    .unwrap_or_else(|| self.directory.clone());
                let proxy = self.proxy.clone();
                // New panes start at the window-wide font size.
                let size = self
                    .renderer
                    .pane_size(self.active_rect(), self.renderer.metrics());
                std::thread::spawn(move || {
                    let wake = proxy.clone();
                    let result = Session::spawn(
                        &config,
                        size,
                        &[],
                        Some(&cwd),
                        Arc::new(move || {
                            let _ = wake.send_event(Event::Wake(id));
                        }),
                    )
                    .map_err(|e| format!("{e:#}"));
                    let _ = proxy.send_event(Event::Spawned {
                        id,
                        origin,
                        axis,
                        size,
                        result,
                    });
                });
            }
            Action::TabColor => {
                let tab = &mut self.workspace.tabs[self.workspace.active_tab];
                let colors = [
                    [114, 182, 255],
                    [242, 155, 99],
                    [196, 151, 255],
                    [112, 210, 160],
                    [242, 113, 132],
                ];
                let next = tab
                    .color
                    .and_then(|color| colors.iter().position(|c| *c == color))
                    .map_or(0, |i| i + 1);
                tab.color = colors.get(next).copied();
            }
            Action::GitStatus => {
                self.clear_flash();
                self.refresh_git();
            }
            Action::MaximizePane => {
                let tab = &mut self.workspace.tabs[self.workspace.active_tab];
                tab.maximized = !tab.maximized;
                self.refocus();
            }
            Action::MoveTabLeft | Action::MoveTabRight => {
                let pos = self.workspace.active_tab;
                self.workspace.move_tab(if action == Action::MoveTabLeft {
                    pos.saturating_sub(1)
                } else {
                    pos + 1
                });
            }
            Action::FocusLeft
            | Action::FocusRight
            | Action::FocusUp
            | Action::FocusDown
            | Action::ResizeLeft
            | Action::ResizeRight
            | Action::ResizeUp
            | Action::ResizeDown => {
                use Action::*;
                let axis = if matches!(action, FocusLeft | FocusRight | ResizeLeft | ResizeRight) {
                    Axis::Columns
                } else {
                    Axis::Rows
                };
                let positive = matches!(action, FocusRight | FocusDown | ResizeRight | ResizeDown);
                self.workspace.tabs[self.workspace.active_tab].maximized = false;
                if matches!(action, FocusLeft | FocusRight | FocusUp | FocusDown) {
                    self.workspace.focus_direction(
                        self.renderer.content_rect(self.workspace.tabs.len()),
                        self.gap(),
                        axis,
                        positive,
                    );
                } else {
                    self.workspace
                        .adjust(axis, if positive { 0.05 } else { -0.05 });
                }
                self.refocus();
            }
            Action::SaveWorkspace => {
                let layout = SavedLayout {
                    workspace: self.workspace.clone(),
                    directories: self
                        .panes
                        .iter()
                        .map(|(id, p)| {
                            (
                                *id,
                                p.session.cwd().unwrap_or_else(|| self.directory.clone()),
                            )
                        })
                        .collect(),
                };
                let proxy = self.proxy.clone();
                let path = self.layout_path.clone();
                std::thread::spawn(move || {
                    let event = match layout.save(&path) {
                        Ok(()) => Event::Flash(format!("Workspace saved to {}", path.display())),
                        Err(e) => Event::Notice(format!("Save failed · {e:#}")),
                    };
                    let _ = proxy.send_event(event);
                });
            }
            Action::OpenConfig => {
                let path = self.config_path.clone();
                let editor = config.link_editor.clone();
                let proxy = self.proxy.clone();
                std::thread::spawn(move || {
                    let open = || -> Result<()> {
                        std::fs::create_dir_all(path.parent().unwrap())?;
                        std::fs::OpenOptions::new()
                            .append(true)
                            .create(true)
                            .open(&path)?;
                        let target = links::Target::File {
                            path: path.clone(),
                            line: None,
                            column: None,
                        };
                        anyhow::ensure!(
                            links::command(&target, path.parent().unwrap(), &editor)?
                                .status()?
                                .success(),
                            "Editor failed"
                        );
                        Ok(())
                    };
                    if let Err(e) = open() {
                        let _ = proxy
                            .send_event(Event::Notice(format!("Open configuration failed · {e}")));
                    }
                });
            }
            Action::ClosePane if config.confirm_close && self.session().busy() => {
                self.palette = Some((
                    String::new(),
                    0,
                    Picker::Close(Some(self.workspace.active())),
                ));
            }
            Action::ClosePane => self.close_pane(self.workspace.active()),
            Action::NextTab | Action::PreviousTab => {
                self.workspace.cycle_tab(action == Action::NextTab);
                self.refocus();
            }
            Action::NextPane | Action::PreviousPane => {
                self.workspace.cycle_pane(action == Action::NextPane);
                self.refocus();
            }
            Action::PreviousFailure | Action::PreviousCommand | Action::NextCommand => {
                let found = {
                    let session = self.session();
                    let mut term = session.terminal.lock();
                    let mut history = session.shared.commands.lock().unwrap();
                    if action == Action::PreviousFailure {
                        history.previous_failure(&mut term)
                    } else {
                        history.navigate(&mut term, action == Action::PreviousCommand)
                    }
                };
                if found {
                    self.redraw();
                } else {
                    self.flash("No earlier command in scrollback");
                }
            }
            Action::CopyLastOutput => {
                let output = self
                    .session()
                    .shared
                    .commands
                    .lock()
                    .unwrap()
                    .last_output()
                    .map(str::to_owned);
                if let Some(output) = output {
                    if self
                        .clipboard
                        .try_send(ClipboardCommand::Copy(output, false))
                        .is_ok()
                    {
                        self.flash("Copied last command output");
                    } else {
                        self.notice("Clipboard busy; try again");
                    }
                } else {
                    self.notice(
                        "No captured output; requires Bash/Zsh integration and retained scrollback",
                    );
                }
            }
            Action::SelectText => {
                let mut term = self.session().terminal.lock();
                if !term.mode().contains(TermMode::VI) {
                    term.toggle_vi_mode();
                }
                term.selection = None;
                drop(term);
                self.notice(
                    "Copy mode · click or move to the start · v to start selecting · Esc to cancel",
                );
            }
            Action::Copy => {
                self.copy(false);
                self.finish_keyboard_selection();
            }
            Action::Paste => {
                self.clipboard(ClipboardCommand::Paste(self.workspace.active(), false))
            }
            Action::Reload => {
                self.reload_pending = true;
                let path = self.config_path.clone();
                let proxy = self.proxy.clone();
                std::thread::spawn(move || {
                    let _ = proxy.send_event(Event::Config(
                        Config::load(&path).map_err(|e| format!("{e:#}")),
                    ));
                });
            }
            Action::ZoomIn | Action::ZoomOut | Action::ZoomReset => {
                config.font_size = match action {
                    Action::ZoomIn => (config.font_size + 1.0).min(72.0),
                    Action::ZoomOut => (config.font_size - 1.0).max(6.0),
                    _ => {
                        // Resetting the window also clears every pane's own zoom.
                        for pane in self.panes.values_mut() {
                            pane.zoom = 0.0;
                        }
                        self.configured_font_size
                    }
                };
                self.renderer.configure_font(config);
                self.remeasure(config);
            }
            Action::PaneZoomIn | Action::PaneZoomOut | Action::PaneZoomReset => {
                let pane = self.panes.get_mut(&self.workspace.active()).unwrap();
                let current = (config.font_size + pane.zoom).clamp(6.0, 72.0);
                pane.zoom = match action {
                    Action::PaneZoomIn => (current + 1.0).min(72.0) - config.font_size,
                    Action::PaneZoomOut => (current - 1.0).max(6.0) - config.font_size,
                    _ => 0.0,
                };
                self.remeasure(config);
            }
            Action::Themes
            | Action::SendSelection
            | Action::Palette
            | Action::CommandHistory
            | Action::SwitchPane
            | Action::RenameTab => {
                self.search = None;
                self.search_worker.cancel();
                let mut query = String::new();
                let picker = match action {
                    Action::CommandHistory => {
                        Picker::History(self.session().shared.commands.lock().unwrap().recent())
                    }
                    Action::RenameTab => {
                        query = self.workspace.tabs[self.workspace.active_tab].name.clone();
                        Picker::Rename
                    }
                    Action::Themes => Picker::Themes,
                    Action::SendSelection | Action::SwitchPane => {
                        let text = if action == Action::SendSelection {
                            let Some(text) = self.session().terminal.lock().selection_to_string()
                            else {
                                return;
                            };
                            if text.len() > vibeterm::session::MAX_INPUT {
                                self.notice("Selection exceeds 256 KiB");
                                return;
                            }
                            Some(text)
                        } else {
                            None
                        };
                        let mut rows = Vec::new();
                        for (index, tab) in self.workspace.tabs.iter().enumerate() {
                            for id in tab.ids() {
                                if text.is_some() && id == self.workspace.active() {
                                    continue;
                                }
                                let pane = &self.panes[&id];
                                let cwd = pane.session.cwd().unwrap_or_default();
                                rows.push((
                                    id,
                                    format!(
                                        "{} {} · pane {id} · {} · {}",
                                        index + 1,
                                        tab.name,
                                        pane.session.shared.title.lock().unwrap(),
                                        cwd.display()
                                    ),
                                ));
                            }
                        }
                        Picker::Panes(rows, text)
                    }
                    _ => Picker::Actions,
                };
                self.palette = Some((query, 0, picker));
            }
            Action::Search | Action::SearchAll => {
                self.palette = None;
                self.search = Some(SearchUi {
                    all: action == Action::SearchAll,
                    remaining: Vec::new(),
                    backward: false,
                    query: String::new(),
                    status: "Type to search · Enter next · Shift Enter previous · Esc close".into(),
                    token: 0,
                    matched: None,
                });
            }
        }
        self.redraw();
    }

    fn search_next_pane(&mut self) {
        let ui = self.search.as_mut().unwrap();
        while let Some(pane) = ui.remaining.pop() {
            let Some(p) = self.panes.get(&pane) else {
                continue;
            };
            let request = search::Request {
                pane,
                token: ui.token,
                query: ui.query.clone(),
                origin: Point::new(Line(0), Column(0)),
                backward: ui.backward,
                terminal: p.session.terminal.clone(),
                revision: p.session.shared.revision.clone(),
            };
            ui.status = self
                .search_worker
                .submit(request)
                .err()
                .unwrap_or_else(|| "Searching all panes…".into());
            return;
        }
        ui.status = "No matching pane".into();
    }

    fn search_submit(&mut self, next: bool, backward: bool) {
        let Some(ui) = &self.search else {
            return;
        };
        if ui.all {
            let mut ids: Vec<_> = self.workspace.tabs.iter().flat_map(|t| t.ids()).collect();
            if backward {
                ids.reverse();
            }
            let index = ids
                .iter()
                .position(|id| *id == self.workspace.active())
                .unwrap();
            let n = ids.len();
            ids.rotate_left((index + usize::from(next)) % n);
            ids.reverse();
            let ui = self.search.as_mut().unwrap();
            ui.remaining = ids;
            ui.backward = backward;
            ui.matched = None;
        }
        let ui = self.search.as_mut().unwrap();
        let query = ui.query.clone();
        let matched = ui.matched.clone();
        let token = self.search_worker.cancel();
        ui.token = token;
        if query.is_empty() {
            let ui = self.search.as_mut().unwrap();
            ui.status = "Type to search".into();
            ui.matched = None;
            self.session().terminal.lock().selection = None;
            return;
        }
        if ui.all {
            self.search_next_pane();
            return;
        }
        let pane = self.workspace.active();
        let session = self.session();
        let term = session.terminal.lock();
        let mut origin = Point::new(Line(-(term.grid().display_offset() as i32)), Column(0));
        if next && let Some(found) = matched {
            origin = if backward {
                *found.start()
            } else {
                *found.end()
            };
            if backward {
                if origin.column.0 > 0 {
                    origin.column.0 -= 1;
                } else {
                    origin.line.0 -= 1;
                    origin.column = term.last_column();
                }
            } else {
                origin.column.0 += 1;
                if origin.column.0 >= term.columns() {
                    origin.column = Column(0);
                    origin.line.0 += 1;
                }
            }
            if origin.line < term.topmost_line() {
                origin = Point::new(term.bottommost_line(), term.last_column());
            }
            if origin.line > term.bottommost_line() {
                origin = Point::new(term.topmost_line(), Column(0));
            }
        }
        drop(term);
        let request = search::Request {
            token,
            pane,
            query,
            origin,
            backward,
            terminal: session.terminal.clone(),
            revision: session.shared.revision.clone(),
        };
        let result = self.search_worker.submit(request);
        let ui = self.search.as_mut().unwrap();
        ui.token = token;
        ui.status = result.err().unwrap_or_else(|| "Searching…".into());
    }
}

struct App {
    args: Args,
    config: Config,
    config_path: PathBuf,
    proxy: EventLoopProxy<Event>,
    state: Option<State>,
    failure: Option<anyhow::Error>,
    started: Instant,
    /// System font discovery, started before the event loop so it overlaps window setup.
    fonts: Option<std::thread::JoinHandle<FontSystem>>,
}
impl App {
    fn initialize(&mut self, event_loop: &ActiveEventLoop) -> Result<State> {
        let layout_path = self
            .args
            .workspace
            .clone()
            .unwrap_or_else(|| self.config_path.with_file_name("workspace.toml"));
        let layout_path = std::env::current_dir()?.join(layout_path);
        let layout = if self.args.restore {
            Some(SavedLayout::load(&layout_path).context("Restore workspace")?)
        } else {
            None
        };
        let initial = layout.as_ref().map_or(1, |l| l.workspace.active());
        let attributes = Window::default_attributes()
            .with_title("vibeterm")
            .with_inner_size(LogicalSize::new(1060, 700))
            .with_min_inner_size(LogicalSize::new(320, 180));
        let attributes = winit::platform::wayland::WindowAttributesExtWayland::with_name(
            attributes, "vibeterm", "vibeterm",
        );
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .context("Open native window")?,
        );
        window.set_ime_allowed(true);
        // Measure the font and start the shell while the GPU initialises on this thread.
        let fonts = self.fonts.take().context("Fonts already consumed")?;
        let (scale, inner) = (window.scale_factor() as f32, window.inner_size());
        let config = self.config.clone();
        let command = self.args.command.clone();
        let directory = layout
            .as_ref()
            .and_then(|l| {
                l.directories
                    .iter()
                    .find(|(id, _)| *id == initial)
                    .map(|(_, d)| d.clone())
            })
            .or_else(|| self.args.directory.clone());
        let proxy = self.proxy.clone();
        let early = std::thread::spawn(move || {
            let mut fonts = fonts
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            let metrics = measure_cell(&mut fonts, &config, scale, config.font_size);
            let size = window_cells(inner.width, inner.height, scale, &config, metrics);
            let session = Session::spawn(
                &config,
                size,
                &command,
                directory.as_deref(),
                Arc::new(move || {
                    let _ = proxy.send_event(Event::Wake(initial));
                }),
            );
            (fonts, session.map(|session| (session, size)))
        });
        let mut spawned = None;
        let renderer = pollster::block_on(Renderer::new(window, &self.config, || {
            let (fonts, session) = early
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            spawned = Some(session);
            fonts
        }));
        let (session, size) = match spawned {
            Some(result) => result?,
            // GPU setup failed before joining; the early thread finishes on its own.
            None => return Err(renderer.err().unwrap()),
        };
        let renderer = renderer?;
        if self.args.diagnostics {
            eprintln!("GPU: {}", renderer.adapter_info);
            eprintln!(
                "Window: {:?}, scale={}, font={} {}, grid={}x{}, scrollback={}",
                renderer.window.inner_size(),
                renderer.scale,
                self.config.font_family,
                self.config.font_size,
                renderer.size().columns,
                renderer.size().rows,
                self.config.scrollback
            );
            if let Some(monitor) = renderer.window.current_monitor() {
                eprintln!(
                    "Monitor: {:?}, refresh={:?} mHz",
                    monitor.size(),
                    monitor.refresh_rate_millihertz()
                );
            }
        }
        let search_proxy = self.proxy.clone();
        let search_worker = SearchWorker::new(move |result| {
            let _ = search_proxy.send_event(Event::Search(result));
        });
        let watch_proxy = self.proxy.clone();
        let watcher = ConfigWatcher::start(self.config_path.clone(), move |result| {
            let _ = watch_proxy.send_event(Event::Config(result));
        });
        let watcher_error = watcher
            .as_ref()
            .err()
            .map(|e| format!("Automatic config reload unavailable: {e}"));
        let mut state = State {
            layout_path,
            git_pending: false,
            git_next: None,
            git_enabled: self.config.git_status,
            discard_git_result: false,
            bindings: actions::Bindings::new(&self.config.keybindings),
            tab_drag: false,
            last_divider: None,
            search: None,
            search_worker,
            _watcher: watcher.ok(),
            panes: BTreeMap::from([(
                initial,
                Pane {
                    session,
                    size,
                    zoom: 0.0,
                    metrics: renderer.metrics(),
                    snapshot: Snapshot::default(),
                    unread: false,
                    last_status: None,
                    git: None,
                },
            )]),
            workspace: Workspace::new(initial),
            next_id: 2,
            spawning: false,
            proxy: self.proxy.clone(),
            directory: self
                .args
                .directory
                .clone()
                .unwrap_or(std::env::current_dir()?),
            config_path: self.config_path.clone(),
            palette: None,
            renderer,
            clipboard: clipboard_worker(self.proxy.clone()),
            modifiers: ModifiersState::empty(),
            mouse: PhysicalPosition::new(0.0, 0.0),
            pressed: None,
            last_click: None,
            selecting: false,
            autoscroll: None,
            drag: None,
            pane_resize_pending: false,
            cursor_icon: CursorIcon::Default,
            hovered_link: None,
            link_press: None,
            configured_font_size: self.config.font_size,
            preedit: String::new(),
            composing: false,
            focused: true,
            occluded: false,
            blink_on: true,
            next_blink: Instant::now() + Duration::from_millis(600),
            retry: None,
            notice: watcher_error,
            notice_until: None,
            reload_pending: false,
            wheel_pixels: 0.0,
            wheel_lines: input::ScrollAccumulator::default(),
            title: String::new(),
            ime_position: None,
        };
        if let Some(layout) = layout {
            state.workspace = layout.workspace;
            for (id, dir) in layout.directories {
                state.next_id = state.next_id.max(id + 1);
                if id == initial {
                    continue;
                }
                let proxy = state.proxy.clone();
                let session = Session::spawn(
                    &self.config,
                    size,
                    &[],
                    Some(&dir),
                    Arc::new(move || {
                        let _ = proxy.send_event(Event::Wake(id));
                    }),
                )?;
                state.panes.insert(
                    id,
                    Pane {
                        session,
                        size,
                        zoom: 0.,
                        metrics: state.renderer.metrics(),
                        snapshot: Snapshot::default(),
                        unread: false,
                        last_status: None,
                        git: None,
                    },
                );
            }
            state.sync_focus();
            state.resize_panes();
        }
        if state.git_enabled {
            state.refresh_git();
        }
        Ok(state)
    }
}

impl ApplicationHandler<Event> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.state.is_some() {
            return;
        }
        match self.initialize(event_loop) {
            Ok(state) => {
                state.redraw();
                self.state = Some(state);
            }
            Err(error) => {
                self.failure = Some(error);
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: Event) {
        let Some(state) = &mut self.state else {
            return;
        };
        if state.workspace.tabs.is_empty() {
            event_loop.exit();
            return;
        }
        match event {
            Event::Git(id, result) => {
                state.git_pending = false;
                if !state.discard_git_result
                    && !state.git_next.as_ref().is_some_and(|(next, _)| *next == id)
                    && let Some(pane) = state.panes.get_mut(&id)
                {
                    pane.git = result;
                    if id == state.workspace.active() {
                        state.redraw();
                    }
                }
                if let Some((next, dir)) = state.git_next.take()
                    && state.panes.contains_key(&next)
                {
                    state.lookup_git(next, dir);
                }
            }
            Event::Wake(id) => {
                let Some(pane) = state.panes.get_mut(&id) else {
                    return;
                };
                let background = !state.workspace.visible(id);
                let first_activity = background && !pane.unread;
                pane.unread = background;
                let completion = if pane.session.shared.completed.swap(false, Ordering::AcqRel) {
                    pane.session
                        .shared
                        .commands
                        .lock()
                        .unwrap()
                        .completion
                        .take()
                } else {
                    None
                };
                if let Some(result) = completion {
                    pane.last_status = Some(result);
                    pane.git = None;
                }
                let error = pane.session.shared.error.lock().unwrap().take();
                let exited = pane.session.shared.exited.load(Ordering::Acquire);
                let copies = std::mem::take(&mut *pane.session.shared.clipboard.lock().unwrap());
                for (slot, text) in copies.into_iter().enumerate() {
                    if let Some(text) = text {
                        state.clipboard(ClipboardCommand::Copy(text, slot == 1));
                    }
                }
                if completion.is_some() && id == state.workspace.active() && self.config.git_status
                {
                    state.refresh_git();
                }
                if let Some((status, duration)) = completion
                    && self.config.notify_after_seconds > 0
                    && duration.as_secs() >= self.config.notify_after_seconds
                    && (!state.focused || id != state.workspace.active())
                {
                    state.flash(format!(
                        "Pane {id} finished · exit {status} · {:.1}s",
                        duration.as_secs_f64()
                    ));
                    if !state.focused {
                        state.renderer.window.request_user_attention(Some(
                            winit::window::UserAttentionType::Informational,
                        ));
                    }
                }
                if let Some(error) = error {
                    state.notice(error);
                }
                if exited && !self.args.hold {
                    state.close_pane(id);
                } else if exited && state.notice.is_none() {
                    state.notice("Process exited · Ctrl Shift W closes the pane");
                }
                if state.workspace.tabs.is_empty() {
                    event_loop.exit();
                    return;
                }
                if first_activity || state.workspace.visible(id) {
                    state.redraw();
                }
            }
            Event::Spawned {
                id,
                origin,
                axis,
                size,
                result,
            } => {
                state.spawning = false;
                match result {
                    Ok(session) if state.panes.contains_key(&origin) => {
                        let previous = state.workspace.active();
                        state.workspace.focus(origin);
                        state.panes.insert(
                            id,
                            Pane {
                                session,
                                size,
                                zoom: 0.0,
                                metrics: state.renderer.metrics(),
                                snapshot: Snapshot::default(),
                                unread: false,
                                last_status: None,
                                git: None,
                            },
                        );
                        if let Some(axis) = axis {
                            state.workspace.split(id, axis);
                        } else {
                            state.workspace.add_tab(id);
                        }
                        if previous != origin {
                            state.workspace.focus(previous);
                        }
                        state.refresh_layout(previous);
                        // A short-lived child can exit before its Spawned event is delivered.
                        if state.panes[&id]
                            .session
                            .shared
                            .exited
                            .load(Ordering::Acquire)
                            && !self.args.hold
                        {
                            state.close_pane(id);
                        }
                    }
                    Ok(session) => {
                        session.close();
                        std::thread::spawn(move || drop(session));
                    }
                    Err(error) => state.notice(error),
                }
            }
            Event::Paste(id, Ok(_))
                if id != state.workspace.active() || state.palette.is_some() =>
            {
                state.notice("Paste cancelled · focus changed")
            }
            Event::Paste(_, Ok(text)) if text.len() > vibeterm::session::MAX_INPUT => {
                state.notice("Paste exceeds 256 KiB")
            }
            Event::Paste(id, Ok(text))
                if text.contains(['\r', '\n']) && state.workspace.active() == id =>
            {
                state.search = None;
                state.palette = Some((String::new(), 0, Picker::Paste(id, text)));
                state.redraw();
            }
            Event::Paste(id, Ok(text)) => {
                state.paste(id, &text);
            }
            Event::Flash(message) => state.flash(message),
            Event::Paste(_, Err(error)) | Event::Notice(error) => state.notice(error),
            Event::Search(response) => {
                if state
                    .search
                    .as_ref()
                    .is_some_and(|ui| ui.all && ui.token == response.token)
                {
                    if !state.panes.contains_key(&response.pane)
                        || matches!(response.result, Ok(None))
                    {
                        state.search_next_pane();
                        state.redraw();
                        return;
                    }
                    if response.pane != state.workspace.active()
                        && matches!(response.result, Ok(Some(_)))
                    {
                        let saved = state.search.take();
                        state.workspace.focus(response.pane);
                        state.refocus();
                        state.search = saved;
                    } else if let Err(error) = &response.result {
                        state.search.as_mut().unwrap().status = error.clone();
                        state.redraw();
                        return;
                    }
                }
                if let Some(ui) = &mut state.search
                    && ui.token == response.token
                    && state.workspace.active() == response.pane
                {
                    let pane = &state.panes[&response.pane];
                    let mut term = pane.session.terminal.lock();
                    if pane.session.shared.revision.load(Ordering::Acquire) != response.revision {
                        ui.status = "Output changed; press Enter to search again".into();
                    } else {
                        match response.result {
                            Ok(Some(found)) => {
                                let mut selection = Selection::new(
                                    SelectionType::Simple,
                                    *found.start(),
                                    Side::Left,
                                );
                                selection.update(*found.end(), Side::Right);
                                term.selection = Some(selection);
                                term.scroll_to_point(*found.start());
                                ui.matched = Some(found);
                                ui.status = if ui.all {
                                    "Enter next pane · Shift Enter previous pane · Esc close"
                                } else {
                                    "Enter next · Shift Enter previous · Esc close"
                                }
                                .into();
                            }
                            Ok(None) => {
                                ui.matched = None;
                                ui.status = "No match".into();
                                term.selection = None;
                            }
                            Err(e) => ui.status = e,
                        }
                    }
                    drop(term);
                    state.redraw();
                }
            }
            Event::Config(result) => {
                state.reload_pending = false;
                match result {
                    Ok(mut config) => {
                        let zoom = self.config.font_size - state.configured_font_size;
                        state.configured_font_size = config.font_size;
                        config.font_size = (config.font_size + zoom).clamp(6.0, 72.0);
                        state.blink_on = true;
                        for pane in state.panes.values() {
                            pane.session.configure(&config);
                        }
                        state.renderer.configure_font(&config);
                        state.remeasure(&config);
                        state.bindings = actions::Bindings::new(&config.keybindings);
                        self.config = config;
                        state.git_enabled = self.config.git_status;
                        if state.git_enabled {
                            state.refresh_git();
                        } else {
                            state.git_next = None;
                            state.discard_git_result = true;
                            for pane in state.panes.values_mut() {
                                pane.git = None;
                            }
                        }
                        state.flash("Configuration reloaded");
                    }
                    Err(error) => state.notice(format!(
                        "Reload rejected; keeping previous settings: {error}"
                    )),
                }
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        let Some(state) = &mut self.state else {
            return;
        };
        if state.workspace.tabs.is_empty() {
            event_loop.exit();
            return;
        }
        match event {
            WindowEvent::DroppedFile(path) => match attachments::path_text(&path) {
                Ok(text) => state.paste(state.workspace.active(), &text),
                Err(error) => state.notice(format!("File drop failed: {error:#}")),
            },
            WindowEvent::CloseRequested
                if self.config.confirm_close && state.panes.values().any(|p| p.session.busy()) =>
            {
                state.search = None;
                state.palette = Some((String::new(), 0, Picker::Close(None)));
                state.redraw();
            }
            WindowEvent::CloseRequested => {
                for pane in state.panes.values() {
                    pane.session.close();
                }
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if state.renderer.surface_size() != (size.width, size.height) {
                    state.ime_position = None;
                    state.resize();
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                state.renderer.configure_font(&self.config);
                state.remeasure(&self.config);
            }
            WindowEvent::Occluded(occluded) => {
                state.occluded = occluded;
                if !occluded {
                    state.redraw();
                }
            }
            WindowEvent::Focused(focused) => {
                state.focused = focused;
                if focused {
                    state.renderer.window.request_user_attention(None);
                }
                state.session().terminal.lock().is_focused = focused;
                if state.mode().contains(TermMode::FOCUS_IN_OUT) {
                    state.report(if focused {
                        b"\x1b[I".to_vec()
                    } else {
                        b"\x1b[O".to_vec()
                    });
                }
                if !focused {
                    state.tab_drag = false;
                    state.pressed = None;
                    state.link_press = None;
                    state.selecting = false;
                    state.autoscroll = None;
                    state.drag = None;
                }
                state.blink_on = true;
                state.redraw();
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                state.modifiers = modifiers.state();
                state.redraw();
            }
            WindowEvent::Ime(Ime::Preedit(text, cursor)) => {
                // Compositors answer every IME cursor-area update with an empty preedit;
                // redrawing for those doubled the frames drawn while typing.
                if state.preedit != text || state.composing != cursor.is_some() {
                    state.preedit = text;
                    state.composing = cursor.is_some();
                    state.redraw();
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                state.preedit.clear();
                state.composing = false;
                if let Some(ui) = &mut state.search {
                    if ui.query.len() + text.len() <= 256 {
                        ui.query.push_str(&text);
                        state.search_submit(false, false);
                    }
                    state.redraw();
                } else if let Some((query, selected, _)) = &mut state.palette {
                    if query.len() + text.len() <= 256 {
                        query.push_str(&text);
                        *selected = 0;
                    }
                    state.redraw();
                } else if !state.mode().contains(TermMode::VI) {
                    state.send(text.into_bytes());
                }
            }
            WindowEvent::Ime(Ime::Disabled) => {
                if !state.preedit.is_empty() || state.composing {
                    state.preedit.clear();
                    state.composing = false;
                    state.redraw();
                }
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } if event.state == ElementState::Pressed => {
                if state.composing {
                    return;
                }
                let mods = state.modifiers;
                let key = &input::latin(&event.logical_key, event.physical_key, mods);
                if state.search.is_some() {
                    if *key == Key::Named(NamedKey::Escape) {
                        state.search = None;
                        state.search_worker.cancel();
                        state.redraw();
                        return;
                    }
                    if *key == Key::Named(NamedKey::Enter) {
                        state.search_submit(true, mods.shift_key());
                        state.redraw();
                        return;
                    }
                    if *key == Key::Named(NamedKey::Backspace) {
                        state.search.as_mut().unwrap().query.pop();
                        state.search_submit(false, false);
                        state.redraw();
                        return;
                    }
                    if !mods.control_key() && !mods.alt_key() && !mods.super_key() {
                        if let Some(text) = event.text.as_deref() {
                            let ui = state.search.as_mut().unwrap();
                            if ui.query.len() + text.len() <= 256 {
                                ui.query.push_str(text);
                                state.search_submit(false, false);
                            }
                        }
                        state.redraw();
                        return;
                    }
                }
                if state.palette.is_some() {
                    let items = if matches!(state.palette, Some((_, _, Picker::Actions))) {
                        state.palette_items()
                    } else {
                        Vec::new()
                    };
                    let (query, selected, picker) = state.palette.as_mut().unwrap();
                    let count = || match &*picker {
                        Picker::History(entries) => shell::matching(entries, query).len(),
                        Picker::Themes => THEMES.len(),
                        Picker::Panes(rows, _) => pane_matches(rows, query).count(),
                        _ => items.len(),
                    };
                    match key {
                        Key::Named(NamedKey::Escape) => state.palette = None,
                        Key::Named(NamedKey::ArrowDown) => {
                            *selected = (*selected + 1).min(count().saturating_sub(1))
                        }
                        Key::Named(NamedKey::ArrowUp) => *selected = selected.saturating_sub(1),
                        Key::Named(NamedKey::Backspace) => {
                            query.pop();
                            *selected = 0;
                        }
                        Key::Named(NamedKey::Enter) => {
                            if event.repeat {
                                return;
                            }
                            let (query, index, picker) = state.palette.take().unwrap();
                            match picker {
                                Picker::History(entries) => {
                                    if let Some(entry) =
                                        shell::matching(&entries, &query).get(index)
                                    {
                                        state.paste(state.workspace.active(), &entry.command);
                                    }
                                }
                                Picker::Themes => apply_theme(&mut self.config, index),
                                Picker::Panes(rows, text) => {
                                    if let Some((id, _)) = pane_matches(&rows, &query).nth(index)
                                        && state.workspace.focus(*id)
                                    {
                                        state.refocus();
                                        if let Some(text) = text {
                                            state.palette =
                                                Some((String::new(), 0, Picker::Paste(*id, text)));
                                        }
                                    }
                                }
                                Picker::Rename => {
                                    state.workspace.tabs[state.workspace.active_tab].name = query
                                        .trim()
                                        .chars()
                                        .filter(|c| !c.is_control())
                                        .take(32)
                                        .collect();
                                }
                                Picker::Close(Some(id)) => state.close_pane(id),
                                Picker::Close(None) => {
                                    for pane in state.panes.values() {
                                        pane.session.close();
                                    }
                                    event_loop.exit();
                                    return;
                                }
                                Picker::Paste(id, text) => state.paste(id, &text),
                                Picker::Actions => {
                                    if let Some((action, _)) = items.get(index) {
                                        state.action(*action, &mut self.config);
                                    }
                                }
                            }
                        }
                        _ if matches!(picker, Picker::Paste(..) | Picker::Close(_)) => {}
                        _ => {
                            if !mods.control_key()
                                && !mods.alt_key()
                                && !mods.super_key()
                                && let Some(text) = event.text.as_deref()
                                && query.len() + text.len() <= 256
                            {
                                query.push_str(text);
                                *selected = 0;
                            }
                        }
                    }
                    state.redraw();
                    if state.workspace.tabs.is_empty() {
                        event_loop.exit();
                    }
                    return;
                }
                let action = if mods.is_empty() {
                    None
                } else {
                    state.bindings.resolve(
                        key,
                        &input::latin(&event.key_without_modifiers(), event.physical_key, mods),
                        mods,
                    )
                };
                if state.mode().contains(TermMode::VI) {
                    if mods.is_empty() && key.as_ref() == Key::Character("v") {
                        if event.repeat {
                            return;
                        }
                        let mut term = state.session().terminal.lock();
                        if term.selection.is_none() {
                            let mut selection = Selection::new(
                                SelectionType::Simple,
                                term.vi_mode_cursor.point,
                                Side::Left,
                            );
                            selection.include_all();
                            term.selection = Some(selection);
                            drop(term);
                            state.notice(
                                "Selecting · click or move to the end · y to copy · Esc to cancel",
                            );
                        }
                    } else if (action == Some(Action::Copy)
                        || (mods.is_empty() && key.as_ref() == Key::Character("y")))
                        && state.session().terminal.lock().selection.is_some()
                    {
                        state.action(Action::Copy, &mut self.config);
                    } else if *key == Key::Named(NamedKey::Escape) {
                        state.finish_keyboard_selection();
                    } else if !mods.intersects(
                        ModifiersState::CONTROL | ModifiersState::ALT | ModifiersState::SUPER,
                    ) {
                        state.extend_keyboard_selection(key);
                    }
                    return;
                }
                if let Some(action) = action {
                    state.action(action, &mut self.config);
                    if state.workspace.tabs.is_empty() {
                        event_loop.exit();
                    }
                    return;
                }
                if mods.shift_key() && !mods.control_key() && !mods.alt_key() {
                    match key {
                        Key::Named(NamedKey::PageUp) => {
                            state.scroll(Scroll::PageUp);
                            return;
                        }
                        Key::Named(NamedKey::PageDown) => {
                            state.scroll(Scroll::PageDown);
                            return;
                        }
                        Key::Named(NamedKey::Home) => {
                            state.scroll(Scroll::Top);
                            return;
                        }
                        Key::Named(NamedKey::End) => {
                            state.scroll(Scroll::Bottom);
                            return;
                        }
                        _ => (),
                    }
                }
                if *key == Key::Named(NamedKey::Escape) {
                    state.notice = None;
                }
                if !mods.super_key() {
                    state.send(input::encode(
                        key,
                        event.text.as_deref(),
                        mods,
                        state.mode(),
                    ));
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if state.tab_drag {
                    state.mouse = position;
                    let width = state.renderer.window.inner_size().width.max(1) as f64
                        / state.workspace.tabs.len() as f64;
                    let index = ((position.x / width) as usize).min(state.workspace.tabs.len() - 1);
                    state.workspace.move_tab(index);
                    state.redraw();
                    return;
                }
                if let Some(divider) = state.drag.clone()
                    && state.palette.is_none()
                {
                    state.mouse = position;
                    let min = 2.0 * state.renderer.padding + 2.0 * state.renderer.cell_width;
                    let min = match divider.axis {
                        Axis::Columns => min,
                        Axis::Rows => 2.0 * state.renderer.padding + state.renderer.cell_height,
                    };
                    let gap = state.gap();
                    state
                        .workspace
                        .drag(&divider, gap, position.x as f32, position.y as f32, min);
                    state.pane_resize_pending = true;
                    state.redraw();
                    return;
                }
                let previous = state.cell();
                let previous_divider = state.divider();
                state.mouse = position;
                if previous_divider != state.divider()
                    || state.modifiers.control_key()
                    || self.config.link_single_click
                    || state.hovered_link.is_some()
                {
                    state.redraw();
                }
                if state.palette.is_some() {
                    return;
                }
                if let Some(press) = &mut state.link_press {
                    if !press.gesture.update([position.x, position.y]) {
                        return;
                    }
                    let press = state.link_press.take().unwrap();
                    state.selecting = true;
                    state.last_click = None;
                    state.session().terminal.lock().selection = Some(Selection::new(
                        SelectionType::Simple,
                        press.point,
                        press.side,
                    ));
                }
                if state.pressed.is_none() {
                    let icon = match state.divider().map(|d| d.axis) {
                        Some(Axis::Columns) => CursorIcon::ColResize,
                        Some(Axis::Rows) => CursorIcon::RowResize,
                        None => CursorIcon::Default,
                    };
                    state.set_cursor_icon(icon);
                }
                let current = state.cell();
                if state.selecting {
                    let (point, side) = state.point();
                    if let Some(selection) = state.session().terminal.lock().selection.as_mut() {
                        selection.update(point, side);
                    }
                    if state.overscroll() != 0.0 && state.autoscroll.is_none() {
                        state.autoscroll = Some(Instant::now());
                    }
                    state.redraw();
                } else if current != previous
                    && state
                        .active_rect()
                        .contains(position.x as f32, position.y as f32)
                    && !state.mode().contains(TermMode::VI)
                    && state.reporting()
                    && (state.mode().contains(TermMode::MOUSE_MOTION)
                        || (state.mode().contains(TermMode::MOUSE_DRAG) && state.pressed.is_some()))
                {
                    let code = match state.pressed {
                        Some(MouseButton::Left) => 0,
                        Some(MouseButton::Middle) => 1,
                        Some(MouseButton::Right) => 2,
                        _ => 3,
                    } + 32;
                    state.report(input::mouse(
                        code,
                        current.0,
                        current.1,
                        false,
                        state.modifiers,
                        state.mode(),
                    ));
                }
            }
            WindowEvent::CursorLeft { .. } => {
                if state.link_press.take().is_some() {
                    state.pressed = None;
                }
                state.mouse = PhysicalPosition::new(-1.0, -1.0);
                state.set_cursor_icon(CursorIcon::Default);
                state.redraw();
            }
            WindowEvent::MouseInput {
                state: button_state,
                button,
                ..
            } => {
                let pressed = button_state == ElementState::Pressed;
                if button == MouseButton::Left && !pressed && state.tab_drag {
                    state.tab_drag = false;
                    return;
                }
                if button == MouseButton::Left
                    && !pressed
                    && let Some(mut press) = state.link_press.take()
                {
                    state.pressed = None;
                    let dragged = press.gesture.update([state.mouse.x, state.mouse.y]);
                    if !dragged
                        && state
                            .link_at_mouse(true, self.config.link_single_click)
                            .is_some_and(|(pane, link)| pane == press.pane && link == press.link)
                    {
                        state.notice = None;
                        state.open_link(press.pane, press.link, &self.config);
                    }
                    state.redraw();
                    return;
                }
                if state.palette.is_some() {
                    return;
                }
                if button == MouseButton::Left && !pressed && state.drag.take().is_some() {
                    state.redraw();
                    return;
                }
                if pressed
                    && button == MouseButton::Left
                    && let Some(divider) = state.divider()
                {
                    if let Some((previous, time)) = state.last_divider.take()
                        && divider == previous
                        && time.elapsed() < Duration::from_millis(400)
                    {
                        state.workspace.equalize(&divider);
                        state.resize();
                        return;
                    }
                    state.last_divider = Some((divider.clone(), Instant::now()));
                    state.drag = Some(divider);
                    state.redraw();
                    return;
                }
                if pressed && button == MouseButton::Left {
                    let header = state.renderer.header_height(state.workspace.tabs.len());
                    if state.mouse.y < (header as f64) {
                        let width = state.renderer.window.inner_size().width as f64
                            / state.workspace.tabs.len() as f64;
                        state.workspace.active_tab =
                            ((state.mouse.x / width) as usize).min(state.workspace.tabs.len() - 1);
                        state.refocus();
                        state.tab_drag = true;
                        return;
                    }
                    if let Some((id, _)) = state
                        .placements()
                        .into_iter()
                        .find(|(_, r)| r.contains(state.mouse.x as f32, state.mouse.y as f32))
                        && id != state.workspace.active()
                    {
                        state.workspace.focus(id);
                        state.refocus();
                    }
                }
                if state.mode().contains(TermMode::VI) && button == MouseButton::Left {
                    if pressed
                        && state
                            .active_rect()
                            .contains(state.mouse.x as f32, state.mouse.y as f32)
                    {
                        let (point, _) = state.point();
                        state.session().terminal.lock().vi_goto_point(point);
                        state.redraw();
                    }
                    return;
                }
                if pressed
                    && button == MouseButton::Left
                    && let Some((id, link)) =
                        state.link_at_mouse(true, self.config.link_single_click)
                {
                    state.notice = None;
                    if state.modifiers.control_key() {
                        state.open_link(id, link, &self.config);
                    } else {
                        let (point, side) = state.point();
                        state.pressed = Some(MouseButton::Left);
                        state.link_press = Some(LinkPress {
                            pane: id,
                            link,
                            point,
                            side,
                            gesture: input::ClickGesture::new(
                                [state.mouse.x, state.mouse.y],
                                f64::from(state.renderer.scale),
                            ),
                        });
                    }
                    state.redraw();
                    return;
                }
                if pressed {
                    if !state
                        .active_rect()
                        .contains(state.mouse.x as f32, state.mouse.y as f32)
                    {
                        return;
                    }
                    state.pressed = Some(button);
                } else if state.pressed != Some(button) {
                    return;
                }
                if state.reporting() {
                    let code = match button {
                        MouseButton::Left => 0,
                        MouseButton::Middle => 1,
                        MouseButton::Right => 2,
                        _ => return,
                    };
                    let (col, row) = state.cell();
                    state.report(input::mouse(
                        code,
                        col,
                        row,
                        !pressed,
                        state.modifiers,
                        state.mode(),
                    ));
                } else if button == MouseButton::Left {
                    state.selecting = pressed;
                    if !pressed {
                        state.autoscroll = None;
                    }
                    if pressed {
                        let cell = state.cell();
                        let now = Instant::now();
                        let clicks = state
                            .last_click
                            .filter(|(time, previous, _)| {
                                now.duration_since(*time) < Duration::from_millis(400)
                                    && *previous == cell
                            })
                            .map(|(_, _, n)| n % 3 + 1)
                            .unwrap_or(1);
                        state.last_click = Some((now, cell, clicks));
                        let (point, side) = state.point();
                        state.session().terminal.lock().selection = Some(Selection::new(
                            match clicks {
                                2 => SelectionType::Semantic,
                                3 => SelectionType::Lines,
                                _ => SelectionType::Simple,
                            },
                            point,
                            side,
                        ));
                    } else {
                        state.copy(true);
                        if self.config.copy_on_select {
                            state.copy(false);
                        }
                    }
                    state.redraw();
                } else if button == MouseButton::Middle && pressed {
                    state.clipboard(ClipboardCommand::Paste(state.workspace.active(), true));
                }
                if !pressed {
                    state.pressed = None;
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if state.link_press.take().is_some() {
                    state.pressed = None;
                }
                if state.palette.is_some()
                    || !state
                        .active_rect()
                        .contains(state.mouse.x as f32, state.mouse.y as f32)
                {
                    return;
                }
                let lines = match delta {
                    MouseScrollDelta::LineDelta(_, y) => {
                        state.wheel_lines.lines(f64::from(y) * 3.0)
                    }
                    MouseScrollDelta::PixelDelta(delta) => {
                        state.wheel_pixels += delta.y;
                        let height = f64::from(state.metrics().cell_height);
                        let lines = (state.wheel_pixels / height) as i32;
                        state.wheel_pixels -= f64::from(lines) * height;
                        lines
                    }
                }
                .clamp(-100, 100);
                if lines == 0 {
                    return;
                }
                if state.mode().contains(TermMode::VI) {
                    state.scroll(Scroll::Delta(lines));
                } else if state.reporting() {
                    let (col, row) = state.cell();
                    for _ in 0..lines.abs() {
                        state.report(input::mouse(
                            if lines > 0 { 64 } else { 65 },
                            col,
                            row,
                            false,
                            state.modifiers,
                            state.mode(),
                        ));
                    }
                } else if state
                    .mode()
                    .contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL)
                    && !state.modifiers.shift_key()
                {
                    for _ in 0..lines.abs() {
                        state.send(input::encode(
                            &Key::Named(if lines > 0 {
                                NamedKey::ArrowUp
                            } else {
                                NamedKey::ArrowDown
                            }),
                            None,
                            ModifiersState::empty(),
                            state.mode(),
                        ));
                    }
                } else {
                    state.scroll(Scroll::Delta(lines));
                }
            }
            WindowEvent::RedrawRequested if !state.occluded => {
                if state.pane_resize_pending {
                    state.resize_panes();
                }
                state.hovered_link = state.link_at_mouse(false, self.config.link_single_click);
                if state.drag.is_none() && state.pressed.is_none() {
                    let icon = match state.divider().map(|divider| divider.axis) {
                        Some(Axis::Columns) => CursorIcon::ColResize,
                        Some(Axis::Rows) => CursorIcon::RowResize,
                        None if state.hovered_link.is_some() => CursorIcon::Pointer,
                        None => CursorIcon::Default,
                    };
                    state.set_cursor_icon(icon);
                }
                let active = state.workspace.active();
                let mut preview;
                let colors = if let Some((_, index, Picker::Themes)) = &state.palette {
                    preview = self.config.clone();
                    apply_theme(&mut preview, *index);
                    &preview
                } else {
                    &self.config
                };
                let palette = Palette::new(colors);
                let placements = state.placements();
                let damage: Vec<_> = placements
                    .iter()
                    .map(|(id, _)| {
                        let pane = state.panes.get_mut(id).unwrap();
                        pane.session.shared.dirty.store(false, Ordering::Release);
                        let mut term = pane.session.terminal.lock();
                        pane.snapshot.failed_rows.clear();
                        if self.config.shell_integration
                            && !term.mode().contains(TermMode::ALT_SCREEN)
                        {
                            let history = pane.session.shared.commands.lock().unwrap();
                            pane.snapshot.failed_rows.extend(history.visible_failures(
                                term.grid().display_offset(),
                                term.screen_lines(),
                            ));
                        }
                        let cursor_visible =
                            *id == active && (state.blink_on || term.mode().contains(TermMode::VI));
                        pane.snapshot.update(
                            &mut term,
                            &palette,
                            cursor_visible,
                            state.focused,
                            if *id == active { &state.preedit } else { "" },
                        )
                    })
                    .collect();
                let frames: Vec<_> = placements
                    .into_iter()
                    .zip(damage)
                    .map(|((id, rect), damage)| {
                        let pane = &state.panes[&id];
                        PaneFrame {
                            id,
                            rect,
                            metrics: pane.metrics,
                            snapshot: &pane.snapshot,
                            damage,
                            active: id == active,
                            link: state
                                .hovered_link
                                .as_ref()
                                .filter(|(pane, _)| *pane == id)
                                .map(|(_, link)| link),
                        }
                    })
                    .collect();
                let title = state.session().shared.title.lock().unwrap().clone();
                if state.title != title {
                    state
                        .renderer
                        .window
                        .set_title(&format!("{title} — vibeterm"));
                    state.title = title;
                }
                let current = frames.iter().find(|f| f.active).unwrap();
                let status = state
                    .search
                    .as_ref()
                    .map(|ui| {
                        let scope=if ui.all {"All panes"}else{"Find"};
                        format!("{scope} > {}{}  ·  {}",ui.query, state.preedit, ui.status)
                    })
                    .or_else(|| state.notice.clone())
                    .or_else(|| {
                        state.hovered_link.as_ref().map(|(_, link)| {
                            format!(
                                "{} to open · {}",
                                if self.config.link_single_click && !state.reporting() {
                                    "Click"
                                } else {
                                    "Ctrl+click"
                                },
                                link.target.label()
                            )
                        })
                    })
                    .unwrap_or_else(|| {
                        if current.snapshot.offset > 0 {
                            format!(
                                "HISTORY ↑{} · Shift End returns to prompt",
                                current.snapshot.offset
                            )
                        } else {
                            // Mention the pane's font only when it differs from the window's.
                            let font = if current.metrics.font_size == self.config.font_size {
                                String::new()
                            } else {
                                format!(" · {}pt", current.metrics.font_size)
                            };
                            let pane=&state.panes[&active];
                            let result=pane.last_status.map_or_else(String::new,|(code,time)|{
                                format!(" · exit {code} · {:.2}s",time.as_secs_f64())
                            });
                            let git=pane.git.as_ref().map_or_else(String::new,|label|format!(" · {label}"));
                            format!(
                                "vibeterm / pane {} · {} × {}{font}{result}{git} · Ctrl Shift P commands",
                                active,
                                current.snapshot.columns,
                                current.snapshot.rows.len()
                            )
                        }
                    });
                if let Some((col, row, _)) = current.snapshot.cursor
                    && state.ime_position != Some((col, row))
                {
                    state.ime_position = Some((col, row));
                    state.renderer.window.set_ime_cursor_area(
                        PhysicalPosition::new(
                            current.rect.x
                                + state.renderer.padding
                                + col as f32 * current.metrics.cell_width,
                            current.rect.y
                                + state.renderer.padding
                                + (row + 1) as f32 * current.metrics.cell_height,
                        ),
                        PhysicalSize::new(current.metrics.cell_width, current.metrics.cell_height),
                    );
                }
                let tabs: Vec<_> = state
                    .workspace
                    .tabs
                    .iter()
                    .enumerate()
                    .map(|(index, tab)| TabLabel {
                        text: format!(
                            "{}{}  {}",
                            index + 1,
                            if tab.has_activity(|id| state.panes[&id].unread) {
                                " •"
                            } else {
                                ""
                            },
                            if tab.name.is_empty() {
                                state.panes[&tab.active]
                                    .session
                                    .shared
                                    .title
                                    .lock()
                                    .unwrap()
                                    .clone()
                            } else {
                                tab.name.clone()
                            }
                        ),
                        active: index == state.workspace.active_tab,
                        color: tab.color,
                    })
                    .collect();
                let overlay = state.palette.as_ref().map(|(query, selected, picker)| {
                    if let Picker::Close(id) = picker {
                        return Overlay {
                            title: format!(
                                "Close {} with running processes?",
                                if id.is_some() { "pane" } else { "window" }
                            ),
                            selected: 0,
                            rows: vec!["Enter closes · Esc keeps working".into()],
                        };
                    }
                    if let Picker::Rename = picker {
                        return Overlay {
                            title: format!("Rename tab > {query}{}", state.preedit),
                            selected: 0,
                            rows: vec!["Enter saves · Empty resets · Esc cancels".into()],
                        };
                    }
                    if let Picker::Paste(_, text) = picker {
                        return Overlay {
                            title: format!(
                                "Paste {} bytes? Preview only · Enter confirms · Esc cancels",
                                text.len()
                            ),
                            selected: 0,
                            rows: text
                                .split(['\r', '\n'])
                                .take(12)
                                .map(|line| {
                                    line.chars()
                                        .take(160)
                                        .map(|c| if c.is_control() { '�' } else { c })
                                        .collect()
                                })
                                .collect(),
                        };
                    }
                    if let Picker::Themes = picker {
                        return Overlay {
                            title: "Theme · ↑↓ preview · Enter applies · Esc cancels".into(),
                            selected: *selected,
                            rows: THEMES
                                .iter()
                                .enumerate()
                                .map(|(i, t)| {
                                    format!("{} {}", if i == *selected { ">" } else { " " }, t.0)
                                })
                                .collect(),
                        };
                    }
                    if let Picker::Panes(rows, text) = picker {
                        return Overlay {
                            title: format!(
                                "{} > {query}{}",
                                if text.is_some() { "Send to" } else { "Panes" },
                                state.preedit
                            ),
                            selected: *selected,
                            rows: pane_matches(rows, query)
                                .enumerate()
                                .map(|(i, (_, text))| {
                                    format!("{} {text}", if i == *selected { ">" } else { " " })
                                })
                                .collect(),
                        };
                    }
                    if let Picker::History(entries) = picker {
                        return history_overlay(entries, query, *selected, &state.preedit);
                    }
                    Overlay {
                        title: format!("Commands > {query}{}", state.preedit),
                        selected: *selected,
                        rows: state
                            .palette_items()
                            .iter()
                            .enumerate()
                            .map(|(i, (action, label))| {
                                format!(
                                    "{} {}   {}{}",
                                    if i == *selected { ">" } else { " " },
                                    label,
                                    actions::label(*action, &self.config.keybindings),
                                    if state.enabled(*action) {
                                        ""
                                    } else {
                                        "  [unavailable]"
                                    }
                                )
                            })
                            .chain(std::iter::once("↑↓ choose · Enter run · Esc close".into()))
                            .collect(),
                    }
                });
                let highlighted = state
                    .drag
                    .clone()
                    .or_else(|| state.pressed.is_none().then(|| state.divider()).flatten());
                let dividers: Vec<_> = state
                    .workspace
                    .dividers(
                        state.renderer.content_rect(state.workspace.tabs.len()),
                        state.gap(),
                    )
                    .into_iter()
                    .map(|(axis, rect)| {
                        let divider = state.workspace.divider_at(
                            state.renderer.content_rect(state.workspace.tabs.len()),
                            state.gap(),
                            rect.x + rect.width / 2.0,
                            rect.y + rect.height / 2.0,
                            0.0,
                        );
                        (axis, rect, highlighted.is_some() && highlighted == divider)
                    })
                    .collect();
                match state.renderer.draw(
                    &frames,
                    colors,
                    &status,
                    &tabs,
                    overlay.as_ref(),
                    &dividers,
                ) {
                    Ok(true) => {
                        state.retry = None;
                        if state.renderer.frames == 1 && self.args.diagnostics {
                            eprintln!(
                                "First frame: {:.2} ms (font/GPU setup included; shell readiness not measured)",
                                self.started.elapsed().as_secs_f64() * 1000.0
                            );
                        }
                    }
                    Ok(false) => {
                        if state.renderer.window.inner_size().width > 0
                            && state.renderer.window.inner_size().height > 0
                        {
                            state.retry = Some(Instant::now() + Duration::from_millis(100));
                        }
                    }
                    Err(error) => {
                        self.failure = Some(error);
                        event_loop.exit();
                    }
                }
            }
            _ => (),
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(state) = &mut self.state else {
            return;
        };
        if state
            .notice_until
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            state.clear_flash();
        }
        let blink =
            self.config.cursor_blink && state.focused && !state.occluded && state.palette.is_none();
        if blink && Instant::now() >= state.next_blink {
            state.blink_on = !state.blink_on;
            state.next_blink = Instant::now() + Duration::from_millis(600);
            state.redraw();
        }
        if state
            .retry
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            state.retry = None;
            state.redraw();
        }
        if state
            .autoscroll
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            state.autoscroll_step();
        }
        let deadline = state
            .retry
            .into_iter()
            .chain(blink.then_some(state.next_blink))
            .chain(state.autoscroll)
            .chain(state.notice_until)
            .min();
        event_loop.set_control_flow(
            deadline
                .map(ControlFlow::WaitUntil)
                .unwrap_or(ControlFlow::Wait),
        );
    }
}

pub fn run(args: Args, config: Config, config_path: PathBuf) -> Result<()> {
    let started = Instant::now();
    let fonts = std::thread::spawn(FontSystem::new);
    let mut builder = EventLoop::<Event>::with_user_event();
    if args.wayland {
        builder.with_wayland();
    } else if std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty()) {
        // Winit 0.30 only implements Linux file drops on its X11 backend.
        builder.with_x11();
    }
    let event_loop = builder.build().context("Connect to Wayland/X11 desktop")?;
    let proxy = event_loop.create_proxy();
    let mut app = App {
        args,
        config,
        config_path,
        proxy,
        state: None,
        failure: None,
        started,
        fonts: Some(fonts),
    };
    event_loop.run_app(&mut app)?;
    if app.args.diagnostics
        && let Some(state) = &app.state
    {
        eprintln!("Frames presented: {}", state.renderer.frames);
        eprintln!(
            "GPU surface configurations: {}",
            state.renderer.surface_configurations
        );
        let mut times: Vec<_> = state
            .renderer
            .frame_times
            .iter()
            .map(|sample| sample.total)
            .collect();
        times.sort_unstable();
        if !times.is_empty() {
            eprintln!(
                "Frame CPU + surface acquisition + submission: n={}, p50={:.3} ms, p95={:.3} ms (not GPU or key-to-photon latency)",
                times.len(),
                times[times.len() / 2].as_secs_f64() * 1000.0,
                times[(times.len() * 95).div_ceil(100) - 1].as_secs_f64() * 1000.0
            );
        }
    }
    if app.args.diagnostics
        && let Some(state) = &app.state
    {
        for (label, component) in [
            ("CPU preparation/submission", 0),
            ("Surface acquisition wait", 1),
            ("Presentation call", 2),
        ] {
            let mut times: Vec<_> = state
                .renderer
                .frame_times
                .iter()
                .map(|sample| match component {
                    0 => sample.cpu(),
                    1 => sample.acquire,
                    _ => sample.present,
                })
                .collect();
            times.sort_unstable();
            if !times.is_empty() {
                eprintln!(
                    "{label}: n={}, p50={:.3} ms, p95={:.3} ms",
                    times.len(),
                    times[times.len() / 2].as_secs_f64() * 1000.0,
                    times[(times.len() * 95).div_ceil(100) - 1].as_secs_f64() * 1000.0
                );
            }
        }
    }
    if let Some(error) = app.failure {
        return Err(error);
    }
    Ok(())
}

fn history_overlay(
    entries: &[shell::Entry],
    query: &str,
    selected: usize,
    preedit: &str,
) -> Overlay {
    let mut rows: Vec<_> = shell::matching(entries, query)
        .into_iter()
        .enumerate()
        .map(|(i, entry)| {
            let cursor = if i == selected { ">" } else { " " };
            format!(
                "{cursor} exit {:3}  {:6.2}s  {}",
                entry.status,
                entry.duration.as_secs_f64(),
                entry.command
            )
        })
        .collect();
    if rows.is_empty() {
        let message = if entries.is_empty() {
            "No completed commands in this pane · requires Bash or Zsh integration"
        } else {
            "No matches"
        };
        rows.push(message.into());
    }
    Overlay {
        title: format!("History > {query}{preedit}   · Enter inserts · Esc closes"),
        selected,
        rows,
    }
}

fn pane_matches<'a>(
    rows: &'a [(PaneId, String)],
    query: &str,
) -> impl Iterator<Item = &'a (PaneId, String)> {
    let query = query.to_lowercase();
    rows.iter()
        .filter(move |(_, text)| text.to_lowercase().contains(&query))
}

const THEMES: [(&str, &str, &str, &str); 4] = [
    ("Graphite", "#d8dee9", "#171b24", "#80cbc4"),
    ("Midnight", "#e3ebff", "#0b1020", "#8aaaff"),
    ("Ember", "#f7e7d5", "#211919", "#ffac76"),
    ("Paper", "#17202a", "#f4f1e9", "#006758"),
];
fn apply_theme(config: &mut Config, index: usize) {
    let (_, fg, bg, accent) = THEMES[index];
    config.foreground = fg.into();
    config.background = bg.into();
    config.accent = accent.into();
}
