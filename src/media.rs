// ฟัง event จาก Windows Media Session (GlobalSystemMediaTransportControls)
// ใช้ event MediaPropertiesChanged / PlaybackInfoChanged / TimelinePropertiesChanged ไม่ poll
// เมื่อมีการเปลี่ยน -> ส่งข้อมูลผ่าน channel แล้วเรียก ctx.request_repaint()
//
// Threading: WinRT invokes our handlers on MTA thread-pool threads. Handlers
// only push a tiny enum into an mpsc channel. One dedicated worker thread
// blocks on that channel (0 CPU idle) and does all the WinRT reads.
//
// Track-change work (lyrics request, cover decode) is debounced by a short
// "settle" window: browsers fire several events per change and the timeline /
// thumbnail often arrive after the title.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use eframe::egui;
use windows::Foundation::{
    AsyncOperationCompletedHandler, AsyncStatus, DateTime, IAsyncOperation, TypedEventHandler,
};
use windows::Media::Control::{
    CurrentSessionChangedEventArgs, GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionMediaProperties as MediaProps,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status, MediaPropertiesChangedEventArgs,
    PlaybackInfoChangedEventArgs, SessionsChangedEventArgs, TimelinePropertiesChangedEventArgs,
};
use windows::Storage::Streams::DataReader;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

use crate::lyrics::{LyricsWorker, Request};
use crate::state::{self, Lyrics, Shared};

/// Cover texture edge in pixels (drawn at 64 pt; 96 px stays sharp at 150 %).
const COVER_PX: u32 = 96;
/// Thumbnails larger than this are ignored (normal ones are a few hundred KB).
const MAX_THUMB_BYTES: u64 = 8 * 1024 * 1024;
/// Quiet time after the last event before track-change work runs.
const SETTLE: Duration = Duration::from_millis(350);
/// While the timeline still belongs to the previous track, wait this much more
/// (at most `MAX_SETTLE_EXTENSIONS` times) so lyrics get the right duration.
const SETTLE_EXTEND: Duration = Duration::from_millis(500);
const MAX_SETTLE_EXTENSIONS: u8 = 2;
/// Thumbnail reads per track (bounds work if a source spams property events).
const MAX_THUMB_READS: u8 = 6;
/// Timeline older than the track change by more than this is the old track's.
const STALE_TICKS: i64 = 2 * DateTime::TICKS_PER_SECOND;
const TICKS_PER_MS: i64 = 10_000;
/// Upper bound for any single WinRT async call (join() alone waits forever).
const ASYNC_TIMEOUT: Duration = Duration::from_secs(3);
/// RequestAsync can be slow on first use after boot.
const MANAGER_TIMEOUT: Duration = Duration::from_secs(10);
/// RequestAsync attempts (the media service may still be starting at logon).
const MANAGER_ATTEMPTS: u32 = 3;
const MANAGER_RETRY_WAIT: Duration = Duration::from_secs(5);

/// Bounded replacement for `IAsyncOperation::join()`.
///
/// Uses only the public projection: `Status()`, `SetCompleted()` (WinRT calls
/// the handler immediately if the op already finished), `GetResults()` and
/// `Cancel()`. On timeout the op is cancelled and an error is returned.
fn join_timeout<T: windows::core::RuntimeType + 'static>(
    op: &IAsyncOperation<T>,
    timeout: Duration,
) -> windows::core::Result<T> {
    if op.Status()? == AsyncStatus::Started {
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        op.SetCompleted(&AsyncOperationCompletedHandler::<T>::new(move |_, _| {
            let _ = tx.try_send(());
            Ok(())
        }))?;
        if rx.recv_timeout(timeout).is_err() {
            let _ = op.Cancel();
            return Err(windows::core::Error::empty());
        }
    }
    op.GetResults()
}

#[derive(Clone, Copy)]
enum Ev {
    Sessions,
    Props,
    Playback,
    Timeline,
}

/// Bit set of pending event kinds (several events coalesce into one pass).
#[derive(Default, Clone, Copy)]
struct Pending {
    sessions: bool,
    props: bool,
    playback: bool,
    timeline: bool,
}

