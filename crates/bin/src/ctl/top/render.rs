//! Render loop for `sozu top`. Synchronous (no tokio): the UI thread owns
//! the terminal, polls crossterm events with `event::poll(timeout)`, and
//! drains snapshot + event channels between input ticks.
//!
//! Frame cap: 30 fps. Data ticks fire as snapshots arrive on the
//! collector channel. Synchronized output (DEC mode 2026 via
//! `BeginSynchronizedUpdate` / `EndSynchronizedUpdate`) wraps each frame
//! so tmux + iTerm2 see a single atomic paint instead of per-cell flicker.

use std::fs::File;
use std::io::{self, IsTerminal};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event as CtEvent, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, poll, read,
};
use crossterm::execute;
use crossterm::terminal::{
    BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
    disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Tabs};
use ratatui::{Terminal, TerminalOptions, Viewport};
use tui_big_text::{BigText, PixelSize};
use tui_input::backend::crossterm::EventHandler;

use super::app::{ActiveTab, App};
use super::panes;
use super::theme::{GlyphMode, Skin};
use super::transport::{CertsSnapshot, ListenersSnapshot, Snapshot, TopEvent};

/// Cap the redraw rate at 30 fps regardless of how often new snapshots /
/// events arrive. Higher rates only burn CPU on tmux + non-Sixel
/// terminals; 33 ms is the documented btop-style upper bound.
const RENDER_INTERVAL: Duration = Duration::from_millis(33);

/// Tells the render loop when the next frame is due, one per
/// [`RENDER_INTERVAL`] at most.
struct FrameClock {
    next_frame: Instant,
}

impl FrameClock {
    /// The first frame is due at once.
    fn new(now: Instant) -> Self {
        Self { next_frame: now }
    }

    /// How long the loop may wait for input before a frame is due.
    fn wait(&self, now: Instant) -> Duration {
        self.next_frame.saturating_duration_since(now)
    }

    /// Whether a frame is due, which sets the date of the next one even when
    /// the caller then has nothing to draw. A date that only moved with a
    /// drawn frame would stay in the past on a quiet system, and the loop
    /// would turn without waiting until the next snapshot.
    fn due(&mut self, now: Instant) -> bool {
        if now < self.next_frame {
            return false;
        }
        self.next_frame = now + RENDER_INTERVAL;
        debug_assert!(!self.wait(now).is_zero(), "the loop waits after a frame");
        true
    }
}

/// Fixed frame size for `--snapshot` runs, which render to stdout without
/// terminal control: stdout may be a pipe or a file, so there is no terminal
/// to ask for its size. 80x24 matches the smaller of the two sizes the
/// `insta` snapshot tests render every pane at.
const SNAPSHOT_AREA: Rect = Rect {
    x: 0,
    y: 0,
    width: 80,
    height: 24,
};

pub struct RenderConfig {
    pub mouse: bool,
    pub tick_once: bool,
    pub snapshot_frames: Option<u32>,
    /// How long `tick_once` and `snapshot_frames` wait for the first metrics
    /// before they give up.
    pub first_snapshot_timeout: Duration,
    /// Optional `--skin <name>` override, threaded through from clap so
    /// the renderer can call `Skin::resolve` once at startup. `None`
    /// resolves to the built-in default unless `SOZU_TOP_SKIN` overrides.
    pub skin: Option<String>,
    /// Optional `--glyphs` clap override. `None` runs `GlyphMode::resolve`
    /// auto-detect against `TERM` / `LC_ALL` / `LC_CTYPE` / `LANG`.
    pub glyphs: Option<crate::cli::TopGlyphs>,
    /// What went wrong before the first frame (e.g. a lease that was
    /// refused). The status bar shows it, since the alt-screen wipes what
    /// is written to `stderr`.
    pub startup_notes: Vec<String>,
    /// Shared status slot the lease renewer (and, in the future, the
    /// four transport collectors) push degraded-mode notes into. The
    /// render loop drains it once per tick into `App::set_status` so
    /// the operator sees the message on the F-key bar instead of the
    /// wiped alt-screen. See `cardinality::StatusSlot` for the type.
    pub lease_status: crate::ctl::top::cardinality::StatusSlot,
}

/// Whether a frame can be drawn. `--snapshot` and `--tick-once` (`scripted`)
/// draw a given number of frames and leave: a frame without data would count
/// and say nothing. An interactive session shows its frame at once.
fn ready_to_draw(app: &App, scripted: bool) -> bool {
    !scripted || app.last_snapshot_at.is_some()
}

/// The end of a scripted run that has waited `waited` for its first metrics
/// and got none within `limit`, with what the status bar would have said.
fn check_first_snapshot(app: &App, waited: Duration, limit: Duration) -> io::Result<()> {
    if app.last_snapshot_at.is_some() || waited < limit {
        return Ok(());
    }
    let why = app
        .notice()
        .map(|notice| format!(": {notice}"))
        .unwrap_or_default();
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("no metrics from the main process within {limit:?}{why}"),
    ))
}

/// What [`wait_for_input`] found on the terminal.
#[derive(Debug, PartialEq, Eq)]
enum Input {
    /// Nothing to read yet.
    None,
    /// `crossterm` has an event to give.
    Event,
    /// The terminal was closed, see [`is_gone`].
    Gone,
}

