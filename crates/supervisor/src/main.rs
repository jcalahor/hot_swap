//! Supervisor: worker registry, health monitoring, config validation & push,
//! and a periodic consistency check (asks every worker for its running config).
//!
//! Sockets:
//!   ROUTER  workers   (bind)  sign-in, heartbeats, config push/ack
//!   ROUTER  ui_cmd    (bind)  commands from the TUI
//!   PUB     ui_status (bind)  state snapshots for the TUI

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;
use protocol::*;

#[derive(Parser)]
#[command(about = "hot_swap supervisor")]
struct Args {
    #[arg(long, default_value = "tcp://*:5555")]
    worker_bind: String,
    #[arg(long, default_value = "tcp://*:5556")]
    ui_cmd_bind: String,
    #[arg(long, default_value = "tcp://*:5557")]
    ui_status_bind: String,
    /// JSON file with the initial settings (missing fields use built-in defaults).
    #[arg(long)]
    config: Option<std::path::PathBuf>,
    /// Seconds between consistency checks.
    #[arg(long, default_value_t = DEFAULT_CHECK_INTERVAL_SECS)]
    check_interval: u64,
}

struct Worker {
    identity: Vec<u8>,
    pid: u32,
    data_endpoint: String,
    last_seen: Instant,
    acked_version: u64,
    /// Version the worker refused, with its reason (not re-pushed).
    rejected: Option<(u64, String)>,
    /// Last `ConfigReport`: (check id, config it runs, when).
    report: Option<(u64, Option<Config>, Instant)>,
    /// Verdict of the last completed check for this worker.
    consistency: Consistency,
}

impl Worker {
    fn health(&self) -> Health {
        let age = self.last_seen.elapsed().as_millis() as u64;
        if age >= DEAD_AFTER_MS {
            Health::Dead
        } else if age >= SUSPECT_AFTER_MS {
            Health::Suspect
        } else {
            Health::Alive
        }
    }
}

/// A consistency check in flight.
struct CheckRound {
    id: u64,
    started: Instant,
    expected: Config,
    /// Workers asked in this round.
    members: BTreeSet<String>,
}

struct CheckState {
    every: Duration,
    next_at: Instant,
    next_id: u64,
    round: Option<CheckRound>,
    /// Last completed check: (id, when, expected config, consistent?).
    last: Option<(u64, Instant, Config, bool)>,
}

struct Supervisor {
    config: Config,
    workers: BTreeMap<String, Worker>,
    check: CheckState,
    workers_sock: zmq::Socket,
    ui_cmd_sock: zmq::Socket,
    ui_status_sock: zmq::Socket,
}

fn log(msg: &str) {
    println!("{} [supervisor] {msg}", chrono::Local::now().format("%H:%M:%S%.3f"));
}

fn log_error(msg: &str) {
    eprintln!("{} [supervisor] ERROR {msg}", chrono::Local::now().format("%H:%M:%S%.3f"));
}

impl Supervisor {
    // ---- worker channel ---------------------------------------------------

    fn on_worker_msg(&mut self, identity: Vec<u8>, msg: WorkerToSup) {
        match msg {
            WorkerToSup::Hello { id, data_endpoint, pid } => self.on_hello(identity, id, data_endpoint, pid),
            WorkerToSup::Heartbeat { id } => match self.workers.get_mut(&id) {
                Some(w) if w.identity == identity => {
                    let was_dead = w.health() == Health::Dead;
                    w.last_seen = Instant::now();
                    let _ = send_to(&self.workers_sock, &identity, &SupToWorker::HeartbeatAck);
                    if was_dead {
                        log(&format!("worker '{id}' is back"));
                    }
                }
                _ => {
                    let _ = send_to(&self.workers_sock, &identity, &SupToWorker::UnknownWorker);
                }
            },
            WorkerToSup::ConfigAck { id, version } => {
                if let Some(w) = self.workers.get_mut(&id) {
                    if w.identity == identity {
                        w.acked_version = version;
                        w.last_seen = Instant::now();
                        log(&format!("worker '{id}' acked config v{version}"));
                    }
                }
            }
            WorkerToSup::ConfigRejected { id, version, reason } => {
                if let Some(w) = self.workers.get_mut(&id) {
                    if w.identity == identity {
                        w.rejected = Some((version, reason.clone()));
                        w.last_seen = Instant::now();
                        log(&format!("worker '{id}' REJECTED config v{version}: {reason}"));
                    }
                }
            }
            WorkerToSup::ConfigReport { id, check_id, applied } => {
                if let Some(w) = self.workers.get_mut(&id) {
                    if w.identity == identity {
                        w.report = Some((check_id, applied, Instant::now()));
                        w.last_seen = Instant::now();
                    }
                }
                // Judge early once everyone in the round has answered.
                if let Some(round) = &self.check.round {
                    let all_in = round.members.iter().all(|m| {
                        self.workers
                            .get(m)
                            .is_none_or(|w| w.report.as_ref().is_some_and(|(c, _, _)| *c == round.id))
                    });
                    if all_in {
                        self.finish_check();
                    }
                }
            }
            WorkerToSup::Bye { id } => {
                if let Some(w) = self.workers.get(&id) {
                    if w.identity == identity {
                        self.workers.remove(&id);
                        log(&format!("worker '{id}' signed out"));
                    }
                }
            }
        }
    }

