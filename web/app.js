'use strict';
const el = id => document.getElementById(id);
let key = sessionStorage.getItem('jtKey') || '', current = '', request = 0;
let listing, page = 0;
const perPage = 100;
// Paths ticked in the current folder or search, for one ZIP download.
const picked = new Map();
let statusTimer = null;
function flashStatus(text, ms = 3500) {
  clearTimeout(statusTimer);
  el('status').textContent = text;
  statusTimer = setTimeout(() => {
    if (el('status').textContent === text) el('status').textContent = '';
  }, ms);
}
const dates = new Intl.DateTimeFormat(undefined, {dateStyle:'medium',timeStyle:'short'});
document.querySelectorAll('.host').forEach(node => node.textContent = location.host);

function icon(id) {
  const svg = document.createElementNS('http://www.w3.org/2000/svg','svg');
  svg.setAttribute('class','icon');
  const use = document.createElementNS(svg.namespaceURI,'use');
  use.setAttribute('href','#' + id);
  svg.append(use);
  return svg;
}

async function api(url) {
  let res;
  try {
    res = await fetch(url, {
      headers: {Authorization: 'Bearer ' + key},
      redirect: 'error'
    });
  } catch {
    throw new Error('Cannot reach ' + location.host + ' — check that Tailscale is connected and jalantol serve is still running.');
  }
  if (res.status === 401) forget();
  if (!res.ok) throw new Error(await res.text() || 'Connection failed');
  return res;
}

function hideKey() {
  const input = el('key');
  if (input) input.type = 'password';
  const toggle = el('toggleKey');
  if (toggle) {
    toggle.textContent = 'Show';
    toggle.setAttribute('aria-label', 'Show access key');
  }
}

// The key lives in this tab only, so a refresh does not ask for it again.
function forget() {
  key = '';
  sessionStorage.removeItem('jtKey');
  clearTimeout(idleTimer);
  idleTimer = null;
  cancelled = true;
  stopHashing?.();
  active?.abort();
  closePreview();
  picked.clear();
  listing = null;
  if (el('rows')) el('rows').replaceChildren();
  if (el('failures')) el('failures').replaceChildren();
  if (el('transfers')) el('transfers').hidden = true;
  hideKey();
  el('gate').hidden = false;
  el('browser').hidden = el('leave').hidden = true;
}

function download(path) {
  flashStatus('Starting download…');
  const form = el('save');
  form.elements.key.value = key;
  form.elements.path.value = path;
  form.submit();
  form.reset();
}

function size(n) {
  let i = 0;
  while (n >= 1024 && i < 5) { n /= 1024; i++; }
  return n.toFixed(i ? 1 : 0) + ' ' + ['B','KB','MB','GB','TB','PB'][i];
}

function render(data) {
  listing = data;
  const dropOnly = !!data.drop_only;
  el('drop').hidden = !data.write;
  el('title').textContent = data.folder || 'Shared files';
  el('mode').textContent = dropOnly ? 'Drop-only inbox' : data.write ? 'Read & write' : 'Read only';
  el('upload').hidden = !data.write;
  if (el('uploadFolder')) el('uploadFolder').hidden = !data.write;
  document.querySelector('.tools').hidden = dropOnly;
  document.querySelector('.deep').hidden = dropOnly;
  const nav = el('crumbs');
  nav.replaceChildren();
  const parts = current ? current.split('/') : [];
  ['Home', ...parts].forEach((part, index) => {
    const button = document.createElement('button');
    button.textContent = part;
    button.onclick = () => browse(parts.slice(0,index).join('/'));
    if (index) nav.append(' / ');
    nav.append(button);
  });
  draw();
}

