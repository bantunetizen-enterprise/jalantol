//! Browser-facing extras: cached assets, paged and recursive folder listings,
//! compression and ZIP downloads.

use super::*;
use std::io::Write;
use tower_http::compression::{
    CompressionLayer,
    predicate::{Predicate, SizeAbove},
};

/// Most matches a subfolder search returns, and most entries it visits.
const SEARCH_MATCHES: usize = 500;
const SEARCH_VISITS: usize = 200_000;
const ARCHIVE_MAX_PATHS: usize = 10_000;
const ARCHIVE_MAX_ENTRIES: usize = 200_000;

/// An embedded asset the browser may keep, revalidating it by content hash.
pub fn asset(headers: &HeaderMap, content_type: &'static str, body: &'static str) -> Response {
    static ETAGS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<usize, String>>> =
        std::sync::OnceLock::new();
    let tag = {
        let mut cache = ETAGS
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache
            .entry(body.as_ptr() as usize)
            .or_insert_with(|| {
                // Weak: the same tag covers the compressed and uncompressed forms.
                format!(
                    "W/\"{}\"",
                    &hex::encode(Sha256::digest(body.as_bytes()))[..32]
                )
            })
            .clone()
    };
    let fresh = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|c| c.trim() == tag));
    let response = Response::builder()
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::ETAG, tag);
    if fresh {
        response
            .status(StatusCode::NOT_MODIFIED)
            .body(Body::empty())
    } else {
        response.body(Body::from(body))
    }
    .unwrap()
}

/// Gzip for text only. File downloads stay byte-exact so lengths and ranges
/// keep working, and event streams are never buffered.
pub fn compression() -> CompressionLayer<impl Predicate> {
    CompressionLayer::new().compress_when(SizeAbove::new(1024).and(
        |_: StatusCode, _: axum::http::Version, h: &HeaderMap, _: &axum::http::Extensions| {
            h.get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|t| {
                    t.starts_with("application/json")
                        || (t.starts_with("text/") && !t.starts_with("text/event-stream"))
                })
        },
    ))
}

#[derive(Serialize)]
pub(super) struct Page {
    #[serde(flatten)]
    listing: files::Listing,
    /// Matches before paging. Absent for unpaged listings.
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<usize>,
    /// A subfolder search stopped early.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    truncated: bool,
    /// Unix timestamp (seconds) when `--for` stops this share.
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<u64>,
    /// Whether `--once` stops this share after one download.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    once: bool,
    /// Configured download cap (`--once` or `--max-downloads N`), if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_downloads: Option<u64>,
    /// Remaining downloads before auto-stop, if capped.
    #[serde(skip_serializing_if = "Option::is_none")]
    downloads_remaining: Option<u64>,
}

impl Page {
    /// Lightweight weak ETag for `/list` revalidation (304 Not Modified on unchanged folders).
    pub(super) fn etag(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.listing.folder.as_bytes());
        h.update([
            self.listing.write as u8,
            self.listing.drop_only as u8,
            self.truncated as u8,
            self.once as u8,
        ]);
        if let Some(t) = self.total {
            h.update(t.to_le_bytes());
        }
        if let Some(e) = self.expires_at {
            h.update(e.to_le_bytes());
        }
        if let Some(m) = self.max_downloads {
            h.update(m.to_le_bytes());
        }
        if let Some(r) = self.downloads_remaining {
            h.update(r.to_le_bytes());
        }
        for e in &self.listing.entries {
            h.update(e.path.as_bytes());
            h.update([0, e.dir as u8]);
            h.update(e.size.to_le_bytes());
            if let Some(m) = e.modified {
                h.update(m.to_le_bytes());
            }
        }
        format!("W/\"{}\"", &hex::encode(h.finalize())[..24])
    }

    pub(super) fn all(listing: files::Listing) -> Self {
        Self {
            listing,
            total: None,
            truncated: false,
            expires_at: None,
            once: false,
            max_downloads: None,
            downloads_remaining: None,
        }
    }
    pub(super) fn drop_only_inbox(folder: String, expires_at: Option<u64>, once: bool) -> Self {
        Self {
            listing: files::Listing {
                folder,
                write: true,
                drop_only: true,
                ..files::Listing::default()
            },
            total: Some(0),
            truncated: false,
            expires_at,
            once,
            max_downloads: once.then_some(1),
            downloads_remaining: once.then_some(1),
        }
    }
}

