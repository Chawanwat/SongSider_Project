// ดึงเนื้อเพลงแบบ synced จาก LRCLIB ครั้งเดียวต่อเพลง (เช็ค cache ก่อน)
// แปลง LRC เป็น Vec<(ms, String)> แล้วหาบรรทัดปัจจุบันด้วย binary search
//
// One long-lived worker thread blocks on a channel (0 CPU when idle). When
// several requests are queued only the newest is served ("newest wins"), and a
// fetch in progress is abandoned between HTTP calls if a newer track arrives.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use serde::Deserialize;

use crate::cache::{Cache, CacheHit, NegKind};
use crate::state::{self, Lyrics, Shared};

/// LRCLIB asks clients to identify themselves (name, version, homepage/contact).
const USER_AGENT: &str = concat!(
    "Songsider/",
    env!("CARGO_PKG_VERSION"),
    " (personal desktop lyrics overlay)"
);
const API_GET: &str = "https://lrclib.net/api/get";
const API_SEARCH: &str = "https://lrclib.net/api/search";
/// Back-off before the single retry of a transient failure.
const RETRY_DELAY: Duration = Duration::from_millis(1500);
/// Minimum gap between two LRCLIB calls (their docs ask for 200-500 ms).
const CALL_SPACING: Duration = Duration::from_millis(250);
/// Search results farther than this from the track duration are rejected.
const MAX_DURATION_DIFF_S: f64 = 5.0;

// ---------------------------------------------------------------------------
// LRC parsing + lookup

/// Parse LRC text into lines sorted by start time (ms).
/// Handles `[mm:ss.xx]`, `[mm:ss.xxx]`, `[mm:ss]`, `[mm:ss:xx]`, several
/// timestamps on one line, metadata tags (`[ar:..]`, `[offset:..]`, ...),
/// enhanced-LRC word tags (`<mm:ss.xx>`, stripped), BOM and CRLF.
/// Empty timed lines are kept as gaps ("").
pub fn parse_lrc(text: &str) -> Vec<(u32, String)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut out: Vec<(u32, String)> = Vec::new();
    let mut offset_ms: i64 = 0;
    let mut stamps: Vec<u32> = Vec::new();

    for raw in text.lines() {
        let line = raw.trim_end_matches('\r').trim_start_matches([' ', '\t', '\u{feff}']);
        let mut rest = line;
        stamps.clear();
        while let Some(after) = rest.strip_prefix('[') {
            let Some(end) = after.find(']') else { break };
            let tag = &after[..end];
            if let Some(ms) = parse_timestamp(tag) {
                stamps.push(ms);
                rest = &after[end + 1..];
                continue;
            }
            if stamps.is_empty() {
                if let Some((k, v)) = tag.split_once(':') {
                    if k.trim().eq_ignore_ascii_case("offset") {
                        offset_ms = v.trim().trim_start_matches('+').parse().unwrap_or(0);
                        // Anything beyond a day is garbage; keeps math sane.
                        offset_ms = offset_ms.clamp(-86_400_000, 86_400_000);
                    }
                }
            }
            break;
        }
        if stamps.is_empty() {
            continue; // metadata or junk line
        }
        let body = strip_word_tags(rest.trim());
        for &t in &stamps {
            out.push((t, body.clone()));
        }
    }

    if offset_ms != 0 {
        // LRC spec: positive offset makes lyrics appear sooner.
        for l in &mut out {
            l.0 = i64::from(l.0).saturating_sub(offset_ms).clamp(0, i64::from(u32::MAX)) as u32;
        }
    }
    out.sort_by_key(|l| l.0); // stable: same-time lines keep file order
    out
}

