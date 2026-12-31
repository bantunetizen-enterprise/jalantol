"use strict";
const el = id => document.getElementById(id);
const invoke = window.__TAURI__.core.invoke;
let paths = [], chosen = {}, survey = null, devices = [], busy = false, looked = 0;
// The newest transfer and what it holds, so "Undo" can put the selection back.
let newest = { id: "", paths: [] };

const size = n => {
  const units = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1000 && i < units.length - 1) { n /= 1000; i++; }
  return (i && n < 100 ? n.toFixed(1) : Math.round(n)) + " " + units[i];
};
const tr = window.jtSay || (text => text);
const base = path => path.replace(/[\\/]+$/, "").split(/[\\/]/).pop() || path;
const plural = (n, word) => n + " " + word + (n === 1 ? "" : "s");
function time(seconds) {
  if (seconds < 60) return "less than a minute left";
  const minutes = Math.round(seconds / 60);
  return minutes < 90 ? plural(minutes, "minute") + " left" : plural(Math.round(minutes / 60), "hour") + " left";
}
function make(tag, text, name) {
  const e = document.createElement(tag);
  if (text !== undefined) e.textContent = text;
  if (name) e.className = name;
  if (name === "name") e.translate = false;
  return e;
}
const list = (node, items) => {
  node.replaceChildren(...items.slice(0, 5).map(t => make("li", t)));
  if (items.length > 5) node.append(make("li", tr("and " + (items.length - 5) + " more")));
};
// Counts what was said, so a long task does not wipe a newer message.
let said = 0, dropped = [];
function tell(text) {
  el("message").textContent = text;
  return ++said;
}
async function task(text, run) {
  if (busy) return;
  busy = true;
  const mine = tell(text);
  ready();
  try { const end = await run(); if (end || said === mine) tell(end || ""); }
  catch (e) { tell(String(e)); }
  finally { busy = false; ready(); }
  if (dropped.length) await select([...paths, ...dropped.splice(0)]);
}

/* What is selected. */
const blocked = () => busy || !survey || !(survey.files || survey.folders) || (survey.secrets.length > 0 && !el("allowSecrets").checked)
  || (el("cleanPhotos").checked && survey.uncleanable.length > 0);
function ready() {
  document.querySelectorAll("#what button,#more button,#footer button").forEach(b => (b.disabled = busy));
  document.querySelectorAll(".device,#saveKey").forEach(b => (b.disabled = blocked()));
}
async function select(next, tell = true) {
  paths = [...new Set(next)];
  survey = null;
  if (tell) await invoke("send_choose", { paths });
  chosen = await invoke("send_selection");
  el("allowSecrets").checked = el("cleanPhotos").checked = false;
  el("secrets").hidden = el("photos").hidden = el("output").hidden = el("syncForm").hidden = true;
  el("clear").hidden = el("where").hidden = el("names").hidden = !paths.length;
  // A name stays as it is; "2 items" is text.
  el("title").translate = paths.length !== 1;
  el("title").textContent = paths.length === 1 ? base(paths[0]) : paths.length ? plural(paths.length, "item") : "Send files";
  el("summary").textContent = paths.length ? "Counting files…" : "Drop files or folders here, or choose them.";
  list(el("names"), paths.length > 1 ? paths.map(base) : []);
  const one = paths.length === 1;
  el("backup").hidden = el("versions").hidden = chosen.backup === null;
  el("versions").hidden ||= chosen.folder;
  el("driveNote").hidden = !(chosen.drive && one && chosen.backup === null);
  el("shareIt").hidden = el("syncIt").hidden = !(one && chosen.folder);
  el("linkIt").hidden = !(one && !chosen.folder);
  el("hash").hidden = one && chosen.folder;
  ready();
  if (!paths.length) return;
  const seq = ++looked;
  find();
  let result;
  try { result = await invoke("send_survey", { paths }); }
  catch (e) { if (seq === looked) el("summary").textContent = String(e); return; }
  if (seq !== looked) return;
  survey = result;
  const left = survey.skipped + survey.unreadable.length;
  const folders = survey.folders ? plural(survey.folders, "empty folder") : "";
  el("summary").textContent = survey.files || folders
    ? (survey.files ? plural(survey.files, "file") + ", " + size(survey.bytes) + (folders && ", " + folders) : folders) + (left ? ". " + left + " hidden, linked or unreadable not included" : "")
    : "There are no files to send here.";
  el("secrets").hidden = !survey.secrets.length;
  list(el("secretNames"), survey.secrets.map(([path, why]) => path + " (" + why + ")"));
  el("photos").hidden = !(survey.photos || survey.uncleanable.length);
  photoNote();
  ready();
}
function photoNote() {
  const rest = survey?.uncleanable || [];
  el("photoNote").textContent = el("cleanPhotos").checked && rest.length
    ? "Jalantol cannot clean " + rest.slice(0, 3).map(base).join(", ") + (rest.length > 3 ? " and " + (rest.length - 3) + " more" : "")
      + ". Leave these out, or turn this off."
    : "Your originals stay as they are.";
}
el("allowSecrets").onchange = ready;
el("cleanPhotos").onchange = () => { photoNote(); ready(); };
el("addFiles").onclick = () => task("", async () => { const more = await invoke("send_browse", { folder: false }); if (more.length) await select([...paths, ...more]); });
el("addFolder").onclick = () => task("", async () => { const more = await invoke("send_browse", { folder: true }); if (more.length) await select([...paths, ...more]); });
el("clear").onclick = () => select([]);