/// The descriptor that `crossterm` reads the keys from: the standard input when
/// it is a terminal, else the controlling terminal.
fn open_input() -> io::Result<OwnedFd> {
    let stdin = io::stdin();
    if stdin.is_terminal() {
        stdin.as_fd().try_clone_to_owned()
    } else {
        File::open("/dev/tty").map(OwnedFd::from)
    }
}

/// Wait at most `timeout` for something to read on the terminal `input`, and
/// return the events of `poll(2)`: none when there is nothing, or when a signal
/// ended the wait.
fn poll_terminal(input: BorrowedFd<'_>, timeout: Duration) -> libc::c_short {
    let mut descriptor = libc::pollfd {
        fd: input.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // Rounded up: the rest of a millisecond is not a wait of zero.
    let millis = libc::c_int::try_from(timeout.as_micros().div_ceil(1000)).unwrap_or(i32::MAX);
    // SAFETY: the pointer is to one `pollfd`, which lives until the call
    // returns, and `input` keeps its descriptor open.
    let ready = unsafe { libc::poll(&mut descriptor, 1, millis) };
    if ready > 0 { descriptor.revents } else { 0 }
}

/// Whether [`poll_terminal`] found that nobody holds the other end any more: the
/// window was closed, or the connection that carried the session dropped.
fn is_gone(found: libc::c_short) -> bool {
    found & libc::POLLHUP != 0
}

/// Wait at most `timeout` for an event of the terminal `input`.
///
/// `crossterm` must neither wait nor read once the terminal is gone: its `poll`
/// reads the end of the terminal again and again, and does not return. The
/// process then kept a processor core and its lease until `kill -9`, since a
/// signal only sets a flag that the render loop has to read.
fn wait_for_input(input: BorrowedFd<'_>, timeout: Duration) -> io::Result<Input> {
    // First without waiting, for the events that `crossterm` read earlier along
    // with another one: the descriptor no longer announces them.
    for timeout in [Duration::ZERO, timeout] {
        let found = poll_terminal(input, timeout);
        if is_gone(found) {
            return Ok(Input::Gone);
        }
        // macOS cannot wait on `/dev/tty` with `poll(2)`, and `crossterm` can.
        let rest = if found & libc::POLLNVAL != 0 {
            timeout
        } else {
            Duration::ZERO
        };
        // Even when there is nothing to read: a resize comes as a signal, which
        // `crossterm` keeps for its next `poll`.
        if poll(rest)? {
            return Ok(Input::Event);
        }
    }
    Ok(Input::None)
}

/// Draw one frame, in one synchronized update when `sync_output`.
fn draw_frame(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &App,
    skin: &Skin,
    sync_output: bool,
) -> io::Result<()> {
    if sync_output {
        execute!(io::stdout(), BeginSynchronizedUpdate)?;
    }
    terminal.draw(|f| draw(f, app, skin))?;
    if sync_output {
        execute!(io::stdout(), EndSynchronizedUpdate)?;
    }
    Ok(())
}

/// Drive the TUI to completion. Returns when the user quits, the terminal is
/// gone, the data channels close, or `tick_once` / `snapshot_frames` exhausts.
/// The last two only count the frames that show metrics, and fail when none
/// come.
pub fn run(
    cfg: RenderConfig,
    snapshots: Receiver<Snapshot>,
    events: Receiver<TopEvent>,
    listeners: Receiver<ListenersSnapshot>,
    certs: Receiver<CertsSnapshot>,
) -> io::Result<()> {
    // Panic hook: explicitly leave alternate screen and disable raw mode
    // before the prior hook prints the panic message. The `RawModeGuard`
    // Drop also restores the terminal on the unwinding path, but installing
    // the hook here means the panic banner lands in the operator's normal
    // shell scrollback instead of inside the alt-screen (which the OS
    // discards when the program exits).
    //
    // `PanicHookGuard` restores the prior hook on clean return so repeated
    // `run` calls in the same process (tests, embedded callers) do not
    // stack hook layers indefinitely.
    //
    // `--snapshot` takes no terminal control (see `cli.rs`): it enters
    // neither raw mode nor the alternate screen, reads no input, and renders
    // fixed-size frames to stdout, so it runs without a controlling terminal
    // (CI, a pipe, `ssh -T`). There is nothing to restore, so no hook either.
    let snapshot_mode = cfg.snapshot_frames.is_some();
    let _panic_guard = (!snapshot_mode).then(|| {
        PanicHookGuard::install(|| {
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
        })
    });

    // SIGINT/SIGTERM handler: flips a shared flag the loop checks every
    // tick. The terminal restore happens via `RawModeGuard::Drop` regardless
    // of how we exit (clean quit, panic, or signal-driven exit). A failed
    // install is degraded gracefully — the crossterm event loop already
    // observes Ctrl-C as a keypress, so the handler is belt-and-braces
    // rather than the primary path. The previous `.expect` aborted the
    // TUI on programmatic re-entry (a second `run` in the same process
    // address space returned `MultipleHandlers`); falling through with a
    // status-bar note preserves Ctrl-C-as-keypress and keeps embedded
    // callers viable.
    let signal_quit = Arc::new(AtomicBool::new(false));
    let mut signal_handler_status: Option<String> = None;
    if let Err(err) = ctrlc::set_handler({
        let signal_quit = Arc::clone(&signal_quit);
        move || signal_quit.store(true, Ordering::SeqCst)
    }) {
        signal_handler_status = Some(format!(
            "ctrlc handler install failed ({err}); Ctrl-C via keypress still works"
        ));
    }

    let mut app = App::new();
    let (skin, skin_status) = Skin::resolve(cfg.skin.as_deref());
    let glyphs = GlyphMode::resolve(cfg.glyphs);
    app.glyphs = glyphs;
    // The status bar is one line and a narrow terminal cuts it, so what
    // answers an option of the operator comes first, and what costs nothing
    // to miss comes last.
    let notes: Vec<String> = skin_status
        .into_iter()
        .chain(cfg.startup_notes)
        .chain(crate::ctl::top::cardinality::take_status(&cfg.lease_status))
        .chain(signal_handler_status)
        .collect();
    if !notes.is_empty() {
        app.set_status(notes.join(" · "));
    }

    let _guard = if snapshot_mode {
        None
    } else {
        Some(RawModeGuard::install(cfg.mouse)?)
    };
    // A snapshot run reads no input: `crossterm` would open the controlling
    // terminal, which may not exist.
    let input = if snapshot_mode {
        None
    } else {
        Some(open_input()?)
    };
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = if snapshot_mode {
        // A fixed viewport is never sized from, nor resized to, the terminal.
        Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Fixed(SNAPSHOT_AREA),
            },
        )?
    } else {
        Terminal::new(backend)?
    };

    // Opt-out for terminals that don't speak DEC mode 2026 synchronised
    // output. `SOZU_TOP_SYNC=0` skips the `BeginSynchronizedUpdate` /
    // `EndSynchronizedUpdate` frame wrap; the default behaviour stays
    // wrapped because every modern terminal either honours the
    // sequence or silently ignores it.
    let sync_output = std::env::var("SOZU_TOP_SYNC").ok().as_deref() != Some("0");

    let mut frame_clock = FrameClock::new(Instant::now());
    let mut frames_drawn: u32 = 0;
    let snapshot_frames_target = cfg.snapshot_frames;
    let scripted = cfg.tick_once || snapshot_frames_target.is_some();
    let started = Instant::now();

    loop {
        if signal_quit.load(Ordering::SeqCst) || app.should_quit {
            break;
        }

        // Drain snapshots: keep the freshest one (the channel is
        // bounded(1), so at most a handful are buffered).
        while let Ok(snap) = snapshots.try_recv() {
            app.ingest_snapshot(&snap);
        }
        while let Ok(ev) = events.try_recv() {
            app.ingest_event(ev);
        }
        while let Ok(listeners) = listeners.try_recv() {
            app.ingest_listeners(listeners);
        }
        while let Ok(certs) = certs.try_recv() {
            app.ingest_certs(certs);
        }

        // Drain any renewer-published status. The renewer thread writes
        // here when its channel open fails or its send loop errors; the
        // operator sees the resulting message on the F-key bar instead
        // of the wiped alt-screen.
        if let Some(msg) = crate::ctl::top::cardinality::take_status(&cfg.lease_status) {
            app.set_status(msg);
        }

        if scripted {
            check_first_snapshot(&app, started.elapsed(), cfg.first_snapshot_timeout)?;
        }

        // Poll for input or sleep until the next frame is due, which also
        // drains the channels about 30 times per second.
        let timeout = frame_clock.wait(Instant::now());

        match &input {
            None => std::thread::sleep(timeout),
            Some(input) => match wait_for_input(input.as_fd(), timeout)? {
                Input::None => {}
                Input::Gone => {
                    // As when the operator quits. When it is dropped, `terminal`
                    // reports with `eprintln!` that it cannot show the cursor,
                    // which panics if the standard error was the same terminal.
                    std::mem::forget(terminal);
                    return Ok(());
                }
                Input::Event => match read()? {
                    CtEvent::Key(key) if key.kind == KeyEventKind::Press => {
                        handle_key(&mut app, key);
                    }
                    CtEvent::Resize(_, _) => {
                        // ratatui re-queries the size on the next draw, but the
                        // render loop's dirty-gate would otherwise skip that draw
                        // on a quiet system. Mark the App dirty so the next frame
                        // re-flows every pane into the new terminal area.
                        app.mark_dirty();
                    }
                    _ => {}
                },
            },
        }

        // Frame cap: look at most once per RENDER_INTERVAL whether there is
        // something to draw. Synchronized output wraps the draw to give tmux
        // a single atomic frame.
        if frame_clock.due(Instant::now()) {
            // Before the dirty check: a pulse or a message that ends is a
            // change to draw.
            let now = Instant::now();
            app.tick_pulses(now);
            app.tick_notice(now);
            // Dirty-gate: skip the synchronized-update + draw when nothing
            // visible changed. `take_dirty` is read-and-clear so the flag
            // won't strand for the next frame.
            if !ready_to_draw(&app, scripted) || !app.take_dirty() {
                continue;
            }
            if let Err(error) = draw_frame(&mut terminal, &app, &skin, sync_output) {
                match &input {
                    // The next wait finds it too, and ends the loop.
                    Some(input) if is_gone(poll_terminal(input.as_fd(), Duration::ZERO)) => {
                        continue;
                    }
                    _ => return Err(error),
                }
            }
            frames_drawn += 1;

            if cfg.tick_once && frames_drawn >= 1 {
                break;
            }
            if let Some(target) = snapshot_frames_target
                && frames_drawn >= target
            {
                break;
            }
        }
    }
    Ok(())
}

