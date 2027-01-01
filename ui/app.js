// Placeholder frontend for phase 1. Uses window.__TAURI__ (withGlobalTauri).
// Commands and events are documented in docs/api.md.
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);
const downloads = new Map(); // id -> Download
const progress = new Map(); // id -> ProgressUpdate

function setStatus(text, isError = false) {
  $("status").textContent = text;
  $("status").className = isError ? "error" : "";
}

function describe(err) {
  return err && err.code ? `${err.code}: ${err.message}` : String(err);
}

function bytes(n) {
  if (n == null) return "?";
  const units = ["B", "KB", "MB", "GB"];
  let i = 0;
  while (n >= 1024 && i < units.length - 1) { n /= 1024; i++; }
  return i ? `${n.toFixed(1)} ${units[i]}` : `${n} B`;
}

const ACTIONS = {
  queued: ["pause", "cancel"],
  starting: ["pause", "cancel"],
  downloading: ["pause", "cancel"],
  processing: ["pause", "cancel"],
  paused: ["resume", "cancel", "remove"],
  failed: ["resume", "retry", "cancel", "remove"],
  canceled: ["retry", "remove"],
  completed: ["remove"],
};

async function act(action, id) {
  try {
    if (action === "remove") await invoke("remove_download", { id, deleteFile: false });
    else await invoke(`${action}_download`, { id });
  } catch (e) {
    setStatus(describe(e), true);
  }
}

function render() {
  const list = $("list");
  list.replaceChildren();
  const items = [...downloads.values()].sort((a, b) => b.createdAt - a.createdAt);
  for (const d of items) {
    const p = progress.get(d.id);
    const li = document.createElement("li");
    const row = document.createElement("div");
    row.className = "row";
    const title = document.createElement("div");
    title.className = "title";
    title.textContent = d.title || d.url;
    const actions = document.createElement("div");
    actions.className = "actions";
    for (const a of ACTIONS[d.state] || []) {
      const b = document.createElement("button");
      b.textContent = a;
      b.onclick = () => act(a, d.id);
      actions.append(b);
    }
    row.append(title, actions);
    const meta = document.createElement("div");
    meta.className = "meta";
    const done = p ? p.downloadedBytes : d.downloadedBytes;
    const total = p ? p.totalBytes : d.totalBytes;
    const extra = p && p.speed ? ` · ${bytes(p.speed)}/s · stream ${p.streamIndex}/${p.streamCount}` : "";
    const err = d.error ? ` · ${describe(d.error)}` : "";
    const file = d.filePath ? ` · ${d.filePath}` : "";
    meta.textContent = `${d.state} · ${bytes(done)} / ${bytes(total)}${extra}${err}${file}`;
    li.append(row, meta);
    if (p && p.percent != null && d.state !== "completed") {
      const bar = document.createElement("progress");
      bar.max = 100;
      bar.value = p.percent;
      li.append(bar);
    }
    list.append(li);
  }
}

$("fetch").onclick = async () => {
  setStatus("Fetching…");
  try {
    const info = await invoke("fetch_metadata", { url: $("url").value });
    $("info").hidden = false;
    $("thumb").src = info.thumbnail || "";
    $("info-title").textContent = info.title || info.webpageUrl;
    const heights = info.heights.length ? ` · up to ${info.heights[0]}p` : "";
    const entries = info.kind === "playlist" ? ` · playlist of ${info.entries.length}` : "";
    $("info-meta").textContent = `${info.extractor || ""}${heights}${entries} · ${info.formats.length} formats`;
    setStatus("");
  } catch (e) {
    setStatus(describe(e), true);
  }
};

$("form").onsubmit = async (event) => {
  event.preventDefault();
  try {
    const d = await invoke("start_download", { url: $("url").value });
    upsert(d);
    render();
    setStatus("Queued.");
  } catch (e) {
    setStatus(describe(e), true);
  }
};

// Keep the newer copy: a command's result can arrive after its own events.
function upsert(d) {
  const held = downloads.get(d.id);
  if (!held || held.updatedAt <= d.updatedAt) downloads.set(d.id, d);
}

const listening = Promise.all([
listen("gravix://download-updated", ({ payload }) => {
  upsert(payload);
  if (!["downloading", "processing"].includes(payload.state)) progress.delete(payload.id);
  render();
}),
listen("gravix://download-removed", ({ payload }) => {
  downloads.delete(payload.id);
  progress.delete(payload.id);
  render();
}),
listen("gravix://progress", ({ payload }) => {
  for (const p of payload) progress.set(p.id, p);
  render();
}),
]);

(async () => {
  try {
    await listening; // listen first, then list, so nothing emitted in between is lost
    for (const d of await invoke("list_downloads")) upsert(d);
    render();
    const tools = await invoke("tools_status");
    if (!tools.ready) {
      setStatus("yt-dlp was not found: install it with Homebrew (brew install yt-dlp).", true);
    } else {
      const v = (t) => (t ? t.version || "found" : "missing");
      setStatus(`yt-dlp ${v(tools.ytDlp)} · ffmpeg ${v(tools.ffmpeg)} · deno ${v(tools.deno)}`);
    }
  } catch (e) {
    setStatus(describe(e), true);
  }
})();
