// Discord Rich Presence: shows "Listening to <title>" on the user's profile.
//
// Talks to the local Discord client over its named pipe
// (\\.\pipe\discord-ipc-N). No network use of our own, no polling: one thread
// blocks on a channel and wakes only when the media state changed.
//
// Enabled only when %LOCALAPPDATA%\Songsider\config.txt has
// `discord_app_id=<Application ID from the Discord Developer Portal>`.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::state::{self, Shared};

const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;
/// Quiet time before sending, so a track change (title, then timeline, then
/// seek events) becomes one update. Discord allows 5 updates per 20 s.
const SETTLE: Duration = Duration::from_millis(1500);
/// A start-time shift smaller than this is extrapolation jitter, not a seek.
const SEEK_TOLERANCE_MS: i64 = 3000;
/// Largest response we bother to read.
const MAX_FRAME: usize = 64 * 1024;

const CONFIG_TEMPLATE: &str = "\
# Songsider settings. Lines starting with # are ignored.
#
# Discord Rich Presence (shows what you are listening to on your profile):
# 1. Open https://discord.com/developers/applications and press New Application.
#    The application's name is what Discord shows, e.g. \"Listening to YouTube Music\".
# 2. Copy its Application ID and put it after the = below, then restart Songsider.
discord_app_id=
";

fn config_path() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Songsider").join("config.txt"))
}

/// config.txt next to the exe (checked first, handy for a portable copy).
fn exe_config_path() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.join("config.txt"))
}

fn parse_app_id(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .find_map(|l| l.strip_prefix("discord_app_id"))
        .and_then(|rest| rest.trim_start().strip_prefix('='))
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty() && v.len() <= 32 && v.bytes().all(|b| b.is_ascii_digit()))
}

/// The configured Application ID (digits only) and the folder it came from
/// (the log is written there too). Looks next to the exe, then in
/// %LOCALAPPDATA%\Songsider, where a template is created on first run so the
/// user has something to fill in.
pub fn configured_app_id() -> Option<(String, PathBuf)> {
    let mut template_needed = false;
    for path in [exe_config_path(), config_path()].into_iter().flatten() {
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                if let Some(id) = parse_app_id(&text) {
                    return Some((id, path.parent()?.to_path_buf()));
                }
            }
            Err(_) => template_needed = Some(&path) == config_path().as_ref(),
        }
    }
    if template_needed {
        if let Some(path) = config_path() {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(&path, CONFIG_TEMPLATE);
        }
    }
    None
}