fn handle_key(app: &mut App, key: KeyEvent) {
    // Palette mode swallows almost every key so the operator can type
    // command text freely. Only Enter / Escape / Ctrl-C escape back to
    // the normal handler.
    if app.palette_open {
        match key.code {
            KeyCode::Enter => app.apply_palette(),
            KeyCode::Esc => app.cancel_palette(),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.cancel_palette()
            }
            _ => {
                // Forward editing keys (backspace, arrows, character input)
                // to the tui-input widget so it maintains its own cursor.
                // The widget mutates its internal buffer (palette_input)
                // without setting our dirty flag; mark dirty unconditionally
                // so the next frame repaints the typed text instead of
                // waiting for the next snapshot tick (~1 s on a quiet
                // system).
                app.palette_input.handle_event(&CtEvent::Key(key));
                app.mark_dirty();
            }
        }
        return;
    }
    match key.code {
        KeyCode::Char(':') => app.open_palette(),
        KeyCode::Char('q') | KeyCode::Char('Q') => app.should_quit = true,
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.should_quit = true
        }
        KeyCode::F(10) => app.should_quit = true,
        // Esc closes the help overlay. With the palette open the branch
        // above already took it, so Esc cancels the palette first and a
        // second Esc closes the help.
        KeyCode::Esc if app.help_visible => {
            app.help_visible = false;
            app.mark_dirty();
        }
        KeyCode::Esc if app.notice().is_some() => app.dismiss_notice(),
        KeyCode::Char('?') | KeyCode::F(1) => {
            app.help_visible = !app.help_visible;
            app.mark_dirty();
        }
        // F2 Theme: cycle the resolved glyph mode (Block → Braille → Tty).
        // The skin's gradient colours don't have a CLI override yet, so the
        // closest visible "theme switch" is the bar alphabet.
        KeyCode::F(2) => {
            app.glyphs = app.glyphs.cycle();
            app.mark_dirty();
        }
        // F3 Find / F4 Filter — both open the colon palette so the
        // operator can type `:cluster <id>` / `:backend <id>` / `:help`.
        // No dedicated find/filter widget yet; the palette is the
        // closest behaviour and matches the rest of the binding.
        KeyCode::F(3) | KeyCode::F(4) => app.open_palette(),
        // F5 Pause: hold the snapshot ingest in place. Transport keeps
        // polling so we don't drop the lease, but the App ignores
        // incoming snapshots until F5 is pressed again.
        KeyCode::F(5) => {
            app.paused = !app.paused;
            app.mark_dirty();
        }
        // F6 Sort: cycle the active pane's sort column. Mirrors `s`.
        KeyCode::F(6) => match app.active_tab {
            ActiveTab::Clusters => {
                app.cluster_sort = app.cluster_sort.cycle();
                app.mark_dirty();
            }
            ActiveTab::Backends => {
                app.backend_sort = app.backend_sort.cycle();
                app.mark_dirty();
            }
            _ => {}
        },
        KeyCode::Tab => {
            app.active_tab = app.active_tab.cycle(true);
            app.mark_dirty();
        }
        KeyCode::BackTab => {
            app.active_tab = app.active_tab.cycle(false);
            app.mark_dirty();
        }
        KeyCode::Char(c @ '1'..='7') => {
            if let Some(tab) = ActiveTab::from_digit(c.to_digit(10).unwrap_or(0) as u8) {
                app.active_tab = tab;
                app.mark_dirty();
            }
        }
        // CLUSTERS sort cycle / reverse; mirror procs / k9s muscle memory.
        KeyCode::Char('s') if app.active_tab == ActiveTab::Clusters => {
            app.cluster_sort = app.cluster_sort.cycle();
            app.mark_dirty();
        }
        KeyCode::Char('S') if app.active_tab == ActiveTab::Clusters => {
            app.cluster_sort_reverse = !app.cluster_sort_reverse;
            app.mark_dirty();
        }
        KeyCode::Char('s') if app.active_tab == ActiveTab::Backends => {
            app.backend_sort = app.backend_sort.cycle();
            app.mark_dirty();
        }
        KeyCode::Char('S') if app.active_tab == ActiveTab::Backends => {
            app.backend_sort_reverse = !app.backend_sort_reverse;
            app.mark_dirty();
        }
        // Pause toggle via 'p' as well, matching htop / btop muscle memory.
        KeyCode::Char('p') | KeyCode::Char('P') => {
            app.paused = !app.paused;
            app.mark_dirty();
        }
        _ => {}
    }
}