/* Where it goes: devices with a stored key first, then those that are online. */
async function find() {
  if (!el("devices").children.length) el("devices").replaceChildren(make("small", "Looking for your devices…"));
  let problem = "";
  try { devices = await invoke("send_devices"); }
  catch (e) { devices = []; problem = String(e); }
  const known = [];
  // A device may be named in a transfer and stored by its address: one row.
  const place = host => {
    const [, at, port = "7433"] = host.match(/^(.*?)(?::(\d+))?$/);
    const d = devices.find(d => d.ip === at || d.name.toLowerCase() === at.toLowerCase());
    return { host, online: d ? d.online : null, at: (d ? d.ip : at.toLowerCase()) + ":" + port };
  };
  for (const d of devices)
    for (const port of d.ports) known.push(place(port === 7433 ? d.name : d.name + ":" + port));
  const recent = (chosen.recent || []).map(place);
  for (const r of recent) if (!known.some(k => k.at === r.at)) known.push(r);
  const rank = k => { const i = recent.findIndex(r => r.at === k.at); return (k.online === false ? 100 : 0) + (i < 0 ? 50 : i); };
  known.sort((a, b) => rank(a) - rank(b) || a.host.localeCompare(b.host));
  const rows = known.map(k => {
    const row = make("button", undefined, "device");
    row.append(make("span", undefined, "dot" + (k.online ? " on" : "")), make("span", k.host, "name"),
      make("span", k.online === false ? "Offline · sends when it is back" : k.online ? "Online" : "", "state"));
    row.onclick = () => send(k.host);
    return row;
  });
  const strangers = devices.filter(d => d.online && !d.ports.length);
  for (const d of strangers) {
    const row = make("button", undefined, "device");
    row.append(make("span", undefined, "dot on"), make("span", d.name, "name"), make("span", "Needs its access key", "state"));
    row.onclick = () => { el("other").open = true; el("host").value = d.name; el("key").focus(); };
    rows.push(row);
  }
  if (!rows.length) rows.push(make("small", problem || "No other devices found. Share a folder on the other device first, then enter its address and key below."));
  el("devices").replaceChildren(...rows);
  if (!rows.some(r => r.tagName === "BUTTON")) el("other").open = true;
  el("syncHost").replaceChildren(...known.map(k => new Option(k.host, k.host)));
  ready();
}
const send = host => task("Preparing…", async () => {
  const id = await invoke("send_start", { options: { host, paths, clean: el("cleanPhotos").checked, secrets: el("allowSecrets").checked } });
  newest = { id, paths };
  await select([], false);
  await jobs();
});
// A share link holds the address and the key.
el("host").oninput = () => {
  const link = el("host").value.trim().match(/^http:\/\/([^/\s#]+)\/#k=([0-9A-Za-z]+)$/);
  if (!link) return;
  el("host").value = link[1];
  el("key").value = link[2];
};
el("saveKey").onclick = () => {
  const host = el("host").value.trim(), key = el("key").value.trim();
  if (!host || !key) { el("message").textContent = "Enter the device and its access key."; return; }
  let saved = false;
  task("Checking the key…", async () => {
    await invoke("send_save_key", { host, key });
    el("key").value = "";
    saved = true;
  }).then(() => saved && send(host));
};

/* The other actions. */
el("backup").onclick = () => task("", () => invoke("open_page", { page: "index.html#source=" + encodeURIComponent(chosen.backup) }));
el("versions").onclick = () => task("", () => invoke("open_page", { page: "index.html#find=" + encodeURIComponent(chosen.backup) }));
el("shareIt").onclick = () => task("", () => invoke("open_page", { page: "share.html#folder=" + encodeURIComponent(paths[0]) }));
el("linkIt").onclick = () => task("", () => invoke("open_page", { page: "share.html#link=" + encodeURIComponent(paths[0]) }));
el("hash").onclick = () => task("Reading the files…", async () => {
  el("output").textContent = (await invoke("send_hash", { paths })).trim();
  el("output").hidden = false;
});
el("synced").onclick = () => task("", () => invoke("open_page", { page: "sync.html" }));
el("syncIt").onclick = () => {
  el("syncForm").hidden = !el("syncForm").hidden;
  if (!el("syncHost").options.length) el("message").textContent = "Save the key of a device first.";
};
el("syncStart").onclick = () => task("Setting up the sync…", async () => {
  if (!el("syncHost").value) throw "Save the key of a device first.";
  el("output").textContent = (await invoke("send_schedule", { host: el("syncHost").value, folder: paths[0], every: el("syncEvery").value })).trim();
  el("output").hidden = el("synced").hidden = false;
});

/* Transfers. Rows are kept between updates, so buttons stay under the pointer. */
const rows = new Map();
const says = {
  asking: () => "Waiting for someone on the other device to accept",
  soon: j => "Sends in " + plural(j.left, "second"),
  queued: () => "Starts soon",
  away: () => "Waiting for the device to be back",
  paused: () => "Paused",
  stopped: j => j.why,
  gone: () => "These files are no longer on this computer.",
  done: j => ["Sent " + plural(j.files, "file") + ", " + size(j.bytes),
    j.at && new Date(j.at * 1000).toLocaleString(document.documentElement.lang, { dateStyle: "medium", timeStyle: "short" }),
    j.renamed?.length && "Saved as " + j.renamed.join(", ")].filter(Boolean).join(" · "),
  sending: j => size(j.done) + " of " + size(j.bytes) + (j.speed ? " · " + size(j.speed) + "/s · " + time((j.bytes - j.done) / j.speed) : ""),
};
// Sets a text only when it changed. Comparing with the page would not do:
// lang.js has translated what is there, so it never equals the English.
function put(node, text) {
  if (node.dataset.text === text) return;
  node.dataset.text = text;
  node.textContent = text;
}
function row(job) {
  let r = rows.get(job.id);
  if (!r) {
    r = { box: make("div", undefined, "job"), name: make("span", "", "name"), act: make("button"), again: make("button", "Send again"), drop: make("button"), bar: make("progress"), note: make("small") };
    const top = make("div", undefined, "top");
    top.append(r.name, r.act, r.again, r.drop);
    r.box.append(top, r.bar, r.note);
    rows.set(job.id, r);
  }
  const running = ["sending", "asking", "queued", "away"].includes(job.state), done = job.state === "done";
  put(r.name, job.name + " → " + job.host);
  put(r.note, says[job.state](job));
  r.bar.hidden = job.state !== "sending";
  r.bar.max = Math.max(1, job.bytes);
  r.bar.value = job.done || 0;
  r.bar.setAttribute("aria-label", job.name);
  const act = (button, text, cmd) => {
    put(button, text);
    button.onclick = () => invoke(cmd, { id: job.id }).catch(e => tell(String(e))).then(jobs);
  };
  r.act.hidden = done && !job.shown;
  const verb = { done: ["Show in folder", "send_reveal"], soon: ["Send now", "send_retry"], paused: ["Resume", "send_retry"] }[job.state]
    || (running ? ["Pause", "send_pause"] : ["Retry", "send_retry"]);
  act(r.act, ...verb);
  act(r.drop, done ? "Clear" : job.state === "soon" ? "Undo" : job.state === "gone" ? "Remove" : "Cancel", "send_remove");
  if (!done) r.drop.onclick = () => take(job);
  r.again.hidden = !job.again;
  r.again.onclick = () => task("", async () => {
    await select(await invoke("send_again", { id: job.id }));
    scrollTo(0, 0);
  });
  return r.box;
}
// Also while something else runs: a transfer does not wait for it.
async function take(job) {
  try {
    const was = await invoke("send_remove", { id: job.id });
    await jobs();
    if (!was.started) {
      tell("Taken back. Nothing was sent.");
      if (newest.id === job.id && !paths.length) await select(newest.paths);
    } else if (was.sent) tell("Stopped. Already there: " + plural(was.sent, "file") + ".");
    else tell("Stopped before a file had arrived.");
  } catch (e) { tell(String(e)); }
}
let full = false;
const SHOWN = 5;
el("older").onclick = () => { full = !full; jobs(); };
el("clearDone").onclick = () => invoke("send_clear").then(jobs).catch(e => tell(String(e)));
async function jobs() {
  let all = await invoke("send_jobs");
  pace(all.some(j => MOVING.includes(j.state)));
  el("transfers").hidden = !all.length;
  const old = all.filter(j => j.state === "done");
  el("clearDone").hidden = !old.length;
  el("older").hidden = old.length <= SHOWN;
  put(el("older"), full ? "Show less" : "Show " + (old.length - SHOWN) + " older");
  if (!full) all = all.filter(j => !old.slice(SHOWN).includes(j));
  const boxes = all.map(row);
  for (const id of rows.keys()) if (!all.some(j => j.id === id)) rows.delete(id);
  if (boxes.length !== el("jobs").children.length || boxes.some((b, i) => el("jobs").children[i] !== b)) el("jobs").replaceChildren(...boxes);
}
// Every second while something moves, every five when all is still.
const MOVING = ["sending", "asking", "queued", "soon"];
let pollTimer = 0, pollFast = true;
function pace(fast) {
  if (pollTimer && fast === pollFast) return;
  pollFast = fast;
  clearTimeout(pollTimer);
  pollTimer = setTimeout(async () => {
    pollTimer = 0;
    if (!document.hidden) await jobs().catch(() => {});
    if (!pollTimer) pace(pollFast);
  }, fast ? 1000 : 5000);
}
pace(true);
document.addEventListener("visibilitychange", () => { if (!document.hidden) jobs().catch(() => {}); });

/* The right-click entry. */
async function menu() {
  try {
    const state = await invoke("menu_status");
    el("menu").checked = state === "installed";
    el("menuNote").textContent = state === "outdated" ? "The entry opens another copy of Jalantol. Turn it on to use this one." : "";
  } catch (e) { el("menu").disabled = true; el("menuNote").textContent = String(e); }
}
el("menu").onchange = async () => {
  const enable = el("menu").checked;
  el("menu").disabled = true;
  try { const said = await invoke("menu_set", { enable }); await menu(); el("menuNote").textContent = said.trim(); }
  catch (e) { el("menu").checked = !enable; el("menuNote").textContent = String(e); }
  finally { el("menu").disabled = false; }
};

window.__TAURI__.webview.getCurrentWebview().onDragDropEvent(({ payload }) => {
  el("send").classList.toggle("over", payload.type === "over" || payload.type === "enter");
  if (payload.type !== "drop") return;
  if (!busy) return select([...paths, ...payload.paths]);
  dropped.push(...payload.paths);
  tell("These files are added in a moment.");
});
(async () => {
  menu();
  jobs().catch(() => {});
  chosen = await invoke("send_selection");
  await select(chosen.paths, false);
})();
