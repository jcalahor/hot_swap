# hot_swap

A supervisor, a set of workers and a terminal UI talking over ZeroMQ, written in Rust.

- **Workers** compute `100 * X` every N seconds and print the result in their own terminal.
- **The supervisor** signs workers in, checks their health, validates config changes, pushes them to
  every worker, and regularly checks that all workers run the same config.
- **The TUI** (ratatui) edits the config as JSON and shows the workers' state.
- **The GUI** (Tauri) does the same in a desktop window. Run either one, or both at once.

X and N live in a JSON config that can be changed while everything runs (hot swap):
TUI → supervisor (validates and versions it) → every worker (applies it and acks).

---

## Quick start

Needs a Rust toolchain and a C++ compiler (`g++`). libzmq is built from source during the first
build, so nothing else needs installing.

Run each command in its own terminal, from the project folder:

```bash
cargo build                                   # once; the first build compiles libzmq

cargo run -p supervisor                       # 1. supervisor
cargo run -p worker -- --id w1 --port 6001    # 2. one or more workers
cargo run -p worker -- --id w2 --port 6002
cargo run -p tui                              # 3. the terminal UI, and/or
cargo run -p gui                              #    the desktop UI (first build takes a few minutes)
```

`cargo build` skips the GUI because Tauri is a heavy build. `cargo run -p gui` builds it on demand.
On Linux it needs the WebKitGTK 4.1 development packages (`libwebkit2gtk-4.1-dev` and friends).

Then in the TUI change `"x": 1` to `"x": 5` and press `Ctrl+S`. Every worker switches at once and
prints `100 * 5 = 500`.

To skip cargo's build check on each start, run the binaries directly after `cargo build`:
`./target/debug/supervisor`, `./target/debug/worker --id w1 --port 6001`, `./target/debug/tui`.

---

## Command-line options

Every binary prints its options with `--help` (e.g. `cargo run -p worker -- --help`).

### supervisor

| Option | Default | Meaning |
|---|---|---|
| `--config <file.json>` | built-in `{"x": 1, "interval_secs": 2}` | Initial settings. Missing fields use defaults |
| `--check-interval <secs>` | `5` | Seconds between consistency checks |
| `--worker-bind <endpoint>` | `tcp://*:5555` | Where workers connect |
| `--ui-cmd-bind <endpoint>` | `tcp://*:5556` | Where the TUI sends commands |
| `--ui-status-bind <endpoint>` | `tcp://*:5557` | Where the TUI receives snapshots |

```bash
cargo run -p supervisor -- --config config/default.json --check-interval 10
```

### worker

| Option | Default | Meaning |
|---|---|---|
| `--id <name>` | required | Unique worker name |
| `--port <port>` | required | Port of the worker's own result socket (see the note below) |
| `--supervisor <endpoint>` | `tcp://127.0.0.1:5555` | Supervisor address |
| `--advertise-host <host>` | `127.0.0.1` | Host part of the result endpoint the worker reports at sign-in |

**About `--port`:** at startup the worker frees the port by killing whatever process is listening on
it (SIGTERM, then SIGKILL after 2 s). Restarting a worker with the same id and port therefore
replaces the old one cleanly. Ports 5555–5557 are refused so a worker can never kill the supervisor.
The worker publishes each result on this port, but nothing subscribes to it at present.

### tui and gui

Both take the same options.

| Option | Default |
|---|---|
| `--cmd <endpoint>` | `tcp://127.0.0.1:5556` |
| `--status <endpoint>` | `tcp://127.0.0.1:5557` |

---

## The TUI