impl Pending {
    fn add(&mut self, ev: Ev) {
        match ev {
            Ev::Sessions => self.sessions = true,
            Ev::Props => self.props = true,
            Ev::Playback => self.playback = true,
            Ev::Timeline => self.timeline = true,
        }
    }
}

pub fn spawn(shared: Shared, ctx: egui::Context, lyrics: LyricsWorker) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("songsider-media".into())
        .spawn(move || run(shared, ctx, lyrics))
        .map(|_| ())
}

fn run(shared: Shared, ctx: egui::Context, lyrics: LyricsWorker) {
    // MTA: GSMTC objects are agile and async ops can be joined here.
    // S_FALSE (already initialised) is Ok; RPC_E_CHANGED_MODE cannot happen on
    // a fresh thread, and if it did WinRT calls would still work, so ignore.
    // SAFETY: plain FFI call with a valid constant.
    let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };

    // A few tries, then give up for this session (e.g. Windows N without
    // the Media Feature Pack). A plain sleep is fine: this thread has nothing
    // else to do yet and it only happens at startup.
    let mut manager = None;
    for attempt in 1..=MANAGER_ATTEMPTS {
        if let Ok(m) = Manager::RequestAsync().and_then(|op| join_timeout(&op, MANAGER_TIMEOUT)) {
            manager = Some(m);
            break;
        }
        if attempt < MANAGER_ATTEMPTS {
            std::thread::sleep(MANAGER_RETRY_WAIT);
        }
    }
    let Some(manager) = manager else { return };

    let (tx, rx) = mpsc::channel::<Ev>();
    let _mgr_sub = match ManagerSub::new(&manager, &tx) {
        Ok(s) => s,
        Err(_) => return,
    };

    let mut w = MediaWorker {
        shared,
        ctx,
        lyrics,
        tx,
        manager,
        sub: None,
        track: TrackState::default(),
        session_fresh: false,
        status_changed_sys: 0,
        settle_at: None,
        settle_extensions: 0,
    };
    w.process(Pending {
        sessions: true,
        ..Pending::default()
    });
    w.event_loop(&rx);
}

/// Manager-level subscriptions, removed on drop.
struct ManagerSub {
    manager: Manager,
    t_sessions: i64,
    t_current: i64,
}

impl ManagerSub {
    fn new(manager: &Manager, tx: &Sender<Ev>) -> windows::core::Result<Self> {
        let t1 = tx.clone();
        let t_sessions = manager.SessionsChanged(&TypedEventHandler::<Manager, SessionsChangedEventArgs>::new(
            move |_, _| {
                let _ = t1.send(Ev::Sessions);
                Ok(())
            },
        ))?;
        let t2 = tx.clone();
        let t_current = match manager.CurrentSessionChanged(
            &TypedEventHandler::<Manager, CurrentSessionChangedEventArgs>::new(move |_, _| {
                let _ = t2.send(Ev::Sessions);
                Ok(())
            }),
        ) {
            Ok(t) => t,
            Err(e) => {
                let _ = manager.RemoveSessionsChanged(t_sessions);
                return Err(e);
            }
        };
        Ok(Self {
            manager: manager.clone(),
            t_sessions,
            t_current,
        })
    }
}

impl Drop for ManagerSub {
    fn drop(&mut self) {
        let _ = self.manager.RemoveSessionsChanged(self.t_sessions);
        let _ = self.manager.RemoveCurrentSessionChanged(self.t_current);
    }
}

/// Session-level subscriptions, removed on drop (so switching sessions never
/// leaks handlers or keeps a dead session alive).
struct SessionSub {
    session: Session,
    t_props: Option<i64>,
    t_play: Option<i64>,
    t_time: Option<i64>,
}

