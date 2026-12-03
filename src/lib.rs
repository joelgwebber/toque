//! # toque
//!
//! Drive a [`ratatui`] app **headlessly** — from under the hat, so to speak. Instead of a real
//! terminal, the app renders into an in-memory [`ratatui::backend::TestBackend`] buffer; you inject
//! keys over a tiny line protocol and get back a plain-text snapshot after each step.
//!
//! Two jobs, both from a hidden position:
//! - **Drive** — feed keystrokes (`key j`, `key C-c`, `type hello`, `resize`).
//! - **Observe** — emit a deterministic text snapshot: a state header (internal
//!   app facts you choose to expose) and the character grid (layout). The text
//!   snapshot is the cheap, greppable, diffable channel; for *visual* inspection
//!   (colour, emphasis, borders) render the same buffer to SVG with
//!   [`render_to_svg`].
//!
//! Because the frame is a pure function of the app plus the terminal size, the
//! output is deterministic — good for agent-driven exploration *and* for
//! `insta`-style snapshot tests of any ratatui UI.
//!
//! ## Using it
//!
//! Implement [`HeadlessApp`] for your app, then either drive it interactively
//! with [`run`] (reads the protocol from stdin, writes frames to stdout) or
//! step it programmatically with [`Session`] for tests. To snapshot a single
//! frame without the protocol at all, use [`render_to_buffer`] + [`SnapshotEncoder`].
//!
//! ```no_run
//! use toque::{HeadlessApp, DriverOpts, run};
//! use ratatui::Frame;
//! use ratatui::crossterm::event::{KeyCode, KeyEvent};
//!
//! struct MyApp { /* … */ }
//! impl HeadlessApp for MyApp {
//!     fn render(&self, f: &mut Frame) { /* draw widgets */ }
//!     fn handle_key(&mut self, key: KeyEvent) { /* mutate state */ }
//! }
//!
//! run(MyApp { /* … */ }, DriverOpts { width: 80, height: 24, diff: false }).unwrap();
//! ```
//!
//! ## Protocol (one action per stdin line; a framed snapshot follows each)
//!
//! ```text
//!   key <name>     press one key: a single char, or a name (Enter, Esc, Tab,
//!                  BackTab, Space, Backspace, Up/Down/Left/Right, Home, End,
//!                  PageUp, PageDown, Delete). Prefix `C-` for Ctrl (e.g. C-c).
//!   type <text>    type each character of the rest of the line verbatim.
//!   click <c> <r>  a left click (button down, then up) at column c, row r (0-based);
//!                  `dclick`, two of them.
//!   drag <c1> <r1> <c2> <r2>  press at the first cell, drag to the second, release.
//!   scroll up|down|left|right <c> <r> [n]  n wheel notches (default 1) over that cell.
//!   snapshot       re-emit the current frame.
//!   resize <w> <h> change the terminal size.
//!   wait <ms>      let time pass (see [`HeadlessApp::wait`]), then re-emit.
//!   svg <path>     write the current frame, with colour, as SVG to <path>.
//!   png <path>     the same as PNG (needs the `png` feature).
//!   quit           exit.
//! ```
//!
//! `svg` and `png` are how a human sees what a script saw: attach one rendered frame of the
//! state a change is about to its review or task, beside the text frames.
//!
//! ## Apps with state of their own
//!
//! Not every app changes only when a key is pressed: a client of a server gets replies and
//! pushes whenever they arrive. [`HeadlessApp::settle`] runs before every frame, so such an app
//! can absorb what has arrived (and wait for the replies its last key asked for) and the frame
//! shows the settled state, not a race. `wait <ms>` lets time pass for what happens on its own,
//! such as a progress bar moving.
//!
//! ## Visual output
//!
//! The text snapshot deliberately carries no colour. When you need to *see* the
//! frame — colour, bold/dim, borders — render the buffer to a self-contained SVG
//! with [`render_to_svg`] (or [`buffer_to_svg`]); rasterise that to PNG if a
//! pixel image is required.