static LOG_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Append one line to %LOCALAPPDATA%\Songsider\discord.log (a few lines per
/// track change; the file is restarted when it passes 256 KB).
fn log(msg: &str) {
    let Some(path) = LOG_DIR.get().map(|d| d.join("discord.log")) else {
        return;
    };
    let big = std::fs::metadata(&path).is_ok_and(|m| m.len() > 256 * 1024);
    let file = OpenOptions::new().create(true).append(!big).write(true).truncate(big).open(&path);
    if let Ok(mut f) = file {
        let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let short: String = msg.chars().take(600).collect();
        let _ = writeln!(f, "{secs} {short}");
    }
}

/// Start the presence thread if an Application ID is configured.
pub fn spawn(shared: Shared) {
    let Some((app_id, dir)) = configured_app_id() else {
        return;
    };
    let _ = LOG_DIR.set(dir);
    log(&format!("start pid={} app_id={app_id}", std::process::id()));
    let (tx, rx) = std::sync::mpsc::channel();
    if !state::set_presence_notifier(&shared, tx) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("songsider-discord".into())
        .spawn(move || Presence::new(app_id, shared).run(&rx));
}

/// What we last told Discord.
#[derive(PartialEq)]
enum Shown {
    Nothing,
    Track { title: String, artist: String, start_ms: i64, end_ms: i64, art: Option<String> },

}

struct Presence {
    app_id: String,
    shared: Shared,
    pipe: Option<File>,
    shown: Shown,
    nonce: u64,
    /// Cleared if Discord rejects the newer status_display_type field.
    use_display_type: bool,
    /// Do not hammer the pipe when Discord is not running.
    next_connect: Instant,
    /// Cover lookup for the last track: (title, artist, https URL if found).
    art: Option<(String, String, Option<String>)>,
    agent: Option<ureq::Agent>,
}

impl Presence {
    fn new(app_id: String, shared: Shared) -> Self {
        Self {
            app_id,
            shared,
            pipe: None,
            shown: Shown::Nothing,
            nonce: 0,
            use_display_type: true,
            next_connect: Instant::now(),
            art: None,
            agent: None,
        }
    }

    fn run(mut self, rx: &Receiver<()>) {
        // Blocks until the media state changes; then waits for it to settle.
        while rx.recv().is_ok() {
            loop {
                match rx.recv_timeout(SETTLE) {
                    Ok(()) => {}
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            self.sync();
        }
    }

    fn wanted(&self) -> Shown {
        let s = state::lock(&self.shared);
        if !s.has_session || !s.playing || s.title.is_empty() {
            return Shown::Nothing;
        }
        let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
        let start_ms = now_ms - s.position_ms(Instant::now()) as i64;
        let end_ms = if s.duration_ms > 0 { start_ms + s.duration_ms as i64 } else { 0 };
        Shown::Track { title: s.title.clone(), artist: s.artist.clone(), start_ms, end_ms, art: None }
    }

    fn sync(&mut self) {
        let mut want = self.wanted();
        if let Shown::Track { title, artist, art, start_ms, end_ms } = &mut want {
            let duration_s = if *end_ms > *start_ms { ((*end_ms - *start_ms) / 1000) as u64 } else { 0 };
            *art = self.art_for(title, artist, duration_s);
        }
        let same = match (&self.shown, &want) {
            (Shown::Nothing, Shown::Nothing) => true,
            (
                Shown::Track { title: t0, artist: a0, start_ms: s0, end_ms: e0, .. },
                Shown::Track { title: t1, artist: a1, start_ms: s1, end_ms: e1, .. },
            ) => t0 == t1 && a0 == a1 && (s0 - s1).abs() < SEEK_TOLERANCE_MS && (*e0 == 0) == (*e1 == 0),
            _ => false,
        };
        if same {
            return;
        }
        // Nothing to clear if we never connected.
        if want == Shown::Nothing && self.pipe.is_none() {
            self.shown = Shown::Nothing;
            return;
        }
        if self.send_activity(&want) {
            self.shown = want;
        }
    }

    fn send_activity(&mut self, want: &Shown) -> bool {
        for attempt in 0..2 {
            if self.pipe.is_none() && !self.connect() {
                return false;
            }
            let payload = self.activity_json(want);
            match self.request(OP_FRAME, &payload) {
                Some(reply) => {
                    log(&format!("sent {payload}"));
                    log(&format!("reply {reply}"));
                    // Older clients may reject status_display_type: retry once without it.
                    if self.use_display_type && reply.contains("\"evt\":\"ERROR\"") && attempt == 0 {
                        self.use_display_type = false;
                        continue;
                    }
                    return true;
                }
                None => {
                    log("send failed: pipe closed or no reply");
                    // Pipe broke (Discord restarted): reconnect once.
                    self.pipe = None;
                    self.next_connect = Instant::now();
                }
            }
        }
        false
    }

    fn activity_json(&mut self, want: &Shown) -> String {
        self.nonce += 1;
        let activity = match want {
            Shown::Nothing => serde_json::Value::Null,
            Shown::Track { title, artist, start_ms, end_ms, art } => {
                let mut timestamps = serde_json::json!({ "start": start_ms });
                if *end_ms > 0 {
                    timestamps["end"] = serde_json::json!(end_ms);
                }
                let mut a = serde_json::json!({
                    "type": 2, // Listening
                    "details": field(title),
                    "timestamps": timestamps,
                });
                if !artist.is_empty() {
                    a["state"] = serde_json::json!(field(artist));
                }
                if let Some(url) = art {
                    // Discord fetches https images itself and shows them as the cover.
                    a["assets"] = serde_json::json!({ "large_image": url });
                }
                if self.use_display_type {
                    a["status_display_type"] = serde_json::json!(2); // show the title
                }
                a
            }
        };
        serde_json::json!({
            "cmd": "SET_ACTIVITY",
            "args": { "pid": std::process::id(), "activity": activity },
            "nonce": self.nonce.to_string(),
        })
        .to_string()
    }

    /// Cover image URL for this track: memory, then disk cache, then one
    /// search lookup (iTunes, then Deezer; no API key). Looked up once per song.
    fn art_for(&mut self, title: &str, artist: &str, duration_s: u64) -> Option<String> {
        if let Some((t, a, url)) = &self.art {
            if t == title && a == artist {
                return url.clone();
            }
        }
        let cache_file = art_cache_file(title, artist);
        let cached = cache_file.as_ref().and_then(|p| read_art_cache(p));
        let url = match cached {
            Some(hit) => hit,
            None => {
                let agent = self.agent.get_or_insert_with(crate::lyrics::make_agent).clone();
                let found = lookup_art(&agent, title, artist, duration_s);
                log(&format!("cover lookup {title:?} / {artist:?} -> {found:?}"));
                // Only a definite answer is cached; a network error is retried next time.
                if let (Some(path), Ok(answer)) = (&cache_file, &found) {
                    if let Some(dir) = path.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    let _ = std::fs::write(path, answer.as_deref().unwrap_or(""));
                }
                found.unwrap_or(None)
            }
        };
        self.art = Some((title.to_owned(), artist.to_owned(), url.clone()));
        url
    }

    fn connect(&mut self) -> bool {
        let now = Instant::now();
        if now < self.next_connect {
            return false;
        }
        self.next_connect = now + Duration::from_secs(30);
        for n in 0..10 {
            let Ok(pipe) = OpenOptions::new().read(true).write(true).open(format!(r"\\.\pipe\discord-ipc-{n}")) else {
                continue;
            };
            self.pipe = Some(pipe);
            let hello = serde_json::json!({ "v": 1, "client_id": self.app_id }).to_string();
            match self.request(OP_HANDSHAKE, &hello) {
                Some(ready) => {
                    log(&format!("connected discord-ipc-{n}: {}", ready.chars().take(160).collect::<String>()));
                    self.shown = Shown::Nothing;
                    return true;
                }
                None => log(&format!("handshake refused on discord-ipc-{n}")),
            }
            self.pipe = None;
        }
        log("no Discord pipe available");
        false
    }

    /// Write one frame and read Discord's reply to it.
    fn request(&mut self, op: u32, json: &str) -> Option<String> {
        let pipe = self.pipe.as_mut()?;
        let mut frame = Vec::with_capacity(8 + json.len());
        frame.extend_from_slice(&op.to_le_bytes());
        frame.extend_from_slice(&(json.len() as u32).to_le_bytes());
        frame.extend_from_slice(json.as_bytes());
        pipe.write_all(&frame).ok()?;

        let mut head = [0u8; 8];
        pipe.read_exact(&mut head).ok()?;
        let reply_op = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
        let len = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
        if len > MAX_FRAME {
            return None;
        }
        let mut body = vec![0u8; len];
        pipe.read_exact(&mut body).ok()?;
        // Op 2 = CLOSE (e.g. invalid Application ID).
        (reply_op != 2).then(|| String::from_utf8_lossy(&body).into_owned())
    }
}

/// A "not found" answer is asked again after this long.
const ART_MISS_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
fn art_cache_file(title: &str, artist: &str) -> Option<PathBuf> {
    let key = crate::cache::Cache::key(&artist.to_lowercase(), &title.to_lowercase(), 0);
    Some(config_path()?.with_file_name("art").join(format!("{key}.txt")))
}

/// Some(Some(url)) = cached hit, Some(None) = fresh cached miss, None = ask.
fn read_art_cache(path: &std::path::Path) -> Option<Option<String>> {
    let text = std::fs::read_to_string(path).ok()?;
    let url = text.trim();
    if url.starts_with("https://") {
        return Some(Some(url.to_owned()));
    }
    let age = std::fs::metadata(path).ok()?.modified().ok()?.elapsed().ok()?;
    (age < ART_MISS_TTL).then_some(None)
}

/// Letters and digits only, lowercased: tolerant title/artist comparison.
fn loose(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Ok(Some(url)) found, Ok(None) definitely not found, Err(()) network trouble.
///
/// Two public searches, no API key: iTunes (Thai store, which also finds Thai
/// artists whose name is stored in Latin script), then Deezer. Plain
/// "title artist" queries proved more reliable than field-specific ones.
fn lookup_art(agent: &ureq::Agent, title: &str, artist: &str, duration_s: u64) -> Result<Option<String>, ()> {
    let clean_title = crate::lyrics::clean_title(title);
    let main_artist = crate::lyrics::primary_artist(artist);
    let want_title = loose(&clean_title);
    let want_artist = loose(&main_artist);
    if want_title.is_empty() {
        return Ok(None);
    }
    let term = format!("{clean_title} {main_artist}");
    let term = term.trim();
    // The artist is part of the query, so when our artist name is not ASCII
    // (e.g. Thai) and the service stores it in Latin, the names cannot be
    // compared: an exact title match is accepted then.
    let artist_comparable = main_artist.is_ascii();
    let matches = |t: &str, a: &str, dur_s: u64| {
        let (t, a) = (loose(t), loose(a));
        let exact = t == want_title;
        let title_ok = !t.is_empty() && (exact || t.starts_with(&want_title) || want_title.starts_with(&t));
        let artist_ok = !a.is_empty() && !want_artist.is_empty() && (a.contains(&want_artist) || want_artist.contains(&a));
        let duration_ok = duration_s > 0 && dur_s.abs_diff(duration_s) <= 3;
        title_ok && (artist_ok || duration_ok || (exact && !artist_comparable))
    };
    let mut any_ok = false;

    let itunes = agent
        .get("https://itunes.apple.com/search")
        .query("term", term)
        .query("entity", "song")
        .query("limit", "10")
        .query("country", "TH")
        .call()
        .ok()
        .and_then(|mut r| r.body_mut().read_json::<serde_json::Value>().ok());
    if let Some(json) = itunes {
        any_ok = true;
        let results = json["results"].as_array().map(Vec::as_slice).unwrap_or_default();
        let hit = results.iter().find(|r| {
            matches(
                r["trackName"].as_str().unwrap_or(""),
                r["artistName"].as_str().unwrap_or(""),
                r["trackTimeMillis"].as_u64().unwrap_or(0) / 1000,
            )
        });
        if let Some(url) = hit.and_then(|r| r["artworkUrl100"].as_str()).filter(|u| u.starts_with("https://")) {
            return Ok(Some(url.replace("100x100bb", "512x512bb")));
        }
    }

    let deezer = agent
        .get("https://api.deezer.com/search")
        .query("q", term)
        .query("limit", "10")
        .call()
        .ok()
        .and_then(|mut r| r.body_mut().read_json::<serde_json::Value>().ok());
    if let Some(json) = deezer {
        any_ok = true;
        let results = json["data"].as_array().map(Vec::as_slice).unwrap_or_default();
        let hit = results.iter().find(|r| {
            matches(
                r["title"].as_str().unwrap_or(""),
                r["artist"]["name"].as_str().unwrap_or(""),
                r["duration"].as_u64().unwrap_or(0),
            )
        });
        let url = hit.and_then(|r| r["album"]["cover_big"].as_str().or(r["album"]["cover_medium"].as_str()));
        if let Some(url) = url.filter(|u| u.starts_with("https://")) {
            return Ok(Some(url.to_owned()));
        }
    }

    if any_ok {
        Ok(None)
    } else {
        Err(())
    }
}

/// Discord requires 2..=128 characters per text field.
fn field(s: &str) -> String {
    let mut out: String = s.chars().take(128).collect();
    while out.chars().count() < 2 {
        out.push(' ');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Live check against the running Discord client; needs the configured
    /// Application ID. Run with: cargo test --release live_presence -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_presence() {
        let (app_id, _) = configured_app_id().expect("discord_app_id in config.txt");
        let shared = state::new_shared();
        {
            let mut s = state::lock(&shared);
            s.has_session = true;
            s.playing = true;
            s.title = "Songsider test track".into();
            s.artist = "Songsider".into();
            s.duration_ms = 180_000;
        }
        let mut p = Presence::new(app_id, shared);
        assert!(p.connect(), "could not connect / handshake with Discord");
        let want = p.wanted();
        let json = p.activity_json(&want);
        let reply = p.request(OP_FRAME, &json).expect("no reply to SET_ACTIVITY");
        println!("REPLY: {reply}");
        assert!(!reply.contains("\"evt\":\"ERROR\""), "Discord rejected the activity");
        std::thread::sleep(Duration::from_secs(8));
        let clear = p.activity_json(&Shown::Nothing);
        println!("CLEAR: {:?}", p.request(OP_FRAME, &clear));
    }

    /// Live end-to-end check: real media session -> presence thread.
    /// cargo test --release live_media -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_media() {
        let shared = state::new_shared();
        let ctx = eframe::egui::Context::default();
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(state::set_presence_notifier(&shared, tx));
        let lyrics = crate::lyrics::LyricsWorker::spawn(shared.clone(), ctx.clone()).expect("lyrics");
        crate::media::spawn(shared.clone(), ctx, lyrics).expect("media");
        let (app_id, _) = configured_app_id().expect("app id");
        let p = Presence::new(app_id, shared);
        std::thread::spawn(move || p.run(&rx));
        std::thread::sleep(Duration::from_secs(12));
    }

    /// cargo test --release live_art -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_art() {
        let agent = crate::lyrics::make_agent();
        for (t, a, d) in [
            ("Rodrick Rules", "Malcolm Todd", 183),
            ("Drive", "วิโอเลต วอเทียร์", 0),
            ("ลา ลา ลา", "เดปท์", 264),
            ("Nemo", "Nightwish", 0),
            ("เมื่อไหร่ที่คิดถึงเธอ (Echo)", "LANDOKMAI", 262),
            ("zzzz no such song qqq", "nobody", 100),
        ] {
            println!("{t} / {a} -> {:?}", lookup_art(&agent, t, a, d));
        }
    }

    #[test]
    fn loose_compare() {
        assert_eq!(loose("Who's the Fool?"), "whosthefool");
        assert_eq!(loose("ลา ลา ลา"), loose("ลาลาลา"));
    }

    #[test]
    fn field_length_limits() {
        assert_eq!(field("a").chars().count(), 2);
        assert_eq!(field(&"ก".repeat(300)).chars().count(), 128);
        assert_eq!(field("Drive"), "Drive");
    }
}