impl SessionSub {
    fn new(session: Session, tx: &Sender<Ev>) -> Self {
        let t1 = tx.clone();
        let t_props = session
            .MediaPropertiesChanged(&TypedEventHandler::<Session, MediaPropertiesChangedEventArgs>::new(
                move |_, _| {
                    let _ = t1.send(Ev::Props);
                    Ok(())
                },
            ))
            .ok();
        let t2 = tx.clone();
        let t_play = session
            .PlaybackInfoChanged(&TypedEventHandler::<Session, PlaybackInfoChangedEventArgs>::new(
                move |_, _| {
                    let _ = t2.send(Ev::Playback);
                    Ok(())
                },
            ))
            .ok();
        let t3 = tx.clone();
        let t_time = session
            .TimelinePropertiesChanged(&TypedEventHandler::<Session, TimelinePropertiesChangedEventArgs>::new(
                move |_, _| {
                    let _ = t3.send(Ev::Timeline);
                    Ok(())
                },
            ))
            .ok();
        Self {
            session,
            t_props,
            t_play,
            t_time,
        }
    }
}

impl Drop for SessionSub {
    fn drop(&mut self) {
        if let Some(t) = self.t_props {
            let _ = self.session.RemoveMediaPropertiesChanged(t);
        }
        if let Some(t) = self.t_play {
            let _ = self.session.RemovePlaybackInfoChanged(t);
        }
        if let Some(t) = self.t_time {
            let _ = self.session.RemoveTimelinePropertiesChanged(t);
        }
    }
}

/// Per-track bookkeeping on the worker side.
#[derive(Default)]
struct TrackState {
    /// (title, artist) of the current track; empty title = no track.
    title: String,
    artist: String,
    album: String,
    generation: u64,
    /// System time (WinRT ticks) when we saw this track start.
    changed_sys: i64,
    lyrics_requested: bool,
    /// Duration (s) the lyrics request used; a later, clearly different
    /// duration triggers one re-request.
    requested_duration_s: u32,
    lyrics_rerequested: bool,
    /// Latest duration from a timeline that belongs to this track (ms).
    duration_ms: u64,
    timeline_fresh: bool,
    /// Hash of the thumbnail bytes currently shown (0 = none).
    thumb_hash: u64,
    thumb_reads: u8,
}

struct MediaWorker {
    shared: Shared,
    ctx: egui::Context,
    lyrics: LyricsWorker,
    tx: Sender<Ev>,
    manager: Manager,
    sub: Option<SessionSub>,
    track: TrackState,
    /// Set when we (re)subscribed to a session: the first track seen there is
    /// "already playing", so its timeline is never considered stale.
    session_fresh: bool,
    /// System time (ticks) of the last playing <-> paused transition.
    status_changed_sys: i64,
    settle_at: Option<Instant>,
    settle_extensions: u8,
}

fn now_sys() -> i64 {
    DateTime::now().universal_time
}

