"use strict";
const el = id => document.getElementById(id);
const invoke = window.__TAURI__.core.invoke;
let busy = false, windows = false, filled = false, asked = "";
// The send window opens this page with a folder to share or a file to link.
const wanted = new URLSearchParams(location.hash.slice(1));
history.replaceState(null, "", location.pathname);
async function task(text, run) {
  if (busy) return;
  busy = true;
  document.querySelectorAll("button,input").forEach(b => b.disabled = true);
  el("message").textContent = text;
  try { await run(); el("message").textContent = ""; }
  catch (e) { el("message").textContent = String(e); }
  finally {
    busy = false;
    document.querySelectorAll("button,input").forEach(b => b.disabled = false);
    ready();
  }
}
function ready() {
  el("start").disabled = busy || !el("folder").value;
  el("missing").textContent = el("folder").value ? "" : "To continue: choose a folder.";
}
const base = path => path.replace(/[\\/]+$/, "").split(/[\\/]/).pop() || path;
function firewall() {
  el("firewall").hidden = !(windows && el("tailscale").checked);
}
function show(state) {
  const share = state.running;
  windows = !!state.windows;
  el("status").textContent = state.locked ? "Locked" : share ? (share.tailscale ? "Sharing on Tailscale" : "Sharing on this computer")
    : state.starting ? "Starting…" : "Not sharing";
  el("locked").hidden = !state.locked;
  if (state.locked) {
    // Never keep the key in the page while locked.
    el("setup").hidden = el("running").hidden = true;
    forget();
    el("lockedStop").hidden = !share;
    el("lockedText").textContent = share
      ? `${base(share.folder)} is still shared. Unlock to see its address and key, or stop sharing now.`
      : "Unlock with this computer's sign-in to share a folder.";
    return;
  }
  el("setup").hidden = !!share;
  el("running").hidden = !share;
  firewall();
  if (!share) {
    if (state.notice) el("message").textContent = state.notice;
    return;
  }
  el("name").textContent = base(share.folder);
  el("mode").textContent = (share.inbox ? "Inbox" : share.write ? "Read and write" : "Read only") + " · " + share.folder;
  desk(share);
  el("url").value = share.url;
  el("key").value = share.key;
  el("keyHint").textContent = share.keep
    ? "Send the address and key separately. This share keeps its key when it restarts; on another computer, jalantol key save stores it for scheduled syncs."
    : "Send the address and key separately. A new key is made each time the share starts, so stopping it locks everyone out.";
  el("firewallRunning").hidden = !(windows && share.tailscale);
}
// Leaves no address, key or link in the page.
function forget() {
  for (const id of ["url", "key", "link", "newKey"]) el(id).value = "";
  for (const id of ["qr", "linkQr", "keys", "log", "received", "offers", "alerts"]) el(id).replaceChildren();
  el("linkMade").hidden = el("keyMade").hidden = true;
  el("accessBox").open = false;
  away();
}
const tr = window.jtSay || (text => text);
const plain = text => { const e = make("span", text); e.translate = false; return e; };
const make = (tag, text) => { const e = document.createElement(tag); e.textContent = text; return e; };
const count = n => n + (n === 1 ? " file" : " files");
function size(n) {
  const units = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1000 && i < units.length - 1) { n /= 1000; i++; }
  return (i && n < 100 ? n.toFixed(1) : Math.round(n)) + " " + units[i];
}
/* Offers, arrivals and warnings. Offers are redrawn only when they change, so
   a button never moves while it is pressed. */
