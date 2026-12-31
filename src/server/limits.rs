//! Download limits that hold while downloads run.
//!
//! A download takes its place when it starts, so several at the same time
//! cannot each be "the last one", and bytes that leave in pieces add up, so
//! leaving out the last byte does not make a copy free.

use super::*;
use std::collections::HashSet;

/// A one-time link that is used up, or was started from another device.
const LINK_USED: Failure = (
    StatusCode::FORBIDDEN,
    "This link was already used from another device",
);
const LINK_BUSY: Failure = (
    StatusCode::TOO_MANY_REQUESTS,
    "This link is being downloaded right now; try again when that ends",
);
const LAST_RUNNING: Failure = (
    StatusCode::TOO_MANY_REQUESTS,
    "The last download of this share is under way; try again shortly",
);
const LIMIT_REACHED: Failure = (
    StatusCode::FORBIDDEN,
    "This share has reached its download limit",
);
/// Files with pieces under way that are remembered, and for how long.
const PIECES_CAP: usize = 4096;
const PIECES_FOR: Duration = Duration::from_secs(3600);
/// A device that got pieces of a file this recently is still fetching it, and
/// holds a place on a share with a download limit.
const PIECES_HOLD: Duration = Duration::from_secs(120);

/// How a request for a file is counted.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Count {
    /// A download: logged, and it uses up limits.
    Download,
    /// Goes on with a download that was counted before.
    Again,
    /// Looking at a file in the browser. Uses up `--max-downloads` like a
    /// download, once per device and file, because the bytes are the same.
    Preview,
}

#[derive(Default)]
pub(super) struct Limits(std::sync::Mutex<Inner>);

#[derive(Default)]
struct Inner {
    /// Downloads under way that will count under `--max-downloads`.
    running: u64,
    /// Devices that use a link with a download limit, by the link's name.
    links: HashMap<String, Vec<Claim>>,
    pieces: HashMap<Key, Pieces>,
    /// Previews under way on a limited share. A player reads one file through
    /// several requests at once, which share one place.
    viewing: HashMap<Key, u32>,
    /// Previews that were counted.
    viewed: HashSet<Key>,
}

/// A device, its key and a file.
type Key = (IpAddr, String, String);

struct Claim {
    ip: IpAddr,
    busy: bool,
}

/// What a device got of one file without reaching its end.
struct Pieces {
    sent: u64,
    unlogged: u64,
    at: Instant,
    /// Pieces of a download, not of a preview, which holds its own place.
    download: bool,
}

/// What a finished request amounts to.
#[derive(Debug, PartialEq)]
pub(super) enum Went {
    /// A whole copy left. Holds the number of downloads so far, when counted.
    Whole(Option<u64>),
    /// Part of a copy left; so many bytes belong in the access log now.
    Part(u64),
    /// Part of a copy left, and the log has an entry about it already.
    Quiet,
}

/// The place of one running download. Dropping it gives the place back.
pub(super) struct Place {
    share: Shared,
    caller: Caller,
    path: String,
    size: u64,
    count: Count,
    slot: bool,
    viewing: bool,
    claimed: bool,
}

impl Limits {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Downloads under way that will count.
    pub(super) fn running(&self) -> u64 {
        self.lock().running
    }
}

impl Place {
    /// Takes a place for `want` of the `size` bytes of a file. `to_end` says
    /// whether the request includes the file's last byte.
    pub(super) fn take(
        share: &Shared,
        caller: &Caller,
        path: &str,
        (size, want): (u64, u64),
        to_end: bool,
        count: Count,
    ) -> Result<Self, Failure> {
        let mut place = Self {
            share: share.clone(),
            caller: caller.clone(),
            path: path.to_owned(),
            size,
            count,
            slot: false,
            viewing: false,
            claimed: false,
        };
        if count == Count::Again {
            return Ok(place);
        }
        let mut inner = share.limits.lock();
        if count == Count::Preview {
            let key = place.key();
            let Some((limit, _)) = &share.max_downloads else {
                return Ok(place);
            };
            if inner.viewed.contains(&key) {
                return Ok(place);
            }
            if let Some(n) = inner.viewing.get_mut(&key) {
                *n += 1;
            } else {
                let done = share.downloads.load(Ordering::Relaxed);
                if done >= *limit {
                    return Err(LIMIT_REACHED);
                }
                if done + inner.running >= *limit {
                    return Err(LAST_RUNNING);
                }
                inner.running += 1;
                inner.viewing.insert(key, 1);
            }
            place.viewing = true;
            return Ok(place);
        }
        if let Some((limit, _)) = &share.max_downloads {
            let done = share.downloads.load(Ordering::Relaxed);
            if done >= *limit {
                return Err(LIMIT_REACHED);
            }
            // Devices fetching a file in pieces hold places too, or two of them
            // could each get to 90% while neither ever had one.
            let key = place.key();
            let fetching = inner
                .pieces
                .iter()
                .filter(|(k, p)| {
                    **k != key && p.download && p.sent > 0 && p.at.elapsed() < PIECES_HOLD
                })
                .count() as u64;
            let mine = inner.pieces.contains_key(&key);
            if to_end || nearly(want, size) {
                if done + inner.running + fetching >= *limit {
                    return Err(LAST_RUNNING);
                }
                inner.running += 1;
                place.slot = true;
            } else if !mine && done + inner.running + fetching >= *limit {
                return Err(LAST_RUNNING);
            }
        }
        if caller.left.is_some() {
            // Read again under the lock: another request may have used it up.
            let claimed = match share.access.left(&caller.name) {
                None => Err(DENIED),
                Some(left) => {
                    let claims = inner.links.entry(caller.name.clone()).or_default();
                    let others = claims.len();
                    match claims.iter_mut().find(|c| c.ip == caller.ip) {
                        Some(claim) if claim.busy => Err(LINK_BUSY),
                        Some(claim) => {
                            claim.busy = true;
                            Ok(())
                        }
                        None if others >= left as usize => Err(LINK_USED),
                        None => {
                            claims.push(Claim {
                                ip: caller.ip,
                                busy: true,
                            });
                            Ok(())
                        }
                    }
                }
            };
            place.claimed = claimed.is_ok();
            // Before `place` is dropped, which takes the lock itself.
            drop(inner);
            claimed?;
        }
        Ok(place)
    }