pub(super) fn draw(f: &mut ratatui::Frame<'_>, app: &App, skin: &Skin) {
    let area = f.area();
    let alert = app.thresholds.critical_message(&app.overview);
    let constraints: Vec<Constraint> = match alert {
        Some(_) => vec![
            Constraint::Length(3), // tabs row
            Constraint::Length(5), // big-text alert banner
            Constraint::Min(8),    // active pane
            Constraint::Length(1), // function-key bar
        ],
        None => vec![
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(1),
        ],
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    draw_tabs(f, chunks[0], app, skin);
    if let Some(headline) = alert {
        draw_alert(f, chunks[1], skin, headline);
        draw_pane(f, chunks[2], app, skin);
        draw_fkey_bar(f, chunks[3], app, skin);
    } else {
        draw_pane(f, chunks[1], app, skin);
        draw_fkey_bar(f, chunks[2], app, skin);
    }
    // Drawn last so the overlay sits on top of every pane and the alert.
    if app.help_visible {
        draw_help(f, area, skin);
    }
}

/// Rows of the help overlay's key table: the keys, then what they do.
/// Mirrors the arms of [`handle_key`]; keep the two in step when a
/// binding is added or removed.
const HELP_KEYS: &[(&str, &str)] = &[
    ("F1  ?", "Toggle this help"),
    ("Esc", "Close this help (or cancel the palette)"),
    ("F2", "Cycle the glyph mode (Block, Braille, TTY)"),
    ("F3  F4  :", "Open the command palette (Find / Filter)"),
    ("F5  p  P", "Pause / resume the snapshot feed"),
    ("F6  s", "Cycle the sort column (CLUSTERS, BACKENDS)"),
    ("S", "Reverse the sort order (CLUSTERS, BACKENDS)"),
    ("Tab  Shift-Tab", "Next / previous tab"),
    ("1-7", "Jump to a tab"),
    ("F7  F8  F9", "Reserved, no action yet"),
    ("F10  q  Q  Ctrl-C", "Quit"),
];

/// Commands the colon palette accepts, one entry per command with all of
/// its spellings. Mirrors [`App::apply_palette`] and
/// [`ActiveTab::from_alias`]; a test feeds every spelling back through
/// `apply_palette` so a rename cannot leave the overlay lying.
const HELP_PALETTE: &[&str] = &[
    ":overview :o",
    ":cluster :clusters :c",
    ":backend :backends :b",
    ":listener :listeners :l",
    ":cert :certs",
    ":h2",
    ":event :events :e",
    ":help :h :?",
    ":quit :q",
];

/// Build the help overlay's text: the key table, then the palette commands
/// laid out in two columns so the whole popup fits an 80x24 terminal.
fn help_lines(skin: &Skin) -> Vec<Line<'static>> {
    let key_style = Style::default()
        .fg(skin.accent)
        .add_modifier(Modifier::BOLD);
    let text_style = Style::default().fg(skin.primary);
    let heading_style = Style::default()
        .fg(skin.secondary)
        .add_modifier(Modifier::BOLD);

    let key_width = HELP_KEYS
        .iter()
        .map(|(keys, _)| keys.chars().count())
        .max()
        .unwrap_or(0)
        + 2;
    let mut lines: Vec<Line<'static>> = HELP_KEYS
        .iter()
        .map(|(keys, what)| {
            Line::from(vec![
                Span::styled(format!("{keys:<key_width$}"), key_style),
                Span::styled((*what).to_owned(), text_style),
            ])
        })
        .collect();

    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        "Palette (open with :, Enter applies, Esc cancels)",
        heading_style,
    )));
    let cell_width = HELP_PALETTE
        .iter()
        .map(|cmd| cmd.chars().count())
        .max()
        .unwrap_or(0)
        + 2;
    for row in HELP_PALETTE.chunks(2) {
        lines.push(Line::from(
            row.iter()
                .map(|cmd| Span::styled(format!("{cmd:<cell_width$}"), key_style))
                .collect::<Vec<_>>(),
        ));
    }
    lines
}