const PREVIEW_IMG = /\.(png|jpe?g|webp|gif|svg)$/i;
const PREVIEW_TXT = /\.(txt|md|json|csv|log|ya?ml|toml|ini|conf|sh|ps1|py|rs|js|ts|css|html?)$/i;
const PREVIEW_PDF = /\.pdf$/i;
function previewKind(file) {
  if (file.dir) return null;
  if (PREVIEW_IMG.test(file.path) && file.size <= 10 * 1024 * 1024) return 'image';
  if (PREVIEW_PDF.test(file.path) && file.size <= 10 * 1024 * 1024) return 'pdf';
  if (PREVIEW_TXT.test(file.path) && file.size <= 1024 * 1024) return 'text';
  return null;
}

let previewUrl = null;
function closePreview() {
  if (previewUrl) { URL.revokeObjectURL(previewUrl); previewUrl = null; }
  const dlg = el('previewModal');
  if (dlg?.open) dlg.close();
  if (el('previewBody')) el('previewBody').replaceChildren();
}
if (el('previewClose')) el('previewClose').onclick = closePreview;
if (el('previewModal')) el('previewModal').addEventListener('close', () => {
  if (previewUrl) { URL.revokeObjectURL(previewUrl); previewUrl = null; }
});

async function openPreview(file, kind) {
  const dlg = el('previewModal');
  if (!dlg) return download(file.path);
  closePreview();
  const fileName = file.path.split('/').pop();
  el('previewTitle').textContent = fileName;
  el('previewDownload').onclick = () => download(file.path);
  el('previewBody').textContent = 'Loading preview…';
  dlg.showModal();
  try {
    const res = await api('/file?' + new URLSearchParams({path: file.path}));
    if (kind === 'text') {
      const text = await res.text();
      const pre = document.createElement('pre');
      pre.textContent = text;
      el('previewBody').replaceChildren(pre);
      previewUrl = URL.createObjectURL(new Blob([text], {type: 'text/plain;charset=utf-8'}));
    } else {
      const raw = await res.blob();
      const mime = kind === 'pdf' ? 'application/pdf'
        : /\.svg$/i.test(file.path) ? 'image/svg+xml'
        : /\.png$/i.test(file.path) ? 'image/png'
        : /\.webp$/i.test(file.path) ? 'image/webp'
        : /\.gif$/i.test(file.path) ? 'image/gif' : 'image/jpeg';
      previewUrl = URL.createObjectURL(new Blob([raw], {type: mime}));
      if (kind === 'pdf') {
        const frame = document.createElement('iframe');
        frame.src = previewUrl;
        frame.title = file.path;
        el('previewBody').replaceChildren(frame);
      } else {
        const img = document.createElement('img');
        img.src = previewUrl;
        img.alt = file.path;
        el('previewBody').replaceChildren(img);
      }
    }
    // Save directly from the already-fetched Blob instead of re-downloading
    // from the host (also works when the share used --once).
    el('previewDownload').onclick = () => {
      if (!previewUrl) return download(file.path);
      const a = document.createElement('a');
      a.href = previewUrl;
      a.download = fileName;
      document.body.append(a);
      a.click();
      a.remove();
    };
  } catch (e) {
    el('previewBody').textContent = 'Preview unavailable: ' + e.message;
  }
}

function downloadZipPaths(paths) {
  flashStatus('Preparing ZIP download…', 5000);
  const form = el('archive');
  form.elements.key.value = key;
  form.elements.paths.value = JSON.stringify(paths);
  form.submit();
  form.reset();
}

