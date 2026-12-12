//! Wire protocol shared by supervisor, workers and the TUI.
//!
//! Every message is one JSON frame with a uniform envelope:
//!
//! ```json
//! {"type": "SetConfig", "payload": {"config": {"version": 3, "settings": {"x": 7, "interval_secs": 2}}}}
//! ```
//!
//! (ROUTER sockets add the peer identity frame in front of it.)
//!
//! The config itself is a free-form JSON object (`settings`). To add a setting, add a
//! field to [`WorkerSettings`] (with a default); nothing else in the protocol changes.

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;

/// Workers connect their DEALER here (supervisor binds ROUTER).
pub const DEFAULT_WORKER_ENDPOINT: &str = "tcp://127.0.0.1:5555";
/// TUI connects its DEALER here to send commands (supervisor binds ROUTER).
pub const DEFAULT_UI_CMD_ENDPOINT: &str = "tcp://127.0.0.1:5556";
/// TUI subscribes here for state snapshots / results (supervisor binds PUB).
pub const DEFAULT_UI_STATUS_ENDPOINT: &str = "tcp://127.0.0.1:5557";
/// Ports reserved by the supervisor; workers refuse to use (or kill) them.
pub const RESERVED_PORTS: [u16; 3] = [5555, 5556, 5557];

/// The constant in `BASE * X`.
pub const BASE: i64 = 100;

pub const HEARTBEAT_INTERVAL_MS: u64 = 1000;
/// Worker is `Suspect` after this long without a heartbeat.
pub const SUSPECT_AFTER_MS: u64 = 3000;
/// Worker is `Dead` after this long without a heartbeat.
pub const DEAD_AFTER_MS: u64 = 6000;
/// Worker re-registers if it hears nothing from the supervisor for this long.
pub const SUPERVISOR_TIMEOUT_MS: u64 = 4000;
/// Default seconds between consistency checks.
pub const DEFAULT_CHECK_INTERVAL_SECS: u64 = 5;
/// How long the supervisor waits for `ConfigReport`s before judging a check.
pub const CHECK_REPLY_TIMEOUT_MS: u64 = 1000;

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

/// Versioned config envelope. `settings` is the JSON object that gets edited and pushed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// Monotonic version assigned by the supervisor.
    pub version: u64,
    pub settings: Value,
}

/// Typed view of `Config::settings`, used for defaults and validation.
///
/// Missing fields take their default; unknown fields are rejected so typos
/// (e.g. `"intervall_secs"`) don't silently do nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorkerSettings {
    /// X in `100 * X`.
    pub x: i64,
    /// N: seconds between computations.
    pub interval_secs: u64,
}

impl Default for WorkerSettings {
    fn default() -> Self {
        Self { x: 1, interval_secs: 2 }
    }
}

pub const MAX_ABS_X: i64 = 1_000_000_000;
pub const MAX_INTERVAL_SECS: u64 = 3600;

impl WorkerSettings {
    pub fn validate(&self) -> Result<(), String> {
        if self.x.unsigned_abs() > MAX_ABS_X as u64 {
            return Err(format!("x must be within ±{MAX_ABS_X}"));
        }
        if self.interval_secs == 0 || self.interval_secs > MAX_INTERVAL_SECS {
            return Err(format!("interval_secs must be 1..={MAX_INTERVAL_SECS}"));
        }
        Ok(())
    }

    /// Parse and validate a settings JSON object.
    pub fn from_json(v: &Value) -> Result<Self, String> {
        if !v.is_object() {
            return Err("settings must be a JSON object".into());
        }
        let s: Self = serde_json::from_value(v.clone()).map_err(|e| e.to_string())?;
        s.validate()?;
        Ok(s)
    }

    /// Canonical JSON form (all fields present, defaults filled in).
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).expect("settings always serialize")
    }
}

/// Validate a settings object and return it in canonical form.
pub fn normalize_settings(v: &Value) -> Result<Value, String> {
    WorkerSettings::from_json(v).map(|s| s.to_json())
}

/// RFC 7386 JSON merge patch: objects merge recursively, `null` deletes a key
/// (so it falls back to its default), anything else replaces.
pub fn merge_patch(target: &mut Value, patch: &Value) {
    match patch {
        Value::Object(p) => {
            if !target.is_object() {
                *target = Value::Object(Default::default());
            }
            let t = target.as_object_mut().unwrap();
            for (k, v) in p {
                if v.is_null() {
                    t.remove(k);
                } else {
                    merge_patch(t.entry(k.clone()).or_insert(Value::Null), v);
                }
            }
        }
        other => *target = other.clone(),
    }
}