/// Centre a `width` x `height` box in `area`, clamped so it never exceeds it.
fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

/// Draw the help overlay centred over `area`, clearing what is beneath it.
///
/// The bottom row stays uncovered: it holds the function-key bar, or the
/// palette input once `:` is pressed with the overlay still open. The popup
/// is sized to its content and clamped to the frame, so a small terminal
/// shows a truncated overlay instead of panicking.
fn draw_help(f: &mut ratatui::Frame<'_>, area: Rect, skin: &Skin) {
    let usable = Rect {
        height: area.height.saturating_sub(1),
        ..area
    };
    let lines = help_lines(skin);
    let width = lines.iter().map(Line::width).max().unwrap_or(0);
    // Two border columns and one padding column on each side; two border rows.
    let popup = centered(
        usable,
        u16::try_from(width + 4).unwrap_or(u16::MAX),
        u16::try_from(lines.len() + 2).unwrap_or(u16::MAX),
    );
    if popup.is_empty() {
        return;
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(skin.accent))
        .title(" Key bindings ")
        .padding(Padding::horizontal(1));
    f.render_widget(Clear, popup);
    f.render_widget(Paragraph::new(lines).block(block), popup);
}

fn draw_alert(f: &mut ratatui::Frame<'_>, area: Rect, skin: &Skin, headline: &str) {
    // Two-column layout: big-text headline on the left, narrow context
    // strip on the right with the headline label so screen-readers /
    // tmux-buffer scrollers still get a copyable string.
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(70), Constraint::Percentage(30)])
        .split(area);
    let big = BigText::builder()
        .pixel_size(PixelSize::Quadrant)
        .style(Style::default().fg(skin.hot).add_modifier(Modifier::BOLD))
        .lines(vec![Line::from(headline.to_owned())])
        .build();
    f.render_widget(big, cols[0]);
    let side = Paragraph::new(vec![
        Line::from(Span::styled(
            "ALERT",
            Style::default().fg(skin.hot).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            headline.to_owned(),
            Style::default().fg(skin.primary),
        )),
        Line::from(Span::styled(
            "see OVERVIEW for context",
            Style::default().fg(skin.secondary),
        )),
    ])
    .alignment(Alignment::Left);
    f.render_widget(side, cols[1]);
}