function draw() {
  const term = el('filter').value.trim();
  const n = listing.total;
  const start = page * perPage;
  const rows = document.createDocumentFragment();
  for (const file of listing.entries) {
    // Search results from subfolders show where they are.
    const name = current ? file.path.slice(current.length + 1) : file.path;
    const item = document.createElement('div');
    item.className = 'item';
    const pick = document.createElement('input');
    pick.type = 'checkbox';
    pick.checked = picked.has(file.path);
    pick.setAttribute('aria-label', 'Select ' + name);
    pick.onchange = () => {
      pick.checked ? picked.set(file.path, {dir: !!file.dir, size: file.size || 0}) : picked.delete(file.path);
      selection();
    };
    const row = document.createElement('button');
    row.className = 'row';
    const label = document.createElement('span');
    label.textContent = name;
    row.append(icon(file.dir ? 'folder' : 'file'),label);
    const modified = document.createElement('time');
    modified.textContent = file.modified ? dates.format(file.modified * 1000) : '';
    row.append(modified);
    if (!file.dir) {
      const bytes = document.createElement('span');
      bytes.className = 'bytes';
      bytes.textContent = size(file.size);
      row.append(bytes);
    }
    row.title = file.dir ? 'Open folder' : 'Download file';
    row.append(icon(file.dir ? 'arrow' : 'down'));
    row.onclick = () => file.dir ? browse(file.path) : download(file.path);
    item.append(pick, row);
    if (file.dir) {
      const zipBtn = document.createElement('button');
      zipBtn.type = 'button';
      zipBtn.className = 'row-action';
      zipBtn.textContent = 'ZIP';
      zipBtn.title = 'Download folder as ZIP';
      zipBtn.onclick = () => downloadZipPaths([file.path]);
      item.append(zipBtn);
    } else {
      const kind = previewKind(file);
      if (kind) {
        const pv = document.createElement('button');
        pv.type = 'button';
        pv.className = 'row-action';
        pv.textContent = 'Preview';
        pv.title = 'Preview file';
        pv.onclick = () => openPreview(file, kind);
        item.append(pv);
      }
    }
    rows.append(item);
  }
  if (!n) {
    const empty = document.createElement('p');
    empty.className = 'empty';
    empty.textContent = listing.drop_only
      ? 'Drop-only inbox — upload or drop files above. Existing files stay private.'
      : term ? (el('deep').checked ? 'No matches here or in subfolders.' : 'No matches in this folder.') : 'No files to show in this folder.';
    rows.append(empty);
  }
  el('rows').replaceChildren(rows);
  el('all').hidden = !listing.entries.length;
  el('all').textContent = listing.entries.length && listing.entries.every(f => picked.has(f.path))
    ? 'Unselect page' : 'Select page';
  el('pages').hidden = n <= perPage;
  el('previous').disabled = page === 0;
  el('next').disabled = start + perPage >= n;
  const range = n > perPage ? (start+1) + '–' + Math.min(n,start+perPage) + ' of ' : '';
  el('count').textContent = range + n + (n === 1 ? ' item' : ' items') +
    (listing.truncated ? ' · search stopped early, narrow it' : '') +
    (listing.skipped ? ' · ' + listing.skipped + ' hidden or unsupported' : '') +
    (listing.unreadable?.length ? ' · ' + listing.unreadable.length + ' unreadable' : '');
  selection();
}

function selection() {
  el('selection').hidden = !picked.size;
  let bytes = 0, dirs = 0;
  for (const meta of picked.values()) {
    if (meta.dir) dirs++;
    else bytes += meta.size;
  }
  const extra = [];
  if (bytes > 0) extra.push(size(bytes));
  if (dirs > 0) extra.push((bytes > 0 ? '+ ' : '') + dirs + (dirs === 1 ? ' folder' : ' folders'));
  el('selected').textContent = picked.size + ' selected' + (extra.length ? ' · ' + extra.join(' ') : '');
  if (listing) {
    el('all').textContent = listing.entries.length && listing.entries.every(f => picked.has(f.path))
      ? 'Unselect page' : 'Select page';
  }
}

function clearSelection() {
  picked.clear();
  if (listing) draw();
}

el('clear').onclick = clearSelection;
el('all').onclick = () => {
  const every = listing.entries.every(f => picked.has(f.path));
  for (const f of listing.entries) every ? picked.delete(f.path) : picked.set(f.path, {dir: !!f.dir, size: f.size || 0});
  draw();
};
el('zip').onclick = () => downloadZipPaths([...picked.keys()]);