function desk(share) {
  const { offers = [], received = [], alerts = [] } = share.desk || {};
  const ids = offers.map(o => o.id).join();
  if (ids !== asked) {
    asked = ids;
    el("offers").replaceChildren(...offers.map(o => {
      const box = make("div", ""), row = make("div", ""), names = make("p", o.names.join(", ") + (o.files > o.names.length ? " …" : ""));
      names.translate = false;
      box.className = "notice";
      row.className = "row";
      box.append(make("strong", o.from + " wants to send " + count(o.files) + " (" + size(o.bytes) + ")"),
        names, row);
      for (const [text, answer] of [["Accept", "accept"], ["Always from this device", "always"], ["Decline", "decline"]]) {
        const b = make("button", text);
        b.onclick = () => task("", async () => { await invoke("answer_offer", { id: o.id, answer }); await refresh(); });
        row.append(b);
      }
      return box;
    }));
  }
  el("alerts").hidden = !alerts.length;
  el("alerts").replaceChildren(...alerts.slice(0, 3).map(a => make("p", a)));
  el("receivedBox").hidden = !share.inbox;
  el("received").replaceChildren(...(received.length
    ? received.slice(0, 8).map(f => { const li = make("li", ""); li.append(plain(f.path + " · " + size(f.bytes) + " · " + f.from)); return li; })
    : [make("li", "Nothing yet.")]));
}
async function drawQr(node, text) {
  const code = await invoke("qr", { text });
  const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
  path.setAttribute("d", code.path);
  node.setAttribute("viewBox", `0 0 ${code.size} ${code.size}`);
  node.replaceChildren(path);
}
const day = at => new Date(at * 1000).toLocaleString([], { dateStyle: "medium", timeStyle: "short" });
const may = { read: "read", drop: "send only", write: "read and write" };
const did = { open: "opened the share", download: "downloaded", upload: "sent", refused: "used a wrong key", offer: "asked to send", accepted: "was accepted", declined: "was declined" };
async function people() {
  const all = await invoke("access_list");
  const off = (text, name) => {
    const li = make("li", ""), b = make("button", "Turn off");
    li.append(plain(text), " ");
    b.setAttribute("aria-label", "Turn off " + name);
    b.onclick = () => task("", async () => { await invoke("access_revoke", { name }); await people(); });
    li.append(b);
    return li;
  };
  const rows = all.keys.map(k => off(k.name + " · " + (k.path ? tr("link to") + " " + k.path : tr(may[k.role] || k.role))
    + (k.expired ? " · " + tr("expired") : k.expires ? " · " + tr("until") + " " + day(k.expires) : ""), k.name))
    .concat(all.trusted.map(t => off(t.name + " · " + tr("files accepted without asking"), t.name)));
  el("keys").replaceChildren(...(rows.length ? rows : [make("li", "No device keys yet. Everyone uses the key above.")]));
  const seen = [...all.log].sort((a, b) => b.at - a.at).slice(0, 20);
  el("log").replaceChildren(...(seen.length ? seen.map(e => make("li", day(e.at) + " · " + e.device + " " + tr(did[e.what] || e.what)
    + (e.path ? " " + e.path : ""))) : [make("li", tr("Nobody has used this share yet."))]));
}
async function refresh() {
  const state = await invoke("share_status");
  if (!state.available) throw Error("Place the Jalantol agent executable next to the desktop app.");
  // Offer the last folder once, as soon as the page is unlocked.
  if (!filled && !state.locked) filled = true;
  else state.saved = null;
  if (state.saved && !state.running) {
    el("folder").value = state.saved.folder;
    el("inbox").checked = !!state.saved.inbox;
    el("write").checked = !!state.saved.write && !state.saved.inbox;
    el("read").checked = !state.saved.write && !state.saved.inbox;
    el("ask").checked = !!state.saved.ask;
    el("tailscale").checked = !!state.saved.tailscale;
    el("keep").checked = !!state.saved.keep;
  }
  if (!state.locked) want(state);
  show(state);
  el("askRow").hidden = !el("inbox").checked;
}
// Once: what the send window asked for.
function want(state) {
  const folder = wanted.get("folder"), link = wanted.get("link");
  wanted.delete("folder");
  wanted.delete("link");
  if (folder && !state.running) el("folder").value = folder;
  if (folder && state.running && folder !== state.running.folder) el("message").textContent = "Stop the current share to share another folder.";
  if (!link) return;
  el("linkFile").value = link;
  el("linkBox").open = true;
  if (state.running) return;
  el("folder").value = link.replace(/[\\/][^\\/]*$/, "") || "/";
  el("message").textContent = "Start sharing this file's folder, then make the link. The link opens only this file.";
}
async function copy(id) {
  const text = el(id).value, secret = id !== "url";
  try { await (secret ? invoke("copy_secret", { text }) : navigator.clipboard.writeText(text)); }
  catch {
    const field = el(id), type = field.type;
    field.type = "text";
    field.select();
    document.execCommand("copy");
    field.type = type;
  }
  el("message").textContent = secret ? "Copied. The clipboard is cleared after a minute." : "Address copied.";
}
el("choose").onclick = () => task("", async () => {
  const path = await invoke("pick", { client: false, purpose: "share" });
  if (path) el("folder").value = path;
});
el("start").onclick = () => task("Starting the share…", async () => {
  const options = { folder: el("folder").value, write: el("write").checked, tailscale: el("tailscale").checked, keep: el("keep").checked,
    inbox: el("inbox").checked, ask: el("inbox").checked && el("ask").checked };
  await invoke("start_share", { options });
  await refresh();
});
el("stop").onclick = el("lockedStop").onclick = () => task("Letting open transfers finish…", async () => {
  await invoke("stop_share");
  await refresh();
});
el("unlock").onclick = () => task("Waiting for this computer's sign-in…", async () => {
  await invoke("unlock");
  await refresh();
});
el("tailscale").onchange = firewall;
for (const id of ["read", "write", "inbox"]) el(id).onchange = () => (el("askRow").hidden = !el("inbox").checked);
el("sendFiles").onclick = () => invoke("open_send_window", { paths: [] });
el("openFolder").onclick = () => task("", () => invoke("open_shared_folder"));
el("showQr").onclick = () => task("", async () => {
  const open = el("qrBox").hidden;
  if (open) await drawQr(el("qr"), el("url").value + "#k=" + el("key").value);
  else el("qr").replaceChildren();
  el("qrBox").hidden = !open;
  el("showQr").setAttribute("aria-expanded", String(open));
});
el("chooseLink").onclick = () => task("", async () => { const f = await invoke("pick_file"); if (f) el("linkFile").value = f; });
el("makeLink").onclick = () => task("", async () => {
  if (!el("linkFile").value) throw "Choose a file first.";
  el("link").value = await invoke("make_link", { file: el("linkFile").value, expires: el("linkFor").value, once: el("linkOnce").checked });
  await drawQr(el("linkQr"), el("link").value);
  el("linkMade").hidden = false;
});
el("copyLink").onclick = () => copy("link");
el("accessBox").ontoggle = () => {
  if (el("accessBox").open) people().catch(e => (el("message").textContent = String(e)));
  else { el("newKey").value = ""; el("keyMade").hidden = true; }
};
el("addKey").onclick = () => task("", async () => {
  if (!el("keyName").value.trim()) throw "Give the key a name, such as the device it is for.";
  el("newKey").value = await invoke("access_add", { key: { name: el("keyName").value, role: el("keyRole").value, device: el("keyDevice").value, expires: el("keyFor").value } });
  el("keyMade").hidden = false;
  el("keyName").value = el("keyDevice").value = "";
  await people();
});
el("copyNew").onclick = () => copy("newKey");
window.__TAURI__.webview.getCurrentWebview().onDragDropEvent(({ payload }) => {
  if (payload.type === "drop") invoke("open_send_window", { paths: payload.paths });
});
// Using this page counts as activity for the dashboard's inactivity lock.
let pinged = 0;
for (const type of ["pointerdown", "keydown"]) addEventListener(type, () => {
  if (Date.now() - pinged < 30000) return;
  pinged = Date.now();
  invoke("share_activity").catch(() => {});
}, { passive: true });
el("open").onclick = () => task("", () => invoke("open_share"));
el("copyUrl").onclick = () => copy("url");
el("copyKey").onclick = () => copy("key");
el("reveal").onclick = () => {
  const hidden = el("key").type === "password";
  el("key").type = hidden ? "text" : "password";
  el("reveal").textContent = hidden ? "Hide" : "Show";
  el("reveal").setAttribute("aria-pressed", String(hidden));
};
// Notice a share that stopped on its own (folder removed, Tailscale down).
setInterval(() => { if (!busy && !document.hidden) refresh().catch(() => {}); }, 3000);
// The window may come back from the tray after the desktop locked: hide the
// key while away, and ask again the moment the page is seen, not 5 s later.
function away() {
  el("key").type = "password";
  el("reveal").textContent = "Show";
  el("reveal").setAttribute("aria-pressed", "false");
  el("qr").replaceChildren();
  el("qrBox").hidden = true;
  el("showQr").setAttribute("aria-expanded", "false");
}
function back() { if (!busy) refresh().catch(() => {}); }
document.addEventListener("visibilitychange", () => document.hidden ? away() : back());
addEventListener("blur", away);
addEventListener("focus", back);
task("", refresh);