fn draw_tabs(f: &mut ratatui::Frame<'_>, area: Rect, app: &App, skin: &Skin) {
    let titles: Vec<Line<'_>> = ActiveTab::ALL
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let n = i + 1;
            Line::from(vec![Span::styled(
                format!(" {n} {} ", t.label()),
                if *t == app.active_tab {
                    skin.tab_focused()
                } else {
                    skin.tab_unfocused()
                },
            )])
        })
        .collect();
    let selected = ActiveTab::ALL
        .iter()
        .position(|t| *t == app.active_tab)
        .unwrap_or(0);
    let title = format!(
        " sōzu top · {} ",
        app.last_snapshot_at
            .map(|_| "live".to_owned())
            .unwrap_or_else(|| "no snapshot yet".into())
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(title)
        .style(Style::default().fg(skin.muted));
    let tabs = Tabs::new(titles)
        .select(selected)
        .block(block)
        .divider(Span::raw(" "));
    f.render_widget(tabs, area);
}

fn draw_pane(f: &mut ratatui::Frame<'_>, area: Rect, app: &App, skin: &Skin) {
    match app.active_tab {
        ActiveTab::Overview => panes::overview::render(f, area, app, skin),
        ActiveTab::Clusters => panes::clusters::render(f, area, app, skin),
        ActiveTab::Backends => panes::backends::render(f, area, app, skin),
        ActiveTab::Listeners => panes::listeners::render(f, area, app, skin),
        ActiveTab::Certs => panes::certs::render(f, area, app, skin),
        ActiveTab::H2 => panes::h2::render(f, area, app, skin),
        ActiveTab::Events => panes::events::render(f, area, app, skin),
    }
}

fn draw_fkey_bar(f: &mut ratatui::Frame<'_>, area: Rect, app: &App, skin: &Skin) {
    // Palette mode replaces the F-key bar with a one-line input so the
    // operator types `:cluster` / `:backend` / … inline. Drop back to
    // the htop-style strip otherwise.
    if app.palette_open {
        draw_palette(f, area, app, skin);
        return;
    }
    // htop-style F-key strip: alternating label/action so muscle memory
    // works without reading the keys explicitly. Labels match the keys
    // wired in `handle_key`: F1 Help, F2 Glyphs (cycle Block/Braille/Tty),
    // F3/F4 Palette (open `:`), F5 Pause (also `p`), F6 Sort (per active
    // pane), F10 Quit. F7/F8/F9 remain visible as reserved slots so the
    // bar width stays stable across builds; they are no-ops today.
    let bindings: &[(&str, &str)] = &[
        ("F1", "Help"),
        ("F2", "Glyphs"),
        ("F3", "Find"),
        ("F4", "Filter"),
        ("F5", if app.paused { "Resume" } else { "Pause" }),
        ("F6", "Sort"),
        ("F7", "·"),
        ("F8", "·"),
        ("F9", "·"),
        ("F10", "Quit"),
    ];
    let mut spans: Vec<Span<'_>> = Vec::new();
    for (k, a) in bindings {
        spans.push(Span::styled(format!(" {k} "), skin.fkey_label()));
        spans.push(Span::styled(format!(" {a} "), skin.fkey_action()));
    }
    spans.push(Span::raw("  "));
    spans.push(Span::styled(
        " : palette ",
        Style::default()
            .fg(skin.accent)
            .add_modifier(Modifier::BOLD),
    ));

    // The strip is wider than a common terminal: what changes gets its own
    // columns on the right, and the strip what remains.
    let right = right_of_the_bar(app, skin, area.width);
    let width = u16::try_from(right.width()).unwrap_or(u16::MAX);
    let [strip, side] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(width)]).areas(area);
    f.render_widget(Paragraph::new(Line::from(spans)), strip);
    f.render_widget(Paragraph::new(right), side);
}

/// The right-hand end of the function-key bar: the message of
/// [`App::notice`], else the sort column of a pane that sorts, else nothing.
/// At most `width - 1` columns, the ellipsis of a message cut short included.
fn right_of_the_bar(app: &App, skin: &Skin, width: u16) -> Line<'static> {
    let Some(notice) = app.notice() else {
        let label = match app.active_tab {
            ActiveTab::Clusters => app.cluster_sort.label(),
            ActiveTab::Backends => app.backend_sort.label(),
            _ => return Line::default(),
        };
        return Line::styled(
            format!(" sort: {label} "),
            Style::default()
                .fg(skin.accent)
                .add_modifier(Modifier::BOLD),
        );
    };

    let color = if app.palette_error.is_some() {
        skin.hot
    } else {
        skin.warm
    };
    // One column for the strip and one on each side of the message, which may
    // quote a file or the answer of another process.
    let room = usize::from(width).saturating_sub(3);
    let printable = |c: char| if c.is_control() { ' ' } else { c };
    let mut text: String = notice.chars().map(printable).take(room).collect();
    if notice.chars().nth(room).is_some() || Span::raw(text.as_str()).width() > room {
        while Span::raw(text.as_str()).width() >= room && text.pop().is_some() {}
        text.push('…');
    }
    Line::styled(
        format!(" {text} "),
        Style::default().fg(color).add_modifier(Modifier::BOLD),
    )
}

