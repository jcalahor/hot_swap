//! Ratatui front-end for the supervisor.
//!
//! The config panel is always an editor: just type into the JSON.
//!   Ctrl+S push · Esc revert · Ctrl+R defaults · Ctrl+K check now · Ctrl+P purge dead · Ctrl+Q quit
//!
//! The bottom panel asks the supervisor (GetWorkerSettings, every 2 s) for the settings
//! each worker reported in the last consistency check.

use std::time::{Duration, Instant};

use anyhow::Result;
use clap::Parser;
use protocol::*;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table};
use ratatui::{DefaultTerminal, Frame};
use ratatui_textarea::TextArea;
use serde_json::Value;

#[derive(Parser)]
#[command(about = "hot_swap TUI")]
struct Args {
    #[arg(long, default_value = DEFAULT_UI_CMD_ENDPOINT)]
    cmd: String,
    #[arg(long, default_value = DEFAULT_UI_STATUS_ENDPOINT)]
    status: String,
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string())
}

/// Always-on JSON editor for the settings object.
struct Editor {
    textarea: TextArea<'static>,
    /// Text the editor was last loaded with (to tell whether the user changed it).
    base_text: String,
    /// Config version that text came from (`None` = built-in defaults, no supervisor yet).
    base_version: Option<u64>,
    /// A push is in flight: reload from the supervisor's config when the reply/new version arrives.
    awaiting: bool,
}

impl Editor {
    fn new() -> Self {
        let mut ed = Self { textarea: TextArea::default(), base_text: String::new(), base_version: None, awaiting: false };
        ed.load(&WorkerSettings::default().to_json(), None);
        ed
    }

    fn load(&mut self, settings: &Value, version: Option<u64>) {
        let text = pretty(settings);
        let mut textarea = TextArea::new(text.lines().map(String::from).collect());
        textarea.set_cursor_line_style(Style::new());
        textarea.set_line_number_style(Style::new().dark_gray());
        self.textarea = textarea;
        self.base_text = text;
        self.base_version = version;
        self.awaiting = false;
    }

    fn text(&self) -> String {
        self.textarea.lines().join("\n")
    }

    fn dirty(&self) -> bool {
        self.text() != self.base_text
    }

    /// Follow the live config unless the user has unpushed edits.
    fn sync(&mut self, config: &Config) {
        if self.base_version != Some(config.version) && (self.awaiting || !self.dirty()) {
            self.load(&config.settings, Some(config.version));
        }
    }
}

struct App {
    cmd_sock: zmq::Socket,
    status_sock: zmq::Socket,
    config: Option<Config>,
    workers: Vec<WorkerInfo>,
    last_snapshot: Option<Instant>,
    editor: Editor,
    status_line: Line<'static>,
    /// Latest answer to GetWorkerSettings, and when it arrived.
    consistency: Option<(ConsistencyReport, Instant)>,
    next_settings_poll: Instant,
    quit: bool,
}

const SETTINGS_POLL: Duration = Duration::from_secs(2);

impl App {
    fn connected(&self) -> bool {
        self.last_snapshot.is_some_and(|t| t.elapsed() < Duration::from_secs(2))
    }