let typing;
const restart = () => { page = 0; load(current); };
el('filter').oninput = () => { clearTimeout(typing); typing = setTimeout(restart, 250); };
el('sort').onchange = restart;
el('deep').onchange = () => { if (el('filter').value.trim()) restart(); };
el('next').onclick = async () => { page++; await load(current); el('filter').scrollIntoView(); };
el('previous').onclick = async () => { page--; await load(current); el('filter').scrollIntoView(); };

// The folder is part of the address, so Back and refresh keep their place.
function folderFromAddress() {
  try { return location.hash.slice(2).split('/').map(decodeURIComponent).join('/'); }
  catch { return ''; }
}
function browse(path) {
  const hash = '#/' + path.split('/').map(encodeURIComponent).join('/');
  if (location.hash === hash || (!path && !location.hash)) return load(path);
  location.hash = hash;
}
addEventListener('hashchange', () => { if (key) load(folderFromAddress()); });

async function load(path) {
  const seq = ++request;
  if (current !== path) { page = 0; el('filter').value = ''; picked.clear(); }
  current = path;
  el('status').textContent = 'Loading folder…';
  try {
    const query = new URLSearchParams({
      path, limit: perPage, offset: page * perPage, sort: el('sort').value,
      q: el('filter').value.trim(), deep: el('deep').checked
    });
    const data = await (await api('/list?' + query)).json();
    if (seq !== request) return;
    // The folder shrank under us: show its last page instead of an empty one.
    if (page && !data.entries.length) {
      page = Math.max(0, Math.ceil(data.total / perPage) - 1);
      return load(path);
    }
    sessionStorage.setItem('jtKey', key);
    bumpIdle();
    render(data);
    el('gate').hidden = true;
    el('key').value = '';
    hideKey();
    el('browser').hidden = el('leave').hidden = false;
    el('status').textContent = '';
  } catch (error) {
    if (seq === request) el(el('gate').hidden ? 'status' : 'error').textContent = error.message;
  }
}

if (el('toggleKey')) {
  el('toggleKey').onclick = () => {
    const input = el('key');
    const show = input.type === 'password';
    input.type = show ? 'text' : 'password';
    el('toggleKey').textContent = show ? 'Hide' : 'Show';
    el('toggleKey').setAttribute('aria-label', show ? 'Hide access key' : 'Show access key');
  };
}
el('connect').onsubmit = async event => {
  event.preventDefault();
  key = el('key').value.trim();
  el('error').textContent = '';
  await load(folderFromAddress());
};
el('leave').onclick = () => { forget(); location.href = location.pathname; };
el('reload').onclick = () => load(current);
el('upload').onclick = () => el('picker').click();
el('picker').onchange = event => {
  const selected = Array.from(event.target.files);
  event.target.value = '';
  upload(selected, current);
};
if (el('uploadFolder') && el('folderPicker')) {
  el('uploadFolder').onclick = () => el('folderPicker').click();
  el('folderPicker').onchange = event => {
    const selected = Array.from(event.target.files);
    event.target.value = '';
    upload(selected, current);
  };
}

// The host verifies uploads against this hash. Reuse one Web Worker across
// batches instead of spawning a new thread per file; Cancel terminates it.
let hashWorker = null, stopHashing = null;
function digest(file, progress) {
  if (!globalThis.Worker) return Promise.resolve(null);
  return new Promise(resolve => {
    const worker = hashWorker || (hashWorker = new Worker('/hash-worker.js'));
    let done = false;
    const finish = (hash, kill = false) => {
      if (done) return;
      done = true;
      stopHashing = null;
      worker.onmessage = worker.onerror = null;
      if (kill) { worker.terminate(); hashWorker = null; }
      resolve(hash);
    };
    stopHashing = () => finish(null, true);
    worker.onmessage = ({data}) => 'done' in data ? progress(data.done / file.size) : finish(data.hash);
    worker.onerror = () => finish(null, true);
    worker.postMessage(file);
  });
}

function duration(s) {
  return s >= 3600 ? Math.ceil(s / 3600) + ' h' : s >= 60 ? Math.ceil(s / 60) + ' min' : Math.ceil(s) + ' sec';
}