    fn key(&self) -> Key {
        (self.caller.ip, self.caller.name.clone(), self.path.clone())
    }

    /// Notes that `sent` bytes left; `completed` when that is all of the range
    /// that was asked for.
    pub(super) fn finish(&mut self, completed: bool, to_end: bool, sent: u64) -> Went {
        {
            let mut inner = self.share.limits.lock();
            let key = self.key();
            let before = inner.pieces.get(&key).map_or(0, |p| p.sent);
            // A player often reads only the end of a file, so for a preview the
            // last byte says nothing: it is a copy once most of it was read.
            // Neither does it for a download that got just the last bytes, like
            // `bytes=-1`: that is a copy once most of the file left.
            let whole = completed && to_end && nearly(before.saturating_add(sent), self.size);
            if self.count == Count::Preview || !whole {
                if inner.pieces.len() >= PIECES_CAP {
                    inner.pieces.retain(|_, p| p.at.elapsed() < PIECES_FOR);
                    if inner.pieces.len() >= PIECES_CAP {
                        inner.pieces.clear();
                    }
                }
                let new = !inner.pieces.contains_key(&key);
                let pieces = inner.pieces.entry(key.clone()).or_insert(Pieces {
                    sent: 0,
                    unlogged: 0,
                    at: Instant::now(),
                    download: false,
                });
                pieces.download |= self.count == Count::Download;
                pieces.at = Instant::now();
                pieces.sent = pieces.sent.saturating_add(sent);
                pieces.unlogged = pieces.unlogged.saturating_add(sent);
                // A download that broke off may start over once; one that
                // stopped short on purpose may not.
                let copy = if completed {
                    nearly(pieces.sent, self.size)
                } else {
                    pieces.sent >= self.size.saturating_add(self.size / 2)
                };
                if !copy || self.count == Count::Again {
                    // A file read in many small ranges gets a few entries.
                    if pieces.unlogged > 0 && (new || pieces.unlogged >= self.size / 2) {
                        return Went::Part(std::mem::take(&mut pieces.unlogged));
                    }
                    return Went::Quiet;
                }
            }
            inner.pieces.remove(&key);
            if self.count == Count::Download {
                if std::mem::take(&mut self.slot) {
                    inner.running -= 1;
                }
                self.share.downloads.fetch_add(1, Ordering::Relaxed);
            }
            if std::mem::take(&mut self.viewing) && inner.viewing.remove(&key).is_some() {
                inner.running -= 1;
                inner.viewed.insert(key);
                return Went::Whole(Some(
                    self.share.downloads.fetch_add(1, Ordering::Relaxed) + 1,
                ));
            }
        }
        if self.claimed
            && let Err(e) = self.share.access.spend(&self.caller.name)
        {
            eprintln!("Could not count a download of a link: {e:#}");
            // The claim stays, so nobody else can use the link.
            self.claimed = false;
        } else if self.claimed {
            self.release(true);
        }
        Went::Whole(
            (self.count == Count::Download).then(|| self.share.downloads.load(Ordering::Relaxed)),
        )
    }

    fn release(&mut self, done: bool) {
        if !std::mem::take(&mut self.claimed) {
            return;
        }
        let mut inner = self.share.limits.lock();
        let key = self.key();
        let got = inner.pieces.get(&key).map_or(0, |p| p.sent);
        if let Some(claims) = inner.links.get_mut(&self.caller.name) {
            // Someone who got little may leave the link to another device.
            if done || got < self.size.div_ceil(2) {
                claims.retain(|c| c.ip != self.caller.ip);
            } else if let Some(claim) = claims.iter_mut().find(|c| c.ip == self.caller.ip) {
                claim.busy = false;
            }
            if claims.is_empty() {
                inner.links.remove(&self.caller.name);
            }
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        if std::mem::take(&mut self.slot) {
            self.share.limits.lock().running -= 1;
        }
        if std::mem::take(&mut self.viewing) {
            let mut inner = self.share.limits.lock();
            let key = self.key();
            // Gone when another request of the same preview counted it.
            if let Some(n) = inner.viewing.get_mut(&key) {
                *n -= 1;
                if *n == 0 {
                    inner.viewing.remove(&key);
                    inner.running -= 1;
                }
            }
        }
        self.release(false);
    }
}

/// True for 90% of a file or more.
fn nearly(sent: u64, size: u64) -> bool {
    u128::from(sent) * 10 >= u128::from(size) * 9
}
