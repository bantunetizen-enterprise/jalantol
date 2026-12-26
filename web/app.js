'use strict';
const el = id => document.getElementById(id);
let key = sessionStorage.getItem('jtKey') || '', current = '', request = 0;
let listing, page = 0;
const perPage = 100;
// Paths ticked in the current folder or search, for one ZIP download.
const picked = new Map();
let statusTimer = null, countdownTimer = null, catFilter = 'all';
const isTouchDevice = () =>
  !!(window.matchMedia?.('(pointer: coarse)')?.matches || navigator.maxTouchPoints > 0);
function fmtCountdown(expiresAt) {
  const left = Math.max(0, Math.floor(expiresAt - Date.now() / 1000));
  if (left <= 0) return 'Stopping soon';
  if (left < 60) return 'Stops in <1m';
  if (left < 3600) return 'Stops in ' + Math.ceil(left / 60) + 'm';
  const h = Math.floor(left / 3600), m = Math.ceil((left % 3600) / 60);
  return m ? `Stops in ${h}h ${m}m` : `Stops in ${h}h`;
}
function updateModeText() {
  if (!listing) return;
  const parts = [listing.drop_only ? 'Drop-only inbox' : listing.write ? 'Read & write' : 'Read only'];
  if (listing.once) parts.push('1 download left');
  if (listing.expires_at) {
    parts.push(fmtCountdown(listing.expires_at));
    if (listing.expires_at <= Date.now() / 1000) {
      clearInterval(countdownTimer);
      countdownTimer = null;
    }
  }
  el('mode').textContent = parts.join(' · ');
}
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