    fn drain_sockets(&mut self) {
        while let Ok(bytes) = self.status_sock.recv_bytes(zmq::DONTWAIT) {
            match decode::<StatusMsg>(&bytes) {
                Ok(StatusMsg::Snapshot { config, workers }) => {
                    self.editor.sync(&config);
                    self.config = Some(config);
                    self.workers = workers;
                    self.last_snapshot = Some(Instant::now());
                }
                Err(e) => self.status_line = Line::from(format!("bad status msg: {e}")).red(),
            }
        }
        while let Ok(bytes) = self.cmd_sock.recv_bytes(zmq::DONTWAIT) {
            match decode::<UiReply>(&bytes) {
                Ok(UiReply::Ok { message }) => {
                    // A real change arrives as a new version in the next snapshot (sync reloads then).
                    // "unchanged" brings no new version, so reload now to show the canonical JSON.
                    if self.editor.awaiting && message == "config unchanged" {
                        if let Some(c) = &self.config {
                            self.editor.load(&c.settings, Some(c.version));
                        }
                    }
                    self.status_line = Line::from(format!("✔ {message}")).green();
                }
                Ok(UiReply::Err { message }) => {
                    self.editor.awaiting = false; // keep the user's text so they can fix it
                    self.status_line = Line::from(format!("✘ supervisor rejected: {message}")).red();
                }
                Ok(UiReply::WorkerSettings(report)) => self.consistency = Some((report, Instant::now())),
                Err(e) => self.status_line = Line::from(format!("bad reply: {e}")).red(),
            }
        }
    }

    /// Ask the supervisor for each worker's reported settings (quietly, on a timer).
    fn poll_worker_settings(&mut self) {
        if Instant::now() >= self.next_settings_poll {
            self.next_settings_poll = Instant::now() + SETTINGS_POLL;
            if self.connected() {
                let _ = send(&self.cmd_sock, &UiCommand::GetWorkerSettings);
            }
        }
    }

    fn send_cmd(&mut self, cmd: UiCommand) -> bool {
        if !self.connected() {
            self.status_line = Line::from("✘ not connected to the supervisor (is it running?)").red();
            return false;
        }
        match send(&self.cmd_sock, &cmd) {
            Ok(()) => {
                self.status_line = Line::from("… sent, waiting for supervisor").gray();
                true
            }
            Err(e) => {
                self.status_line = Line::from(format!("send failed: {e}")).red();
                false
            }
        }
    }

    fn push_config(&mut self) {
        match serde_json::from_str::<Value>(&self.editor.text()) {
            Ok(settings) => {
                if self.send_cmd(UiCommand::SetConfig { settings }) {
                    self.editor.awaiting = true;
                }
            }
            Err(e) => self.status_line = Line::from(format!("✘ invalid JSON: {e}")).red(),
        }
    }