let active = null, cancelled = false;
const pause = ms => new Promise(done => setTimeout(done, ms));
function sendFile(file, path, hash, sending) {
  return new Promise((resolve, reject) => {
    const xhr = active = new XMLHttpRequest();
    const query = hash ? {path, hash} : {path};
    xhr.open('PUT','/file?' + new URLSearchParams(query));
    xhr.setRequestHeader('Authorization','Bearer ' + key);
    xhr.upload.onprogress = e => {
      if (!e.lengthComputable || !e.total) return;
      el('progress').value = e.loaded/e.total;
      sending(e.loaded);
    };
    xhr.onload = () => {
      if (xhr.status === 201) return resolve();
      const error = new Error(xhr.responseText || 'Upload failed');
      error.status = xhr.status;
      error.retry = [423, 429, 503].includes(xhr.status);
      reject(error);
    };
    xhr.onerror = () => reject(new Error('Connection lost'));
    xhr.onabort = () => reject(new Error('Cancelled'));
    xhr.send(file);
  });
}

function numberedName(rel) {
  const i = rel.lastIndexOf('/');
  const dir = i >= 0 ? rel.slice(0, i + 1) : '';
  const name = i >= 0 ? rel.slice(i + 1) : rel;
  const dot = name.lastIndexOf('.');
  const stem = dot > 0 ? name.slice(0, dot) : name;
  const ext = dot > 0 ? name.slice(dot) : '';
  const m = stem.match(/^(.*) \((\d+)\)$/);
  const nextStem = m ? `${m[1]} (${Number(m[2]) + 1})` : `${stem} (2)`;
  return dir + nextStem + ext;
}