/// "mm:ss", "mm:ss.f", "mm:ss.ff", "mm:ss.fff", "mm:ss:ff" (colon before the
/// fraction, a common LRC variant) and "hh:mm:ss.ff". A three-part stamp is
/// read as hh:mm:ss only when it has a '.' fraction; "a:b:c" stays mm:ss:ff.
fn parse_timestamp(tag: &str) -> Option<u32> {
    let tag = tag.trim();
    let all_digits = |x: &str| !x.is_empty() && x.len() <= 5 && x.bytes().all(|b| b.is_ascii_digit());
    let frac_ms = |f: &str| -> Option<u32> {
        if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        // First 3 digits, right-padded: "5" -> 500, "12" -> 120.
        let mut ms = 0u32;
        let mut scale = 100;
        for b in f.bytes().take(3) {
            ms += u32::from(b - b'0') * scale;
            scale /= 10;
        }
        Some(ms)
    };

    let (main, frac) = match tag.split_once('.') {
        Some((m, f)) => (m, Some(f)),
        None => (tag, None),
    };
    let parts: Vec<&str> = main.split(':').collect();
    if !parts.iter().all(|p| all_digits(p)) {
        return None;
    }
    let num = |p: &str| p.parse::<u32>().ok();
    let (h, m, s, ms) = match (parts.as_slice(), frac) {
        ([m, s], None) => (0, num(m)?, num(s)?, 0),
        ([m, s], Some(f)) => (0, num(m)?, num(s)?, frac_ms(f)?),
        ([m, s, f], None) => (0, num(m)?, num(s)?, frac_ms(f)?),
        ([h, m, s], Some(f)) => (num(h)?, num(m)?, num(s)?, frac_ms(f)?),
        _ => return None,
    };
    h.checked_mul(3_600_000)?
        .checked_add(m.checked_mul(60_000)?)?
        .checked_add(s.checked_mul(1000)?)?
        .checked_add(ms)
}