```
┌ hot_swap supervisor ─────────────────────────────────────────────────────────────────┐
│ CONNECTED   config v2   {"x":9,"interval_secs":2}                                    │  connection + live config
├ config JSON v2: type to edit ────────────────────────────────────────────────────────┤
│ 1 {                                                                                  │  always-editable JSON
│ 2   "x": 9,                                                                          │
│ 3   "interval_secs": 2                                                               │
│ 4 }                                                                                  │
├ status ──────────────────────────────────────────────────────────────────────────────┤
│ ✔ config v2 pushed                                                                   │  result of your last action
├ workers (2) ─────────────────────────────────────────────────────────────────────────┤
│ WORKER  HEALTH  PID      ENDPOINT              LAST HB  CONFIG                       │  health + acked version
│ w1      ALIVE   3906447  tcp://127.0.0.1:6001  0.2s     v2 ✔                         │
│ w2      ALIVE   3906448  tcp://127.0.0.1:6002  0.2s     v2 ✔                         │
├ worker settings: ✔ ALL CONSISTENT  check #8 1.1s ago  expected v2 {...} ─────────────┤
│ WORKER  VERSION  REPORTED SETTINGS          REPORTED  CHECK                          │  what each worker
│ w1      v2       {"x":9,"interval_secs":2}  1.1s      ✔ consistent                   │  says it runs
│ w2      v2       {"x":9,"interval_secs":2}  1.1s      ✔ consistent                   │
└──────────────────────────────────────────────────────────────────────────────────────┘
```

### Keys

| Key | Action |
|---|---|
| typing, arrows, `Backspace`, `Enter` | Edit the JSON |
| `Ctrl+S` or `F5` | Push the JSON to the supervisor |
| `Esc` | Discard your edits and reload the live config |
| `Ctrl+R` | Replace the text with the defaults (push with `Ctrl+S`) |
| `Ctrl+K` | Run a consistency check now |
| `Ctrl+P` | Remove dead workers from the table |
| `Ctrl+Q` or `Ctrl+C` | Quit |

### Reading the screen

- **Editor border:** green = no unpushed changes, yellow **● modified** = unpushed changes,
  red = invalid JSON (with the line and column), cyan = push in progress. While you have no unpushed
  edits the editor follows the live config. While you do, it keeps your text and warns if someone
  else pushed a newer version.
- **Workers, CONFIG column:** `v2 ✔` = the worker acked the current version,
  `v1 (updating…)` = not acked yet, `✘ rejected …` = the worker refused it.
- **Workers, HEALTH column:** `ALIVE`, `SUSPECT` (no heartbeat for 3 s), `DEAD` (none for 6 s).
- **Worker settings panel:** the result of the supervisor's latest consistency check, with the
  settings each worker reported.

---

## The GUI (Tauri)

The same layout, keys and behaviour as the TUI, in a desktop window: connection header, JSON editor
with line numbers and a coloured border, buttons for every action, status line, workers table, and
worker settings panel. The keyboard shortcuts are the same (`Ctrl+S`/`F5`, `Esc`, `Ctrl+R`,
`Ctrl+K`, `Ctrl+P`).

How it is built (`crates/gui`):

- **Rust side (`src/main.rs`):** a background thread owns the same two ZMQ sockets as the TUI
  (DEALER to `:5556`, SUB to `:5557`) and forwards the protocol's JSON messages to the page as Tauri
  events (`status` = `StatusMsg`, `reply` = `UiReply`, `connection`). It also asks for
  `GetWorkerSettings` every 2 s.
- **Commands the page calls:** `push_config`, `check_now`, `purge_dead`, `default_settings`,
  `ui_log`. A command is refused with "not connected" when no snapshot arrived in the last 2 s.
- **Page (`ui/`):** plain `index.html`, `style.css` and `app.js`, with no npm or bundler. Tauri
  embeds them in the binary at build time.

The page writes its key moments (ready, first snapshot, replies, JS errors) to the GUI's stdout as
`[gui] page: ...`.

---

## Config

The config is a versioned JSON envelope. Only `settings` is edited. The supervisor assigns the
`version`.

```json
{ "version": 3, "settings": { "x": 7, "interval_secs": 2 } }
```