use std::io::{self, BufRead, Write};
use std::time::Duration;

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use unicode_width::UnicodeWidthStr;

pub mod hits;
#[cfg(feature = "image")]
pub mod image;
#[cfg(feature = "keys")]
pub mod keys;
#[cfg(feature = "png")]
mod raster;
mod svg;
#[cfg(feature = "theme")]
pub mod theme;
#[cfg(feature = "png")]
pub use raster::{
    Raster, rasterize_svg, rasterize_svg_scaled, render_to_png, svg_to_png, svg_to_png_scaled,
};
pub use svg::{buffer_to_svg, render_to_svg};

/// The seam a headless-drivable app implements.
///
/// [`render`](HeadlessApp::render) and [`handle_key`](HeadlessApp::handle_key)
/// are the same pure functions your live terminal loop already calls, so what a
/// headless consumer sees is faithful to the real UI. The rest are optional
/// hooks with sensible defaults.
pub trait HeadlessApp {
    /// Paint the current state into the frame. Called for every snapshot.
    fn render(&self, frame: &mut ratatui::Frame);

    /// Apply one key event, mutating state.
    fn handle_key(&mut self, key: KeyEvent);

    /// Told the current viewport size on startup and on every `resize`. Use it
    /// to derive anything key handling needs before the next render (e.g. page
    /// size for PageUp/PageDown). Default: no-op.
    fn on_resize(&mut self, _width: u16, _height: u16) {}

    /// A one-line, human-readable digest of internal state, appended to each
    /// frame header — invaluable for debugging what the UI *thinks* is true.
    /// Default: empty (the header omits it entirely).
    fn state_header(&self) -> String {
        String::new()
    }

    /// Apply one mouse event (the `click`, `dclick`, `drag` and `scroll` actions). Default: ignored.
    fn handle_mouse(&mut self, _event: MouseEvent) {}

    /// Whether the driver loop should stop after the last key. Default: never.
    fn should_quit(&self) -> bool {
        false
    }

    /// Bring state up to date with whatever happened outside key handling: the reply to a
    /// request a key sent, a push from a server, a finished background job. Called before every
    /// frame is drawn, so a snapshot shows where the app has settled rather than whatever had
    /// arrived by chance. Default: no-op, for apps whose state only keys change.
    fn settle(&mut self) {}