function sanitizeKey(raw) {
  return raw.trim().replace(/^access key:\s*/i, '').trim().replace(/^["']|["']$/g, '').trim();
}
// The key lives in this tab only, so a refresh does not ask for it again.
function forget() {
  key = '';
  sessionStorage.removeItem('jtKey');
  clearTimeout(idleTimer);
  idleTimer = null;
  clearTimeout(typing);
  typing = null;
  clearTimeout(statusTimer);
  statusTimer = null;
  clearInterval(countdownTimer);
  countdownTimer = null;
  catFilter = 'all';
  cancelled = true;
  stopHashing?.();
  if (hashWorker) { hashWorker.terminate(); hashWorker = null; }
  active?.abort();
  closePreview();
  if (el('noteModal')?.open) el('noteModal').close();
  picked.clear();
  sentThisSession.length = 0;
  sentTotal = 0;
  listing = null;
  if (el('retry')) { el('retry').hidden = true; el('retry').onclick = null; }
  if (el('rows')) el('rows').replaceChildren();
  if (el('failures')) el('failures').replaceChildren();
  if (el('transfers')) el('transfers').hidden = true;
  if (el('upload')) el('upload').disabled = false;
  if (el('takePhoto')) el('takePhoto').disabled = false;
  if (el('uploadFolder')) el('uploadFolder').disabled = false;
  if (el('sendNote')) el('sendNote').disabled = false;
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

const sentThisSession = [];
let sentTotal = 0;
function recordSent(path, sizeBytes) {
  sentTotal++;
  sentThisSession.unshift({path, size: sizeBytes});
  if (sentThisSession.length > 200) sentThisSession.length = 200;
}
function render(data) {
  listing = data;
  catFilter = 'all';
  const dropOnly = !!data.drop_only;
  el('drop').hidden = !data.write;
  if (el('dropInbox')) el('dropInbox').hidden = !dropOnly;
  el('title').textContent = data.folder || 'Shared files';
  updateModeText();
  clearInterval(countdownTimer);
  countdownTimer = data.expires_at ? setInterval(updateModeText, 15000) : null;
  el('upload').hidden = !data.write;
  if (el('takePhoto')) el('takePhoto').hidden = !(data.write && isTouchDevice());
  if (el('uploadFolder')) el('uploadFolder').hidden = !data.write;
  if (el('sendNote')) el('sendNote').hidden = !data.write;
  if (el('catBar') && dropOnly) el('catBar').hidden = true;
  document.querySelector('.tools').hidden = dropOnly;
  document.querySelector('.deep').hidden = dropOnly;
  if (el('panelHead')) el('panelHead').hidden = dropOnly;
  if (el('panelFoot')) el('panelFoot').hidden = dropOnly;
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
const PREVIEW_AUD = /\.(mp3|wav|m4a|ogg|flac|aac)$/i;
const PREVIEW_VID = /\.(mp4|webm|mov)$/i;
function previewMime(path, kind) {
  if (kind === 'pdf') return 'application/pdf';
  const ext = (path.match(/\.([a-z0-9]+)$/i)?.[1] || '').toLowerCase();
  const map = {
    svg: 'image/svg+xml', png: 'image/png', webp: 'image/webp', gif: 'image/gif',
    jpg: 'image/jpeg', jpeg: 'image/jpeg',
    mp3: 'audio/mpeg', wav: 'audio/wav', m4a: 'audio/mp4', ogg: 'audio/ogg',
    flac: 'audio/flac', aac: 'audio/aac',
    mp4: 'video/mp4', webm: 'video/webm', mov: 'video/quicktime'
  };
  return map[ext] || (kind === 'audio' ? 'audio/mpeg' : kind === 'video' ? 'video/mp4' : 'image/jpeg');
}
function previewKind(file) {
  if (file.dir) return null;
  if (PREVIEW_IMG.test(file.path) && file.size <= 15 * 1024 * 1024) return 'image';
  if (PREVIEW_PDF.test(file.path) && file.size <= 15 * 1024 * 1024) return 'pdf';
  if (PREVIEW_TXT.test(file.path) && file.size <= 1024 * 1024) return 'text';
  if (PREVIEW_AUD.test(file.path) && file.size <= 30 * 1024 * 1024) return 'audio';
  if (PREVIEW_VID.test(file.path) && file.size <= 60 * 1024 * 1024) return 'video';
  return null;
}

let previewUrl = null, previewSeq = 0, previewAbort = null, previewCurrentPath = null;
function clearPreviewMedia() {
  previewAbort?.abort();
  previewAbort = null;
  if (previewUrl) { URL.revokeObjectURL(previewUrl); previewUrl = null; }
  if (el('previewBody')) el('previewBody').replaceChildren();
  if (el('previewCopy')) el('previewCopy').hidden = true;
}
function closePreview() {
  previewSeq++;
  previewCurrentPath = null;
  clearPreviewMedia();
  const dlg = el('previewModal');
  if (dlg?.open) dlg.close();
}
if (el('previewClose')) el('previewClose').onclick = closePreview;
if (el('previewModal')) el('previewModal').addEventListener('close', () => {
  if (el('previewModal').open) return;
  previewSeq++;
  previewCurrentPath = null;
  clearPreviewMedia();
});
function visibleEntries() {
  const entries = listing?.entries || [];
  return catFilter === 'all'
    ? entries
    : entries.filter(f => !f.dir && fileCategory(f) === catFilter);
}
function previewableList() {
  return visibleEntries().map(f => ({file: f, kind: previewKind(f)})).filter(x => x.kind);
}
function stepPreview(delta) {
  const list = previewableList();
  const idx = list.findIndex(x => x.file.path === previewCurrentPath);
  if (idx < 0 || list.length < 2) return;
  const next = list[(idx + delta + list.length) % list.length];
  openPreview(next.file, next.kind);
}
if (el('previewPrev')) el('previewPrev').onclick = () => stepPreview(-1);
if (el('previewNext')) el('previewNext').onclick = () => stepPreview(1);

async function openPreview(file, kind) {
  const dlg = el('previewModal');
  if (!dlg) return download(file.path);
  const seq = ++previewSeq;
  clearPreviewMedia();
  previewCurrentPath = file.path;
  const list = previewableList();
  const pos = list.findIndex(x => x.file.path === file.path);
  const multi = list.length > 1;
  if (el('previewPrev')) el('previewPrev').hidden = !multi;
  if (el('previewNext')) el('previewNext').hidden = !multi;
  const fileName = file.path.split('/').pop();
  el('previewTitle').textContent = multi && pos >= 0 ? `${fileName} · ${pos + 1} of ${list.length}` : fileName;
  el('previewDownload').onclick = () => download(file.path);
  el('previewBody').textContent = 'Loading preview…';
  if (!dlg.open) dlg.showModal();
  const controller = previewAbort = new AbortController();
  try {
    const res = await fetch('/file?' + new URLSearchParams({path: file.path}), {
      headers: {Authorization: 'Bearer ' + key},
      redirect: 'error',
      signal: controller.signal
    });
    if (res.status === 401) { forget(); return; }
    if (!res.ok) throw new Error(await res.text() || 'Preview failed');
    if (seq !== previewSeq || !dlg.open) return;
    if (kind === 'text') {
      const text = await res.text();
      if (seq !== previewSeq || !dlg.open) return;
      const pre = document.createElement('pre');
      pre.textContent = text;
      el('previewBody').replaceChildren(pre);
      previewUrl = URL.createObjectURL(new Blob([text], {type: 'text/plain;charset=utf-8'}));
      if (el('previewCopy')) {
        el('previewCopy').hidden = false;
        el('previewCopy').onclick = async () => {
          try { await navigator.clipboard.writeText(text); flashStatus('Text copied to clipboard.'); }
          catch { flashStatus('Could not access clipboard.'); }
        };
      }
    } else {
      const raw = await res.blob();
      if (seq !== previewSeq || !dlg.open) return;
      const mime = previewMime(file.path, kind);
      previewUrl = URL.createObjectURL(new Blob([raw], {type: mime}));
      if (kind === 'pdf') {
        const frame = document.createElement('iframe');
        frame.src = previewUrl;
        frame.title = file.path;
        el('previewBody').replaceChildren(frame);
      } else if (kind === 'audio') {
        const audio = document.createElement('audio');
        audio.src = previewUrl;
        audio.controls = true;
        el('previewBody').replaceChildren(audio);
      } else if (kind === 'video') {
        const video = document.createElement('video');
        video.src = previewUrl;
        video.controls = true;
        el('previewBody').replaceChildren(video);
      } else {
        const img = document.createElement('img');
        img.src = previewUrl;
        img.alt = file.path;
        img.title = 'Click to toggle 1:1 zoom';
        img.onclick = () => img.classList.toggle('zoomed');
        el('previewBody').replaceChildren(img);
      }
    }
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
    if (e?.name === 'AbortError' || seq !== previewSeq) return;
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

const CAT_IMG = /\.(png|jpe?g|webp|gif|svg|heic|heif|bmp|tiff?)$/i;
const CAT_DOC = /\.(pdf|docx?|xlsx?|pptx?|odt|ods|odp|txt|md|csv|json|ya?ml|toml|rtf|epub)$/i;
const CAT_MEDIA = /\.(mp3|wav|m4a|ogg|flac|aac|mp4|webm|mov|mkv|avi)$/i;
function fileCategory(file) {
  if (file.dir) return 'dir';
  if (CAT_IMG.test(file.path)) return 'images';
  if (CAT_DOC.test(file.path)) return 'docs';
  if (CAT_MEDIA.test(file.path)) return 'media';
  return 'other';
}
function renderCategories() {
  const bar = el('catBar');
  if (!bar) return;
  if (!listing || listing.drop_only) { bar.hidden = true; return; }
  const counts = { images: 0, docs: 0, media: 0, other: 0 };
  for (const f of listing.entries) {
    if (!f.dir) counts[fileCategory(f)]++;
  }
  const present = Object.entries(counts).filter(([, c]) => c > 0);
  if (present.length < 2) {
    catFilter = 'all';
    bar.hidden = true;
    return;
  }
  if (catFilter !== 'all' && !counts[catFilter]) catFilter = 'all';
  const labels = { images: 'Images', docs: 'Docs', media: 'Media', other: 'Other' };
  const pills = [['all', 'All (' + listing.entries.length + ')'], ...present.map(([k, c]) => [k, labels[k] + ' (' + c + ')'])];
  bar.replaceChildren(...pills.map(([id, text]) => {
    const b = document.createElement('button');
    b.type = 'button';
    b.className = 'cat-pill' + (catFilter === id ? ' active' : '');
    b.textContent = text;
    b.setAttribute('aria-pressed', String(catFilter === id));
    b.onclick = () => { catFilter = id; draw(); };
    return b;
  }));
  bar.hidden = false;
}
function draw() {
  renderCategories();
  const term = el('filter').value.trim();
  const n = listing.total;
  const start = page * perPage;
  const visible = visibleEntries();
  const rows = document.createDocumentFragment();
  for (const file of visible) {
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
    if (listing.drop_only && sentThisSession.length) {
      const hdr = document.createElement('div');
      hdr.className = 'sent-item';
      const extra = sentTotal > sentThisSession.length ? ` (showing newest ${sentThisSession.length})` : '';
      hdr.innerHTML = '<strong>Sent this session (' + sentTotal + extra + ')</strong><span>Existing inbox files stay private</span>';
      rows.append(hdr);
      for (const s of sentThisSession) {
        const row = document.createElement('div');
        row.className = 'sent-item';
        const left = document.createElement('span');
        left.textContent = '✓ ' + s.path;
        const right = document.createElement('span');
        right.textContent = size(s.size);
        row.append(left, right);
        rows.append(row);
      }
    } else {
      const empty = document.createElement('p');
      empty.className = 'empty';
      empty.textContent = listing.drop_only
        ? 'Drop-only inbox — upload files, folders, or a text note above. Existing files stay private.'
        : term ? (el('deep').checked ? 'No matches here or in subfolders.' : 'No matches in this folder.') : 'No files to show in this folder.';
      rows.append(empty);
    }
  }
  el('rows').replaceChildren(rows);
  el('all').hidden = !visible.length;
  el('all').textContent = visible.length && visible.every(f => picked.has(f.path))
    ? 'Unselect page' : 'Select page';
  el('pages').hidden = n <= perPage;
  el('previous').disabled = page === 0;
  el('next').disabled = start + perPage >= n;
  const range = n > perPage ? (start+1) + '–' + Math.min(n,start+perPage) + ' of ' : '';
  const filteredNote = catFilter !== 'all' ? ` (showing ${visible.length} filtered)` : '';
  el('count').textContent = range + n + (n === 1 ? ' item' : ' items') + filteredNote +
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
    const visible = visibleEntries();
    el('all').textContent = visible.length && visible.every(f => picked.has(f.path))
      ? 'Unselect page' : 'Select page';
  }
}

function clearSelection() {
  picked.clear();
  if (listing) draw();
}

el('clear').onclick = clearSelection;
el('all').onclick = () => {
  const visible = visibleEntries();
  const every = visible.every(f => picked.has(f.path));
  for (const f of visible) every ? picked.delete(f.path) : picked.set(f.path, {dir: !!f.dir, size: f.size || 0});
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
    if (el('upload')) el('upload').disabled = false;
  if (el('takePhoto')) el('takePhoto').disabled = false;
  if (el('uploadFolder')) el('uploadFolder').disabled = false;
  if (el('sendNote')) el('sendNote').disabled = false;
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
  key = sanitizeKey(el('key').value);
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
if (el('takePhoto') && el('cameraPicker')) {
  el('takePhoto').onclick = () => el('cameraPicker').click();
  el('cameraPicker').onchange = event => {
    const selected = Array.from(event.target.files);
    event.target.value = '';
    upload(selected, current);
  };
}
if (el('uploadFolder') && el('folderPicker')) {
  el('uploadFolder').onclick = () => el('folderPicker').click();
  el('folderPicker').onchange = event => {
    const selected = Array.from(event.target.files);
    event.target.value = '';
    upload(selected, current);
  };
}
function stampName(prefix, ext) {
  const now = new Date();
  const pad = n => String(n).padStart(2, '0');
  return `${prefix}-${now.getFullYear()}${pad(now.getMonth() + 1)}${pad(now.getDate())}-${pad(now.getHours())}${pad(now.getMinutes())}${pad(now.getSeconds())}.${ext}`;
}
if (el('sendNote') && el('noteModal')) {
  el('sendNote').onclick = () => {
    el('noteName').value = stampName('note', 'txt');
    el('noteText').value = '';
    el('noteModal').showModal();
    el('noteText').focus();
  };
  el('noteClose').onclick = () => el('noteModal').close();
  el('noteForm').onsubmit = async e => {
    e.preventDefault();
    let name = el('noteName').value.trim().replace(/[\\/]/g, '-');
    if (!name) return;
    if (!/\.[a-z0-9]{1,8}$/i.test(name)) name += '.txt';
    const text = el('noteText').value;
    el('noteModal').close();
    const f = new File([text], name, {type: 'text/plain;charset=utf-8'});
    await upload([f], current);
  };
}
// Paste screenshots directly to upload, or paste text to open the Quick Note modal.
addEventListener('paste', event => {
  if (el('browser').hidden || !listing?.write || el('upload').disabled || resolvingConflict) return;
  const tag = document.activeElement?.tagName;
  if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') return;
  if (el('previewModal')?.open || el('noteModal')?.open) return;
  const cd = event.clipboardData;
  if (!cd) return;
  const pastedFiles = [];
  for (const item of Array.from(cd.items || [])) {
    if (item.kind !== 'file') continue;
    const raw = item.getAsFile();
    if (!raw) continue;
    const ext = (raw.type.split('/')[1] || 'bin').replace(/[^a-z0-9]/gi, '').replace('jpeg', 'jpg') || 'png';
    const generic = !raw.name || /^image\.(png|jpe?g|webp|gif)$/i.test(raw.name);
    const f = generic ? new File([raw], stampName('clipboard', ext), {type: raw.type}) : raw;
    pastedFiles.push(f);
  }
  if (pastedFiles.length) {
    event.preventDefault();
    upload(pastedFiles, current);
    return;
  }
  const text = cd.getData('text/plain');
  if (text && el('noteModal')) {
    event.preventDefault();
    el('noteName').value = stampName('clip', 'txt');
    el('noteText').value = text;
    el('noteModal').showModal();
    el('noteText').focus();
  }
});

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

const RESERVED_WIN = /^(CON|PRN|AUX|NUL|CONIN\$|CONOUT\$|COM[0-9]|LPT[0-9])$/i;
function dropPrefix() {
  if (!listing?.drop_only || !el('dropPrefix')) return '';
  const clean = el('dropPrefix').value.trim().replace(/[\\/:*?"<>|]/g, '-').replace(/^\.+|\.+$/g, '').trim();
  if (!clean) return '';
  const stem = clean.split('.')[0].trim();
  if (RESERVED_WIN.test(stem)) {
    flashStatus(`"${clean}" is a reserved folder name — choose another name.`, 5000);
    return null;
  }
  return clean;
}
let resolvingConflict = false;
async function resolveConflict(c, nextName, row, targetDir, baseDir) {
  if (resolvingConflict || el('upload').disabled) return;
  resolvingConflict = true;
  cancelled = false;
  const conflictBtns = Array.from(el('failures').querySelectorAll('button'));
  conflictBtns.forEach(b => b.disabled = true);
  el('cancel').hidden = el('progress').hidden = false;
  el('progress').value = 0;
  el('progressLabel').textContent = 'Checking ' + nextName + '…';
  const fullPath = targetDir ? targetDir + '/' + nextName : nextName;
  try {
    const hash = await digest(c.file, done => { el('progress').value = done; });
    if (cancelled) throw new Error('Cancelled');
    el('progressLabel').textContent = 'Uploading ' + nextName + '…';
    el('progress').value = 0;
    await sendFile(c.file, fullPath, hash, () => {});
    recordSent(fullPath, c.file.size);
    row.remove();
    if (!el('failures').children.length && el('retry').hidden) {
      el('progressLabel').textContent = 'All conflicts resolved.';
    }
    flashStatus('Uploaded as ' + nextName);
    if (listing?.drop_only) draw();
    else if (current === baseDir && key) await load(current);
  } catch (err) {
    if (err.status === 401) { forget(); return; }
    if (err.status === 409) {
      const again = numberedName(nextName);
      const btn = row.querySelector('button');
      if (btn) {
        btn.textContent = 'Upload as ' + again.split('/').pop();
        btn.onclick = () => resolveConflict(c, again, row, targetDir, baseDir);
      }
      flashStatus(nextName + ' also exists — click again to try ' + again.split('/').pop());
    } else {
      flashStatus(nextName + ' — ' + err.message, 5000);
    }
  } finally {
    active = null;
    resolvingConflict = false;
    el('cancel').hidden = el('progress').hidden = true;
    el('failures').querySelectorAll('button').forEach(b => b.disabled = false);
  }
}
async function upload(files, dir) {
  if (!listing?.write || el('upload').disabled || resolvingConflict) return;
  if (!files.length) { flashStatus('No files found in the dropped selection.'); return; }
  const prefix = dropPrefix();
  if (prefix === null) return;
  const failed = [], errors = [], conflicts = [];
  let sent = 0;
  const targetDir = prefix ? (dir ? dir + '/' + prefix : prefix) : dir;
  // Bytes still to send, for the time estimate of the whole queue.
  let waiting = files.reduce((n, f) => n + f.size, 0);
  cancelled = false;
  el('upload').disabled = true;
  if (el('takePhoto')) el('takePhoto').disabled = true;
  if (el('uploadFolder')) el('uploadFolder').disabled = true;
  if (el('sendNote')) el('sendNote').disabled = true;
  el('transfers').hidden = el('cancel').hidden = el('progress').hidden = false;
  el('failures').replaceChildren();
  el('retry').hidden = true;
  el('retry').onclick = null;
  for (const file of files) {
    if (cancelled) { failed.push(file); continue; }
    const relName = (file._rel || file.webkitRelativePath || file.name).replace(/\\/g, '/').replace(/^\/+/, '');
    const path = targetDir ? targetDir + '/' + relName : relName;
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
      recordSent(path, file.size);
    }
    catch (error) {
      if (error.status === 401) { forget(); return; }
      if (error.status === 409) conflicts.push({file, relName, message: error.message});
      else { failed.push(file); errors.push(relName + ' — ' + error.message); }
    }
    finally { active = null; el('rate').textContent = ''; }
  }
  el('cancel').hidden = el('progress').hidden = true;
  el('progressLabel').textContent = (cancelled ? 'Cancelled. ' : '') + 'Uploaded ' + sent + ' of ' + files.length + ' to /' + targetDir;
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
    btn.onclick = () => resolveConflict(c, nextName, row, targetDir, dir);
    row.append(msg, btn);
    failBox.append(row);
  }
  if (failed.length) {
    el('retry').hidden = false;
    el('retry').onclick = () => upload(failed,dir);
  }
  el('upload').disabled = false;
  if (el('takePhoto')) el('takePhoto').disabled = false;
  if (el('uploadFolder')) el('uploadFolder').disabled = false;
  if (el('sendNote')) el('sendNote').disabled = false;
  if (current === dir && key) await load(current);
}
el('cancel').onclick = () => { cancelled = true; stopHashing?.(); active?.abort(); };
async function collectDropped(items) {
  // Snapshot all entries/files synchronously before the first await so the
  // browser does not clear DataTransferItemList after the event turn ends.
  const handles = items.map(item => {
    const entry = item.webkitGetAsEntry?.();
    return entry ? { entry } : { file: item.getAsFile?.() || null };
  });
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
  for (const h of handles) {
    if (h.entry) await walk(h.entry, '');
    else if (h.file) out.push(h.file);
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
// Keyboard shortcuts: / focuses search, Backspace goes up, Left/Right steps preview, Esc closes.
addEventListener('keydown', event => {
  if (el('browser').hidden) return;
  if (el('previewModal')?.open) {
    if (event.key === 'ArrowLeft') { event.preventDefault(); stepPreview(-1); return; }
    if (event.key === 'ArrowRight') { event.preventDefault(); stepPreview(1); return; }
    if (event.key === 'Escape') { closePreview(); return; }
  }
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
    if (el('noteModal')?.open) el('noteModal').close();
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