fn draw_palette(f: &mut ratatui::Frame<'_>, area: Rect, app: &App, skin: &Skin) {
    // Single-line `:cmd_here_` input. Prefixed `:` is implicit (the
    // operator presses `:` to enter palette mode, so the rendered text
    // does NOT include the colon — `apply_palette` strips any leading
    // colon defensively so paste-from-clipboard still works).
    let value = app.palette_input.value();
    let line = Line::from(vec![
        Span::styled(
            " :",
            Style::default()
                .fg(skin.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            value.to_owned(),
            Style::default()
                .fg(skin.primary)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "_  ", // poor man's cursor; ratatui doesn't render the OS cursor
            Style::default()
                .fg(skin.accent)
                .add_modifier(Modifier::SLOW_BLINK),
        ),
        Span::styled(
            "Enter apply · Esc cancel · :cluster :backend :listener :cert :h2 :event :help :quit",
            Style::default().fg(skin.secondary),
        ),
    ]);
    f.render_widget(Paragraph::new(line).alignment(Alignment::Left), area);
}

/// RAII guard that restores the terminal on drop, panic, or signal exit.
/// Combines: `enable_raw_mode`, `EnterAlternateScreen`, optional
/// `EnableMouseCapture`, and cursor hide. Drop reverses the same sequence
/// so a panic mid-render doesn't leave the user's shell in raw mode with
/// the cursor hidden.
///
/// Install ordering matters: every step that succeeds MUST be matched
/// by a Drop branch that reverses it, even if a later step fails. The
/// guard is therefore constructed AFTER `enable_raw_mode` succeeds and
/// progressively flips `alt_entered` / `mouse_enabled` flags as the
/// follow-on `execute!` calls succeed. Any `?` after that point still
/// triggers Drop on the unwinding return — so a failure in
/// `EnableMouseCapture` cleanly leaves raw mode and the alt-screen,
/// not "raw mode on, alt-screen on, no Drop scheduled".
struct RawModeGuard {
    mouse_enabled: bool,
    alt_entered: bool,
}

impl RawModeGuard {
    fn install(mouse: bool) -> io::Result<Self> {
        enable_raw_mode()?;
        let mut guard = Self {
            mouse_enabled: false,
            alt_entered: false,
        };
        let mut out = io::stdout();
        execute!(out, EnterAlternateScreen, Hide)?;
        guard.alt_entered = true;
        if mouse {
            execute!(out, EnableMouseCapture)?;
            guard.mouse_enabled = true;
        }
        Ok(guard)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let mut out = io::stdout();
        if self.mouse_enabled {
            let _ = execute!(out, DisableMouseCapture);
        }
        if self.alt_entered {
            let _ = execute!(out, Show, LeaveAlternateScreen);
        }
        let _ = disable_raw_mode();
    }
}

type BoxedPanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync + 'static>;

/// RAII guard around `std::panic::set_hook` so that repeated calls to
/// `render::run` in the same process (tests, embedded callers) do not
/// stack hook layers indefinitely. The installed hook chains the prior
/// hook for banner emission, and Drop restores the prior hook so the
/// next install starts from the same baseline.
struct PanicHookGuard {
    prior: std::sync::Arc<std::sync::Mutex<Option<BoxedPanicHook>>>,
}

impl PanicHookGuard {
    fn install<F>(restore: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        let prior = std::sync::Arc::new(std::sync::Mutex::new(Some(std::panic::take_hook())));
        let prior_for_hook = std::sync::Arc::clone(&prior);
        std::panic::set_hook(Box::new(move |info| {
            restore();
            if let Ok(g) = prior_for_hook.lock()
                && let Some(h) = g.as_ref()
            {
                h(info);
            }
        }));
        Self { prior }
    }
}

impl Drop for PanicHookGuard {
    fn drop(&mut self) {
        // `set_hook` panics on a thread that panics already, and that second
        // panic would wait for ever, in the hook, for the lock taken below.
        // The hook stays: it still calls the prior one.
        if std::thread::panicking() {
            return;
        }
        if let Ok(mut g) = self.prior.lock()
            && let Some(prior) = g.take()
        {
            std::panic::set_hook(prior);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// A fresh `App` whose dirty flag has been consumed, so a test can
    /// tell whether a key repainted the frame.
    fn settled_app() -> App {
        let mut app = App::new();
        let _ = app.take_dirty();
        app
    }

    /// A panic in the render loop ends its thread, so that `sozu top` leaves
    /// with the message of the panic.
    ///
    /// TO SEE THIS RED: remove the look at `panicking` in the `Drop` of
    /// `PanicHookGuard`.
    #[test]
    fn a_panic_while_the_hook_is_installed_ends_the_thread() {
        let (ended, end) = crossbeam_channel::bounded::<()>(0);
        let drawing = std::thread::spawn(move || {
            let _ended = ended;
            let _guard = PanicHookGuard::install(|| {});
            panic!("this panic is the one of a test");
        });
        let ended = end.recv_timeout(Duration::from_secs(10));
        if ended == Err(crossbeam_channel::RecvTimeoutError::Timeout) {
            // The other thread keeps the lock that the hook takes, so an
            // assertion that fails here would wait for it too.
            let _ = io::stderr().write_all(b"the thread that panicked never ended\n");
            std::process::exit(1);
        }
        assert!(drawing.join().is_err());
    }

    /// TO SEE THIS RED: move `next_frame` in `FrameClock::due` only when the
    /// caller draws.
    #[test]
    fn a_frame_with_nothing_to_draw_still_makes_the_loop_wait() {
        let start = Instant::now();
        let mut clock = FrameClock::new(start);
        assert_eq!(clock.wait(start), Duration::ZERO, "the first is due");
        assert!(clock.due(start));

        // Nothing has been drawn since, and the loop is told to sleep.
        assert_eq!(clock.wait(start), RENDER_INTERVAL);
        let halfway = start + RENDER_INTERVAL / 2;
        assert!(!clock.due(halfway));
        assert_eq!(clock.wait(halfway), RENDER_INTERVAL - RENDER_INTERVAL / 2);

        // A quiet second takes some thirty passes.
        let (mut now, mut passes) = (start, 0);
        while now < start + Duration::from_secs(1) {
            now += clock.wait(now);
            assert!(clock.due(now), "the wait ends when a frame is due");
            passes += 1;
        }
        assert!((29..=32).contains(&passes), "{passes} passes");
    }

    /// `sozu top --tick-once` used to count the empty frame it drew before the
    /// first poll had answered.
    #[test]
    fn a_scripted_run_waits_for_its_first_metrics() {
        let mut app = settled_app();
        assert!(ready_to_draw(&app, false), "a session draws at once");
        assert!(!ready_to_draw(&app, true));

        let limit = Duration::from_secs(6);
        assert!(check_first_snapshot(&app, Duration::from_secs(5), limit).is_ok());
        app.set_status("snapshot poll error: closed".to_owned());
        let error = check_first_snapshot(&app, limit, limit).expect_err("it took too long");
        assert_eq!(
            error.to_string(),
            "no metrics from the main process within 6s: snapshot poll error: closed"
        );

        app.ingest_snapshot(&Snapshot {
            metrics: Default::default(),
            received_at: Instant::now(),
        });
        assert!(ready_to_draw(&app, true));
        assert!(check_first_snapshot(&app, limit, limit).is_ok());
    }

    #[test]
    fn f1_toggles_help_and_repaints() {
        let mut app = settled_app();
        handle_key(&mut app, press(KeyCode::F(1)));
        assert!(app.help_visible, "first F1 opens the help overlay");
        assert!(app.take_dirty(), "opening help must repaint the frame");
        handle_key(&mut app, press(KeyCode::F(1)));
        assert!(!app.help_visible, "second F1 closes the help overlay");
        assert!(app.take_dirty(), "closing help must repaint the frame");
    }

    #[test]
    fn question_mark_toggles_help_and_repaints() {
        let mut app = settled_app();
        handle_key(&mut app, press(KeyCode::Char('?')));
        assert!(app.help_visible);
        assert!(app.take_dirty());
        handle_key(&mut app, press(KeyCode::Char('?')));
        assert!(!app.help_visible);
        assert!(app.take_dirty());
    }

    #[test]
    fn esc_closes_visible_help_and_repaints() {
        let mut app = settled_app();
        app.help_visible = true;
        handle_key(&mut app, press(KeyCode::Esc));
        assert!(!app.help_visible, "Esc closes the help overlay");
        assert!(app.take_dirty(), "closing help must repaint the frame");
    }

    #[test]
    fn esc_without_help_changes_nothing() {
        let mut app = settled_app();
        handle_key(&mut app, press(KeyCode::Esc));
        assert!(!app.help_visible, "Esc must never open the help overlay");
        assert!(!app.should_quit);
    }

    #[test]
    fn esc_removes_the_message_of_the_status_bar() {
        let mut app = settled_app();
        app.set_status("no lease".to_owned());
        app.help_visible = true;
        handle_key(&mut app, press(KeyCode::Esc));
        assert_eq!(app.notice(), Some("no lease"), "the help closes first");
        handle_key(&mut app, press(KeyCode::Esc));
        assert_eq!(app.notice(), None);
        assert!(app.take_dirty(), "removing it must repaint the frame");
    }

    #[test]
    fn q_still_quits_while_help_is_visible() {
        let mut app = settled_app();
        app.help_visible = true;
        handle_key(&mut app, press(KeyCode::Char('q')));
        assert!(app.should_quit);
    }

    #[test]
    fn esc_in_the_palette_cancels_the_palette_and_keeps_help() {
        let mut app = settled_app();
        app.help_visible = true;
        app.open_palette();
        handle_key(&mut app, press(KeyCode::Esc));
        assert!(!app.palette_open, "Esc cancels the palette first");
        assert!(app.help_visible, "the help overlay is not the palette's");
    }

    /// Every spelling the overlay advertises must be one the palette takes.
    #[test]
    fn every_palette_command_in_the_help_is_accepted() {
        for entry in HELP_PALETTE {
            for token in entry.split_whitespace() {
                let mut app = settled_app();
                app.open_palette();
                app.palette_input = tui_input::Input::new(token.to_owned());
                app.apply_palette();
                assert_eq!(app.palette_error, None, "{token} is listed but refused");
                assert!(!app.palette_open, "{token} must close the palette");
            }
        }
    }

    /// A tab added to `ActiveTab::ALL` without a palette entry in the help
    /// overlay would be reachable but undocumented.
    #[test]
    fn every_tab_has_a_palette_command_in_the_help() {
        for &tab in ActiveTab::ALL.iter() {
            let listed = HELP_PALETTE
                .iter()
                .flat_map(|entry| entry.split_whitespace())
                .any(|token| ActiveTab::from_alias(token.trim_start_matches(':')) == Some(tab));
            assert!(listed, "{} has no command in the help overlay", tab.label());
        }
    }

    #[test]
    fn palette_help_command_toggles_help() {
        let mut app = settled_app();
        app.open_palette();
        for c in "help".chars() {
            handle_key(&mut app, press(KeyCode::Char(c)));
        }
        handle_key(&mut app, press(KeyCode::Enter));
        assert!(app.help_visible, ":help opens the help overlay");
        assert!(!app.palette_open);
        assert!(app.take_dirty());
    }
}