    /// Let `duration` pass (the `wait` action), for apps where time itself changes what is
    /// shown. [`settle`](HeadlessApp::settle) follows, as before any frame. Default: sleep; an
    /// app with a clock of its own can advance that instead and keep tests instant.
    fn wait(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// Configuration for a [`Session`] / [`run`].
pub struct DriverOpts {
    pub width: u16,
    pub height: u16,
    /// When true, after the first (full) frame emit only changed body lines as
    /// `L<i>: <line>` — large token savings across a multi-step session.
    pub diff: bool,
}

/// Render a [`HeadlessApp`] into an in-memory buffer at the given size.
///
/// Pure and deterministic — handy on its own for snapshot tests.
pub fn render_to_buffer<A: HeadlessApp>(app: &A, w: u16, h: u16) -> Buffer {
    let mut term = Terminal::new(TestBackend::new(w.max(1), h.max(1))).expect("test backend");
    term.draw(|f| app.render(f)).expect("render");
    term.backend().buffer().clone()
}

/// Encodes buffers into snapshot body lines: the plain character grid, one
/// `String` per row. Reusable independently of the driver.
#[derive(Default)]
pub struct SnapshotEncoder;

impl SnapshotEncoder {
    pub fn new() -> Self {
        SnapshotEncoder
    }

    /// Encode one buffer into body lines (one per grid row). Trailing whitespace
    /// on each row is trimmed, but interior whitespace is preserved verbatim.
    pub fn encode(&mut self, buf: &Buffer) -> Vec<String> {
        plain_grid(buf)
    }
}

/// A stepwise headless session: hold an app, feed it protocol lines, get frames.
///
/// [`run`] is a thin stdin/stdout loop over this; tests can drive it directly by
/// passing any [`Write`] sink to [`emit`](Session::emit) / [`step`](Session::step).
pub struct Session<A: HeadlessApp> {
    app: A,
    w: u16,
    h: u16,
    diff: bool,
    /// Serialized body of the previous frame, for line-level diffing.
    prev_body: Option<Vec<String>>,
    enc: SnapshotEncoder,
    frame: usize,
}

impl<A: HeadlessApp> Session<A> {
    /// Create a session and inform the app of its initial size. Does not emit a
    /// frame — call [`emit`](Session::emit) for the first frame.
    pub fn new(mut app: A, opts: DriverOpts) -> Self {
        let w = opts.width.max(1);
        let h = opts.height.max(1);
        app.on_resize(w, h);
        Session {
            app,
            w,
            h,
            diff: opts.diff,
            prev_body: None,
            enc: SnapshotEncoder::new(),
            frame: 0,
        }
    }

    /// Borrow the underlying app (e.g. to assert on state in a test).
    pub fn app(&self) -> &A {
        &self.app
    }

    /// Settle the app, render its state and write one framed snapshot to `out`.
    pub fn emit(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.app.settle();
        let buf = render_to_buffer(&self.app, self.w, self.h);
        let body = self.enc.encode(&buf);
        // In diff mode, emit only changed lines against the previous frame once
        // we have one to compare with the same shape; otherwise emit the whole
        // body (first frame, or geometry/line-count changed).
        let (tag, lines) = if self.diff {
            match self.prev_body.take() {
                Some(prev) if prev.len() == body.len() => {
                    let changed = prev
                        .iter()
                        .zip(body.iter())
                        .enumerate()
                        .filter(|(_, (a, b))| a != b)
                        .map(|(i, (_, b))| format!("L{i}: {b}"))
                        .collect::<Vec<_>>();
                    (" · diff", changed)
                }
                _ => (" · full", body.clone()),
            }
        } else {
            ("", body.clone())
        };
        let mut head = format!("=== frame {} · {}x{}{}", self.frame, self.w, self.h, tag);
        let hdr = self.app.state_header();
        if !hdr.is_empty() {
            head.push_str(" · ");
            head.push_str(&hdr);
        }
        head.push_str(" ===");
        writeln!(out, "{head}")?;
        for line in &lines {
            writeln!(out, "{line}")?;
        }
        writeln!(out, "=== end ===")?;
        out.flush()?;
        if self.diff {
            self.prev_body = Some(body);
        }
        self.frame += 1;
        Ok(())
    }

    /// Apply one protocol line, emitting the resulting frame. Returns `false`
    /// when the loop should stop (`quit`, or the app reports `should_quit`).
    pub fn step(&mut self, line: &str, out: &mut impl Write) -> io::Result<bool> {
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            return Ok(true);
        }
        if line == "quit" {
            return Ok(false);
        }
        if line == "snapshot" {
            self.emit(out)?;
            return Ok(true);
        }
        if let Some(rest) = line.strip_prefix("resize ") {
            let mut it = rest.split_whitespace();
            if let (Some(w), Some(h)) = (it.next(), it.next())
                && let (Ok(w), Ok(h)) = (w.parse::<u16>(), h.parse::<u16>())
            {
                self.w = w.max(1);
                self.h = h.max(1);
                self.app.on_resize(self.w, self.h);
            }
            self.emit(out)?;
            return Ok(true);
        }
        if let Some(rest) = line.strip_prefix("wait ") {
            match rest.trim().parse::<u64>() {
                Ok(ms) => {
                    self.app.wait(Duration::from_millis(ms));
                    self.emit(out)?;
                    return Ok(!self.app.should_quit());
                }
                Err(_) => {
                    writeln!(out, "! wait takes milliseconds: {line}")?;
                    out.flush()?;
                    return Ok(true);
                }
            }
        }
        if let Some(events) = mouse_events(line) {
            match events {
                Ok(events) => {
                    for event in events {
                        self.app.handle_mouse(event);
                    }
                    self.emit(out)?;
                    return Ok(!self.app.should_quit());
                }
                Err(usage) => {
                    writeln!(out, "! {usage}: {line}")?;
                    out.flush()?;
                    return Ok(true);
                }
            }
        }
        if let Some(path) = line
            .strip_prefix("svg ")
            .or_else(|| line.strip_prefix("png "))
        {
            self.save(&line[..3], path.trim(), out)?;
            return Ok(true);
        }
        if let Some(rest) = line.strip_prefix("type ") {
            for c in rest.chars() {
                self.app
                    .handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            }
            self.emit(out)?;
            return Ok(!self.app.should_quit());
        }
        if let Some(rest) = line.strip_prefix("key ") {
            self.app.handle_key(parse_key(rest.trim()));
            self.emit(out)?;
            return Ok(!self.app.should_quit());
        }
        writeln!(out, "! unknown action: {line} (actions: {ACTIONS})")?;
        out.flush()?;
        Ok(true)
    }

    /// `svg <path>` / `png <path>`: write the settled frame, rendered with colour, to `path`, and
    /// say so in one line (no frame: the last one printed is what was written).
    fn save(&mut self, format: &str, path: &str, out: &mut impl Write) -> io::Result<()> {
        self.app.settle();
        let svg = buffer_to_svg(&render_to_buffer(&self.app, self.w, self.h));
        let bytes = match format {
            "svg" => Some(svg.into_bytes()),
            _ => png_of(&svg),
        };
        let said = match bytes {
            None => "! png needs toque's `png` feature; `svg <path>` works without it".to_owned(),
            Some(bytes) => match std::fs::write(path, bytes) {
                Ok(()) => format!("=== wrote {path} ==="),
                Err(e) => format!("! couldn't write {path}: {e}"),
            },
        };
        writeln!(out, "{said}")?;
        out.flush()
    }
}

/// The crossterm events a mouse action stands for, as a terminal would send them: `None` when
/// `line` is not a mouse action, `Err(usage)` when it is one with arguments that do not parse.
fn mouse_events(line: &str) -> Option<Result<Vec<MouseEvent>, String>> {
    let (verb, rest) = line.split_once(' ')?;
    let mut words = rest.split_whitespace();
    // `scroll`'s direction comes first, then the cell, then a count of notches.
    let direction = match (verb, words.next()) {
        ("scroll", Some("up")) => Some(MouseEventKind::ScrollUp),
        ("scroll", Some("down")) => Some(MouseEventKind::ScrollDown),
        ("scroll", Some("left")) => Some(MouseEventKind::ScrollLeft),
        ("scroll", Some("right")) => Some(MouseEventKind::ScrollRight),
        ("scroll", _) => return Some(Err("scroll takes up|down|left|right".into())),
        _ => None,
    };
    let words: Vec<&str> = if verb == "scroll" {
        words.collect()
    } else {
        rest.split_whitespace().collect()
    };
    let at = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let left = MouseButton::Left;
    let number = |w: &str| w.parse::<u16>().ok();
    let cells: Option<Vec<u16>> = words.iter().map(|w| number(w)).collect();
    Some(match (verb, cells.as_deref()) {
        ("click", Some(&[c, r])) => Ok(vec![
            at(MouseEventKind::Down(left), c, r),
            at(MouseEventKind::Up(left), c, r),
        ]),
        ("dclick", Some(&[c, r])) => Ok([(c, r); 2]
            .into_iter()
            .flat_map(|(c, r)| {
                [
                    at(MouseEventKind::Down(left), c, r),
                    at(MouseEventKind::Up(left), c, r),
                ]
            })
            .collect()),
        ("drag", Some(&[c1, r1, c2, r2])) => Ok(vec![
            at(MouseEventKind::Down(left), c1, r1),
            at(MouseEventKind::Drag(left), c2, r2),
            at(MouseEventKind::Up(left), c2, r2),
        ]),
        ("scroll", Some(&[c, r])) => Ok(vec![at(direction?, c, r)]),
        ("scroll", Some(&[c, r, n])) => Ok(vec![at(direction?, c, r); usize::from(n)]),
        ("click" | "dclick", _) => Err(format!("{verb} takes a column and a row")),
        ("drag", _) => Err("drag takes a column and a row, twice".into()),
        ("scroll", _) => {
            Err("scroll takes a direction, a column and a row, and optionally a count".into())
        }
        _ => return None,
    })
}

/// The protocol's actions, as the reply to an unknown one lists them.
const ACTIONS: &str = "key, type, click <col> <row>, dclick <col> <row>, drag <col> <row> <col> <row>, \
     scroll up|down|left|right <col> <row> [n], snapshot, resize, wait, svg <path>, png <path>, quit";

#[cfg(feature = "png")]
fn png_of(svg: &str) -> Option<Vec<u8>> {
    svg_to_png(svg.as_bytes())
}

#[cfg(not(feature = "png"))]
fn png_of(_svg: &str) -> Option<Vec<u8>> {
    None
}

/// Drive an app from stdin, emitting a framed snapshot to stdout after each
/// action. Blocks until `quit`, EOF, or the app reports `should_quit`.
pub fn run<A: HeadlessApp>(app: A, opts: DriverOpts) -> io::Result<()> {
    let out = io::stdout();
    let mut out = out.lock();
    let mut session = Session::new(app, opts);
    session.emit(&mut out)?; // initial frame
    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let line = line?;
        if !session.step(&line, &mut out)? {
            break;
        }
    }
    Ok(())
}

