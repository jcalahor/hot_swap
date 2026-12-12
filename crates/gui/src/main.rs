//! Tauri desktop UI for the supervisor: the same features as the TUI, in a window.
//!
//! A background thread owns the ZMQ sockets (DEALER for commands, SUB for snapshots) and
//! forwards the protocol's JSON messages to the web page as Tauri events:
//!   "status" -> StatusMsg (Snapshot every 500 ms)
//!   "reply"  -> UiReply   (Ok / Err / WorkerSettings)
//! The page calls the commands below (push_config, check_now, ...).

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;
use protocol::*;
use tauri::{Emitter, Manager, State};

#[derive(Parser)]
#[command(about = "hot_swap GUI (Tauri)")]
struct Args {
    #[arg(long, default_value = DEFAULT_UI_CMD_ENDPOINT)]
    cmd: String,
    #[arg(long, default_value = DEFAULT_UI_STATUS_ENDPOINT)]
    status: String,
}

/// How often the GUI asks the supervisor for each worker's reported settings.
const SETTINGS_POLL: Duration = Duration::from_secs(2);

struct Bridge {
    /// Commands for the ZMQ thread to send to the supervisor.
    tx: Mutex<Sender<UiCommand>>,
    /// When the last snapshot arrived (= supervisor is alive).
    last_snapshot: Arc<Mutex<Option<Instant>>>,
}

impl Bridge {
    fn connected(&self) -> bool {
        self.last_snapshot.lock().unwrap().is_some_and(|t| t.elapsed() < Duration::from_secs(2))
    }

    fn send(&self, cmd: UiCommand) -> Result<(), String> {
        if !self.connected() {
            return Err("not connected to the supervisor (is it running?)".into());
        }
        self.tx.lock().unwrap().send(cmd).map_err(|e| e.to_string())
    }
}

// ---- commands called from the page -------------------------------------------

#[tauri::command]
fn push_config(settings: serde_json::Value, bridge: State<Bridge>) -> Result<(), String> {
    bridge.send(UiCommand::SetConfig { settings })
}

#[tauri::command]
fn check_now(bridge: State<Bridge>) -> Result<(), String> {
    bridge.send(UiCommand::CheckNow)
}

#[tauri::command]
fn purge_dead(bridge: State<Bridge>) -> Result<(), String> {
    bridge.send(UiCommand::PurgeDead)
}

/// Built-in default settings (single source of truth: `WorkerSettings::default`).
#[tauri::command]
fn default_settings() -> serde_json::Value {
    WorkerSettings::default().to_json()
}

/// Lets the page write to this process's stdout (startup, errors).
#[tauri::command]
fn ui_log(message: String) {
    println!("[gui] page: {message}");
}

// ---- ZMQ thread ----------------------------------------------------------------

fn zmq_thread(
    app: tauri::AppHandle,
    args: Args,
    rx: Receiver<UiCommand>,
    last_snapshot: Arc<Mutex<Option<Instant>>>,
) -> zmq::Result<()> {
    let ctx = zmq::Context::new();
    let cmd = ctx.socket(zmq::DEALER)?;
    cmd.set_linger(0)?;
    cmd.connect(&args.cmd)?;
    let status = ctx.socket(zmq::SUB)?;
    status.set_linger(0)?;
    status.set_subscribe(b"")?;
    status.connect(&args.status)?;
    println!("[gui] connecting to supervisor: cmd {} | status {}", args.cmd, args.status);

    let mut next_poll = Instant::now();
    let mut was_connected = false;
    loop {
        {
            let mut items = [status.as_poll_item(zmq::POLLIN), cmd.as_poll_item(zmq::POLLIN)];
            zmq::poll(&mut items, 50)?;
        }
        while let Ok(bytes) = status.recv_bytes(zmq::DONTWAIT) {
            if let Ok(msg) = decode::<StatusMsg>(&bytes) {
                *last_snapshot.lock().unwrap() = Some(Instant::now());
                let _ = app.emit("status", msg);
            }
        }
        while let Ok(bytes) = cmd.recv_bytes(zmq::DONTWAIT) {
            if let Ok(reply) = decode::<UiReply>(&bytes) {
                let _ = app.emit("reply", reply);
            }
        }
        // Outgoing commands from the page.
        while let Ok(c) = rx.try_recv() {
            let _ = send(&cmd, &c);
        }

        let connected = last_snapshot.lock().unwrap().is_some_and(|t| t.elapsed() < Duration::from_secs(2));
        if connected != was_connected {
            println!("[gui] supervisor {}", if connected { "connected" } else { "lost" });
            let _ = app.emit("connection", connected);
            was_connected = connected;
        }
        if connected && Instant::now() >= next_poll {
            next_poll = Instant::now() + SETTINGS_POLL;
            let _ = send(&cmd, &UiCommand::GetWorkerSettings);
        }
    }
}

fn main() {
    let args = Args::parse();

    // WebKitGTK under WSLg / some GPU drivers shows a blank window with the DMA-BUF renderer.
    if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    }

    let (tx, rx) = channel();
    let last_snapshot = Arc::new(Mutex::new(None));
    let bridge = Bridge { tx: Mutex::new(tx), last_snapshot: last_snapshot.clone() };

    tauri::Builder::default()
        .manage(bridge)
        .setup(move |app| {
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                if let Err(e) = zmq_thread(handle.clone(), args, rx, last_snapshot) {
                    eprintln!("[gui] ZMQ thread stopped: {e}");
                    handle.exit(1);
                }
            });
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.set_title("hot_swap supervisor");
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![push_config, check_now, purge_dead, default_settings, ui_log])
        .run(tauri::generate_context!())
        .expect("error while running the hot_swap GUI");
}