    fn on_hello(&mut self, identity: Vec<u8>, id: String, data_endpoint: String, pid: u32) {
        if id.is_empty() {
            let _ = send_to(&self.workers_sock, &identity, &SupToWorker::Rejected { reason: "empty id".into() });
            return;
        }
        // Reject a duplicate id while the existing owner is still healthy, unless the
        // newcomer took over the same data port (the worker kills whoever held it).
        if let Some(existing) = self.workers.get(&id) {
            if existing.identity != identity
                && existing.health() == Health::Alive
                && existing.data_endpoint != data_endpoint
            {
                let reason = format!("id '{id}' already in use by live pid {}", existing.pid);
                log(&format!("rejected sign-in: {reason}"));
                let _ = send_to(&self.workers_sock, &identity, &SupToWorker::Rejected { reason });
                return;
            }
        }

        let reregister = self.workers.contains_key(&id);
        self.workers.insert(
            id.clone(),
            Worker {
                identity: identity.clone(),
                pid,
                data_endpoint: data_endpoint.clone(),
                last_seen: Instant::now(),
                acked_version: 0,
                rejected: None,
                report: None,
                consistency: Consistency::Pending,
            },
        );
        let _ = send_to(&self.workers_sock, &identity, &SupToWorker::Welcome { config: self.config.clone() });
        log(&format!(
            "worker '{id}' {} (pid {pid}, data {data_endpoint})",
            if reregister { "re-registered" } else { "signed in" }
        ));
    }

    // ---- UI channel -------------------------------------------------------

    fn on_ui_cmd(&mut self, cmd: UiCommand) -> UiReply {
        match cmd {
            UiCommand::SetConfig { settings } => self.apply_settings(settings),
            UiCommand::PatchConfig { patch } => {
                let mut settings = self.config.settings.clone();
                merge_patch(&mut settings, &patch);
                self.apply_settings(settings)
            }
            UiCommand::GetWorkerSettings => UiReply::WorkerSettings(self.consistency_report()),
            UiCommand::CheckNow => match self.start_check() {
                Some(id) => UiReply::Ok { message: format!("consistency check #{id} started") },
                None => UiReply::Err { message: "a check is already running or no live workers".into() },
            },
            UiCommand::PurgeDead => {
                let dead: Vec<String> = self
                    .workers
                    .iter()
                    .filter(|(_, w)| w.health() == Health::Dead)
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in &dead {
                    self.workers.remove(id);
                }
                let msg = format!("purged {} dead worker(s)", dead.len());
                log(&msg);
                UiReply::Ok { message: msg }
            }
        }
    }

    /// Validate, normalize, version and push a new settings object.
    fn apply_settings(&mut self, settings: serde_json::Value) -> UiReply {
        let settings = match normalize_settings(&settings) {
            Ok(s) => s,
            Err(e) => {
                log(&format!("rejected config: {e}"));
                return UiReply::Err { message: e };
            }
        };
        if settings == self.config.settings {
            return UiReply::Ok { message: "config unchanged".into() };
        }
        self.config = Config { version: self.config.version + 1, settings };
        log(&format!(
            "config v{} accepted: {}  -> pushing to {} worker(s)",
            self.config.version,
            self.config.settings,
            self.workers.len()
        ));
        self.push_config_to_stale();
        UiReply::Ok { message: format!("config v{} pushed", self.config.version) }
    }

    // ---- consistency check ------------------------------------------------