/// Trailing-trimmed display width of a buffer row (index of last non-space + 1).
fn row_width(buf: &Buffer, y: u16) -> u16 {
    let mut w = 0;
    for x in 0..buf.area.width {
        if buf[(x, y)].symbol() != " " {
            w = x + 1;
        }
    }
    w
}

/// Each row as text. A wide glyph (CJK, most emoji) fills two cells, and the second holds
/// nothing of its own: it is skipped, as a terminal skips it, so the row reads as it looks.
fn plain_grid(buf: &Buffer) -> Vec<String> {
    (0..buf.area.height)
        .map(|y| {
            let w = row_width(buf, y);
            let mut row = String::new();
            let mut x = 0;
            while x < w {
                let symbol = buf[(x, y)].symbol();
                row.push_str(symbol);
                x += u16::try_from(symbol.width().max(1)).unwrap_or(1);
            }
            row
        })
        .collect()
}

/// Parse a key spec: a single char, a named key, optionally `C-`-prefixed for
/// Ctrl. Unknown names map to [`KeyCode::Null`].
pub fn parse_key(spec: &str) -> KeyEvent {
    let (mods, name) = match spec.strip_prefix("C-") {
        Some(rest) => (KeyModifiers::CONTROL, rest),
        None => (KeyModifiers::NONE, spec),
    };
    let code = match name {
        "Enter" => KeyCode::Enter,
        "Esc" => KeyCode::Esc,
        "Tab" => KeyCode::Tab,
        "BackTab" => KeyCode::BackTab,
        "Space" => KeyCode::Char(' '),
        "Backspace" => KeyCode::Backspace,
        "Up" => KeyCode::Up,
        "Down" => KeyCode::Down,
        "Left" => KeyCode::Left,
        "Right" => KeyCode::Right,
        "Home" => KeyCode::Home,
        "End" => KeyCode::End,
        "PageUp" => KeyCode::PageUp,
        "PageDown" => KeyCode::PageDown,
        "Delete" => KeyCode::Delete,
        s if s.chars().count() == 1 => KeyCode::Char(s.chars().next().unwrap()),
        _ => KeyCode::Null,
    };
    KeyEvent::new(code, mods)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Frame;
    use ratatui::style::{Color, Style};
    use ratatui::text::{Line, Span};
    use ratatui::widgets::Paragraph;

    /// A minimal, dependency-free app: one line with a cyan run, a space, and a
    /// red counter that increments on any key (`q` quits).
    struct Dummy {
        n: u32,
        quit: bool,
    }

    impl Dummy {
        fn new() -> Self {
            Dummy { n: 0, quit: false }
        }
    }

    impl HeadlessApp for Dummy {
        fn render(&self, f: &mut Frame) {
            let line = Line::from(vec![
                Span::styled("hi", Style::new().fg(Color::Cyan)),
                Span::raw(" "),
                Span::styled(format!("{}", self.n), Style::new().fg(Color::Red)),
            ]);
            f.render_widget(Paragraph::new(line), f.area());
        }
        fn handle_key(&mut self, key: KeyEvent) {
            match key.code {
                KeyCode::Char('q') => self.quit = true,
                _ => self.n += 1,
            }
        }
        fn state_header(&self) -> String {
            format!("n={}", self.n)
        }
        fn should_quit(&self) -> bool {
            self.quit
        }
        fn handle_mouse(&mut self, event: MouseEvent) {
            // A click adds its column, so a test can see where it landed.
            if event.kind == MouseEventKind::Down(MouseButton::Left) {
                self.n += u32::from(event.column);
            }
        }
    }

    fn session(diff: bool) -> Session<Dummy> {
        Session::new(
            Dummy::new(),
            DriverOpts {
                width: 20,
                height: 3,
                diff,
            },
        )
    }

    fn drive(script: &[&str]) -> String {
        let mut s = session(false);
        let mut out: Vec<u8> = Vec::new();
        s.emit(&mut out).unwrap();
        for line in script {
            s.step(line, &mut out).unwrap();
        }
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn snapshot_has_header_and_grid() {
        let out = drive(&["key j"]);
        assert_eq!(out.matches("=== frame ").count(), 2);
        assert!(out.contains("n=0")); // initial state header
        assert!(out.contains("n=1")); // after a key
        assert!(out.contains("hi"));
    }

    #[test]
    fn empty_state_header_omitted() {
        struct Bare;
        impl HeadlessApp for Bare {
            fn render(&self, _f: &mut Frame) {}
            fn handle_key(&mut self, _k: KeyEvent) {}
        }
        let mut s = Session::new(
            Bare,
            DriverOpts {
                width: 10,
                height: 2,
                diff: false,
            },
        );
        let mut out: Vec<u8> = Vec::new();
        s.emit(&mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        // No trailing " · <hdr>" section when state_header is empty.
        assert!(out.contains("=== frame 0 · 10x2 ==="));
    }

    #[test]
    fn diff_mode_full_then_delta() {
        let mut s = session(true);
        let mut out: Vec<u8> = Vec::new();
        s.emit(&mut out).unwrap(); // frame 0: full
        s.step("key j", &mut out).unwrap(); // counter changes -> a changed line
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains(" · full · "));
        assert!(out.contains(" · diff · "));
        assert!(out.contains("\nL")); // at least one L<i>: changed-line label
    }

    #[test]
    fn svg_writes_the_frame_with_colour_and_png_says_what_it_needs() {
        let dir = std::env::temp_dir().join(format!("toque-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let svg_path = dir.join("frame.svg");
        let mut s = session(false);
        let mut out: Vec<u8> = Vec::new();
        assert!(
            s.step(&format!("svg {}", svg_path.display()), &mut out)
                .unwrap()
        );
        let svg = std::fs::read_to_string(&svg_path).unwrap();
        assert!(svg.starts_with("<svg"), "{svg}");
        let png_path = dir.join("frame.png");
        s.step(&format!("png {}", png_path.display()), &mut out)
            .unwrap();
        let said = String::from_utf8(out).unwrap();
        assert!(
            said.contains(&format!("=== wrote {} ===", svg_path.display())),
            "{said}"
        );
        if cfg!(feature = "png") {
            assert!(std::fs::read(&png_path).unwrap().starts_with(b"\x89PNG"));
        } else {
            assert!(said.contains("png needs toque's `png` feature"), "{said}");
        }
        assert!(
            !said.contains("=== frame"),
            "saving prints no frame: {said}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every mouse event the app sees, as `kind@column,row`.
    fn mouse_log(script: &[&str]) -> (Vec<String>, String) {
        let mut s = Session::new(
            Recorder::default(),
            DriverOpts {
                width: 20,
                height: 3,
                diff: false,
            },
        );
        let mut out: Vec<u8> = Vec::new();
        for line in script {
            s.step(line, &mut out).unwrap();
        }
        (s.app().log.clone(), String::from_utf8(out).unwrap())
    }

    #[derive(Default)]
    struct Recorder {
        log: Vec<String>,
    }

    impl HeadlessApp for Recorder {
        fn render(&self, _f: &mut Frame) {}
        fn handle_key(&mut self, _k: KeyEvent) {}
        fn handle_mouse(&mut self, e: MouseEvent) {
            self.log
                .push(format!("{:?}@{},{}", e.kind, e.column, e.row));
        }
    }

    #[test]
    fn click_and_dclick_reach_the_app_at_their_cell() {
        let mut s = session(false);
        let mut out: Vec<u8> = Vec::new();
        s.step("click 5 0", &mut out).unwrap();
        assert_eq!(s.app().n, 5);
        s.step("dclick 2 0", &mut out).unwrap();
        assert_eq!(s.app().n, 9, "two clicks");
        s.step("scroll down 1 0", &mut out).unwrap();
        assert_eq!(s.app().n, 9, "a scroll is not a click");
        s.step("click x", &mut out).unwrap();
        let said = String::from_utf8(out).unwrap();
        assert!(said.contains("! click takes a column and a row"), "{said}");
    }

    #[test]
    fn a_click_is_a_press_then_a_release_as_a_terminal_sends_it() {
        let (log, _) = mouse_log(&["click 5 2", "dclick 1 0"]);
        assert_eq!(
            log,
            [
                "Down(Left)@5,2",
                "Up(Left)@5,2",
                "Down(Left)@1,0",
                "Up(Left)@1,0",
                "Down(Left)@1,0",
                "Up(Left)@1,0",
            ]
        );
    }

    #[test]
    fn drag_presses_moves_and_releases() {
        let (log, _) = mouse_log(&["drag 1 0 8 2"]);
        assert_eq!(log, ["Down(Left)@1,0", "Drag(Left)@8,2", "Up(Left)@8,2"]);
    }

    #[test]
    fn scroll_takes_a_direction_and_a_count_of_notches() {
        let (log, _) = mouse_log(&["scroll up 3 4", "scroll down 3 4 3", "scroll right 0 0"]);
        assert_eq!(
            log,
            [
                "ScrollUp@3,4",
                "ScrollDown@3,4",
                "ScrollDown@3,4",
                "ScrollDown@3,4",
                "ScrollRight@0,0",
            ]
        );
    }

    #[test]
    fn a_malformed_mouse_action_says_what_it_takes_and_sends_nothing() {
        let (log, said) = mouse_log(&[
            "click 1",
            "drag 1 2 3",
            "scroll sideways 1 1",
            "scroll up 1",
            "wheel 1 1 up",
        ]);
        assert!(log.is_empty(), "{log:?}");
        assert!(
            said.contains("! click takes a column and a row: click 1"),
            "{said}"
        );
        assert!(
            said.contains("! drag takes a column and a row, twice"),
            "{said}"
        );
        assert!(said.contains("! scroll takes up|down|left|right"), "{said}");
        assert!(
            said.contains("! scroll takes a direction, a column and a row"),
            "{said}"
        );
        assert!(said.contains("! unknown action: wheel 1 1 up"), "{said}");
    }

    #[test]
    fn an_unknown_action_lists_the_ones_there_are() {
        let mut s = session(false);
        let mut out: Vec<u8> = Vec::new();
        s.step("screenshot x.png", &mut out).unwrap();
        let said = String::from_utf8(out).unwrap();
        assert!(said.contains("svg <path>"), "{said}");
    }

    #[test]
    fn resize_updates_geometry() {
        let mut s = session(false);
        let mut out: Vec<u8> = Vec::new();
        s.step("resize 40 5", &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("40x5"));
    }

    #[test]
    fn parse_key_handles_names_and_ctrl() {
        assert_eq!(parse_key("Enter").code, KeyCode::Enter);
        assert_eq!(parse_key("j").code, KeyCode::Char('j'));
        let c = parse_key("C-c");
        assert_eq!(c.code, KeyCode::Char('c'));
        assert!(c.modifiers.contains(KeyModifiers::CONTROL));
    }

    /// An app whose state also changes on its own: messages "arrive" in `inbox` and only show
    /// once settled, and a clock that `wait` advances without sleeping.
    #[derive(Default)]
    struct Pushed {
        inbox: Vec<String>,
        shown: Vec<String>,
        clock_ms: u64,
        settles: usize,
    }

    impl HeadlessApp for Pushed {
        fn render(&self, f: &mut Frame) {
            let text = format!("{} @{}", self.shown.join(","), self.clock_ms);
            f.render_widget(Paragraph::new(text), f.area());
        }
        fn handle_key(&mut self, key: KeyEvent) {
            // A key "sends a request"; its reply lands later, outside the key handler.
            if let KeyCode::Char(c) = key.code {
                self.inbox.push(format!("re:{c}"));
            }
        }
        fn settle(&mut self) {
            self.settles += 1;
            self.shown.append(&mut self.inbox);
        }
        fn wait(&mut self, duration: Duration) {
            self.clock_ms += u64::try_from(duration.as_millis()).unwrap();
            self.inbox.push("tick".into());
        }
    }

    fn drive_pushed(script: &[&str]) -> (String, Session<Pushed>) {
        let mut s = Session::new(
            Pushed::default(),
            DriverOpts {
                width: 30,
                height: 1,
                diff: false,
            },
        );
        let mut out: Vec<u8> = Vec::new();
        s.emit(&mut out).unwrap();
        for line in script {
            s.step(line, &mut out).unwrap();
        }
        (String::from_utf8(out).unwrap(), s)
    }

    #[test]
    fn every_frame_shows_the_settled_state() {
        let (out, s) = drive_pushed(&["key a", "snapshot"]);
        assert!(out.contains("\nre:a @0\n"), "{out}");
        assert_eq!(s.app().settles, 3, "once per frame");
    }

    #[test]
    fn wait_lets_time_pass_then_settles() {
        let (out, s) = drive_pushed(&["wait 1500"]);
        assert!(out.contains("\ntick @1500\n"), "{out}");
        assert_eq!(s.app().clock_ms, 1500);
        let (out, _) = drive_pushed(&["wait soon"]);
        assert!(out.contains("! wait takes milliseconds"), "{out}");
    }

    #[test]
    fn a_wide_glyph_reads_as_one_character() {
        struct Wide;
        impl HeadlessApp for Wide {
            fn render(&self, f: &mut Frame) {
                f.render_widget(Paragraph::new("東京 ok 🎵!"), f.area());
            }
            fn handle_key(&mut self, _k: KeyEvent) {}
        }
        let buf = render_to_buffer(&Wide, 20, 1);
        assert_eq!(SnapshotEncoder::new().encode(&buf), ["東京 ok 🎵!"]);
    }

    #[test]
    fn quit_action_stops_the_loop() {
        let mut s = session(false);
        let mut out: Vec<u8> = Vec::new();
        assert!(!s.step("quit", &mut out).unwrap());
    }

    #[test]
    fn should_quit_stops_the_loop() {
        let mut s = session(false);
        let mut out: Vec<u8> = Vec::new();
        // 'q' sets the app's quit flag; step returns false via should_quit()
        assert!(!s.step("key q", &mut out).unwrap());
    }
}