/// Remove enhanced-LRC word timestamps like `<00:12.34>`.
fn strip_word_tags(s: &str) -> String {
    if !s.contains('<') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        match after.find('>') {
            Some(j) if parse_timestamp(&after[..j]).is_some() => rest = &after[j + 1..],
            _ => {
                out.push('<');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    // Collapse the double spaces word tags tend to leave behind.
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Index of the line active at `pos_ms` (last line with start <= pos).
pub fn line_at(lines: &[(u32, String)], pos_ms: u64) -> Option<usize> {
    let idx = lines.partition_point(|(t, _)| u64::from(*t) <= pos_ms);
    idx.checked_sub(1)
}

/// Start time of the first line strictly after `pos_ms`.
pub fn next_line_start(lines: &[(u32, String)], pos_ms: u64) -> Option<u64> {
    let idx = lines.partition_point(|(t, _)| u64::from(*t) <= pos_ms);
    lines.get(idx).map(|(t, _)| u64::from(*t))
}

// ---------------------------------------------------------------------------
// Metadata normalisation (YouTube Music quirks)

/// "Artist - Topic" (auto-generated YT channels) -> "Artist", trims "VEVO".
pub fn clean_artist(artist: &str) -> String {
    let mut a = artist.trim();
    for suffix in [" - Topic", "VEVO"] {
        if let Some(x) = a.strip_suffix(suffix) {
            if !x.trim().is_empty() {
                a = x.trim_end();
            }
        }
    }
    a.to_owned()
}

/// First artist of "A, B & C", "A feat. B", "A x B" ...
pub fn primary_artist(artist: &str) -> String {
    const SEPS: [&str; 10] = [
        ", ", " & ", " feat. ", " feat ", " ft. ", " featuring ", " x ", " × ", " / ", "; ",
    ];
    let lower = artist.to_lowercase();
    // Search in the lowercase copy only when lengths match, so byte indices
    // are valid in the original (lowercasing can change UTF-8 lengths).
    let hay = if lower.len() == artist.len() { lower.as_str() } else { artist };
    let cut = SEPS.iter().filter_map(|s| hay.find(s)).min();
    // `get` (not indexing): never panic on an unexpected char boundary.
    match cut.and_then(|i| artist.get(..i)) {
        Some(head) if !head.trim().is_empty() => head.trim().to_owned(),
        _ => artist.trim().to_owned(),
    }
}

/// Drop "(Official Video)", "[MV]", "(feat. X)", "- Remastered 2011" ...
pub fn clean_title(title: &str) -> String {
    const KW: [&str; 17] = [
        "official", "video", "audio", "lyric", "lyrics", "visualizer", "visualiser", "mv", "m/v",
        "hd", "hq", "4k", "feat", "feat.", "ft", "ft.", "featuring",
    ];
    let has_kw = |inner: &str| {
        let l = inner.to_lowercase();
        l.split(|c: char| !(c.is_alphanumeric() || c == '/' || c == '.'))
            .any(|tok| KW.contains(&tok) || tok.starts_with("remaster"))
    };

    let mut out = String::with_capacity(title.len());
    let mut rest = title;
    while let Some(i) = rest.find(['(', '[']) {
        let close = if rest[i..].starts_with('(') { ')' } else { ']' };
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        match after.find(close) {
            Some(j) if has_kw(&after[..j]) => rest = &after[j + 1..],
            Some(j) => {
                out.push_str(&rest[i..i + 1 + j + 1]);
                rest = &after[j + 1..];
            }
            None => {
                out.push_str(&rest[i..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    // "Song - Remastered 2011" / "Song - Official Video"
    if let Some(i) = out.rfind(" - ") {
        if has_kw(&out[i + 3..]) {
            out.truncate(i);
        }
    }
    let t = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.is_empty() {
        title.trim().to_owned()
    } else {
        t
    }
}

/// Lowercase + collapsed whitespace, for cache keys.
fn norm_key(s: &str) -> String {
    s.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---------------------------------------------------------------------------
// Worker

#[derive(Clone, Debug)]
pub struct Request {
    pub generation: u64,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// 0 = unknown.
    pub duration_ms: u64,
}

pub struct LyricsWorker {
    tx: Sender<Request>,
}

impl LyricsWorker {
    pub fn spawn(shared: Shared, ctx: egui::Context) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel::<Request>();
        std::thread::Builder::new()
            .name("songsider-lyrics".into())
            .spawn(move || worker_loop(&rx, &shared, &ctx))?;
        Ok(Self { tx })
    }

    pub fn request(&self, req: Request) {
        let _ = self.tx.send(req);
    }
}

/// Drain the channel, keeping only the newest request.
fn newest(rx: &Receiver<Request>) -> Option<Request> {
    let mut last = None;
    while let Ok(r) = rx.try_recv() {
        last = Some(r);
    }
    last
}

fn is_current(shared: &Shared, generation: u64) -> bool {
    state::lock(shared).track_gen == generation
}

fn publish(shared: &Shared, ctx: &egui::Context, generation: u64, lyrics: Lyrics) {
    let mut s = state::lock(shared);
    if s.track_gen == generation {
        s.lyrics = lyrics;
        drop(s);
        state::repaint(shared, ctx);
    }
}

struct Worker<'a> {
    rx: &'a Receiver<Request>,
    shared: &'a Shared,
    ctx: &'a egui::Context,
    cache: Cache,
    agent: ureq::Agent,
    /// Set after HTTP 429: no requests until then (honours Retry-After).
    blocked_until: Option<Instant>,
    /// End of the previous HTTP call, for CALL_SPACING.
    last_call: Option<Instant>,
}

fn worker_loop(rx: &Receiver<Request>, shared: &Shared, ctx: &egui::Context) {
    let mut w = Worker {
        rx,
        shared,
        ctx,
        cache: Cache::open(),
        agent: make_agent(),
        blocked_until: None,
        last_call: None,
    };
    let mut pending: Option<Request> = None;
    loop {
        let req = match pending.take() {
            Some(r) => r,
            None => match rx.recv() {
                Ok(r) => r,
                Err(_) => return, // sender gone: app is exiting
            },
        };
        let req = newest(rx).unwrap_or(req);
        pending = w.handle(req);
    }
}

pub(crate) fn make_agent() -> ureq::Agent {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    // SChannel via native-tls: no bundled root store, no C crypto build.
    let tls = TlsConfig::builder()
        .provider(TlsProvider::NativeTls)
        .root_certs(RootCerts::PlatformVerifier)
        .build();
    let config = ureq::Agent::config_builder()
        .tls_config(tls)
        .user_agent(USER_AGENT)
        .timeout_connect(Some(Duration::from_secs(5)))
        .timeout_global(Some(Duration::from_secs(15)))
        .http_status_as_error(false)
        .build();
    ureq::Agent::new_with_config(config)
}

/// Only the fields we use; everything else (incl. the large `lyricsfile`) is
/// skipped by serde.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    instrumental: Option<bool>,
    #[serde(default)]
    plain_lyrics: Option<String>,
    #[serde(default)]
    synced_lyrics: Option<String>,
}

enum Found {
    Synced(String),
    Plain,
    Instrumental,
    Missing,
}

impl Record {
    fn classify(self) -> Found {
        match self.synced_lyrics {
            Some(s) if !s.trim().is_empty() => Found::Synced(s),
            _ if self.instrumental.unwrap_or(false) => Found::Instrumental,
            _ if self.plain_lyrics.as_deref().is_some_and(|p| !p.trim().is_empty()) => Found::Plain,
            _ => Found::Missing,
        }
    }
}

enum FetchErr {
    /// Network / 5xx after the retry budget was used.
    Transient,
    /// HTTP 429 with Retry-After seconds.
    RateLimited(u64),
    /// A newer request arrived; serve it instead.
    Superseded(Request),
    /// App is exiting.
    Shutdown,
}

enum Http<T> {
    Ok(T),
    NotFound,
}

impl Worker<'_> {
    /// Returns a newer request if one superseded this one.
    fn handle(&mut self, req: Request) -> Option<Request> {
        if !is_current(self.shared, req.generation) {
            return None;
        }
        let artist = clean_artist(&req.artist);
        let duration_s = ((req.duration_ms + 500) / 1000) as u32;
        let (artist_n, title_n) = (norm_key(&artist), norm_key(&req.title));
        let key = Cache::key(&artist_n, &title_n, duration_s);

        match self.cache.get_any(&Cache::lookup_keys(&artist_n, &title_n, duration_s)) {
            Some(CacheHit::Synced(text)) => {
                let lines = parse_lrc(&text);
                let l = if lines.is_empty() { Lyrics::NotFound } else { Lyrics::Synced(Arc::new(lines)) };
                publish(self.shared, self.ctx, req.generation, l);
                return None;
            }
            Some(CacheHit::Negative(kind)) => {
                publish(self.shared, self.ctx, req.generation, neg_to_lyrics(kind));
                return None;
            }
            None => {}
        }

        if self.blocked_until.is_some_and(|t| Instant::now() < t) {
            publish(self.shared, self.ctx, req.generation, Lyrics::Error);
            return None;
        }
        self.blocked_until = None;
        publish(self.shared, self.ctx, req.generation, Lyrics::Loading);

        match self.fetch(&req, &artist, duration_s) {
            Ok(Found::Synced(text)) => {
                let lines = parse_lrc(&text);
                if lines.is_empty() {
                    self.cache.put_negative(&key, NegKind::NotFound);
                    publish(self.shared, self.ctx, req.generation, Lyrics::NotFound);
                } else {
                    // Unknown duration: the match may be a different version
                    // of the song, so do not pin it in the cache forever.
                    if duration_s > 0 {
                        self.cache.put_synced(&key, &text);
                    }
                    publish(self.shared, self.ctx, req.generation, Lyrics::Synced(Arc::new(lines)));
                }
                None
            }
            Ok(found) => {
                let kind = match found {
                    Found::Plain => NegKind::PlainOnly,
                    Found::Instrumental => NegKind::Instrumental,
                    _ => NegKind::NotFound,
                };
                self.cache.put_negative(&key, kind);
                publish(self.shared, self.ctx, req.generation, neg_to_lyrics(kind));
                None
            }
            Err(FetchErr::Superseded(newer)) => Some(newer),
            Err(FetchErr::RateLimited(secs)) => {
                // LRCLIB: honour Retry-After plus up to ~30 % random jitter.
                let base = Duration::from_secs(secs.clamp(1, 3600));
                let wait = base + base.mul_f64(jitter_fraction() * 0.3);
                self.blocked_until = Some(Instant::now() + wait);
                publish(self.shared, self.ctx, req.generation, Lyrics::Error);
                None
            }
            Err(FetchErr::Transient) => {
                publish(self.shared, self.ctx, req.generation, Lyrics::Error);
                None
            }
            Err(FetchErr::Shutdown) => None,
        }
    }

    /// Up to 3 HTTP calls: exact get, relaxed get, search. One retry total.
    fn fetch(&mut self, req: &Request, artist: &str, duration_s: u32) -> Result<Found, FetchErr> {
        let mut retries_left = 1u8;
        let dur_param = (1..=3600).contains(&duration_s).then(|| duration_s.to_string());
        let mut best_fallback = Found::Missing;

        // 1) Exact signature.
        let title = req.title.trim();
        let mut params: Vec<(&str, &str)> = vec![("track_name", title), ("artist_name", artist)];
        if !req.album.trim().is_empty() {
            params.push(("album_name", req.album.trim()));
        }
        if let Some(d) = dur_param.as_deref() {
            params.push(("duration", d));
        }
        // /api/get requires a non-empty artist_name (400 otherwise).
        if !artist.is_empty() {
            if let Http::Ok(rec) = self.get_json::<Record>(API_GET, &params, req.generation, &mut retries_left)? {
                match rec.classify() {
                    f @ (Found::Synced(_) | Found::Instrumental) => return Ok(f),
                    f @ Found::Plain => best_fallback = f,
                    Found::Missing => {}
                }
            }
        }

        // 2) Relaxed: cleaned title, primary artist, no album.
        let title_c = clean_title(title);
        let artist_p = primary_artist(artist);
        if !artist_p.is_empty() && (title_c != title || artist_p != artist) {
            let mut params: Vec<(&str, &str)> = vec![("track_name", title_c.as_str()), ("artist_name", artist_p.as_str())];
            if let Some(d) = dur_param.as_deref() {
                params.push(("duration", d));
            }
            if let Http::Ok(rec) = self.get_json::<Record>(API_GET, &params, req.generation, &mut retries_left)? {
                match rec.classify() {
                    f @ (Found::Synced(_) | Found::Instrumental) => return Ok(f),
                    f @ Found::Plain => best_fallback = f,
                    Found::Missing => {}
                }
            }
        }

        // 3) Search, pick the synced record closest in duration.
        let params: Vec<(&str, &str)> = if artist_p.is_empty() {
            vec![("q", title_c.as_str())]
        } else {
            vec![("track_name", title_c.as_str()), ("artist_name", artist_p.as_str())]
        };
        if let Http::Ok(list) = self.get_json::<Vec<Record>>(API_SEARCH, &params, req.generation, &mut retries_left)? {
            let target = f64::from(duration_s);
            let mut best: Option<(f64, Record)> = None;
            for rec in list {
                let diff = match rec.duration {
                    Some(d) if duration_s > 0 => (d - target).abs(),
                    _ if duration_s > 0 => continue, // cannot verify: skip
                    _ => 0.0,                        // unknown track duration
                };
                if diff > MAX_DURATION_DIFF_S {
                    continue;
                }
                let has_synced = rec.synced_lyrics.as_deref().is_some_and(|s| !s.trim().is_empty());
                if !has_synced {
                    if matches!(best_fallback, Found::Missing) {
                        if let f @ (Found::Plain | Found::Instrumental) = rec.classify() {
                            best_fallback = f;
                        }
                    }
                    continue;
                }
                if best.as_ref().is_none_or(|(d, _)| diff < *d) {
                    best = Some((diff, rec));
                }
            }
            if let Some((_, rec)) = best {
                return Ok(rec.classify());
            }
        }
        Ok(best_fallback)
    }

    /// GET + JSON with at most `retries_left` retries for transient errors.
    /// Between attempts (and before each call) a newer request supersedes us.
    fn get_json<T: serde::de::DeserializeOwned>(
        &mut self,
        url: &str,
        params: &[(&str, &str)],
        generation: u64,
        retries_left: &mut u8,
    ) -> Result<Http<T>, FetchErr> {
        loop {
            if let Some(newer) = newest(self.rx) {
                return Err(FetchErr::Superseded(newer));
            }
            if !is_current(self.shared, generation) {
                // Track changed but the new request has not arrived yet:
                // wait for it rather than finishing stale work.
                return match self.rx.recv() {
                    Ok(r) => Err(FetchErr::Superseded(r)),
                    Err(_) => Err(FetchErr::Shutdown),
                };
            }

            // Space sequential calls; a newer track still interrupts the wait.
            if let Some(last) = self.last_call {
                let wait = CALL_SPACING.saturating_sub(last.elapsed());
                if !wait.is_zero() {
                    match self.rx.recv_timeout(wait) {
                        Ok(newer) => return Err(FetchErr::Superseded(newer)),
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => return Err(FetchErr::Shutdown),
                    }
                }
            }

            let mut rb = self.agent.get(url);
            for (k, v) in params {
                rb = rb.query(*k, *v);
            }
            let result = rb.call();
            self.last_call = Some(Instant::now());
            // Err = DNS / connect / TLS / timeout: transient, falls to retry.
            if let Ok(mut resp) = result {
                match resp.status().as_u16() {
                    200 => {
                        if let Ok(v) = resp.body_mut().read_json::<T>() {
                            return Ok(Http::Ok(v));
                        }
                        // Truncated/garbled body: fall through to the retry.
                    }
                    429 => {
                        let secs = resp
                            .headers()
                            .get("retry-after")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.trim().parse::<u64>().ok())
                            .unwrap_or(60);
                        return Err(FetchErr::RateLimited(secs));
                    }
                    500..=599 => {} // transient
                    // 404 TrackNotFound, 400 validation etc.: definitive.
                    _ => return Ok(Http::NotFound),
                }
            }
            if *retries_left == 0 {
                return Err(FetchErr::Transient);
            }
            *retries_left -= 1;
            // Back-off that still reacts instantly to a newer track.
            match self.rx.recv_timeout(RETRY_DELAY) {
                Ok(newer) => return Err(FetchErr::Superseded(newer)),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(FetchErr::Shutdown),
            }
        }
    }
}

/// Pseudo-random value in [0, 1) without a RNG crate: clock nanos hashed
/// (FNV-1a) with the process id, so simultaneous clients spread out.
fn jitter_fraction() -> f64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in nanos
        .to_le_bytes()
        .into_iter()
        .chain(std::process::id().to_le_bytes())
    {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (h % 10_000) as f64 / 10_000.0
}

fn neg_to_lyrics(kind: NegKind) -> Lyrics {
    match kind {
        NegKind::NotFound => Lyrics::NotFound,
        NegKind::PlainOnly => Lyrics::PlainOnly,
        NegKind::Instrumental => Lyrics::Instrumental,
    }
}

// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn times(v: &[(u32, String)]) -> Vec<u32> {
        v.iter().map(|l| l.0).collect()
    }

    #[test]
    fn timestamp_formats() {
        assert_eq!(parse_timestamp("01:02.34"), Some(62_340));
        assert_eq!(parse_timestamp("01:02.345"), Some(62_345));
        assert_eq!(parse_timestamp("01:02"), Some(62_000));
        assert_eq!(parse_timestamp("01:02.5"), Some(62_500));
        assert_eq!(parse_timestamp("01:02:50"), Some(62_500));
        assert_eq!(parse_timestamp("100:00.00"), Some(6_000_000));
        assert_eq!(parse_timestamp("ar:Someone"), None);
        assert_eq!(parse_timestamp("01:xx"), None);
        assert_eq!(parse_timestamp("01:02."), None);
        // hh:mm:ss.xx
        assert_eq!(parse_timestamp("01:02:03.45"), Some(3_723_450));
        assert_eq!(parse_timestamp("1:2:3:4"), None);
        // Overflowing u32 ms is rejected, not wrapped.
        assert_eq!(parse_timestamp("99999:59.99"), None);
    }

    #[test]
    fn parses_metadata_multi_stamps_bom_crlf_gaps() {
        let src = "\u{feff}[ar:Artist]\r\n[ti:Title]\r\n[00:05.00][00:20.00]Chorus\r\n[00:10.50]Verse\r\n[00:15.00]\r\nnot a lyric\r\n";
        let l = parse_lrc(src);
        assert_eq!(times(&l), vec![5_000, 10_500, 15_000, 20_000]);
        assert_eq!(l[0].1, "Chorus");
        assert_eq!(l[1].1, "Verse");
        assert_eq!(l[2].1, ""); // gap kept
        assert_eq!(l[3].1, "Chorus");
    }

    #[test]
    fn applies_offset_and_sorts() {
        let src = "[offset:+500]\n[00:02.00]b\n[00:01.00]a\n[00:00.20]z";
        let l = parse_lrc(src);
        assert_eq!(times(&l), vec![0, 500, 1_500]);
        assert_eq!(l[1].1, "a");
        let l = parse_lrc("[offset:-250]\n[00:01.00]a");
        assert_eq!(times(&l), vec![1_250]);
        // Absurd offsets must not overflow (saturating + clamped).
        let l = parse_lrc("[offset:-9223372036854775808]\n[00:01.00]a");
        assert_eq!(times(&l), vec![86_401_000]);
        let l = parse_lrc("[offset:9223372036854775807]\n[00:01.00]a");
        assert_eq!(times(&l), vec![0]);
        // hh:mm:ss.xx lines
        let l = parse_lrc("[01:00:00.50]late");
        assert_eq!(times(&l), vec![3_600_500]);
    }

    #[test]
    fn strips_word_tags() {
        let l = parse_lrc("[00:01.00]<00:01.00> Hello <00:01.50> world <b>");
        assert_eq!(l[0].1, "Hello world <b>");
    }

    #[test]
    fn thai_text_survives() {
        let l = parse_lrc("[00:01.00]สวัสดี ครับ");
        assert_eq!(l[0].1, "สวัสดี ครับ");
    }

    #[test]
    fn lookup() {
        let l = parse_lrc("[00:01.00]a\n[00:02.00]b\n[00:03.00]c");
        assert_eq!(line_at(&l, 0), None);
        assert_eq!(line_at(&l, 999), None);
        assert_eq!(line_at(&l, 1_000), Some(0));
        assert_eq!(line_at(&l, 2_500), Some(1));
        assert_eq!(line_at(&l, 99_000), Some(2));
        assert_eq!(next_line_start(&l, 0), Some(1_000));
        assert_eq!(next_line_start(&l, 1_000), Some(2_000));
        assert_eq!(next_line_start(&l, 3_000), None);
        assert_eq!(line_at(&[], 5), None);
    }

    #[test]
    fn normalisation() {
        assert_eq!(clean_artist("Some Band - Topic"), "Some Band");
        assert_eq!(clean_artist("SingerVEVO"), "Singer");
        assert_eq!(primary_artist("A, B & C"), "A");
        assert_eq!(primary_artist("A feat. B"), "A");
        assert_eq!(primary_artist("Solo"), "Solo");
        assert_eq!(clean_title("Song (Official Video)"), "Song");
        assert_eq!(clean_title("Song [MV] (feat. X)"), "Song");
        assert_eq!(clean_title("Song (Acoustic)"), "Song (Acoustic)");
        assert_eq!(clean_title("Song - Remastered 2011"), "Song");
        assert_eq!(clean_title("(Official Video)"), "(Official Video)");
    }
}