    /// Ask every non-dead worker for its running config. Returns the check id.
    fn start_check(&mut self) -> Option<u64> {
        if self.check.round.is_some() {
            return None;
        }
        let members: BTreeSet<String> = self
            .workers
            .iter()
            .filter(|(_, w)| w.health() != Health::Dead)
            .map(|(id, _)| id.clone())
            .collect();
        self.check.next_at = Instant::now() + self.check.every;
        if members.is_empty() {
            return None;
        }
        let id = self.check.next_id;
        self.check.next_id += 1;
        for m in &members {
            let w = &self.workers[m];
            let _ = send_to(&self.workers_sock, &w.identity, &SupToWorker::GetConfig { check_id: id });
        }
        self.check.round = Some(CheckRound { id, started: Instant::now(), expected: self.config.clone(), members });
        Some(id)
    }

    /// Judge the round in flight: every worker must run exactly the supervisor's config.
    fn finish_check(&mut self) {
        let Some(round) = self.check.round.take() else { return };
        if self.config != round.expected {
            // A push happened mid-check, answers may straddle versions: try again shortly.
            log(&format!("consistency check #{} inconclusive (config changed during check), retrying", round.id));
            self.check.next_at = Instant::now() + Duration::from_secs(1);
            return;
        }
        let exp = &round.expected;
        let mut errors = Vec::new();
        // settings JSON -> workers running it, to show disagreement between workers.
        let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();

        for id in &round.members {
            let Some(w) = self.workers.get_mut(id) else { continue };
            w.consistency = match &w.report {
                Some((cid, applied, _)) if *cid == round.id => match applied {
                    None => Consistency::Mismatch("no config applied".into()),
                    Some(c) => {
                        groups.entry(format!("v{} {}", c.version, c.settings)).or_default().push(id.clone());
                        if c.settings != exp.settings {
                            Consistency::Mismatch(format!("runs v{} {}", c.version, c.settings))
                        } else if c.version != exp.version {
                            Consistency::Mismatch(format!("same settings but version v{}", c.version))
                        } else {
                            Consistency::Consistent
                        }
                    }
                },
                _ => Consistency::NoReply,
            };
            match &w.consistency {
                Consistency::Mismatch(d) => errors.push(format!("worker '{id}' {d}")),
                Consistency::NoReply => errors.push(format!("worker '{id}' did not answer")),
                _ => {}
            }
        }

        let ok = errors.is_empty();
        if ok {
            // Only report OK when it changes, to keep the log quiet.
            if self.check.last.as_ref().is_none_or(|(_, _, _, was_ok)| !was_ok) {
                log(&format!(
                    "consistency check #{} OK: all {} worker(s) run v{} {}",
                    round.id,
                    round.members.len(),
                    exp.version,
                    exp.settings
                ));
            }
        } else {
            log_error(&format!(
                "consistency check #{} FAILED: expected v{} {}",
                round.id, exp.version, exp.settings
            ));
            for e in &errors {
                log_error(&format!("  {e}"));
            }
            if groups.len() > 1 {
                for (cfg, ids) in &groups {
                    log_error(&format!("  {cfg} <- [{}]", ids.join(", ")));
                }
            }
        }
        self.check.last = Some((round.id, Instant::now(), round.expected, ok));
    }

    fn consistency_report(&self) -> ConsistencyReport {
        let last = self.check.last.as_ref();
        ConsistencyReport {
            check_id: last.map(|l| l.0).unwrap_or(0),
            checked_ms_ago: last.map(|l| l.1.elapsed().as_millis() as u64),
            expected: last.map(|l| l.2.clone()),
            consistent: last.map(|l| l.3),
            workers: self
                .workers
                .iter()
                .map(|(id, w)| WorkerSettingsReport {
                    id: id.clone(),
                    health: w.health(),
                    applied: w.report.as_ref().and_then(|r| r.1.clone()),
                    reported_ms_ago: w.report.as_ref().map(|r| r.2.elapsed().as_millis() as u64),
                    status: w.consistency.clone(),
                })
                .collect(),
        }
    }

    // ---- periodic ---------------------------------------------------------

    /// (Re)send the current config to every non-dead worker that hasn't acked it.
    /// Called on config change and on every tick, so delivery is retried until acked.
    fn push_config_to_stale(&self) {
        for w in self.workers.values() {
            let refused = w.rejected.as_ref().is_some_and(|(v, _)| *v == self.config.version);
            if w.acked_version != self.config.version && !refused && w.health() != Health::Dead {
                let _ = send_to(&self.workers_sock, &w.identity, &SupToWorker::SetConfig { config: self.config.clone() });
            }
        }
    }