async function upload(files, dir) {
  if (!files.length || !listing?.write || el('upload').disabled) return;
  const failed = [], errors = [], conflicts = [];
  let sent = 0;
  // Bytes still to send, for the time estimate of the whole queue.
  let waiting = files.reduce((n, f) => n + f.size, 0);
  cancelled = false;
  el('upload').disabled = true;
  if (el('uploadFolder')) el('uploadFolder').disabled = true;
  el('transfers').hidden = el('cancel').hidden = el('progress').hidden = false;
  el('failures').replaceChildren();
  el('retry').hidden = true;
  el('retry').onclick = null;
  for (const file of files) {
    if (cancelled) { failed.push(file); continue; }
    const relName = (file._rel || file.webkitRelativePath || file.name).replace(/\\/g, '/').replace(/^\/+/, '');
    const path = dir ? dir + '/' + relName : relName;
    const label = (sent + failed.length + conflicts.length + 1) + ' of ' + files.length + ' · ' + path;
    waiting -= file.size;
    el('progressLabel').textContent = label + ' · checking';
    el('progress').value = 0;
    const hash = await digest(file, done => { el('progress').value = done; });
    if (cancelled) { failed.push(file); continue; }
    el('progressLabel').textContent = label;
    el('progress').value = 0;
    let started = performance.now();
    const sending = loaded => {
      const seconds = (performance.now() - started) / 1000;
      if (seconds < 0.5) return;
      const rate = loaded / seconds;
      el('rate').textContent = size(rate) + '/s · ' + duration((file.size - loaded + waiting) / rate) + ' left';
    };
    try {
      // The host may be busy with other uploads; wait a little and try again.
      for (let attempt = 0; ; attempt++) {
        started = performance.now();
        try { await sendFile(file,path,hash,sending); break; }
        catch (error) {
          if (!error.retry || attempt >= 3 || cancelled) throw error;
          await pause(1000 * 2 ** attempt);
        }
      }
      sent++;
    }
    catch (error) {
      if (error.status === 409) conflicts.push({file, relName, message: error.message});
      else { failed.push(file); errors.push(relName + ' — ' + error.message); }
    }
    finally { active = null; el('rate').textContent = ''; }
  }
  el('cancel').hidden = el('progress').hidden = true;
  el('progressLabel').textContent = (cancelled ? 'Cancelled. ' : '') + 'Uploaded ' + sent + ' of ' + files.length + ' to /' + dir;
  const failBox = el('failures');
  failBox.replaceChildren();
  if (errors.length) {
    const p = document.createElement('div');
    p.textContent = errors.join('\n');
    failBox.append(p);
  }
  for (const c of conflicts) {
    const row = document.createElement('div');
    row.className = 'conflict-row';
    const nextName = numberedName(c.relName);
    const msg = document.createElement('span');
    msg.textContent = c.relName + ' already exists.';
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.textContent = 'Upload as ' + nextName.split('/').pop();
    btn.onclick = () => {
      const renamed = new File([c.file], nextName.split('/').pop(), {type: c.file.type, lastModified: c.file.lastModified});
      renamed._rel = nextName;
      upload([renamed], dir);
    };
    row.append(msg, btn);
    failBox.append(row);
  }
  if (failed.length) {
    el('retry').hidden = false;
    el('retry').onclick = () => upload(failed,dir);
  }
  el('upload').disabled = false;
  if (el('uploadFolder')) el('uploadFolder').disabled = false;
  if (current === dir && key) await load(current);
}
el('cancel').onclick = () => { cancelled = true; stopHashing?.(); active?.abort(); };
async function collectDropped(items) {
  const out = [];
  async function walk(entry, prefix) {
    if (entry.isFile) {
      const f = await new Promise((res, rej) => entry.file(res, rej));
      f._rel = prefix ? prefix + '/' + f.name : f.name;
      out.push(f);
    } else if (entry.isDirectory) {
      const reader = entry.createReader();
      let batch;
      do {
        batch = await new Promise((res, rej) => reader.readEntries(res, rej));
        for (const child of batch) await walk(child, prefix ? prefix + '/' + entry.name : entry.name);
      } while (batch.length);
    }
  }
  for (const item of items) {
    const entry = item.webkitGetAsEntry?.();
    if (entry) await walk(entry, '');
    else { const f = item.getAsFile?.(); if (f) out.push(f); }
  }
  return out;
}
document.ondragover = event => {
  event.preventDefault();
  if (listing?.write && !el('upload').disabled) el('drop').classList.add('active');
};
document.ondragleave = event => { if (!event.relatedTarget) el('drop').classList.remove('active'); };
document.ondrop = async event => {
  event.preventDefault();
  el('drop').classList.remove('active');
  try {
    const items = event.dataTransfer.items ? Array.from(event.dataTransfer.items) : [];
    const files = items.length ? await collectDropped(items) : Array.from(event.dataTransfer.files);
    upload(files, current);
  } catch (e) {
    flashStatus('Could not read dropped files: ' + (e?.message || e), 5000);
  }
};
// Keyboard shortcuts: / focuses search, Backspace goes up a folder, Esc clears selection.
addEventListener('keydown', event => {
  if (el('browser').hidden) return;
  const tag = document.activeElement?.tagName;
  const typing = tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT';
  if (event.key === '/' && !typing && !listing?.drop_only) {
    event.preventDefault();
    el('filter').focus();
  } else if (event.key === 'Backspace' && !typing && current) {
    event.preventDefault();
    const parts = current.split('/');
    parts.pop();
    browse(parts.join('/'));
  } else if (event.key === 'Escape') {
    if (el('previewModal')?.open) closePreview();
    else if (picked.size) clearSelection();
  }
});

// Lock the share tab automatically after 30 minutes of inactivity.
let idleTimer = null;
function bumpIdle() {
  clearTimeout(idleTimer);
  if (key) idleTimer = setTimeout(() => { forget(); el('error').textContent = 'Session locked after 30 minutes of inactivity.'; }, 30 * 60 * 1000);
}
for (const ev of ['pointerdown', 'keydown']) addEventListener(ev, bumpIdle, {passive: true});

if (key) { bumpIdle(); load(folderFromAddress()); }
