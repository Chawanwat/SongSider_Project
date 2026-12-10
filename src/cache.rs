// เก็บเนื้อเพลงไว้ที่ %LOCALAPPDATA%\Songsider\lyrics\ เพื่อไม่ต้องโหลดซ้ำ
//
// <key>.lrc  = synced lyrics (raw LRC text from LRCLIB)
// <key>.neg  = negative marker "<kind> <unix_secs>" (not found / plain only /
//              instrumental) with an expiry, so we do not re-query every play.
// Writes are atomic (temp file + rename). IO errors are swallowed: the cache
// is an optimisation only and must never take the app down.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NegKind {
    NotFound,
    PlainOnly,
    Instrumental,
}

impl NegKind {
    fn as_str(self) -> &'static str {
        match self {
            NegKind::NotFound => "notfound",
            NegKind::PlainOnly => "plain",
            NegKind::Instrumental => "instrumental",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "notfound" => Some(NegKind::NotFound),
            "plain" => Some(NegKind::PlainOnly),
            "instrumental" => Some(NegKind::Instrumental),
            _ => None,
        }
    }

    /// How long a negative answer is trusted. Missing lyrics get added to
    /// LRCLIB over time, so "not found" expires soonest.
    fn ttl(self) -> Duration {
        const DAY: u64 = 24 * 60 * 60;
        match self {
            NegKind::NotFound => Duration::from_secs(3 * DAY),
            NegKind::PlainOnly => Duration::from_secs(7 * DAY),
            NegKind::Instrumental => Duration::from_secs(30 * DAY),
        }
    }
}

pub enum CacheHit {
    Synced(String),
    Negative(NegKind),
}

pub struct Cache {
    dir: Option<PathBuf>,
}

impl Cache {
    /// Resolve and create the cache dir. If that fails the cache is disabled.
    pub fn open() -> Self {
        let dir = std::env::var_os("LOCALAPPDATA").map(|base| {
            let mut p = PathBuf::from(base);
            p.push("Songsider");
            p.push("lyrics");
            p
        });
        let dir = dir.filter(|d| fs::create_dir_all(d).is_ok());
        Self { dir }
    }

    /// Stable key: FNV-1a 64 of "artist|title|duration bucket" (already
    /// normalised by the caller). std's DefaultHasher is not guaranteed stable
    /// across Rust releases, so it must not be used for on-disk names.
    pub fn key(artist_norm: &str, title_norm: &str, duration_s: u32) -> String {
        // 3 second buckets: different edits/versions of a song land in
        // different files. Neighbouring buckets are also tried on lookup
        // (see `lookup_keys`) so +-1 s jitter across a boundary still hits.
        Self::key_for_bucket(artist_norm, title_norm, duration_s / 3)
    }

    /// Primary key first, then the two neighbouring buckets.
    pub fn lookup_keys(artist_norm: &str, title_norm: &str, duration_s: u32) -> Vec<String> {
        let b = duration_s / 3;
        let mut keys = vec![Self::key_for_bucket(artist_norm, title_norm, b)];
        if b > 0 {
            keys.push(Self::key_for_bucket(artist_norm, title_norm, b - 1));
        }
        keys.push(Self::key_for_bucket(artist_norm, title_norm, b.saturating_add(1)));
        keys
    }

    fn key_for_bucket(artist_norm: &str, title_norm: &str, bucket: u32) -> String {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in artist_norm
            .bytes()
            .chain(std::iter::once(b'|'))
            .chain(title_norm.bytes())
            .chain(std::iter::once(b'|'))
            .chain(bucket.to_string().bytes())
        {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        format!("{h:016x}")
    }

    /// First hit among `keys` (in order).
    pub fn get_any(&self, keys: &[String]) -> Option<CacheHit> {
        keys.iter().find_map(|k| self.get(k))
    }

    pub fn get(&self, key: &str) -> Option<CacheHit> {
        let dir = self.dir.as_ref()?;
        let lrc = dir.join(format!("{key}.lrc"));
        if let Ok(text) = fs::read_to_string(&lrc) {
            if !text.trim().is_empty() {
                return Some(CacheHit::Synced(text));
            }
        }
        let neg = dir.join(format!("{key}.neg"));
        let text = fs::read_to_string(&neg).ok()?;
        let mut it = text.split_whitespace();
        let kind = it.next().and_then(NegKind::parse);
        let at = it.next().and_then(|s| s.parse::<u64>().ok());
        match (kind, at) {
            (Some(kind), Some(at)) => {
                let now = unix_now();
                // Expired, or written "in the future" (clock change): drop it.
                if at <= now && now - at < kind.ttl().as_secs() {
                    Some(CacheHit::Negative(kind))
                } else {
                    let _ = fs::remove_file(&neg);
                    None
                }
            }
            _ => {
                let _ = fs::remove_file(&neg);
                None
            }
        }
    }

    pub fn put_synced(&self, key: &str, lrc: &str) {
        let Some(dir) = self.dir.as_ref() else { return };
        if write_atomic(dir, &format!("{key}.lrc"), lrc.as_bytes()) {
            let _ = fs::remove_file(dir.join(format!("{key}.neg")));
        }
    }

    pub fn put_negative(&self, key: &str, kind: NegKind) {
        let Some(dir) = self.dir.as_ref() else { return };
        let body = format!("{} {}", kind.as_str(), unix_now());
        write_atomic(dir, &format!("{key}.neg"), body.as_bytes());
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Write to a temp file in the same directory, then rename over the target
/// (std::fs::rename replaces an existing file on Windows). Returns success.
fn write_atomic(dir: &Path, name: &str, data: &[u8]) -> bool {
    let tmp = dir.join(format!("{name}.tmp{}", std::process::id()));
    if write_file(&tmp, data).is_ok() && fs::rename(&tmp, dir.join(name)).is_ok() {
        return true;
    }
    let _ = fs::remove_file(&tmp);
    false
}

fn write_file(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut f = fs::File::create(path)?;
    f.write_all(data)?;
    f.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_is_stable_and_bucketed() {
        let a = Cache::key("artist", "song", 211);
        let b = Cache::key("artist", "song", 212);
        let c = Cache::key("artist", "song", 230);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 16);
        // 212 s and 213 s fall in different buckets, but the lookup of either
        // includes the other's primary key.
        let k213 = Cache::key("artist", "song", 213);
        assert_ne!(a, k213);
        assert!(Cache::lookup_keys("artist", "song", 212).contains(&k213));
        assert!(Cache::lookup_keys("artist", "song", 213).contains(&a));
        assert_eq!(Cache::lookup_keys("artist", "song", 0).len(), 2);
        // Field separator matters: "ab|c" must differ from "a|bc".
        assert_ne!(Cache::key("ab", "c", 0), Cache::key("a", "bc", 0));
    }
}