/// Case-insensitive, with digit runs compared as numbers: `a2` before `a10`.
fn natural(a: &str, b: &str) -> std::cmp::Ordering {
    fn digits(s: &str) -> (&str, &str) {
        s.split_at(
            s.as_bytes()
                .iter()
                .position(|b| !b.is_ascii_digit())
                .unwrap_or(s.len()),
        )
    }
    let (mut x, mut y) = (a, b);
    loop {
        let (Some(&bx), Some(&by)) = (x.as_bytes().first(), y.as_bytes().first()) else {
            return x.len().cmp(&y.len()).then_with(|| a.cmp(b));
        };
        let order = if bx.is_ascii_digit() && by.is_ascii_digit() {
            let ((m, rest_x), (n, rest_y)) = (digits(x), digits(y));
            (x, y) = (rest_x, rest_y);
            let (m, n) = (m.trim_start_matches('0'), n.trim_start_matches('0'));
            m.len().cmp(&n.len()).then_with(|| m.cmp(n))
        } else if bx.is_ascii() && by.is_ascii() {
            (x, y) = (&x[1..], &y[1..]);
            bx.to_ascii_lowercase().cmp(&by.to_ascii_lowercase())
        } else {
            let (Some(c), Some(d)) = (x.chars().next(), y.chars().next()) else {
                return x.len().cmp(&y.len()).then_with(|| a.cmp(b));
            };
            (x, y) = (&x[c.len_utf8()..], &y[d.len_utf8()..]);
            c.to_lowercase().cmp(d.to_lowercase())
        };
        if order.is_ne() {
            return order;
        }
    }
}

/// Drop every item that a selected folder already covers. A byte-wise sort
/// puts `photos 2023` between `photos` and `photos/a.jpg`, so the check looks
/// at every selected ancestor, not just the previous item.
fn covered(items: Vec<(String, bool)>) -> Vec<(String, bool)> {
    let folders: std::collections::HashSet<String> = items
        .iter()
        .filter(|(_, dir)| *dir)
        .map(|(p, _)| p.clone())
        .collect();
    items
        .into_iter()
        .filter(|(path, _)| {
            !path
                .match_indices('/')
                .any(|(at, _)| folders.contains(&path[..at]))
        })
        .collect()
}