    fn on_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('q') | KeyCode::Char('c') if ctrl => self.quit = true,
            KeyCode::Char('s') if ctrl => self.push_config(),
            KeyCode::F(5) => self.push_config(),
            KeyCode::Char('k') if ctrl => {
                if self.send_cmd(UiCommand::CheckNow) {
                    // Fetch the verdict once the workers have had time to answer.
                    self.next_settings_poll = Instant::now() + Duration::from_millis(1500);
                }
            }
            KeyCode::Char('p') if ctrl => {
                self.send_cmd(UiCommand::PurgeDead);
            }
            KeyCode::Char('r') if ctrl => {
                self.editor.load(&WorkerSettings::default().to_json(), self.editor.base_version);
                self.editor.base_text.clear(); // counts as an unpushed edit
                self.status_line = Line::from("editor reset to defaults (Ctrl+S to push)").gray();
            }
            KeyCode::Esc => {
                match &self.config {
                    Some(c) => self.editor.load(&c.settings, Some(c.version)),
                    None => self.editor.load(&WorkerSettings::default().to_json(), None),
                }
                self.status_line = Line::from("edits reverted").gray();
            }
            _ => {
                self.editor.textarea.input(k);
            }
        }
    }

    fn draw(&mut self, f: &mut Frame) {
        // Editor height follows its content (borders + lines), within limits.
        let editor_h = (self.editor.textarea.lines().len() as u16 + 2).clamp(6, 16);
        let [header, config_area, status, table_area, settings_area, help] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Length(editor_h),
            Constraint::Length(3),
            Constraint::Fill(1),
            Constraint::Fill(1),
            Constraint::Length(1),
        ])
        .areas(f.area());

        // ---- header ---------------------------------------------------------
        let conn = if self.connected() {
            Span::styled(" CONNECTED ", Style::new().black().on_green())
        } else {
            Span::styled(" NO SUPERVISOR ", Style::new().white().on_red())
        };
        let summary = match &self.config {
            Some(c) => format!("  config v{}   {}", c.version, c.settings),
            None => "  waiting for supervisor… (start it with: cargo run -p supervisor)".into(),
        };
        f.render_widget(
            Paragraph::new(Line::from(vec![conn, Span::raw(summary)]))
                .block(Block::bordered().title(" hot_swap supervisor ")),
            header,
        );

        // ---- workers table --------------------------------------------------
        let current = self.config.as_ref().map(|c| c.version).unwrap_or(0);
        let rows = self.workers.iter().map(|w| {
            let (htxt, hcol) = match w.health {
                Health::Alive => ("ALIVE", Color::Green),
                Health::Suspect => ("SUSPECT", Color::Yellow),
                Health::Dead => ("DEAD", Color::Red),
            };
            let (cfg_txt, cfg_style) = match &w.config_error {
                Some(err) => (format!("v{} ✘ rejected {err}", w.acked_version), Style::new().red()),
                None if w.acked_version == current => (format!("v{} ✔", w.acked_version), Style::new().green()),
                None => (format!("v{} (updating…)", w.acked_version), Style::new().yellow()),
            };
            Row::new(vec![
                Cell::from(w.id.clone()).bold(),
                Cell::from(htxt).style(Style::new().fg(hcol)),
                Cell::from(w.pid.to_string()),
                Cell::from(w.data_endpoint.clone()),
                Cell::from(format!("{:.1}s", w.last_seen_ms_ago as f64 / 1000.0)),
                Cell::from(cfg_txt).style(cfg_style),
            ])
        });
        let t = Table::new(
            rows,
            [
                Constraint::Length(12),
                Constraint::Length(8),
                Constraint::Length(9),
                Constraint::Length(23),
                Constraint::Length(8),
                Constraint::Min(10),
            ],
        )
        .header(
            Row::new(["WORKER", "HEALTH", "PID", "ENDPOINT", "LAST HB", "CONFIG"])
                .style(Style::new().add_modifier(Modifier::BOLD).underlined()),
        )
        .block(Block::bordered().title(format!(" workers ({}) ", self.workers.len())));
        f.render_widget(t, table_area);

        // ---- config editor (always editable) -----------------------------------
        let ed = &mut self.editor;
        let source = match ed.base_version {
            Some(v) => format!("v{v}"),
            None => "defaults".into(),
        };
        let (title, color) = match serde_json::from_str::<Value>(&ed.text()) {
            Err(e) => (format!(" ✘ invalid JSON: line {} col {} ", e.line(), e.column()), Color::Red),
            Ok(_) if ed.awaiting => (" … pushing ".to_string(), Color::Cyan),
            Ok(_) if ed.dirty() => (format!(" ● modified from {source}: Ctrl+S push "), Color::Yellow),
            Ok(_) => (format!(" config JSON {source}: type to edit "), Color::Green),
        };
        let mut block = Block::bordered().title(title).border_style(Style::new().fg(color));
        if ed.dirty() && ed.base_version.is_some() && ed.base_version != Some(current) {
            block = block.title_bottom(Line::from(format!(" ⚠ config is now v{current} (Esc to load it) ")).yellow());
        }
        ed.textarea.set_block(block);
        f.render_widget(&ed.textarea, config_area);

        self.draw_worker_settings(f, settings_area);

        // ---- status / help ----------------------------------------------
        f.render_widget(
            Paragraph::new(self.status_line.clone()).block(Block::bordered().title(" status ")),
            status,
        );
        f.render_widget(
            Paragraph::new(
                " type to edit JSON   Ctrl+S/F5 push   Esc revert   Ctrl+R defaults   Ctrl+K check now   Ctrl+P purge dead   Ctrl+Q quit",
            )
            .style(Style::new().dark_gray()),
            help,
        );
    }
}

