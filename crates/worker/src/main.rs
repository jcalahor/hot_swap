//! Worker: signs in with the supervisor, computes `100 * X` every N seconds,
//! prints the result and publishes it on its own PUB port.
//!
//!   cargo run -p worker -- --id w1 --port 6001

mod portkill;

use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Parser;
use protocol::*;

#[derive(Parser)]
#[command(about = "hot_swap worker")]
struct Args {
    /// Unique worker name.
    #[arg(long)]
    id: String,
    /// Port for this worker's result PUB socket. Whatever holds it is killed.
    #[arg(long)]
    port: u16,
    /// Supervisor worker endpoint.
    #[arg(long, default_value = DEFAULT_WORKER_ENDPOINT)]
    supervisor: String,
    /// Host the supervisor should use to reach this worker's PUB port.
    #[arg(long, default_value = "127.0.0.1")]
    advertise_host: String,
}

fn ts() -> String {
    chrono::Local::now().format("%H:%M:%S%.3f").to_string()
}

fn main() -> Result<()> {
    let args = Args::parse();
    let id = args.id.clone();
    let log = |m: &str| println!("{} [{id}] {m}", ts());

    if RESERVED_PORTS.contains(&args.port) {
        bail!("port {} is reserved for the supervisor", args.port);
    }
    portkill::ensure_port_free(args.port, log)?;

    let ctx = zmq::Context::new();

    let data = ctx.socket(zmq::PUB)?;
    data.set_linger(0)?;
    data.bind(&format!("tcp://*:{}", args.port))
        .with_context(|| format!("bind data port {}", args.port))?;
    let data_endpoint = format!("tcp://{}:{}", args.advertise_host, args.port);

    let ctrl = ctx.socket(zmq::DEALER)?;
    ctrl.set_linger(0)?;
    ctrl.connect(&args.supervisor)?;

    let hello = WorkerToSup::Hello { id: id.clone(), data_endpoint: data_endpoint.clone(), pid: std::process::id() };
    send(&ctrl, &hello)?;
    log(&format!("signing in with {} (data {data_endpoint})", args.supervisor));

    let hb_every = Duration::from_millis(HEARTBEAT_INTERVAL_MS);
    let hello_retry = Duration::from_secs(2);
    let sup_timeout = Duration::from_millis(SUPERVISOR_TIMEOUT_MS);

    // Applied config: raw JSON envelope + typed view of its settings.
    let mut current: Option<(Config, WorkerSettings)> = None;
    let mut registered = false;
    let mut last_heard = Instant::now();
    let mut next_hb = Instant::now() + hb_every;
    let mut next_hello = Instant::now() + hello_retry;
    let mut next_work: Option<Instant> = None;
    let mut seq: u64 = 0;

    loop {
        // ---- wait for a message or the next deadline ----------------------
        let now = Instant::now();
        let mut deadline = if registered { next_hb } else { next_hello };
        if let Some(w) = next_work {
            deadline = deadline.min(w);
        }
        let timeout = deadline.saturating_duration_since(now).as_millis() as i64;
        if ctrl.poll(zmq::POLLIN, timeout)? > 0 {
            while let Ok(bytes) = ctrl.recv_bytes(zmq::DONTWAIT) {
                last_heard = Instant::now();
                let msg = match decode::<SupToWorker>(&bytes) {
                    Ok(m) => m,
                    Err(e) => {
                        log(&format!("bad message from supervisor: {e}"));
                        continue;
                    }
                };
                match msg {
                    SupToWorker::Welcome { config: c } | SupToWorker::SetConfig { config: c } => {
                        if !registered {
                            registered = true;
                            next_hb = Instant::now() + hb_every;
                            log(&format!("signed in; config v{} {}", c.version, c.settings));
                        }
                        if current.as_ref().is_some_and(|(old, _)| old.version == c.version) {
                            // Re-push of what we already run (our ack was lost): ack again.
                            send(&ctrl, &WorkerToSup::ConfigAck { id: id.clone(), version: c.version })?;
                            continue;
                        }
                        match WorkerSettings::from_json(&c.settings) {
                            Ok(settings) => {
                                if let Some((old, _)) = &current {
                                    log(&format!(
                                        "hot swap v{} -> v{}: {} -> {}",
                                        old.version, c.version, old.settings, c.settings
                                    ));
                                }
                                send(&ctrl, &WorkerToSup::ConfigAck { id: id.clone(), version: c.version })?;
                                current = Some((c, settings));
                                next_work = Some(Instant::now()); // compute right away with new config
                            }
                            Err(reason) => {
                                log(&format!("cannot apply config v{}: {reason}; keeping previous", c.version));
                                send(
                                    &ctrl,
                                    &WorkerToSup::ConfigRejected { id: id.clone(), version: c.version, reason },
                                )?;
                            }
                        }
                    }
                    SupToWorker::HeartbeatAck => {}
                    SupToWorker::GetConfig { check_id } => {
                        // Report what we actually run: settings re-serialized from the parsed values.
                        let applied = current
                            .as_ref()
                            .map(|(c, s)| Config { version: c.version, settings: s.to_json() });
                        send(&ctrl, &WorkerToSup::ConfigReport { id: id.clone(), check_id, applied })?;
                    }
                    SupToWorker::UnknownWorker => {
                        log("supervisor does not know us; signing in again");
                        registered = false;
                        send(&ctrl, &hello)?;
                        next_hello = Instant::now() + hello_retry;
                    }
                    SupToWorker::Rejected { reason } => bail!("sign-in rejected: {reason}"),
                }
            }
        }

        // ---- timers --------------------------------------------------------
        let now = Instant::now();

        if registered && now.duration_since(last_heard) > sup_timeout {
            log("lost contact with supervisor; will keep working and retry sign-in");
            registered = false;
            next_hello = now;
        }
        if registered && now >= next_hb {
            send(&ctrl, &WorkerToSup::Heartbeat { id: id.clone() })?;
            next_hb = now + hb_every;
        }
        if !registered && now >= next_hello {
            send(&ctrl, &hello)?;
            next_hello = now + hello_retry;
        }
        if let (Some((c, s)), Some(w)) = (&current, next_work) {
            if now >= w {
                seq += 1;
                let result = BASE.checked_mul(s.x).unwrap_or(i64::MAX);
                println!("{} [{id}] #{seq} (cfg v{}): {BASE} * {} = {result}", ts(), c.version, s.x);
                let _ = send(
                    &data,
                    &WorkerData::Result(WorkResult {
                        worker_id: id.clone(),
                        seq,
                        config_version: c.version,
                        x: s.x,
                        result,
                        ts_ms: now_ms(),
                    }),
                );
                next_work = Some(w.max(now - Duration::from_millis(50)) + Duration::from_secs(s.interval_secs));
            }
        }
    }
}