impl MediaWorker {
    fn event_loop(&mut self, rx: &Receiver<Ev>) {
        loop {
            // Block forever when nothing is pending; otherwise until the
            // settle deadline. No polling.
            let first = match self.settle_at {
                None => match rx.recv() {
                    Ok(ev) => Some(ev),
                    Err(_) => return,
                },
                Some(at) => {
                    let wait = at.saturating_duration_since(Instant::now());
                    match rx.recv_timeout(wait) {
                        Ok(ev) => Some(ev),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            };
            match first {
                Some(ev) => {
                    let mut p = Pending::default();
                    p.add(ev);
                    while let Ok(ev) = rx.try_recv() {
                        p.add(ev);
                    }
                    self.process(p);
                }
                None => {
                    self.settle_at = None;
                    self.on_settled();
                }
            }
        }
    }

    fn process(&mut self, p: Pending) {
        let mut changed = false;
        if p.sessions {
            changed |= self.select_session();
        }
        let Some(session) = self.sub.as_ref().map(|s| s.session.clone()) else {
            if changed {
                state::repaint(&self.shared, &self.ctx);
            }
            return;
        };
        // A fresh session subscription implies a full refresh.
        let all = changed;
        if all || p.props {
            changed |= self.read_props(&session, false) != PropsResult::Unchanged;
        }
        if all || p.playback {
            // force on a fresh subscription: adopt the new session's
            // status/rate even if it happens to equal the old one's.
            changed |= self.read_playback(&session, all);
        }
        if all || p.timeline || p.playback || p.props {
            // Browsers often update the timeline together with play/pause or
            // track changes without a separate event.
            changed |= self.read_timeline(&session);
        }
        if changed {
            state::repaint(&self.shared, &self.ctx);
        }
    }

    // ---- session selection -------------------------------------------------

    /// Pick the best session and (re)subscribe if it changed.
    /// Returns true if the selection changed.
    fn select_session(&mut self) -> bool {
        let best = self.best_session();
        let same = match (&best, &self.sub) {
            (Some(b), Some(cur)) => *b == cur.session,
            (None, None) => true,
            _ => false,
        };
        if same {
            return false;
        }
        // Drop the old subscription first (removes its handlers).
        self.sub = None;
        match best {
            Some(session) => {
                self.sub = Some(SessionSub::new(session, &self.tx));
                self.session_fresh = true;
                // The old session's pause time means nothing for this one.
                // process() re-reads playback info for a fresh subscription.
                self.status_changed_sys = 0;
                state::lock(&self.shared).has_session = true;
            }
            None => self.clear_track(false),
        }
        true
    }

    fn best_session(&self) -> Option<Session> {
        let current = self.manager.GetCurrentSession().ok();
        let sessions = self.manager.GetSessions().ok()?;
        let mut best: Option<(i32, Session)> = None;
        // Index loop, not `for s in &sessions`: the IntoIterator impl in
        // windows-collections unwraps First() and would abort on failure.
        let count = sessions.Size().unwrap_or(0);
        for i in 0..count {
            let Ok(s) = sessions.GetAt(i) else { continue };
            let id = s
                .SourceAppUserModelId()
                .map(|h| h.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            debug_log_session_id(&id);
            let playing = s
                .GetPlaybackInfo()
                .and_then(|i| i.PlaybackStatus())
                .is_ok_and(|st| st == Status::Playing);
            let is_current = current.as_ref().is_some_and(|c| *c == s);
            let score = session_score(&id, playing, is_current);
            if best.as_ref().is_none_or(|(b, _)| score > *b) {
                best = Some((score, s));
            }
        }
        best.map(|(_, s)| s).or(current)
    }

    // ---- reading WinRT state -----------------------------------------------

    /// Read media properties and apply them. `from_settle` suppresses
    /// re-scheduling the settle timer (avoids a settle -> settle loop).
    fn read_props(&mut self, session: &Session, from_settle: bool) -> PropsResult {
        match fetch_props(session) {
            Some(props) => self.apply_props(&props, from_settle),
            None => PropsResult::Unchanged,
        }
    }

    fn apply_props(&mut self, props: &MediaProps, from_settle: bool) -> PropsResult {
        let title = hs(props.Title()).trim().to_owned();
        let mut artist = hs(props.Artist()).trim().to_owned();
        if artist.is_empty() {
            artist = hs(props.AlbumArtist()).trim().to_owned();
        }
        let album = hs(props.AlbumTitle()).trim().to_owned();

        if title.is_empty() {
            // Transient during track changes in browsers: decide after the
            // settle window instead of blanking the overlay right away.
            if !from_settle {
                self.schedule_settle();
            }
            return PropsResult::Unchanged;
        }

        if title == self.track.title && artist == self.track.artist {
            self.session_fresh = false;
            // Same track. Album may fill in late; thumbnail may arrive late.
            let mut res = PropsResult::Unchanged;
            if album != self.track.album && !album.is_empty() {
                self.track.album.clone_from(&album);
                state::lock(&self.shared).album = album;
                res = PropsResult::Changed;
            }
            if !from_settle && self.track.thumb_reads < MAX_THUMB_READS {
                self.schedule_settle();
            }
            return res;
        }

        self.new_track(title, artist, album);
        PropsResult::NewTrack
    }

    fn new_track(&mut self, title: String, artist: String, album: String) {
        let now = Instant::now();
        // First track after (re)subscribing: it did not "just start", so any
        // timeline it has is valid. Otherwise remember when it changed.
        let sys = if std::mem::take(&mut self.session_fresh) { 0 } else { now_sys() };
        let generation = {
            let mut s = state::lock(&self.shared);
            s.track_gen = s.track_gen.wrapping_add(1);
            s.has_session = true;
            s.title.clone_from(&title);
            s.artist.clone_from(&artist);
            s.album.clone_from(&album);
            s.duration_ms = 0;
            s.anchor_pos_ms = 0;
            s.anchor_at = now;
            s.lyrics = Lyrics::Loading;
            s.cover = None;
            s.cover_version = s.cover_version.wrapping_add(1);
            s.track_gen
        };
        self.track = TrackState {
            title,
            artist,
            album,
            generation,
            changed_sys: sys,
            ..TrackState::default()
        };
        self.settle_extensions = 0;
        self.schedule_settle();
    }

    fn clear_track(&mut self, keep_session: bool) {
        let mut s = state::lock(&self.shared);
        s.track_gen = s.track_gen.wrapping_add(1);
        s.has_session = keep_session;
        s.title.clear();
        s.artist.clear();
        s.album.clear();
        s.duration_ms = 0;
        s.playing = false;
        s.anchor_pos_ms = 0;
        s.anchor_at = Instant::now();
        s.lyrics = Lyrics::Idle;
        s.cover = None;
        s.cover_version = s.cover_version.wrapping_add(1);
        drop(s);
        self.track = TrackState::default();
        self.settle_at = None;
    }

    fn read_playback(&mut self, session: &Session, force: bool) -> bool {
        let Ok(info) = session.GetPlaybackInfo() else {
            return false;
        };
        let playing = info.PlaybackStatus().is_ok_and(|st| st == Status::Playing);
        let rate = info
            .PlaybackRate()
            .and_then(|r| r.Value())
            .ok()
            .filter(|r| r.is_finite() && *r > 0.0 && *r <= 16.0)
            .unwrap_or(1.0);
        let now = Instant::now();
        let mut s = state::lock(&self.shared);
        if !force && s.playing == playing && (s.rate - rate).abs() < 1e-6 {
            return false;
        }
        // Freeze/continue from the extrapolated position.
        s.reanchor(now);
        if s.playing != playing {
            self.status_changed_sys = now_sys();
        }
        s.playing = playing;
        s.rate = rate;
        true
    }

    fn read_timeline(&mut self, session: &Session) -> bool {
        let Ok(tl) = session.GetTimelineProperties() else {
            return false;
        };
        let (Ok(start), Ok(end), Ok(pos), Ok(last)) =
            (tl.StartTime(), tl.EndTime(), tl.Position(), tl.LastUpdatedTime())
        else {
            return false;
        };
        let (start, end, pos, last) = (start.duration, end.duration, pos.duration, last.universal_time);

        // Timeline not yet updated for this track (browsers lag behind the
        // title): ignore it, the anchor stays at 0 from the track change.
        if last <= 0 || last < self.track.changed_sys.saturating_sub(STALE_TICKS) {
            return false;
        }
        self.track.timeline_fresh = true;

        let duration_ms = u64::try_from(end.saturating_sub(start) / TICKS_PER_MS).unwrap_or(0);
        let raw_pos_ms = u64::try_from(pos.saturating_sub(start) / TICKS_PER_MS).unwrap_or(0);

        let now_sys = now_sys();
        let now = Instant::now();
        let mut s = state::lock(&self.shared);
        // Time the media actually played since `last`: up to now if playing,
        // up to the moment we saw it pause otherwise.
        let until = if s.playing {
            now_sys
        } else {
            self.status_changed_sys.min(now_sys)
        };
        // Clamp to 6 h: protects against clock jumps / garbage timestamps.
        let elapsed_ticks = until.saturating_sub(last).clamp(0, 6 * 3600 * DateTime::TICKS_PER_SECOND);
        let elapsed_ms = (elapsed_ticks as f64 / TICKS_PER_MS as f64) * s.rate;
        let mut pos_ms = raw_pos_ms.saturating_add(elapsed_ms as u64);
        if duration_ms > 0 {
            pos_ms = pos_ms.min(duration_ms);
        }

        let changed_duration = duration_ms > 0 && s.duration_ms != duration_ms;
        if duration_ms > 0 {
            s.duration_ms = duration_ms;
        }
        let old = s.position_ms(now);
        s.anchor_pos_ms = pos_ms;
        s.anchor_at = now;
        drop(s);
        if duration_ms > 0 {
            self.track.duration_ms = duration_ms;
        }
        self.maybe_rerequest_lyrics();
        changed_duration || old.abs_diff(pos_ms) > 250
    }

    // ---- settle: lyrics + cover ----------------------------------------------

    fn schedule_settle(&mut self) {
        self.settle_at = Some(Instant::now() + SETTLE);
    }

    fn on_settled(&mut self) {
        let Some(session) = self.sub.as_ref().map(|s| s.session.clone()) else {
            return;
        };
        let props = fetch_props(&session);
        let title_now = props.as_ref().map(|p| hs(p.Title())).unwrap_or_default();
        if title_now.trim().is_empty() {
            if !self.track.title.is_empty() {
                // Still no title after the quiet period: nothing is loaded.
                self.clear_track(true);
                state::repaint(&self.shared, &self.ctx);
            }
            return;
        }
        // Make sure we are on the right track (an event may have been missed).
        let applied = match props.as_ref() {
            Some(p) => self.apply_props(p, true),
            None => PropsResult::Unchanged,
        };
        match applied {
            PropsResult::NewTrack => {
                // Title changed during the quiet period: new_track() already
                // re-armed the settle timer for the new track.
                state::repaint(&self.shared, &self.ctx);
                return;
            }
            PropsResult::Changed => state::repaint(&self.shared, &self.ctx),
            PropsResult::Unchanged => {}
        }
        self.read_timeline(&session);

        if !self.track.timeline_fresh && self.settle_extensions < MAX_SETTLE_EXTENSIONS {
            self.settle_extensions += 1;
            self.settle_at = Some(Instant::now() + SETTLE_EXTEND);
            return;
        }

        if !self.track.lyrics_requested {
            self.request_lyrics();
        }
        if let Some(props) = props {
            if self.track.thumb_reads < MAX_THUMB_READS {
                self.track.thumb_reads += 1;
                self.update_cover(&props);
            }
        }
        state::repaint(&self.shared, &self.ctx);
    }

    fn request_lyrics(&mut self) {
        let t = &mut self.track;
        if t.title.is_empty() {
            return;
        }
        t.lyrics_requested = true;
        t.requested_duration_s = ((t.duration_ms + 500) / 1000) as u32;
        self.lyrics.request(Request {
            generation: t.generation,
            title: t.title.clone(),
            artist: t.artist.clone(),
            album: t.album.clone(),
            duration_ms: t.duration_ms,
        });
    }

    /// The duration became known (or changed a lot) after lyrics were
    /// requested: ask once more, since LRCLIB matching depends on it.
    fn maybe_rerequest_lyrics(&mut self) {
        let t = &self.track;
        if !t.lyrics_requested || t.lyrics_rerequested || t.duration_ms == 0 {
            return;
        }
        let now_s = ((t.duration_ms + 500) / 1000) as u32;
        if now_s.abs_diff(t.requested_duration_s) <= 3 {
            return;
        }
        let synced = matches!(state::lock(&self.shared).lyrics, Lyrics::Synced(_));
        if synced {
            return; // already have lyrics; do not refetch
        }
        self.track.lyrics_rerequested = true;
        {
            let mut s = state::lock(&self.shared);
            if s.track_gen == self.track.generation {
                s.lyrics = Lyrics::Loading;
            }
        }
        self.request_lyrics();
    }

    fn update_cover(&mut self, props: &MediaProps) {
        let Some(bytes) = read_thumbnail(props) else {
            return; // missing for now; a later props event may bring it
        };
        let hash = fnv1a(&bytes);
        if hash == self.track.thumb_hash {
            return; // already showing exactly this image
        }
        let Some(img) = decode_cover(&bytes) else {
            return;
        };
        drop(bytes);
        self.track.thumb_hash = hash;
        let mut s = state::lock(&self.shared);
        if s.track_gen == self.track.generation {
            s.cover = Some(img);
            s.cover_version = s.cover_version.wrapping_add(1);
        }
        // A stale cover from the previous track (browser lag) gets replaced
        // by a later props event: those re-read the thumbnail (bounded by
        // MAX_THUMB_READS) and decode only if the bytes differ.
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PropsResult {
    Unchanged,
    Changed,
    NewTrack,
}

/// Higher is better. YT Music (PWA / app ids) > any browser > others;
/// playing and "current" break ties.
fn session_score(aumid_lower: &str, playing: bool, is_current: bool) -> i32 {
    const YTM: [&str; 4] = [
        "cinhimbnkkaeohfgghhklpknlkffjgod", // YT Music PWA id (Chrome Web Store)
        "youtube-music",                    // th-ch/youtube-music desktop app
        "youtubemusic",
        "ytmusic",
    ];
    const BROWSERS: [&str; 8] = [
        "chrome",
        "msedge",
        "brave",
        "firefox",
        "308046b0af4a39cb", // Firefox's usual AUMID (hash of its install path)
        "opera",
        "vivaldi",
        "thebrowsercompany.arc",
    ];
    let mut score = 0;
    if YTM.iter().any(|k| aumid_lower.contains(k)) {
        score += 8;
    } else if BROWSERS.iter().any(|k| aumid_lower.contains(k)) {
        score += 2;
    }
    if playing {
        score += 4;
    }
    if is_current {
        score += 1;
    }
    score
}

fn fetch_props(session: &Session) -> Option<MediaProps> {
    let op = session.TryGetMediaPropertiesAsync().ok()?;
    join_timeout(&op, ASYNC_TIMEOUT).ok()
}

/// Debug builds: print each new session app id once, to tune `session_score`.
#[cfg(debug_assertions)]
fn debug_log_session_id(id: &str) {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let mut seen = SEEN
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if seen.insert(id.to_owned()) {
        eprintln!("[songsider] media session app id: {id:?}");
    }
}

#[cfg(not(debug_assertions))]
fn debug_log_session_id(_id: &str) {}

fn hs(r: windows::core::Result<windows::core::HSTRING>) -> String {
    r.map(|h| h.to_string_lossy()).unwrap_or_default()
}

fn read_thumbnail(props: &MediaProps) -> Option<Vec<u8>> {
    let reference = props.Thumbnail().ok()?; // Err if null (no thumbnail)
    let stream = join_timeout(&reference.OpenReadAsync().ok()?, ASYNC_TIMEOUT).ok()?;
    let size = stream.Size().ok()?;
    if size == 0 || size > MAX_THUMB_BYTES {
        return None;
    }
    let reader = DataReader::CreateDataReader(&stream).ok()?;
    let loaded = join_timeout(&reader.LoadAsync(size as u32).ok()?, ASYNC_TIMEOUT).ok()?;
    if loaded == 0 {
        return None;
    }
    let mut buf = vec![0u8; loaded as usize];
    reader.ReadBytes(&mut buf).ok()?;
    Some(buf)
}

/// Decode, centre-crop to a square, downscale to COVER_PX, convert. The
/// full-size image is dropped before returning.
fn decode_cover(bytes: &[u8]) -> Option<egui::ColorImage> {
    let img = image::load_from_memory(bytes).ok()?;
    let small = img.resize_to_fill(COVER_PX, COVER_PX, image::imageops::FilterType::Triangle);
    drop(img);
    let rgba = small.into_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    Some(egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::session_score;

    #[test]
    fn prefers_youtube_music() {
        let pwa = session_score("chrome._crx_cinhimbnkkaeohfgghhklpknlkffjgod", false, false);
        let spotify = session_score("spotify.exe", true, true);
        let browser = session_score("msedge", false, false);
        let firefox = session_score("308046b0af4a39cb", false, false);
        let not_arc = session_score("microsoft.zunemusic_8wekyb3d8bbwe!microsoft.zunemusic", false, false);
        assert!(pwa > spotify);
        assert!(spotify > browser);
        assert_eq!(firefox, browser);
        assert_eq!(not_arc, 0);
    }
}