fn leaf(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// One page of a folder, or of its whole subtree when `deep`, filtered by name
/// and sorted the way the browser shows it. Never hashes files.
pub(super) fn page(s: &Share, q: &Params, write: bool) -> Result<Page, Failure> {
    let source = files::Source::Confined(&s.dir);
    let list = |rel: &str| files::list_from(&source, &s.root, rel, false, write, None);
    let mut listing = list(&q.path).map_err(|e| listing_failure(&e))?;
    let term = q.q.to_lowercase();
    let matching =
        |e: &files::Entry| term.is_empty() || leaf(&e.path).to_lowercase().contains(&term);
    let mut truncated = false;
    if q.deep && !term.is_empty() {
        let mut queue: VecDeque<files::Entry> = std::mem::take(&mut listing.entries).into();
        let mut visited = 0;
        while let Some(entry) = queue.pop_front() {
            visited += 1;
            if visited > SEARCH_VISITS || listing.entries.len() >= SEARCH_MATCHES {
                truncated = true;
                break;
            }
            if entry.dir {
                if queue.len() >= SEARCH_VISITS {
                    truncated = true;
                } else {
                    match list(&entry.path) {
                        Ok(inner) => {
                            let room = SEARCH_VISITS.saturating_sub(queue.len());
                            if inner.entries.len() > room {
                                truncated = true;
                            }
                            queue.extend(inner.entries.into_iter().take(room));
                        }
                        Err(_) => listing.unreadable.push(entry.path.clone()),
                    }
                }
            }
            if matching(&entry) {
                listing.entries.push(entry);
            }
        }
    } else {
        listing.entries.retain(matching);
    }
    listing.entries.sort_by(|a, b| {
        let key = |e: &files::Entry| match q.sort.as_str() {
            "modified" => e.modified.unwrap_or(0),
            "size" if !e.dir => e.size,
            _ => 0,
        };
        b.dir
            .cmp(&a.dir)
            .then_with(|| key(b).cmp(&key(a)))
            .then_with(|| natural(leaf(&a.path), leaf(&b.path)))
            .then_with(|| a.path.cmp(&b.path))
    });
    let total = listing.entries.len();
    let start = q.offset.unwrap_or(0).min(total as u64) as usize;
    listing.entries = listing
        .entries
        .drain(start..)
        .take(q.limit.unwrap_or(usize::MAX))
        .collect();
    let max_downloads = s.max_downloads.as_ref().map(|(n, _)| *n);
    let downloads_remaining = max_downloads
        .map(|limit| limit.saturating_sub(s.downloads.load(std::sync::atomic::Ordering::Relaxed)));
    Ok(Page {
        listing,
        total: Some(total),
        truncated,
        expires_at: s.expires_at,
        once: max_downloads == Some(1),
        max_downloads,
        downloads_remaining,
    })
}

/// Sends what is written to it as body chunks.
struct Channel {
    tx: tokio::sync::mpsc::Sender<io::Result<Bytes>>,
    share: Shared,
    handle: tokio::runtime::Handle,
    idle: std::time::Duration,
    closed: bool,
}

impl Write for Channel {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.closed {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }
        if let Some(lim) = &self.share.limiter {
            lim.throttle_blocking(buf.len() as u64);
        }
        let ok = self
            .handle
            .block_on(tokio::time::timeout(
                self.idle,
                self.tx.send(Ok(Bytes::copy_from_slice(buf))),
            ))
            .is_ok_and(|r| r.is_ok());
        if !ok {
            self.closed = true;
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }
        self.share
            .bytes_sent
            .fetch_add(buf.len() as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.closed {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
pub(super) struct Archive {
    key: String,
    /// JSON array of paths below the share.
    paths: String,
}

/// Longest common directory prefix (including trailing `/`) shared by all `paths`,
/// or `""` when paths span multiple top-level folders (e.g. deep-search selections).
fn common_dir_prefix(paths: &[String]) -> String {
    let mut dirs = paths
        .iter()
        .map(|p| p.rsplit_once('/').map_or("", |(d, _)| d));
    let Some(first) = dirs.next() else {
        return String::new();
    };
    let mut prefix: Vec<&str> = if first.is_empty() {
        Vec::new()
    } else {
        first.split('/').collect()
    };
    for dir in dirs {
        if dir.is_empty() {
            prefix.clear();
            break;
        }
        let mut kept = 0;
        for (a, b) in prefix.iter().zip(dir.split('/')) {
            if a == &b {
                kept += 1;
            } else {
                break;
            }
        }
        prefix.truncate(kept);
    }
    if prefix.is_empty() {
        String::new()
    } else {
        format!("{}/", prefix.join("/"))
    }
}

/// Stream the chosen files and folders as one uncompressed ZIP.
pub(super) async fn archive(
    State(s): State<Shared>,
    Extension(From(ip)): Extension<From>,
    Form(form): Form<Archive>,
) -> Result<Response, Failure> {
    let key = Secret::from(form.key);
    let caller = authorize(&s, &key, ip)?;
    if caller.path.is_some() {
        return Err(ONE_FILE);
    }
    if caller.role == Role::Drop {
        return Err(refusal(&caller));
    }
    crate::awake::touch();
    let paths: Vec<String> = serde_json::from_str(&form.paths).map_err(|_| INVALID)?;
    if paths.is_empty() || paths.len() > ARCHIVE_MAX_PATHS {
        return Err(INVALID);
    }
    let permit = s.archives.clone().try_acquire_owned().map_err(|_| BUSY)?;
    let mut place = Place::take(&s, &caller, "", (1, 1), true, Count::Download)?;
    let checked = s.clone();
    let items_info = blocking(move || {
        let source = files::Source::Confined(&checked.dir);
        let mut raw = Vec::with_capacity(paths.len());
        for path in &paths {
            let trimmed = path.trim_matches('/');
            if trimmed.is_empty() {
                return Err(INVALID);
            }
            files::resolve(&checked.root, trimmed).map_err(|_| INVALID)?;
            let meta = checked.dir.symlink_metadata(trimmed).map_err(|_| MISSING)?;
            if !meta.is_file() && !meta.is_dir() {
                return Err(INVALID);
            }
            raw.push((trimmed.to_owned(), meta.is_dir()));
        }
        raw.sort_by(|a, b| a.0.cmp(&b.0));
        raw.dedup_by(|a, b| a.0 == b.0);
        let items = covered(raw);
        let clean_paths: Vec<String> = items.iter().map(|(p, _)| p.clone()).collect();
        // Names inside the archive are relative to the deepest folder shared by all items.
        let common = common_dir_prefix(&clean_paths);
        let base = common.trim_end_matches('/');
        let name = match (clean_paths.len(), base) {
            (1, _) => leaf(&clean_paths[0]).to_owned(),
            (_, "") => source.folder_name(&checked.root),
            (_, dir) => leaf(dir).to_owned(),
        };
        Ok((items, name, common.len()))
    })
    .await?;
    let (items, name, strip) = items_info;
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let handle = tokio::runtime::Handle::current();
    let idle = s.idle;
    spawn_blocking(move || {
        let _permit = permit;
        let what = items.iter().map(|(p, _)| p.as_str()).take(20);
        let what = what.collect::<Vec<_>>().join(", ");
        s.note(ip, &caller.name, "download", &what, None);
        let out = io::BufWriter::with_capacity(
            256 * 1024,
            Channel {
                tx: tx.clone(),
                share: s.clone(),
                handle,
                idle,
                closed: false,
            },
        );
        match write_zip(&s, items, strip, out) {
            Ok(()) => {
                // The archive took its place as one whole unit of one byte.
                if let Went::Whole(Some(n)) = place.finish(true, true, 1) {
                    s.downloaded(n, s.bytes_sent.load(Ordering::Relaxed));
                }
            }
            Err(e) => {
                // Non-blocking send: if the channel is already full (stalled client),
                // dropping `tx` still aborts the HTTP body immediately without wedging
                // this blocking thread or holding the `s.archives` permit forever.
                let _ = tx.try_send(Err(e));
            }
        }
    });
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "application/zip")
        .header(
            header::CONTENT_DISPOSITION,
            disposition("attachment", &format!("{name}.zip")),
        )
        .body(Body::from_stream(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        ))
        .unwrap())
}

fn write_zip(
    s: &Share,
    mut pending: Vec<(String, bool)>,
    strip: usize,
    out: impl Write,
) -> io::Result<()> {
    let mut zip = zip::ZipWriter::new_stream(out);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .large_file(true);
    let source = files::Source::Confined(&s.dir);
    let mut skipped = vec![];
    pending.reverse();
    let mut visited = 0usize;
    let mut buf = vec![0u8; 256 * 1024];
    while let Some((path, dir)) = pending.pop() {
        visited += 1;
        if visited > ARCHIVE_MAX_ENTRIES {
            return Err(io::Error::other("archive exceeds maximum entry limit"));
        }
        let inside = path
            .get(strip..)
            .ok_or_else(|| io::Error::other("bad path"))?;
        if dir {
            match files::list_from(&source, &s.root, &path, false, false, None) {
                Ok(listing) => {
                    if visited
                        .saturating_add(pending.len())
                        .saturating_add(listing.entries.len())
                        > ARCHIVE_MAX_ENTRIES
                    {
                        return Err(io::Error::other("archive exceeds maximum entry limit"));
                    }
                    zip.add_directory(inside, options)?;
                    pending.extend(listing.entries.into_iter().rev().map(|e| (e.path, e.dir)));
                }
                Err(_) => skipped.push(path),
            }
            continue;
        }
        let Ok((mut file, stamp)) = open(s, &path) else {
            skipped.push(path);
            continue;
        };
        zip.start_file(inside, options)?;
        let mut copied = 0u64;
        while copied < stamp.size {
            let want = ((stamp.size - copied) as usize).min(buf.len());
            let n = file.read(&mut buf[..want])?;
            if n == 0 {
                break;
            }
            zip.write_all(&buf[..n])?;
            copied += n as u64;
        }
        let unchanged = file.metadata().is_ok_and(|m| Stamp::of(&m) == stamp);
        if copied != stamp.size || !unchanged {
            return Err(io::Error::other("file changed during download"));
        }
    }
    if !skipped.is_empty() {
        zip.start_file("NOT-INCLUDED.txt", options)?;
        zip.write_all(skipped.join("\n").as_bytes())?;
    }
    zip.finish()?.into_inner().flush()
}

#[cfg(test)]
mod tests {
    use super::{common_dir_prefix, covered, natural};

    #[test]
    fn a_selected_folder_covers_its_files_whatever_sorts_between() {
        let mut items: Vec<(String, bool)> = [
            ("photos/a.jpg", false),
            ("photos 2023", true),
            ("photos", true),
            ("photos-old/b.jpg", false),
            ("photos 2023/c.jpg", false),
        ]
        .into_iter()
        .map(|(p, d)| (p.to_owned(), d))
        .collect();
        items.sort_by(|a, b| a.0.cmp(&b.0));
        let kept: Vec<String> = covered(items).into_iter().map(|(p, _)| p).collect();
        assert_eq!(kept, ["photos", "photos 2023", "photos-old/b.jpg"]);
    }

    #[test]
    fn names_sort_like_people_read_them() {
        let mut names = ["b", "A10", "a2", "a02x", "a1"];
        names.sort_by(|a, b| natural(a, b));
        assert_eq!(names, ["a1", "a2", "a02x", "A10", "b"]);
    }

    #[test]
    fn common_dir_prefix_handles_multi_folder_selections() {
        assert_eq!(
            common_dir_prefix(&["a/b/one.txt".into(), "a/b/two.txt".into()]),
            "a/b/"
        );
        assert_eq!(
            common_dir_prefix(&["a/b/deep/one.txt".into(), "a/c/two.txt".into()]),
            "a/"
        );
        assert_eq!(
            common_dir_prefix(&["a/b/one.txt".into(), "root.txt".into()]),
            ""
        );
        assert_eq!(
            common_dir_prefix(&["alpha/one.txt".into(), "beta/two.txt".into()]),
            ""
        );
    }
}