    fn snapshot(&self) -> StatusMsg {
        StatusMsg::Snapshot {
            config: self.config.clone(),
            workers: self
                .workers
                .iter()
                .map(|(id, w)| WorkerInfo {
                    id: id.clone(),
                    pid: w.pid,
                    data_endpoint: w.data_endpoint.clone(),
                    health: w.health(),
                    last_seen_ms_ago: w.last_seen.elapsed().as_millis() as u64,
                    acked_version: w.acked_version,
                    config_error: w
                        .rejected
                        .as_ref()
                        .filter(|(v, _)| *v == self.config.version)
                        .map(|(v, r)| format!("v{v}: {r}")),
                })
                .collect(),
        }
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let initial = match &args.config {
        Some(path) => {
            let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
            serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?
        }
        None => WorkerSettings::default().to_json(),
    };
    let settings = normalize_settings(&initial).map_err(anyhow::Error::msg).context("invalid initial config")?;
    let config = Config { version: 1, settings };

    let ctx = zmq::Context::new();
    let workers_sock = ctx.socket(zmq::ROUTER)?;
    workers_sock.set_linger(0)?;
    workers_sock.bind(&args.worker_bind).with_context(|| format!("bind {}", args.worker_bind))?;

    let ui_cmd_sock = ctx.socket(zmq::ROUTER)?;
    ui_cmd_sock.set_linger(0)?;
    ui_cmd_sock.bind(&args.ui_cmd_bind).with_context(|| format!("bind {}", args.ui_cmd_bind))?;

    let ui_status_sock = ctx.socket(zmq::PUB)?;
    ui_status_sock.set_linger(0)?;
    ui_status_sock.bind(&args.ui_status_bind).with_context(|| format!("bind {}", args.ui_status_bind))?;

    let check_every = Duration::from_secs(args.check_interval.max(1));
    let mut sup = Supervisor {
        config,
        workers: BTreeMap::new(),
        check: CheckState {
            every: check_every,
            next_at: Instant::now() + check_every,
            next_id: 1,
            round: None,
            last: None,
        },
        workers_sock,
        ui_cmd_sock,
        ui_status_sock,
    };
    log(&format!(
        "listening: workers {} | ui cmd {} | ui status {} | config v1 {}",
        args.worker_bind, args.ui_cmd_bind, args.ui_status_bind, sup.config.settings
    ));

    let tick = Duration::from_millis(500);
    let mut next_tick = Instant::now() + tick;
    let mut last_health: BTreeMap<String, Health> = BTreeMap::new();

    loop {
        let timeout = next_tick.saturating_duration_since(Instant::now()).as_millis() as i64;
        let (w_ready, u_ready) = {
            let mut items = [sup.workers_sock.as_poll_item(zmq::POLLIN), sup.ui_cmd_sock.as_poll_item(zmq::POLLIN)];
            zmq::poll(&mut items, timeout)?;
            (items[0].is_readable(), items[1].is_readable())
        };

        if w_ready {
            while let Ok(frames) = sup.workers_sock.recv_multipart(zmq::DONTWAIT) {
                if frames.len() != 2 {
                    continue;
                }
                match decode::<WorkerToSup>(&frames[1]) {
                    Ok(msg) => sup.on_worker_msg(frames[0].clone(), msg),
                    Err(e) => log(&format!("bad worker message: {e}")),
                }
            }
        }
        if u_ready {
            while let Ok(frames) = sup.ui_cmd_sock.recv_multipart(zmq::DONTWAIT) {
                if frames.len() != 2 {
                    continue;
                }
                let reply = match decode::<UiCommand>(&frames[1]) {
                    Ok(cmd) => sup.on_ui_cmd(cmd),
                    Err(e) => UiReply::Err { message: format!("bad command: {e}") },
                };
                let _ = send_to(&sup.ui_cmd_sock, &frames[0], &reply);
            }
        }

        if Instant::now() >= next_tick {
            next_tick += tick;
            // Report health transitions.
            for (id, w) in &sup.workers {
                let h = w.health();
                if last_health.insert(id.clone(), h) != Some(h) && h != Health::Alive {
                    log(&format!("worker '{id}' is {h:?}"));
                }
            }
            last_health.retain(|id, _| sup.workers.contains_key(id));
            sup.push_config_to_stale();
            // Consistency check: judge the round on timeout, start the next on schedule.
            let timed_out = sup
                .check
                .round
                .as_ref()
                .is_some_and(|r| r.started.elapsed() >= Duration::from_millis(CHECK_REPLY_TIMEOUT_MS));
            if timed_out {
                sup.finish_check();
            }
            if sup.check.round.is_none() && Instant::now() >= sup.check.next_at {
                sup.start_check();
            }
            let _ = send(&sup.ui_status_sock, &sup.snapshot());
        }
    }
}
