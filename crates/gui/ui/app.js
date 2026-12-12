// hot_swap GUI: same behaviour as the TUI.
// Events from the Rust side carry the protocol's JSON envelopes ({type, payload}).
"use strict";

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const $ = (id) => document.getElementById(id);

const state = {
  config: null,        // {version, settings} from the latest snapshot
  workers: [],
  lastSnapshot: 0,     // ms timestamp
  report: null,        // latest ConsistencyReport
  defaults: { x: 1, interval_secs: 2 },
  // editor
  baseText: "",
  baseVersion: null,   // null = built-in defaults (no supervisor yet)
  awaiting: false,     // a push is in flight
};

const log = (m) => invoke("ui_log", { message: String(m) }).catch(() => {});
window.addEventListener("error", (e) => log(`JS error: ${e.message} @${e.lineno}`));

// ---- helpers ----------------------------------------------------------------

const pretty = (v) => JSON.stringify(v, null, 2);
const secs = (ms) => `${(ms / 1000).toFixed(1)}s`;
const connected = () => Date.now() - state.lastSnapshot < 2000;

function el(tag, text, cls) {
  const e = document.createElement(tag);
  if (text !== undefined) e.textContent = text;
  if (cls) e.className = cls;
  return e;
}

function row(cells) {
  const tr = document.createElement("tr");
  for (const [text, cls] of cells) tr.appendChild(el("td", text, cls));
  return tr;
}

function setStatus(text, kind) {
  const s = $("status");
  s.textContent = text;
  s.className = "panel status" + (kind ? " " + kind : "");
}

// ---- editor -----------------------------------------------------------------

const editor = $("editor");

function loadEditor(settings, version) {
  const text = pretty(settings);
  editor.value = text;
  state.baseText = text;
  state.baseVersion = version;
  state.awaiting = false;
  renderEditor();
}

const dirty = () => editor.value !== state.baseText;

/** Follow the live config unless the user has unpushed edits. */
function syncEditor() {
  const c = state.config;
  if (c && state.baseVersion !== c.version && (state.awaiting || !dirty())) {
    loadEditor(c.settings, c.version);
  }
}

function renderEditor() {
  const lines = editor.value.split("\n").length;
  $("gutter").textContent = Array.from({ length: lines }, (_, i) => i + 1).join("\n");

  const source = state.baseVersion === null ? "defaults" : `v${state.baseVersion}`;
  let cls, title;
  try {
    JSON.parse(editor.value);
    if (state.awaiting) [cls, title] = ["pushing", "… pushing"];
    else if (dirty()) [cls, title] = ["modified", `● modified from ${source}: Ctrl+S to push`];
    else [cls, title] = ["valid", `config JSON ${source}: type to edit`];
  } catch (e) {
    [cls, title] = ["invalid", `✘ invalid JSON: ${e.message}`];
  }
  $("editor-panel").className = `panel editor-panel ${cls}`;
  $("editor-title").textContent = title;

  const current = state.config?.version;
  const warn = $("editor-warn");
  const stale = dirty() && state.baseVersion !== null && current !== undefined && state.baseVersion !== current;
  warn.hidden = !stale;
  if (stale) warn.textContent = `⚠ config is now v${current} (Esc to load it)`;
}

editor.addEventListener("input", renderEditor);
editor.addEventListener("scroll", () => { $("gutter").scrollTop = editor.scrollTop; });

// ---- actions ----------------------------------------------------------------

async function push() {
  let settings;
  try {
    settings = JSON.parse(editor.value);
  } catch (e) {
    return setStatus(`✘ invalid JSON: ${e.message}`, "err");
  }
  try {
    await invoke("push_config", { settings });
    state.awaiting = true;
    setStatus("… sent, waiting for supervisor");
    renderEditor();
  } catch (e) {
    setStatus(`✘ ${e}`, "err");
  }
}

function revert() {
  if (state.config) loadEditor(state.config.settings, state.config.version);
  else loadEditor(state.defaults, null);
  setStatus("edits reverted");
}

function resetDefaults() {
  editor.value = pretty(state.defaults);
  state.baseText = ""; // counts as an unpushed edit
  renderEditor();
  setStatus("editor reset to defaults (Ctrl+S to push)");
}

async function command(name, sentText) {
  try {
    await invoke(name);
    setStatus(sentText);
  } catch (e) {
    setStatus(`✘ ${e}`, "err");
  }
}

$("btn-push").onclick = push;
$("btn-revert").onclick = revert;
$("btn-defaults").onclick = resetDefaults;
$("btn-check").onclick = () => command("check_now", "… consistency check requested");
$("btn-purge").onclick = () => command("purge_dead", "… purge requested");

document.addEventListener("keydown", (e) => {
  const ctrl = e.ctrlKey || e.metaKey;
  const k = e.key.toLowerCase();
  if ((ctrl && k === "s") || e.key === "F5") { e.preventDefault(); push(); }
  else if (e.key === "Escape") { e.preventDefault(); revert(); }
  else if (ctrl && k === "r") { e.preventDefault(); resetDefaults(); }
  else if (ctrl && k === "k") { e.preventDefault(); $("btn-check").click(); }
  else if (ctrl && k === "p") { e.preventDefault(); $("btn-purge").click(); }
});

// Tab inserts two spaces instead of leaving the editor.
editor.addEventListener("keydown", (e) => {
  if (e.key === "Tab") {
    e.preventDefault();
    editor.setRangeText("  ", editor.selectionStart, editor.selectionEnd, "end");
    renderEditor();
  }
});