// ---------------------------------------------------------------------------
// Worker <-> Supervisor (DEALER <-> ROUTER)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum WorkerToSup {
    /// Sign in. `data_endpoint` is where the worker's PUB socket publishes results.
    Hello { id: String, data_endpoint: String, pid: u32 },
    Heartbeat { id: String },
    ConfigAck { id: String, version: u64 },
    /// Worker could not apply this config (e.g. it's an older build); it keeps the previous one.
    ConfigRejected { id: String, version: u64, reason: String },
    /// Answer to `GetConfig`: the config the worker is actually running
    /// (`settings` re-serialized from what it parsed), or `None` if it has none yet.
    ConfigReport { id: String, check_id: u64, applied: Option<Config> },
    Bye { id: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum SupToWorker {
    /// Sign-in accepted; carries the current config.
    Welcome { config: Config },
    Rejected { reason: String },
    /// Hot-swapped config.
    SetConfig { config: Config },
    HeartbeatAck,
    /// Supervisor doesn't know this worker (e.g. supervisor restarted): sign in again.
    UnknownWorker,
    /// Consistency check: "what config are you running?" Answer with `ConfigReport`.
    GetConfig { check_id: u64 },
}

// ---------------------------------------------------------------------------
// Worker data stream (worker PUB on its own --port). Local tap only: the supervisor
// does not subscribe, so results are not sent over the network unless someone listens.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum WorkerData {
    Result(WorkResult),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkResult {
    pub worker_id: String,
    pub seq: u64,
    pub config_version: u64,
    pub x: i64,
    pub result: i64,
    /// Unix millis.
    pub ts_ms: i64,
}

// ---------------------------------------------------------------------------
// TUI <-> Supervisor
// ---------------------------------------------------------------------------

/// TUI command (DEALER -> ROUTER).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum UiCommand {
    /// Replace the settings object; missing fields fall back to defaults.
    SetConfig { settings: Value },
    /// RFC 7386 merge patch onto the current settings, e.g. `{"x": 9}`.
    PatchConfig { patch: Value },
    /// Remove workers in `Dead` state from the table.
    PurgeDead,
    /// Ask for every worker's reported settings and the latest consistency verdict.
    GetWorkerSettings,
    /// Start a consistency check right away instead of waiting for the next interval.
    CheckNow,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum UiReply {
    Ok { message: String },
    Err { message: String },
    WorkerSettings(ConsistencyReport),
}

/// Result of the latest completed consistency check.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsistencyReport {
    /// Id of the last completed check (0 = none yet).
    pub check_id: u64,
    pub checked_ms_ago: Option<u64>,
    /// What every worker should be running (supervisor's config when the check ran).
    pub expected: Option<Config>,
    /// `None` until a check has completed.
    pub consistent: Option<bool>,
    pub workers: Vec<WorkerSettingsReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerSettingsReport {
    pub id: String,
    pub health: Health,
    /// Config the worker reported in its last answer.
    pub applied: Option<Config>,
    pub reported_ms_ago: Option<u64>,
    pub status: Consistency,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "detail")]
pub enum Consistency {
    /// Not part of a completed check yet (e.g. joined after it started).
    Pending,
    Consistent,
    Mismatch(String),
    NoReply,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Health {
    Alive,
    Suspect,
    Dead,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerInfo {
    pub id: String,
    pub pid: u32,
    pub data_endpoint: String,
    pub health: Health,
    pub last_seen_ms_ago: u64,
    pub acked_version: u64,
    /// Set when the worker refused a config version.
    pub config_error: Option<String>,
}

/// Supervisor status broadcast (PUB -> TUI SUB).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum StatusMsg {
    Snapshot { config: Config, workers: Vec<WorkerInfo> },
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

pub fn encode<T: Serialize>(msg: &T) -> Vec<u8> {
    serde_json::to_vec(msg).expect("protocol messages always serialize")
}

pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> anyhow::Result<T> {
    Ok(serde_json::from_slice(bytes)?)
}

/// Send a JSON message on a DEALER/PUB-style socket (single frame).
pub fn send<T: Serialize>(sock: &zmq::Socket, msg: &T) -> zmq::Result<()> {
    sock.send(encode(msg), zmq::DONTWAIT)
}

/// Send a JSON message to a specific peer on a ROUTER socket.
pub fn send_to<T: Serialize>(sock: &zmq::Socket, identity: &[u8], msg: &T) -> zmq::Result<()> {
    sock.send_multipart([identity.to_vec(), encode(msg)], zmq::DONTWAIT)
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_fill_missing_fields() {
        assert_eq!(normalize_settings(&json!({"x": 5})).unwrap(), json!({"x": 5, "interval_secs": 2}));
        assert_eq!(normalize_settings(&json!({})).unwrap(), json!({"x": 1, "interval_secs": 2}));
    }

    #[test]
    fn rejects_bad_settings() {
        assert!(normalize_settings(&json!({"intervall_secs": 3})).is_err()); // typo
        assert!(normalize_settings(&json!({"interval_secs": 0})).is_err());
        assert!(normalize_settings(&json!({"x": "seven"})).is_err());
        assert!(normalize_settings(&json!([1, 2])).is_err());
    }

    #[test]
    fn merge_patch_semantics() {
        let mut s = json!({"x": 1, "interval_secs": 2});
        merge_patch(&mut s, &json!({"x": 9}));
        assert_eq!(s, json!({"x": 9, "interval_secs": 2}));
        merge_patch(&mut s, &json!({"interval_secs": null}));
        assert_eq!(s, json!({"x": 9}));
    }

    #[test]
    fn envelope_shape() {
        let v: Value = serde_json::from_slice(&encode(&UiCommand::PatchConfig { patch: json!({"x": 3}) })).unwrap();
        assert_eq!(v, json!({"type": "PatchConfig", "payload": {"patch": {"x": 3}}}));
        let v: Value = serde_json::from_slice(&encode(&SupToWorker::HeartbeatAck)).unwrap();
        assert_eq!(v, json!({"type": "HeartbeatAck"}));
    }
}
