# vibeterm

**A fast, native GPU terminal for Linux.** [vibeterm.sh](https://vibeterm.sh)

Written in Rust with a real shell PTY and GPU text rendering: graphite surfaces,
readable text, a quiet teal accent, and no continuous idle animation.

**0.2.0 is available.** Tabs, splits, scrollback search, a command palette and
live configuration are implemented, and everyday use, nvim, tmux, copy/paste and
search have been checked by hand on KDE Wayland. IME composition, mixed-DPI monitors
and some protocol features still need work; see [the changelog](CHANGELOG.md).
Linux only for now.

![Actual application with tabs and nested splits](docs/workspace.png)

## Install

**Arch / CachyOS:** build the package from [packaging/PKGBUILD](packaging/PKGBUILD):

```sh
git clone https://github.com/lfreixial/vibeterm && cd vibeterm/packaging
makepkg -si
```

**Other distributions:** download `vibeterm-<version>-x86_64-linux.tar.gz` from
[Releases](https://github.com/lfreixial/vibeterm/releases), check it against the
`.sha256` file, extract it and run `./vibeterm`. Copy it to `~/.local/bin` to keep it;
`vibeterm.desktop` and `vibeterm.svg` add a launcher entry. You need glibc 2.39 or newer
(Ubuntu 24.04, Debian 13, Fedora 40 or later), Wayland or X11, `libxkbcommon`, and a
Vulkan driver (OpenGL is used as a fallback).

## Run

```sh
vibeterm
vibeterm -d ~/src
vibeterm -e /bin/bash --noprofile --norc
vibeterm --hold -e /usr/bin/printf '%s\n' 'arguments stay separate'
```

From a source checkout, use `./target/release/vibeterm` after building:

```sh
./target/release/vibeterm
```

`-e` must be the final application option. Arguments are passed directly to the
program. Default shell: configured `shell`, then `$SHELL`, then `/bin/sh`. Default
directory: the launch directory. New tabs and splits launch the configured shell in the
focused shell's current directory (read from `/proc`, so no shell integration is needed),
falling back to the launch directory. They do not repeat a CLI `-e` command.
Shell exit closes its pane unless `--hold` is set; closing the last pane closes the window.

Bash and Zsh panes automatically get command navigation and output copying:

- **Ctrl+Shift+Up / Down:** jump to the previous / next command in scrollback.
- **Ctrl+Shift+Y:** enter copy mode. Click or move to the starting cell and press v to anchor the highlight. Click the ending cell, adjust with arrows or h/j/k/l, jump by page with Page Up/Down, or use g/G for the first/last scrollback row. With shell integration, { jumps back to a prompt and } jumps to the end of the line before the next prompt. Without a prompt boundary in that direction, the braces move by blank-line paragraphs. Press y or Ctrl+Shift+C to copy, or Esc to cancel.
- **Ctrl+Shift+U:** copy the last completed command's output, without its command or prompt.
- **Ctrl+Shift+H** opens fuzzy command history for this pane with exit codes and durations. Use ↑/↓ to select and Enter to insert the command for editing. Esc cancels.
- All four actions also appear in the command palette (**Ctrl+Shift+P**).

Your startup files are read as usual and are never edited. Set `shell_integration = false`
to disable automatic hooks for new panes. Explicit `-e` commands are unchanged.
Navigation retains up to 1,024 commands still in scrollback. Reflow or screen editing
resets navigation; the most recently completed output remains available after resizing.
See [shell integration](docs/shell-integration.md) for compatibility and limits.

## Save a workspace

Press **Ctrl+Shift+S** to save tab names, colors, order, split ratios, active panes
and shell directories to `workspace.toml` beside the config file. Run
`vibeterm --restore` to reopen it. For separate projects, choose the same layout
path when launching and restoring.

```sh
vibeterm --workspace ~/.config/vibeterm/backend.toml -d ~/src/backend
# Arrange the panes and press Ctrl+Shift+S.
vibeterm --workspace ~/.config/vibeterm/backend.toml --restore
```

Each restored pane runs a fresh shell. The file contains local directory paths.
It excludes command history, scrollback, running processes and temporary
maximization. All saved directories must still exist. Restoration cannot be
combined with `-e` or `-d`.

## Build

Rust **1.90.0** is the pinned toolchain/MSRV; `Cargo.lock` pins application dependencies.

```sh
cargo build --release --locked
cargo run --release --locked
```

CachyOS/Arch needs `base-devel`, `pkgconf`, Rust, `wayland`, `libxkbcommon`,
`fontconfig`, X11 libraries, `vulkan-icd-loader`, an appropriate graphics driver,
and an installed monospace font. `mesa` supplies the OpenGL fallback. Verified build
environment: Wayland 1.26, libxkbcommon 1.13.2, Fontconfig 2.18.3, Mesa/RADV 26.2.4.
AMD testing used `vulkan-radeon`. No system packages were installed or shell startup files edited.

The build session installed Rust only under `/tmp`; the binary needs no Rust
installation to run. To rebuild using that temporary compiler, see
[development instructions](docs/development.md).

X11/XWayland is selected when `DISPLAY` is available so file dragging works.
Otherwise VibeTerm uses Wayland. To explicitly select native Wayland, run
`vibeterm --wayland`; file drops are unavailable on that backend with the current
window library.

## Implemented

- Native winit window; wgpu Vulkan/OpenGL renderer; Glyphon glyph atlas.
- Alacritty terminal parser/state, real PTY, truecolor/256 colors, alternate screen,
  scroll regions, bounded scrollback, wide cells, and combining characters.
- Cosmic Text fallback/shaping, bold/italic, underline, inverse, dim, strikeout.
- Mouse selection, word/line selection, clipboard/primary selection, legacy mouse
  reporting, application cursor keys, bracketed paste, and focus reporting.
- IME preedit/commit plumbing, scale-aware layout, font zoom, validated TOML,
  automatic safe reload, status/error footer, explicit commands/working directories.
- Tabs and nested resizable splits, independent shells, mouse/keyboard focus switching.
- Background scrollback search, searchable command palette, configurable shortcuts.
- Bounded input queues/caches, coalesced wakeups, sleeping idle loop, child reaping.

See [compatibility](docs/compatibility.md) for what was actually verified. Shaping
is per terminal cell: cross-cell ligatures and full bidi layout are not promised.
There is no native accessibility tree or screen-reader support yet.

## Configure

Copy [config.example.toml](config.example.toml) to
`$XDG_CONFIG_HOME/vibeterm/config.toml` (normally `~/.config/vibeterm/config.toml`).
All settings are optional; no config is needed. Unknown keys/invalid values are
rejected. `--config PATH` chooses a file; `--check-config` validates it.
Invalid reloads keep the old settings and running shell, showing an error in the footer.
Changes reload automatically after a short debounce, including atomic file replacements.
Deleting the file restores defaults. Ctrl+Shift+R also reloads explicitly. Files are
limited to 64 KiB; existing shells keep running when the configured shell changes.

| Action | Shortcut |
| --- | --- |
| New tab | Ctrl+Shift+T |
| Split side by side / above and below | Ctrl+Shift+E / O |
| Maximize or restore active pane | Ctrl+Shift+M |
| Focus a neighboring pane | Ctrl+Alt+Arrow |
| Move nearest divider on that axis | Ctrl+Alt+Shift+Arrow |
| Find pane by title, tab or directory | Ctrl+Shift+K |
| Rename tab (empty resets) | Ctrl+Shift+N |
| Save workspace | Ctrl+Shift+S |
| Search all panes | Ctrl+Shift+G |
| Previous failed command | Ctrl+Shift+J |
| Close active pane | Ctrl+Shift+W |
| Next / previous tab | Ctrl+Tab / Ctrl+Shift+Tab |
| Next / previous pane | Ctrl+Shift+Right / Left |
| Search command history | Ctrl+Shift+H |
| Search scrollback | Ctrl+Shift+F |
| Command palette | Ctrl+Shift+P |
| Copy selection | Ctrl+Shift+C |
| Paste clipboard | Ctrl+Shift+V or Shift+Insert |
| Paste primary selection | Middle click |
| Select text / word / line | Drag / double click / triple click |
| Select while a TUI captures mouse | Hold Shift |
| Scroll history | Wheel or Shift+PageUp / PageDown |
| Oldest history / return to prompt | Shift+Home / End |
| Increase / decrease font (whole window) | Ctrl+= / Ctrl+− |
| Reset font to configured size (also clears pane zoom) | Ctrl+0 |
| Increase / decrease font (focused pane only) | Ctrl+Shift+= / Ctrl+Shift+− |
| Reset focused pane to the window font | Ctrl+Shift+0 |
| Reload configuration | Ctrl+Shift+R |
| Clear footer notice (also sends Escape) | Escape |

Drag a tab to reorder it. Double-click a divider to reset its split to 50/50.
Use **Ctrl+Shift+P** to cycle the tab color, move tabs, open the configuration,
preview themes, refresh Git status, or send selected text to another pane for
review. Theme changes last until reload or restart. Enter accepts the preview
and Esc cancels. A dot marks activity in a hidden tab.

**Ctrl+Shift+G** searches across tabs and splits. Enter and Shift+Enter cycle
through matching panes. **Ctrl+Shift+F** cycles through matches within one pane.
A thin scroll indicator appears while reviewing history. Failed Bash and Zsh
commands have a red mark beside their prompt until reflow or eviction.

A footer notice reports background commands lasting at least 10 seconds and
requests window attention when unfocused. Set `notify_after_seconds = 0` to disable
these alerts. The footer also shows the latest tracked exit code and duration.
Set `git_status = true` to refresh the active pane's Git branch and dirty marker
at startup, on configuration reload, when you switch panes and after tracked
commands. The reload confirmation clears after 1.5 seconds or when you type.
Git runs with a timeout in the shell's directory.
Only enable automatic Git checks in workspaces you trust.

Multiline clipboard pastes show a limited preview before sending. Enter sends
the entire paste, which may execute commands in the receiving program. Esc
cancels. Closing a pane or window with a detected foreground job or live
`-e` command prompts for confirmation. Set `confirm_close = false` to disable.
Background jobs may escape detection.

Click a pane or tab to focus it. Limits are eight tabs and 32 total panes; splits
need enough room for useful cells. Drag the gap between panes to resize a split.
Dragging a selection past a pane's top or bottom edge scrolls history. Zoom survives
configuration reloads as an offset from the configured `font_size`. Pane zoom is an
offset from the window font, so window zoom keeps each pane's relative size. Panes
inside tmux share one grid and cannot be zoomed separately; use vibeterm splits.
Ctrl+Shift+− replaces the shell's Ctrl+_ undo; Ctrl+/ still sends it.
Search is literal and case-insensitive unless the query includes uppercase letters.
Enter finds the next match, Shift+Enter the previous match, and Escape closes search.
Output changes during a scan cancel its result; Enter retries. Queries are limited
to 256 UTF-8 bytes. Search selects one match at a time, which can be copied normally.

The palette filters commands as you type, shows unavailable actions, and supports
Up/Down, Enter, and Escape. Override shortcuts in `[keybindings]`; see the example
config. Empty strings disable bindings. Duplicate or invalid shortcuts reject the
entire reload. Palette/search consume their own navigation keys while open.

Releasing a selection updates primary selection; `copy_on_select` also updates the
regular clipboard. Paste is capped at 256 KiB and strips ESC to prevent escape from
the bracketed-paste envelope. Clipboard I/O runs off the UI thread. Wayland clipboard
availability depends on compositor data-control support or XWayland.

Drag image files from your file manager into the terminal to insert their paths.
Paste a copied image or screenshot with **Ctrl+Shift+V** or **Shift+Insert**.
Clipboard images become private PNG files in the system temporary directory
(`vibeterm-image-*.png`), and their paths are pasted into the active pane. This lets
local tools such as Codex and Claude read the image; attachment display depends on
the receiving application. Paths with spaces or shell punctuation are quoted.
Files remain available for later reads until you or the system cleans the temporary
directory. Remote SSH/container sessions need access to those files separately.
Text paste and middle-click primary-selection paste continue to work as before.

Hold **Ctrl** over a URL or file reference to underline it and preview its target;
**Ctrl+click** opens it with the system default application. This also works with
HTTP(S) OSC 8 hyperlinks, wrapped text, and scrollback. Websites must include
`http://` or `https://`; bare names such as `google.com` are treated only as local
file candidates and never fall back to opening a website. Relative file paths use the
clicked pane's current shell directory. Quoted paths may contain spaces. You can also click the line number in
`File "my folder/app.py", line 42` or `"my folder/app.py":42:7`.

To open `src/main.rs:42:7` at a specific editor location, configure an external GUI
editor, for example `link_editor = ["code", "--goto", "{path}:{line}:{column}"]`.
Without an editor command, the default application opens the file without a line
position. Commands are invoked with literal arguments, without shell expansion.
Ctrl+click takes precedence over application mouse reporting when a link is found.

Optional `link_single_click = true` shows links on hover without Ctrl and opens
on left-button release over the same link. Moving four logical pixels starts a
normal text selection and cancels opening, even if you move back before releasing.
Shift bypasses link opening for selection. Mouse-aware terminal applications keep
normal clicks; use Ctrl+click to open their links.

## Verify

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --examples --locked
python3 scripts/x11-smoke.py target/debug/vibeterm --workspace
# Optional pointer/clipboard checks, restoring pointer position afterward:
python3 scripts/x11-smoke.py target/debug/vibeterm --pointer
cargo run --release --locked --example replay -- 200000
python3 scripts/measure.py
```

PTY tests need real process/socket permissions. Desktop tests require display/GPU
access; the X11 script also uses `xprop`, ImageMagick, and libXtst. KWin prevented
synthetic pointer targeting in this session; manual mouse acceptance remains pending.
[Performance results](docs/performance.md) distinguish synthetic parsing and frame
submission from physical input latency. No competitor performance claim is made.

## Packaging and next steps

[packaging/PKGBUILD](packaging/PKGBUILD) builds a local source archive; instructions
are at its top. A desktop entry and original icon are included. Packaging has been
syntax/metadata checked only, not installed or published to AUR.

Next: complete manual input/backend acceptance, stress-test multi-pane workloads,
and polish selection, accessibility, and packaging. Shell-aware
navigation/workspaces follow in M3, external-process plugins in M4. AI is deferred.
See [status](docs/status.md) and [architecture](docs/architecture.md).