| Field | Default | Rule |
|---|---|---|
| `x` | `1` | integer within ±1,000,000,000 |
| `interval_secs` | `2` | 1 to 3600 |

Validation is done by the supervisor, against `WorkerSettings` in `crates/protocol/src/lib.rs`:

- **Missing fields** take their default: `{"x": 3}` becomes `{"x": 3, "interval_secs": 2}`.
- **Unknown fields are rejected**, so a typo such as `"intervall_secs"` can't silently do nothing.
- **Wrong types or out-of-range values** are rejected. The TUI status line shows the reason and the
  workers keep the old config.

The config is kept in memory only. A restarted supervisor starts again from the defaults or from
`--config`, at version 1, and the workers take that config when they sign in again.

### Adding a setting

1. Add a field to `WorkerSettings` and give it a value in its `Default` impl.
2. Add any range check to `WorkerSettings::validate`.
3. Use it in the worker (`crates/worker/src/main.rs`, where `s.x` and `s.interval_secs` are read).

No protocol message changes. The new field appears in the TUI editor automatically.

---

## Architecture

```
                         ┌────────────────────────────┐
                         │            TUI             │
                         │   DEALER            SUB    │
                         └─────┬────────────────▲─────┘
    SetConfig, PatchConfig,    │                │   Snapshot (every 500 ms)
    PurgeDead, CheckNow,       │                │
    GetWorkerSettings ────────►│                │
    ◄──── Ok / Err /           │                │
          WorkerSettings       ▼                │
                         ┌─────┴────────────────┴─────┐
                         │ ROUTER :5556     PUB :5557 │
                         │         SUPERVISOR         │
                         │        ROUTER :5555        │
                         └─────────────┬──────────────┘
          Welcome, SetConfig,          │          Hello, Heartbeat,
          GetConfig, HeartbeatAck,     │          ConfigAck, ConfigRejected,
          UnknownWorker, Rejected      │          ConfigReport, Bye
                  ┌────────────────────┼────────────────────┐
             ┌────┴─────┐         ┌────┴─────┐         ┌────┴─────┐
             │  DEALER  │         │  DEALER  │         │  DEALER  │
             │ worker w1│         │ worker w2│         │ worker wN│
             │ PUB :6001│         │ PUB :6002│         │ PUB :600N│  (results; no subscribers)
             └──────────┘         └──────────┘         └──────────┘
```

Only the supervisor binds fixed ports. Workers and the TUI connect to it, so everything can start
in any order, and ZeroMQ reconnects on its own if the supervisor restarts.

### Why these socket types

| Socket | Behaviour | Used for |
|---|---|---|
| **ROUTER** | Sends and receives in any order. Every incoming message carries the sender's identity, and every outgoing one is addressed to a single peer | Supervisor: tracks each worker and TUI by identity and replies or pushes to one of them |
| **DEALER** | Sends and receives in any order, with no strict request/reply steps. Queues messages while disconnected | Workers and TUI: send at any time and stay responsive if the supervisor is down |
| **PUB / SUB** | One-way broadcast. Best effort: late joiners miss earlier messages | Snapshots to the TUI, where losing one doesn't matter because the next comes 500 ms later |

Config is **not** sent over PUB/SUB, even though it goes to every worker. A late-joining worker
would miss it and there would be no acks. ROUTER lets the supervisor confirm each worker applied it
and re-send to any that didn't.

---

## Protocol

Every message is a single JSON frame with the same envelope. ROUTER sockets add a ZeroMQ identity
frame in front of it.

```json
{"type": "<MessageName>", "payload": { ... }}
```

All types are defined in `crates/protocol/src/lib.rs`.

### Worker → supervisor (`WorkerToSup`)

