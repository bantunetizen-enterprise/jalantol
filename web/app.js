'use strict';
const el = id => document.getElementById(id);
let key = sessionStorage.getItem('jtKey') || '', current = '', request = 0;
// What this key may do, as the host says: {role, folder, ask, path, size, once}.
let me = null;
// A link or QR code carries the key after the #, which browsers never send.
// Take it out of the address bar and history at once.
if (location.hash.startsWith('#k=')) {
  key = location.hash.slice(3);
  history.replaceState(null, '', location.pathname);
}
let listing, page = 0;
const perPage = 100;
// Paths ticked in the current folder or search, for one ZIP download.
const picked = new Set();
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
  const res = await fetch(url, {
    headers: {Authorization: 'Bearer ' + key},
    redirect: 'error'
  });
  if (res.status === 401) forget();
  if (!res.ok) throw new Error(await res.text() || 'Connection failed');
  return res;
}

// The key lives in this tab only, so a refresh does not ask for it again.
function forget() {
  key = '';
  me = null;
  sessionStorage.removeItem('jtKey');
  el('gate').hidden = false;
  el('browser').hidden = el('leave').hidden = el('link').hidden = true;
}

function download(path) {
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
  el('drop').hidden = !data.write;
  el('drop').textContent = 'Drop files here to upload to this folder';
  el('title').textContent = data.folder || 'Shared files';
  el('title').translate = !data.folder;
  el('mode').textContent = data.write ? 'Read & write' : 'Read only';
  el('upload').hidden = !data.write;
  const nav = el('crumbs');
  nav.replaceChildren();
  const parts = current ? current.split('/') : [];
  ['Home', ...parts].forEach((part, index) => {
    const button = document.createElement('button');
    button.textContent = part;
    if (index) button.translate = false;
    button.onclick = () => browse(parts.slice(0,index).join('/'));
    if (index) nav.append(' / ');
    nav.append(button);
  });
  draw();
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
      pick.checked ? picked.add(file.path) : picked.delete(file.path);
      selection();
    };
    const row = document.createElement('button');
    row.className = 'row';
    const label = document.createElement('span');
    label.textContent = name;
    label.translate = false;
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
    rows.append(item);
  }
  if (!n) {
    const empty = document.createElement('p');
    empty.className = 'empty';
    empty.textContent = term ? (el('deep').checked ? 'No matches here or in subfolders.' : 'No matches in this folder.') : 'No files to show in this folder.';
    rows.append(empty);
  }
  el('rows').replaceChildren(rows);
  el('all').hidden = !listing.entries.length;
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
  el('selected').textContent = picked.size + ' selected';
}

function clearSelection() {
  picked.clear();
  if (listing) draw();
}

el('clear').onclick = clearSelection;
el('all').onclick = () => {
  const every = listing.entries.every(f => picked.has(f.path));
  for (const f of listing.entries) every ? picked.delete(f.path) : picked.add(f.path);
  draw();
};
el('zip').onclick = () => {
  const form = el('archive');
  form.elements.key.value = key;
  form.elements.paths.value = JSON.stringify([...picked]);
  form.submit();
  form.reset();
};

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

// Opens the page that fits the key: a folder, an inbox or one linked file.
async function enter() {
  if (me) return true;
  me = await (await api('/whoami')).json();
  sessionStorage.setItem('jtKey', key);
  el('key').value = '';
  if (me.role !== 'drop' && me.path === null) return true;
  el('gate').hidden = true;
  if (me.path !== null) {
    el('link').hidden = false;
    el('linkName').textContent = me.path.split('/').pop();
    el('linkInfo').textContent = me.size === null ? 'This file is no longer there.' : size(me.size);
    el('linkGet').disabled = me.size === null;
    el('linkNote').textContent = me.once ? 'This link works for one download.' : '';
    return false;
  }
  el('browser').hidden = el('leave').hidden = false;
  el('inboxNote').hidden = false;
  document.querySelector('.tools').hidden = document.querySelector('.deep').hidden = el('files').hidden = true;
  el('title').textContent = me.folder;
  el('title').translate = false;
  el('mode').textContent = 'Inbox';
  el('upload').hidden = el('drop').hidden = false;
  el('drop').textContent = 'Drop files here to send them';
  listing = {write: true, entries: []};
  return false;
}
el('linkGet').onclick = () => {
  download(me.path);
  if (me.once) { el('linkGet').disabled = true; el('linkNote').textContent = 'Downloading. This link is used up when the download finishes.'; }
};

async function load(path) {
  const seq = ++request;
  if (current !== path) { page = 0; el('filter').value = ''; picked.clear(); }
  current = path;
  el('status').textContent = 'Loading folder…';
  try {
    if (!await enter()) return;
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
    render(data);
    el('gate').hidden = true;
    el('key').value = '';
    el('browser').hidden = el('leave').hidden = false;
    el('status').textContent = '';
  } catch (error) {
    if (seq === request) el(el('gate').hidden ? 'status' : 'error').textContent = error.message;
  }
}