impl App {
    /// Third panel: settings each worker reported in the last consistency check.
    fn draw_worker_settings(&self, f: &mut Frame, area: ratatui::layout::Rect) {
        let Some((r, _)) = &self.consistency else {
            f.render_widget(
                Paragraph::new("waiting for the supervisor's first answer…")
                    .gray()
                    .block(Block::bordered().title(" worker settings (consistency check) ")),
                area,
            );
            return;
        };
        let ago = r.checked_ms_ago.map(|ms| format!("{:.1}s ago", ms as f64 / 1000.0)).unwrap_or_default();
        let expected = r
            .expected
            .as_ref()
            .map(|c| format!("expected v{} {}", c.version, c.settings))
            .unwrap_or_default();
        let (title, color) = match r.consistent {
            None => (" worker settings: no check completed yet ".to_string(), Color::Gray),
            Some(true) => (format!(" worker settings: ✔ ALL CONSISTENT  check #{} {ago}  {expected} ", r.check_id), Color::Green),
            Some(false) => (format!(" worker settings: ✘ INCONSISTENT  check #{} {ago}  {expected} ", r.check_id), Color::Red),
        };
        let rows = r.workers.iter().map(|w| {
            let (version, settings) = match &w.applied {
                Some(c) => (format!("v{}", c.version), c.settings.to_string()),
                None => ("-".into(), "-".into()),
            };
            let (check, style) = match &w.status {
                Consistency::Consistent => ("✔ consistent".to_string(), Style::new().green()),
                Consistency::Mismatch(d) => (format!("✘ mismatch: {d}"), Style::new().red()),
                Consistency::NoReply => ("✘ no reply".to_string(), Style::new().red()),
                Consistency::Pending => ("… pending".to_string(), Style::new().gray()),
            };
            let reported = w
                .reported_ms_ago
                .map(|ms| format!("{:.1}s", ms as f64 / 1000.0))
                .unwrap_or_else(|| "-".into());
            Row::new(vec![
                Cell::from(w.id.clone()).bold(),
                Cell::from(version),
                Cell::from(settings),
                Cell::from(reported),
                Cell::from(check).style(style),
            ])
        });
        let t = Table::new(
            rows,
            [
                Constraint::Length(12),
                Constraint::Length(8),
                Constraint::Length(34),
                Constraint::Length(9),
                Constraint::Min(14),
            ],
        )
        .header(
            Row::new(["WORKER", "VERSION", "REPORTED SETTINGS", "REPORTED", "CHECK"])
                .style(Style::new().add_modifier(Modifier::BOLD).underlined()),
        )
        .block(Block::bordered().title(title).border_style(Style::new().fg(color)));
        f.render_widget(t, area);
    }
}

fn run(terminal: &mut DefaultTerminal, mut app: App) -> Result<()> {
    while !app.quit {
        app.drain_sockets();
        app.poll_worker_settings();
        terminal.draw(|f| app.draw(f))?;
        if event::poll(Duration::from_millis(100))? {
            if let Event::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Press {
                    app.on_key(k);
                }
            }
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let args = Args::parse();
    let ctx = zmq::Context::new();

    let cmd_sock = ctx.socket(zmq::DEALER)?;
    cmd_sock.set_linger(0)?;
    cmd_sock.connect(&args.cmd)?;

    let status_sock = ctx.socket(zmq::SUB)?;
    status_sock.set_linger(0)?;
    status_sock.set_subscribe(b"")?;
    status_sock.connect(&args.status)?;

    let app = App {
        cmd_sock,
        status_sock,
        config: None,
        workers: Vec::new(),
        last_snapshot: None,
        editor: Editor::new(),
        status_line: Line::from("ready: type into the config JSON, Ctrl+S to push").gray(),
        consistency: None,
        next_settings_poll: Instant::now(),
        quit: false,
    };

    let mut terminal = ratatui::init();
    let res = run(&mut terminal, app);
    ratatui::restore();
    res
}