| type | payload | When |
|---|---|---|
| `Hello` | `id`, `data_endpoint`, `pid` | Sign-in at startup. Sent again when the supervisor doesn't recognise the worker or stops answering for 4 s |
| `Heartbeat` | `id` | Every 1 s |
| `ConfigAck` | `id`, `version` | Config applied |
| `ConfigRejected` | `id`, `version`, `reason` | Can't apply the config. The worker keeps running its previous config |
| `ConfigReport` | `id`, `check_id`, `applied` | Answer to `GetConfig`: the config the worker actually runs |
| `Bye` | `id` | Sign-out (defined, not sent yet) |

### Supervisor → worker (`SupToWorker`)

| type | payload | When |
|---|---|---|
| `Welcome` | `config` | Sign-in accepted, with the current config |
| `Rejected` | `reason` | Sign-in refused, e.g. the id is used by a live worker on another port |
| `SetConfig` | `config` | New config. Re-sent every 500 ms until acked |
| `GetConfig` | `check_id` | Consistency check |
| `HeartbeatAck` | none | Reply to each heartbeat |
| `UnknownWorker` | none | Not registered (e.g. the supervisor restarted), so the worker must send `Hello` again |

### TUI → supervisor (`UiCommand`) and replies (`UiReply`)

| type | payload | Reply | Purpose |
|---|---|---|---|
| `SetConfig` | `settings` | `Ok` / `Err` | Replace the settings. Sent by `Ctrl+S` |
| `PatchConfig` | `patch` | `Ok` / `Err` | Change only the given fields (RFC 7386 merge patch; `null` resets a field to its default) |
| `PurgeDead` | none | `Ok` | Remove dead workers. Sent by `Ctrl+P` |
| `CheckNow` | none | `Ok` / `Err` | Start a consistency check. Sent by `Ctrl+K` |
| `GetWorkerSettings` | none | `WorkerSettings` | Latest check result with each worker's reported settings. Sent every 2 s |

### Supervisor → TUI (`StatusMsg`, PUB/SUB)

| type | payload | When |
|---|---|---|
| `Snapshot` | `config`, `workers[]` (health, last heartbeat, acked version, rejection) | Every 500 ms |

### Worker result tap (`WorkerData`, worker PUB on `--port`)

| type | payload | When |
|---|---|---|
| `Result` | `worker_id`, `seq`, `config_version`, `x`, `result`, `ts_ms` | Every N seconds. Dropped while nobody subscribes |

---

## Flows

### Pushing a config (happy path)

```
TUI                         SUPERVISOR                       WORKER
 │ Ctrl+S (JSON parses)          │                                │
 │── SetConfig {settings} ──────►│ validate, normalize, v1 → v2   │
 │                               │── SetConfig {config v2} ──────►│ apply, compute now
 │◄── Ok "config v2 pushed" ─────│                                │
 │                               │◄────────── ConfigAck v2 ───────│
 │                               │ acked_version = 2              │
 │◄── Snapshot (≤500 ms) ────────│                                │
 │ editor shows v2, table v2 ✔   │                                │
```

`Ok` means the supervisor accepted and sent the config. A worker has applied it once its row
shows `v2 ✔`. A push to the workers and their acks take a few milliseconds.

### Consistency check

```
SUPERVISOR ── GetConfig {check_id} ─────────► every live worker      (every --check-interval s)
           ◄── ConfigReport {applied} ──────── each worker
           compare each answer with its own config
TUI ── GetWorkerSettings ──► SUPERVISOR ──► WorkerSettings {verdict, per-worker settings}
```

- **Judged** as soon as every worker has answered, or after 1 s.
- **A worker fails** if it reports different settings, the same settings under another version, no
  config at all, or doesn't answer.
- **What a worker reports** is the settings it actually parsed, serialized back to JSON. A worker
  that misreads a field therefore shows up as a mismatch.
- **Failures** go to the supervisor's **stderr**, grouped by the settings each worker runs:
  ```
  ERROR consistency check #3 FAILED: expected v1 {"x":1,"interval_secs":2}
  ERROR   worker 'w3' runs v1 {"x":666,"interval_secs":2}
  ERROR   v1 {"x":1,"interval_secs":2} <- [w1, w2]
  ERROR   v1 {"x":666,"interval_secs":2} <- [w3]
  ```