// ---- rendering ----------------------------------------------------------------

function renderHeader() {
  const on = connected();
  const conn = $("conn");
  conn.textContent = on ? "CONNECTED" : "NO SUPERVISOR";
  conn.className = "badge " + (on ? "on" : "off");
  $("summary").textContent = state.config
    ? `config v${state.config.version}   ${JSON.stringify(state.config.settings)}`
    : "waiting for supervisor… (start it with: cargo run -p supervisor)";
}

function renderWorkers() {
  const body = $("workers");
  body.replaceChildren();
  $("workers-title").textContent = `workers (${state.workers.length})`;
  if (state.workers.length === 0) {
    const tr = row([["no workers signed in", "empty"]]);
    tr.firstChild.colSpan = 6;
    return body.appendChild(tr);
  }
  const current = state.config?.version ?? 0;
  for (const w of state.workers) {
    const health = { Alive: ["ALIVE", "green"], Suspect: ["SUSPECT", "yellow"], Dead: ["DEAD", "red"] }[w.health];
    let cfg;
    if (w.config_error) cfg = [`v${w.acked_version} ✘ rejected ${w.config_error}`, "red"];
    else if (w.acked_version === current) cfg = [`v${w.acked_version} ✔`, "green"];
    else cfg = [`v${w.acked_version} (updating…)`, "yellow"];
    body.appendChild(row([
      [w.id, "id"],
      health,
      [String(w.pid)],
      [w.data_endpoint],
      [secs(w.last_seen_ms_ago)],
      cfg,
    ]));
  }
}

function renderSettings() {
  const r = state.report;
  const panel = $("settings-panel");
  const body = $("settings");
  body.replaceChildren();
  if (!r) {
    panel.className = "panel table-panel";
    $("settings-title").textContent = "worker settings: waiting for the supervisor's first answer…";
    return;
  }
  const ago = r.checked_ms_ago != null ? `${secs(r.checked_ms_ago)} ago` : "";
  const expected = r.expected ? `expected v${r.expected.version} ${JSON.stringify(r.expected.settings)}` : "";
  if (r.consistent === null || r.consistent === undefined) {
    panel.className = "panel table-panel";
    $("settings-title").textContent = "worker settings: no check completed yet";
  } else if (r.consistent) {
    panel.className = "panel table-panel consistent";
    $("settings-title").textContent = `worker settings: ✔ ALL CONSISTENT   check #${r.check_id} ${ago}   ${expected}`;
  } else {
    panel.className = "panel table-panel inconsistent";
    $("settings-title").textContent = `worker settings: ✘ INCONSISTENT   check #${r.check_id} ${ago}   ${expected}`;
  }
  if (r.workers.length === 0) {
    const tr = row([["no workers", "empty"]]);
    tr.firstChild.colSpan = 5;
    return body.appendChild(tr);
  }
  for (const w of r.workers) {
    const check = {
      Consistent: ["✔ consistent", "green"],
      Mismatch: [`✘ mismatch: ${w.status.detail}`, "red"],
      NoReply: ["✘ no reply", "red"],
      Pending: ["… pending", "muted"],
    }[w.status.state];
    body.appendChild(row([
      [w.id, "id"],
      [w.applied ? `v${w.applied.version}` : "-"],
      [w.applied ? JSON.stringify(w.applied.settings) : "-"],
      [w.reported_ms_ago != null ? secs(w.reported_ms_ago) : "-"],
      check,
    ]));
  }
}

// ---- events from the Rust side ------------------------------------------------

let firstSnapshot = true;

listen("status", ({ payload: msg }) => {
  if (msg.type !== "Snapshot") return;
  state.config = msg.payload.config;
  state.workers = msg.payload.workers;
  state.lastSnapshot = Date.now();
  if (firstSnapshot) {
    firstSnapshot = false;
    log(`first snapshot: config v${state.config.version}, ${state.workers.length} worker(s)`);
  }
  syncEditor();
  renderHeader();
  renderWorkers();
  renderEditor();
});

listen("reply", ({ payload: msg }) => {
  switch (msg.type) {
    case "Ok":
      // A real change arrives as a new version in the next snapshot (syncEditor reloads then).
      // "unchanged" brings no new version, so reload now to show the canonical JSON.
      if (state.awaiting && msg.payload.message === "config unchanged" && state.config) {
        loadEditor(state.config.settings, state.config.version);
      }
      setStatus(`✔ ${msg.payload.message}`, "ok");
      log(`reply ok: ${msg.payload.message}`);
      break;
    case "Err":
      state.awaiting = false; // keep the user's text so they can fix it
      setStatus(`✘ supervisor rejected: ${msg.payload.message}`, "err");
      log(`reply err: ${msg.payload.message}`);
      renderEditor();
      break;
    case "WorkerSettings":
      state.report = msg.payload;
      renderSettings();
      break;
  }
});

// Keep "connected" and ages fresh even when no messages arrive.
setInterval(() => { renderHeader(); if (!connected()) renderEditor(); }, 500);

// ---- start ------------------------------------------------------------------

(async () => {
  try {
    state.defaults = await invoke("default_settings");
  } catch (e) {
    log(`default_settings failed: ${e}`);
  }
  loadEditor(state.defaults, null);
  renderHeader();
  renderWorkers();
  renderSettings();
  editor.focus();
  log("ready");
})();
