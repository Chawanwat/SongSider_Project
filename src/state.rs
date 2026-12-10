// ข้อมูลเพลงปัจจุบันที่ใช้ร่วมกันระหว่าง media / lyrics / overlay
// Shared state: Arc<{Mutex<State>, hidden flag}> (std). Keep critical sections tiny: writers
// set fields and leave, the UI copies what it needs and leaves.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use eframe::egui;

/// Synced lyric lines sorted by start time (ms). Shared via Arc so the UI can
/// grab a reference out of the lock without copying text.
pub type LrcLines = Arc<Vec<(u32, String)>>;

#[derive(Clone, Default)]
pub enum Lyrics {
    /// No track / nothing requested yet.
    #[default]
    Idle,
    Loading,
    Synced(LrcLines),
    /// Only unsynced lyrics exist; we do not show them (no timing).
    PlainOnly,
    Instrumental,
    NotFound,
    /// Network / HTTP problem. Not negative-cached.
    Error,
}

pub struct State {
    /// True when a media session is selected.
    pub has_session: bool,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// 0 = unknown.
    pub duration_ms: u64,
    pub playing: bool,
    /// Playback rate (1.0 normal). Never <= 0 here.
    pub rate: f64,
    /// Position anchor: `anchor_pos_ms` was the position at `anchor_at`.
    pub anchor_pos_ms: u64,
    pub anchor_at: Instant,
    /// Pending downscaled cover; the UI takes it (moves it to the GPU) when
    /// `cover_version` changes. None + version bump = "clear the cover".
    pub cover: Option<egui::ColorImage>,
    pub cover_version: u64,
    pub lyrics: Lyrics,
    /// Incremented on every track change. Async results carrying an older
    /// generation are dropped.
    pub track_gen: u64,
}

impl State {
    fn new() -> Self {
        Self {
            has_session: false,
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            duration_ms: 0,
            playing: false,
            rate: 1.0,
            anchor_pos_ms: 0,
            anchor_at: Instant::now(),
            cover: None,
            cover_version: 0,
            lyrics: Lyrics::Idle,
            track_gen: 0,
        }
    }

    /// Extrapolated playback position at `now` (ms), clamped to duration.
    pub fn position_ms(&self, now: Instant) -> u64 {
        let mut pos = self.anchor_pos_ms;
        if self.playing {
            let elapsed = now.saturating_duration_since(self.anchor_at).as_secs_f64();
            pos = pos.saturating_add((elapsed * self.rate * 1000.0) as u64);
        }
        if self.duration_ms > 0 {
            pos = pos.min(self.duration_ms);
        }
        pos
    }

    /// Re-anchor at `now` keeping the extrapolated position (call before
    /// changing `playing` / `rate`).
    pub fn reanchor(&mut self, now: Instant) {
        self.anchor_pos_ms = self.position_ms(now);
        self.anchor_at = now;
    }
}

pub struct SharedInner {
    state: Mutex<State>,
    /// Overlay hidden by the user (hotkey). Kept outside the mutex so every
    /// thread can check it for free. Overlay::logic() unmaps/remaps the
    /// window itself with ShowWindow(SW_HIDE / SW_SHOWNOACTIVATE); we do not
    /// use ViewportCommand::Visible, whose winit path re-shows with SW_SHOW
    /// (focus steal) and keeps the pass machinery busier.
    hidden: AtomicBool,
    /// Move mode: click-through is off and the overlay can be dragged.
    moving: AtomicBool,
    /// Wakes the Discord presence thread on media changes (unset = feature off).
    presence: std::sync::OnceLock<std::sync::mpsc::Sender<()>>,
}

pub type Shared = Arc<SharedInner>;

pub fn new_shared() -> Shared {
    Arc::new(SharedInner {
        state: Mutex::new(State::new()),
        hidden: AtomicBool::new(false),
        moving: AtomicBool::new(false),
        presence: std::sync::OnceLock::new(),
    })
}

/// Lock without ever panicking: a poisoned mutex still holds valid data for us
/// (and with panic = "abort" poisoning cannot actually happen).
pub fn lock(shared: &Shared) -> MutexGuard<'_, State> {
    shared.state.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn is_hidden(shared: &Shared) -> bool {
    shared.hidden.load(Ordering::Relaxed)
}

/// Flip the hidden flag; returns the new value.
pub fn toggle_hidden(shared: &Shared) -> bool {
    !shared.hidden.fetch_xor(true, Ordering::Relaxed)
}

pub fn is_moving(shared: &Shared) -> bool {
    shared.moving.load(Ordering::Relaxed)
}

pub fn toggle_moving(shared: &Shared) {
    shared.moving.fetch_xor(true, Ordering::Relaxed);
}

/// Register the presence thread's wake channel; false if one is already set.
pub fn set_presence_notifier(shared: &Shared, tx: std::sync::mpsc::Sender<()>) -> bool {
    shared.presence.set(tx).is_ok()
}

/// Wake the UI only if it is visible. While hidden, state is still updated,
/// so un-hiding shows fresh data without any wakeups in between.
pub fn repaint(shared: &Shared, ctx: &egui::Context) {
    // Every media/lyrics change comes through here: also tell Discord presence.
    if let Some(tx) = shared.presence.get() {
        let _ = tx.send(());
    }
    if !is_hidden(shared) {
        ctx.request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn extrapolates_and_clamps() {
        let mut s = State::new();
        let t0 = Instant::now();
        s.anchor_at = t0;
        s.anchor_pos_ms = 1_000;
        s.duration_ms = 3_000;
        s.playing = true;
        assert_eq!(s.position_ms(t0 + Duration::from_millis(500)), 1_500);
        assert_eq!(s.position_ms(t0 + Duration::from_secs(10)), 3_000);
        s.playing = false;
        assert_eq!(s.position_ms(t0 + Duration::from_secs(10)), 1_000);
    }
}