- **A passing check** is printed only when the result changes from failing (or on the first check),
  so a healthy system stays quiet.
- **A config push during a check** makes the check inconclusive. It is retried 1 s later instead of
  reporting false errors.

### Health and recovery

| Situation | What happens |
|---|---|
| Worker stops sending heartbeats | `SUSPECT` after 3 s, `DEAD` after 6 s. Config is no longer pushed to dead workers |
| Dead worker starts sending heartbeats again | Marked alive again |
| Worker restarted with the same id and port | The old process is killed, and the new one re-registers and gets the current config |
| Same id on a different port while the first is alive | Sign-in rejected |
| Supervisor restarted | Workers get `UnknownWorker` (or hear nothing for 4 s) and sign in again. They keep computing with their last config meanwhile, then take the new supervisor's config |
| Supervisor down while the TUI runs | Header shows `NO SUPERVISOR`. Pushes are refused instead of being queued |

---

## Project layout

```
hot_swap/
├── Cargo.toml                 workspace and shared dependency versions
├── config/default.json        example settings file for --config
└── crates/
    ├── protocol/src/lib.rs    all messages, Config / WorkerSettings, validation, merge patch,
    │                          endpoints and timeouts, plus unit tests
    ├── supervisor/src/main.rs registry, health, config push, consistency check
    ├── worker/src/main.rs     sign-in, heartbeat, compute loop, config apply and report
    ├── worker/src/portkill.rs frees --port by killing its current owner (/proc based, Linux)
    ├── tui/src/main.rs        ratatui UI: JSON editor, workers table, settings panel
    └── gui/                   Tauri desktop UI (not built by plain `cargo build`)
        ├── src/main.rs        ZMQ bridge thread + Tauri commands
        ├── ui/                index.html, style.css, app.js
        ├── tauri.conf.json    window and build config
        └── capabilities/      Tauri permissions for the page
```

Timeouts and limits are constants at the top of `crates/protocol/src/lib.rs`:

| Constant | Value |
|---|---|
| `HEARTBEAT_INTERVAL_MS` | 1000 |
| `SUSPECT_AFTER_MS` / `DEAD_AFTER_MS` | 3000 / 6000 |
| `SUPERVISOR_TIMEOUT_MS` | 4000 |
| `DEFAULT_CHECK_INTERVAL_SECS` | 5 |
| `CHECK_REPLY_TIMEOUT_MS` | 1000 |
| `MAX_ABS_X` / `MAX_INTERVAL_SECS` | 1,000,000,000 / 3600 |

## Tests

```bash
cargo test -p protocol
```

These cover defaults and validation, merge-patch behaviour and the JSON envelope shape.

## Troubleshooting

| Symptom | Cause / fix |
|---|---|
| TUI header shows `NO SUPERVISOR` | Start the supervisor. Typing works anyway, but pushing needs it |
| `error: unexpected argument '--x'` | Those options are gone. Use `--config file.json` or edit in the TUI |
| Supervisor fails with `bind ... Address already in use` | Another supervisor is running. Stop it first |
| `Ctrl+S` does nothing | Some IDE terminals capture it. Use `F5` |
| Worker exits with `sign-in rejected` | Another live worker uses that id on a different port. Pick another id or reuse the same port |
| Worker shows `✘ no reply` in the settings panel | It is frozen or dead. Check its HEALTH column and terminal |
| GUI prints `libEGL warning` / `ZINK` lines (WSL) | Harmless: no GPU driver is available, so WebKit uses software rendering |
| GUI window is blank | The GUI already sets `WEBKIT_DISABLE_DMABUF_RENDERER=1`. If it's still blank, try `WEBKIT_DISABLE_COMPOSITING_MODE=1 cargo run -p gui` |