el('connect').onsubmit = async event => {
  event.preventDefault();
  key = el('key').value.trim();
  me = null;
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

// The host verifies uploads against this hash. Hashing reads the file twice, so
// very large files are sent without one.
const hashLimit = 2 * 1024 * 1024 * 1024;
let stopHashing = null;
function digest(file, progress) {
  if (!globalThis.Worker || file.size > hashLimit) return Promise.resolve(null);
  return new Promise(resolve => {
    const worker = new Worker('/hash-worker.js');
    const finish = hash => { worker.terminate(); stopHashing = null; resolve(hash); };
    stopHashing = () => finish(null);
    worker.onmessage = ({data}) => 'done' in data ? progress(data.done / file.size) : finish(data.hash);
    worker.onerror = () => finish(null);
    worker.postMessage(file);
  });
}

function duration(s) {
  return s >= 3600 ? Math.ceil(s / 3600) + ' h' : s >= 60 ? Math.ceil(s / 60) + ' min' : Math.ceil(s) + ' sec';
}

let active = null, cancelled = false;
const pause = ms => new Promise(done => setTimeout(done, ms));
// An inbox may want its owner to accept the files first.
async function offer(files) {
  if (!me?.ask) return null;
  const ask = async (url, options) => {
    const res = await fetch(url, {...options, headers: {Authorization: 'Bearer ' + key, 'Content-Type': 'application/json'}, redirect: 'error'});
    if (!res.ok) throw new Error(await res.text() || 'Connection failed');
    return res.json();
  };
  el('progressLabel').textContent = 'Waiting for someone on the other device to accept…';
  let made = await ask('/offer', {method: 'POST', body: JSON.stringify({
    files: files.length, bytes: files.reduce((n, f) => n + f.size, 0), names: files.slice(0, 5).map(f => f.name)
  })});
  while (made.state === 'waiting' && !cancelled) made = await ask('/offer?offer=' + made.id);
  if (cancelled) throw new Error('Cancelled');
  if (made.state !== 'accepted') throw new Error('The other device did not accept these files');
  return made.id;
}
function sendFile(file, path, hash, sending, offered) {
  return new Promise((resolve, reject) => {
    const xhr = active = new XMLHttpRequest();
    const query = hash ? {path, hash} : {path};
    if (offered) query.offer = offered;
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
      error.retry = [423, 429, 503].includes(xhr.status);
      reject(error);
    };
    xhr.onerror = () => reject(new Error('Connection lost'));
    xhr.onabort = () => reject(new Error('Cancelled'));
    xhr.send(file);
  });
}

async function upload(files, dir) {
  if (!files.length || !listing?.write || el('upload').disabled) return;
  const failed = [], errors = [];
  let sent = 0;
  // Bytes still to send, for the time estimate of the whole queue.
  let waiting = files.reduce((n, f) => n + f.size, 0);
  cancelled = false;
  el('upload').disabled = true;
  el('transfers').hidden = el('cancel').hidden = el('progress').hidden = false;
  el('failures').textContent = '';
  el('retry').hidden = true;
  el('retry').onclick = null;
  let offered = null;
  try { offered = await offer(files); }
  catch (error) { cancelled = true; errors.push(error.message); }
  for (const file of files) {
    if (cancelled) { failed.push(file); continue; }
    const path = dir ? dir + '/' + file.name : file.name;
    const label = (sent + failed.length + 1) + ' of ' + files.length + ' · ' + path;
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
        try { await sendFile(file,path,hash,sending,offered); break; }
        catch (error) {
          if (!error.retry || attempt >= 3 || cancelled) throw error;
          await pause(1000 * 2 ** attempt);
        }
      }
      sent++;
    }
    catch (error) { failed.push(file); errors.push(file.name + ' — ' + error.message); }
    finally { active = null; el('rate').textContent = ''; }
  }
  el('cancel').hidden = el('progress').hidden = true;
  el('progressLabel').textContent = (cancelled && !errors.length ? 'Cancelled. ' : '') + 'Uploaded ' + sent + ' of ' + files.length + ' to ' + (me?.role === 'drop' ? me.folder : '/' + dir);
  el('failures').textContent = errors.join('\n');
  if (failed.length) {
    el('retry').hidden = false;
    el('retry').onclick = () => upload(failed,dir);
  }
  el('upload').disabled = false;
  if (me?.role !== 'drop' && current === dir && key) await load(current);
}
el('cancel').onclick = () => { cancelled = true; stopHashing?.(); active?.abort(); };
document.ondragover = event => {
  event.preventDefault();
  if (listing?.write && !el('upload').disabled) el('drop').classList.add('active');
};
document.ondragleave = event => { if (!event.relatedTarget) el('drop').classList.remove('active'); };
document.ondrop = event => {
  event.preventDefault();
  el('drop').classList.remove('active');
  upload(Array.from(event.dataTransfer.files), current);
};

if (key) load(folderFromAddress());
