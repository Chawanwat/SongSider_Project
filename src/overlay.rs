// หน้าต่าง egui: โปร่งใส, อยู่บนสุด, คลิกทะลุ (with_mouse_passthrough)
// วาดใหม่เฉพาะตอนมี event หรือ request_repaint_after(บรรทัดถัดไป / 1 วินาที)
// โหลดฟอนต์ไทยจาก C:\Windows\Fonts ตอนรัน ไม่ฝังลง exe
//
// Resource budget: the UI never repaints continuously. While playing it
// schedules exactly one repaint for the next visible change (mm:ss tick or
// next lyric line, whichever is sooner). Paused / no session: nothing is
// scheduled; the media thread wakes us with request_repaint() on events.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;

use eframe::egui::{
    self, Color32, FontData, FontDefinitions, FontFamily, FontInsert, FontProvider, Label, RichText,
    Sense, TextureHandle, TextureOptions, Vec2, ViewportCommand,
};

use crate::lyrics::{line_at, next_line_start};
use crate::state::{self, Lyrics, Shared};

pub const WINDOW_SIZE: Vec2 = Vec2::new(280.0, 108.0);
const EDGE_MARGIN: f32 = 16.0;
/// Logical px from the top of the screen (room for 5 Discord overlay rows).
const TOP_OFFSET: f32 = 260.0;
const COVER_SIZE: f32 = 42.0;
const PANEL_RADIUS: f32 = 22.0;
const COVER_RADIUS: f32 = 21.0; // half of COVER_SIZE: a circle
/// Cover drawn at ~55 % opacity so it sits back behind the text.
const COVER_TINT: Color32 = Color32::from_rgba_premultiplied(140, 140, 140, 140);

const BG: Color32 = Color32::from_rgba_premultiplied(10, 10, 14, 190); // ~75 % opaque
const FG: Color32 = Color32::from_rgb(240, 240, 240);
const FG_DIM: Color32 = Color32::from_rgb(160, 160, 170);
const FG_FAINT: Color32 = Color32::from_rgb(110, 110, 120);
const ACCENT: Color32 = Color32::from_rgb(255, 80, 80);

// ---------------------------------------------------------------------------
// Window options

/// %LOCALAPPDATA%\Songsider\position.txt: "x y" in logical px, written when
/// the user leaves move mode.
fn position_file() -> Option<std::path::PathBuf> {
    Some(std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Songsider").join("position.txt"))
}

fn load_position() -> Option<egui::Pos2> {
    let text = std::fs::read_to_string(position_file()?).ok()?;
    let mut it = text.split_whitespace().map(str::parse::<f32>);
    let (x, y) = (it.next()?.ok()?, it.next()?.ok()?);
    (x.is_finite() && y.is_finite()).then(|| egui::pos2(x, y))
}

fn save_position(pos: egui::Pos2) {
    if let Some(path) = position_file() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, format!("{} {}", pos.x.round(), pos.y.round()));
    }
}

/// Where the user last dropped it, else top-left just below Discord's voice
/// overlay when it shows its maximum of 5 users.
fn initial_position() -> egui::Pos2 {
    load_position().unwrap_or(egui::pos2(EDGE_MARGIN, TOP_OFFSET))
}

pub fn native_options() -> eframe::NativeOptions {
    let viewport = egui::ViewportBuilder::default()
        .with_title("Songsider")
        .with_app_id("Songsider")
        .with_inner_size(WINDOW_SIZE)
        .with_min_inner_size(WINDOW_SIZE)
        .with_max_inner_size(WINDOW_SIZE)
        .with_position(initial_position())
        .with_resizable(false)
        .with_decorations(false)
        .with_transparent(true)
        .with_has_shadow(false)
        .with_always_on_top()
        .with_mouse_passthrough(true)
        .with_taskbar(false)
        .with_active(false) // do not steal focus from the game
        .with_drag_and_drop(false)
        .with_icon(egui::IconData::default()); // skip decoding egui's default icon

    let mut o = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    o.renderer = eframe::Renderer::Glow;
    o.multisampling = 0;
    o.depth_buffer = 0;
    o.stencil_buffer = 0;
    // Frames are rare and tiny; never block in SwapBuffers waiting for vblank.
    o.glow_options.vsync = false;
    o.persist_window = false;
    o.dithering = false;
    o.centered = false;
    // We install our own lazy fallback provider (see LazySystemFonts).
    o.system_font_fallback = false;
    o
}

// ---------------------------------------------------------------------------
// Fonts

fn fonts_dir() -> PathBuf {
    let root = std::env::var_os("WINDIR")
        .or_else(|| std::env::var_os("SystemRoot"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("Fonts")
}

/// Read-only memory map of a font file. The pages are file-backed and shared
/// with every other process using the font, so they do not count as our
/// private RAM (unlike `std::fs::read`).
///
/// Caveat: if the file were truncated while mapped, touching the missing pages
/// would fault. Files in %WINDIR%\Fonts are system-owned and in use by the
/// font cache service, so this is accepted.
struct MappedFile {
    ptr: *const u8,
    len: usize,
}

// SAFETY: the view is read-only and immutable for its whole lifetime; it is
// unmapped only in Drop, when no &[u8] borrowed from it can remain.
unsafe impl Send for MappedFile {}
// SAFETY: see above; only shared reads happen.
unsafe impl Sync for MappedFile {}

impl MappedFile {
    fn open(path: &std::path::Path) -> Option<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::System::Memory::{CreateFileMappingW, MapViewOfFile, FILE_MAP_READ, PAGE_READONLY};

        let file = std::fs::File::open(path).ok()?;
        let len64 = file.metadata().ok()?.len();
        let len = usize::try_from(len64).ok()?;
        if len == 0 {
            return None; // zero-length files cannot be mapped
        }
        // Bounds: the section is created with exactly `len` bytes. For a
        // read-only mapping Windows refuses a size larger than the file, so
        // if the file shrank since metadata() the call fails instead of
        // giving us a view shorter than the slice we hand out.
        let (size_hi, size_lo) = ((len64 >> 32) as u32, len64 as u32);
        // SAFETY: `file` is open for reading and outlives this block; the
        // mapping handle can be closed right after MapViewOfFile because the
        // view keeps the section alive. A null view address means failure.
        unsafe {
            let mapping = CreateFileMappingW(
                HANDLE(file.as_raw_handle()),
                None,
                PAGE_READONLY,
                size_hi,
                size_lo,
                windows::core::PCWSTR::null(),
            )
            .ok()?;
            let view = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, len);
            let _ = CloseHandle(mapping);
            if view.Value.is_null() {
                return None;
            }
            Some(Self {
                ptr: view.Value as *const u8,
                len,
            })
        }
    }
}

impl AsRef<[u8]> for MappedFile {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: ptr/len describe the live read-only view (see open()).
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for MappedFile {
    fn drop(&mut self) {
        use windows::Win32::System::Memory::{UnmapViewOfFile, MEMORY_MAPPED_VIEW_ADDRESS};
        // SAFETY: ptr is the base address returned by MapViewOfFile.
        let _ = unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.ptr as *mut core::ffi::c_void,
            })
        };
    }
}

/// Face index used everywhere: we check the charmap of face 0 and tell egui
/// to use face 0 of the same file (matters for .ttc collections).
const FACE_INDEX: u32 = 0;

fn map_font(file: &str) -> Option<FontData> {
    let mapped = MappedFile::open(&fonts_dir().join(file))?;
    let blob: egui::epaint::text::Blob = Arc::new(mapped);
    Some(FontData::from_blob(blob, FACE_INDEX))
}

/// Does face FACE_INDEX of `data` have a glyph for `c`?
fn has_glyph(data: &FontData, c: char) -> bool {
    use skrifa::MetadataProvider;
    // Glyph 0 (.notdef) is "missing" too; epaint filters it the same way
    // (font_face.rs: `.filter(|id| *id != GlyphId::NOTDEF)`).
    skrifa::FontRef::from_index(data.bytes(), FACE_INDEX)
        .is_ok_and(|f| f.charmap().map(c).is_some_and(|g| g != skrifa::GlyphId::NOTDEF))
}

/// Thai UI font first (Leelawadee UI covers Latin + Thai), egui's built-in
/// fonts stay as fallbacks. CJK/Hangul/other scripts load lazily, only when a
/// title/lyric actually contains them.
/// Family used for the title and the current lyric line (bold, in the style
/// of Instagram's music sticker).
fn bold_family() -> FontFamily {
    FontFamily::Name("bold".into())
}

/// Regular: Segoe UI + Leelawadee UI (Thai). Bold: their bold cuts. All are
/// memory-mapped system files; nothing is embedded in the exe.
pub fn install_fonts(ctx: &egui::Context) {
    let mut defs = FontDefinitions::default();
    let mut regular = Vec::new();
    let mut bold = Vec::new();
    for (name, file, is_bold) in [
        ("latin", "segoeui.ttf", false),
        ("thai", "LeelawUI.ttf", false),
        ("latin-bold", "segoeuib.ttf", true),
        ("thai-bold", "LeelaUIb.ttf", true),
    ] {
        if let Some(data) = map_font(file) {
            defs.font_data.insert(name.to_owned(), Arc::new(data));
            if is_bold { &mut bold } else { &mut regular }.push(name.to_owned());
        }
    }
    if !regular.iter().any(|n| n == "thai") {
        if let Some(data) = map_font("tahoma.ttf") {
            defs.font_data.insert("thai".to_owned(), Arc::new(data));
            regular.push("thai".to_owned());
        }
    }
    for fam in [FontFamily::Proportional, FontFamily::Monospace] {
        let list = defs.families.entry(fam).or_default();
        for (i, n) in regular.iter().enumerate() {
            list.insert(i, n.clone());
        }
    }
    // Bold falls back to the regular list (and egui's defaults) for anything
    // the bold files lack, so the family always exists.
    bold.extend(defs.families.get(&FontFamily::Proportional).cloned().unwrap_or_default());
    defs.families.insert(bold_family(), bold);
    ctx.set_fonts(defs);
    ctx.add_font_provider(Arc::new(LazySystemFonts::default()));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Script {
    Cjk,
    Hangul,
    Other,
}

fn script_of(c: char) -> Script {
    match u32::from(c) {
        0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xAC00..=0xD7AF | 0xD7B0..=0xD7FF => Script::Hangul,
        0x2E80..=0x2FDF
        | 0x3000..=0x30FF
        | 0x31F0..=0x31FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xF900..=0xFAFF
        | 0xFF00..=0xFFEF
        | 0x20000..=0x2FA1F => Script::Cjk,
        _ => Script::Other,
    }
}

/// egui asks this at most once per (family, missing char) and does not try
/// another file of ours if the one we return lacks the glyph, so we check
/// the charmap ourselves and return the first candidate that really has it.
/// Files that had the glyph are kept mapped (egui holds them anyway); files
/// that missed are unmapped again. Files that do not exist are remembered.
#[derive(Default)]
struct LazySystemFonts {
    inner: Mutex<LazyInner>,
}

#[derive(Default)]
struct LazyInner {
    kept: Vec<(&'static str, FontData)>,
    missing: Vec<&'static str>,
}

impl LazySystemFonts {
    fn find(&self, candidates: &[&'static str], c: char) -> Option<(&'static str, FontData)> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for &file in candidates {
            if g.missing.contains(&file) {
                continue;
            }
            if let Some((_, d)) = g.kept.iter().find(|(f, _)| *f == file) {
                if has_glyph(d, c) {
                    return Some((file, d.clone())); // cheap: bytes are shared
                }
                continue;
            }
            let Some(d) = map_font(file) else {
                g.missing.push(file);
                continue;
            };
            if has_glyph(&d, c) {
                g.kept.push((file, d.clone()));
                return Some((file, d));
            }
            // Miss: `d` is dropped here, which unmaps the file.
        }
        None
    }
}

impl FontProvider for LazySystemFonts {
    fn font_for(&self, request: &egui::FallbackRequest<'_>) -> Option<FontInsert> {
        let c = request.cluster.chars().next()?;
        let candidates: &[&'static str] = match script_of(c) {
            // Japanese first, then Simplified/Traditional Chinese fonts for
            // hanzi Yu Gothic/Meiryo lack.
            Script::Cjk => &[
                "YuGothR.ttc",
                "meiryo.ttc",
                "msgothic.ttc",
                "msyh.ttc",
                "msjh.ttc",
                "simsun.ttc",
            ],
            Script::Hangul => &["malgun.ttf", "gulim.ttc"],
            // Vietnamese, Greek, Cyrillic, symbols ...
            Script::Other => &["segoeui.ttf", "seguisym.ttf"],
        };
        let (file, data) = self.find(candidates, c)?;
        Some(FontInsert::new(file, data, Vec::new()))
    }
}

// ---------------------------------------------------------------------------
// Native window styles / visibility

/// Our top-level HWND, borrowed from eframe's Frame (valid for the pass).
fn window_hwnd(frame: &eframe::Frame) -> Option<HWND> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = frame.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as *mut core::ffi::c_void)),
        _ => None,
    }
}

fn show_window(hwnd: HWND, show: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE, SW_SHOWNOACTIVATE};
    // SAFETY: hwnd is our live window; ShowWindow only changes visibility.
    // The BOOL result is the previous visibility, not an error.
    let _ = unsafe { ShowWindow(hwnd, if show { SW_SHOWNOACTIVATE } else { SW_HIDE }) };
}

fn is_window_visible(hwnd: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;
    // SAFETY: read-only query on our live window.
    unsafe { IsWindowVisible(hwnd) }.as_bool()
}

/// Required (verified at runtime on Windows 11). winit sets WS_EX_LAYERED
/// (with WS_EX_TRANSPARENT) for mouse passthrough but never calls
/// SetLayeredWindowAttributes, and a layered window without attributes is not
/// composited: only DWM's 1 px border showed and none of our GL content.
/// A constant whole-window alpha of 255 makes DWM present the GL back buffer
/// while keeping its per-pixel transparency.
const FORCE_LAYERED_ALPHA: bool = true;

/// Click-through on/off by toggling WS_EX_TRANSPARENT ourselves. Not winit's
/// set_cursor_hittest: that also drops WS_EX_LAYERED, which loses the layered
/// attributes and makes the overlay invisible again.
fn set_click_through(hwnd: HWND, on: bool) {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE, WS_EX_TRANSPARENT};
    let bit = WS_EX_TRANSPARENT.0 as isize;
    // SAFETY: hwnd is our live top-level window; only its ex-style changes.
    unsafe {
        let cur = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, if on { cur | bit } else { cur & !bit });
    }
}

/// Windows 11 draws its own 1 px border and slightly rounded corners on every
/// top-level window; they showed as a frame outside our rounded card. Turn
/// both off so only the card is visible. Errors (Windows 10) are ignored.
fn remove_dwm_frame(hwnd: HWND) {
    use windows::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
    };
    const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;
    let corner = DWMWCP_DONOTROUND;
    // SAFETY: hwnd is our live window; pointers are to locals of the stated size.
    unsafe {
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, std::ptr::from_ref(&DWMWA_COLOR_NONE).cast(), 4);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            std::ptr::from_ref(&corner).cast(),
            std::mem::size_of_val(&corner) as u32,
        );
    }
}

/// Clip the window itself to the card's rounded shape. The fully transparent
/// corners of a layered GL window are still composited by DWM with a faint
/// light tint (measured: about +7/255 over the background), which showed as a
/// rectangular frame around the card. Returns the size it was applied for.
fn clip_to_card(hwnd: HWND, last: (i32, i32)) -> (i32, i32) {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{CreateRoundRectRgn, SetWindowRgn};
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    let mut r = RECT::default();
    // SAFETY: hwnd is our live window; r is a valid out pointer. The region's
    // ownership passes to the system in SetWindowRgn.
    unsafe {
        if GetWindowRect(hwnd, &mut r).is_err() {
            return last;
        }
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        if (w, h) == last || w <= 0 || h <= 0 {
            return last;
        }
        // Physical px per logical px, from the real window size.
        let scale = w as f32 / WINDOW_SIZE.x;
        let d = (2.0 * PANEL_RADIUS * scale).round() as i32;
        // Starts at row 1: Windows paints a white 1 px line on the top row of
        // an undecorated window once a region is set (seen at runtime).
        let rgn = CreateRoundRectRgn(0, 1, w + 1, h + 1, d, d);
        let _ = SetWindowRgn(hwnd, Some(rgn), true);
        (w, h)
    }
}

fn set_layered_alpha(hwnd: HWND) {
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::UI::WindowsAndMessaging::{SetLayeredWindowAttributes, LWA_ALPHA};
    // SAFETY: hwnd is our live top-level window.
    let _ = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) };
}
/// Off (verified at runtime): adding WS_EX_TOOLWINDOW with SWP_FRAMECHANGED
/// made Windows draw a tool-window caption (a close button) over the overlay,
/// and without it there is already no taskbar button (with_taskbar(false)).
const EXSTYLE_ON: bool = false;

/// Add WS_EX_TOOLWINDOW (no taskbar button / Alt-Tab entry) and
/// WS_EX_NOACTIVATE (clicks never activate us), keeping all existing bits.
///
/// winit rewrites GWL_EXSTYLE from its own flags whenever its window state
/// changes (window_state.rs apply_diff, e.g. on first show), so this is
/// checked on every frame (one GetWindowLongPtrW, frames are rare) and
/// re-applied only if the bits went missing. Returns true if it changed
/// anything.
fn ensure_ex_style(hwnd: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE,
        SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW,
    };

    let want = (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE).0 as isize;

    // SAFETY: hwnd is our live top-level window (borrowed from eframe for the
    // duration of this frame); these calls only read/modify its styles.
    unsafe {
        let cur = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        if cur & want == want {
            return false;
        }
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, cur | want);
        // Style changes to the frame are only picked up after SWP_FRAMECHANGED.
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
    true
}

// ---------------------------------------------------------------------------
// App

pub struct Overlay {
    shared: Shared,
    cover: Option<TextureHandle>,
    cover_version_seen: u64,
    positioned: bool,
    position_tries: u8,
    /// Monitor size the current position was computed for.
    placed_for: Option<Vec2>,
    /// Whether we have unmapped the window with ShowWindow(SW_HIDE).
    window_hidden: bool,
    /// One-time hide/show done after re-applying WS_EX_TOOLWINDOW, so
    /// Explorer re-evaluates (and drops) the taskbar button.
    taskbar_refreshed: bool,
    alpha_set: bool,
    /// Move mode as last applied to the window.
    move_applied: bool,
    /// Window size (physical px) the rounded clip region was made for.
    clipped_for: (i32, i32),
}

impl Overlay {
    pub fn new(cc: &eframe::CreationContext<'_>, shared: Shared) -> Self {
        install_fonts(&cc.egui_ctx);
        cc.egui_ctx.global_style_mut(|s| {
            s.interaction.selectable_labels = false;
            s.animation_time = 0.0;
        });
        Self {
            shared,
            cover: None,
            cover_version_seen: 0,
            positioned: false,
            position_tries: 0,
            placed_for: None,
            window_hidden: false,
            taskbar_refreshed: false,
            alpha_set: false,
            move_applied: false,
            clipped_for: (0, 0),
        }
    }

    /// Move to the fixed top-left spot once the monitor is known,
    /// and again whenever the monitor size changes (resolution / scale change).
    fn ensure_position(&mut self, ctx: &egui::Context) {
        let (monitor, outer) = ctx.input(|i| (i.viewport().monitor_size, i.viewport().outer_rect));
        if let (Some(m), Some(prev)) = (monitor, self.placed_for) {
            if (m - prev).length() > 0.5 {
                self.positioned = false;
                self.position_tries = 0;
            }
        }
        if self.positioned {
            return;
        }
        match monitor {
            Some(m) if m.x > 0.0 && m.y > 0.0 => {
                let target = initial_position();
                if outer.is_none_or(|r| (r.min - target).length() > 1.0) {
                    ctx.send_viewport_cmd(ViewportCommand::OuterPosition(target));
                }
                self.positioned = true;
                self.placed_for = Some(m);
            }
            _ => {
                self.position_tries += 1;
                if self.position_tries >= 8 {
                    self.positioned = true; // keep the initial guess
                } else {
                    ctx.request_repaint_after(Duration::from_millis(250));
                }
            }
        }
    }
}

/// Everything the frame needs, copied out of the lock in one short section.
struct Snapshot {
    has_session: bool,
    title: String,
    /// "Artist · Album" (album omitted when empty).
    subtitle: String,
    playing: bool,
    rate: f64,
    duration_ms: u64,
    pos_ms: u64,
    lyrics: Lyrics,
    cover_version: u64,
    cover: Option<egui::ColorImage>,
}

fn fmt_time(ms: u64) -> String {
    let s = ms / 1000;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

fn line(ui: &mut egui::Ui, text: &str, size: f32, color: Color32, strong: bool) {
    let mut rt = RichText::new(text).size(size).color(color);
    if strong {
        rt = rt.family(bold_family());
    }
    ui.add(Label::new(rt).truncate());
}

impl eframe::App for Overlay {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0] // fully transparent outside the panel
    }

    /// Runs before ui() on every pass, including the direct passes eframe makes
    /// for a window that IsWindowVisible() reports hidden (run.rs
    /// check_redraw_requests). egui-winit never sets `occluded`, so eframe
    /// still calls ui() for a window hidden with SW_HIDE: the early return on
    /// the hidden flag in ui() is required, not just defensive.
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let Some(hwnd) = window_hwnd(frame) else {
            return;
        };

        // Hotkey hide/un-hide. ShowWindow directly (not ViewportCommand::
        // Visible), so winit's VISIBLE flag and its SW_SHOW path stay as is
        // and a hidden overlay is truly unmapped (no topmost layer over a
        // borderless game).
        let hidden = state::is_hidden(&self.shared);
        if hidden != self.window_hidden {
            self.window_hidden = hidden;
            show_window(hwnd, !hidden);
            if !hidden {
                // Now visible again: get a full pass so ui() paints.
                ctx.request_repaint();
            }
        }
        if hidden {
            return;
        }

        let moving = state::is_moving(&self.shared);
        if moving != self.move_applied {
            self.move_applied = moving;
            set_click_through(hwnd, !moving);
            if !moving {
                // Dropped: remember the spot for the next start.
                if let Some(r) = ctx.input(|i| i.viewport().outer_rect) {
                    save_position(r.min);
                }
            }
            ctx.request_repaint();
        }

        self.clipped_for = clip_to_card(hwnd, self.clipped_for);

        if FORCE_LAYERED_ALPHA && !self.alpha_set {
            self.alpha_set = true;
            set_layered_alpha(hwnd);
            remove_dwm_frame(hwnd);
        }

        if EXSTYLE_ON && ensure_ex_style(hwnd) {
            if !self.taskbar_refreshed && is_window_visible(hwnd) {
                // winit's first show wiped WS_EX_TOOLWINDOW and Explorer
                // decided on the taskbar button at that moment; hide + show
                // once so it looks again with the tool-window style.
                self.taskbar_refreshed = true;
                show_window(hwnd, false);
                show_window(hwnd, true);
            }
            // winit may still rewrite the styles while finishing the first
            // show; verify once more shortly after (bounded: only on change).
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        // Hidden by hotkey: paint nothing and schedule nothing. logic() has
        // already unmapped the window; the hotkey thread wakes us on un-hide.
        if state::is_hidden(&self.shared) {
            return;
        }

        self.ensure_position(&ctx);

        let now = Instant::now();
        let mut snap = {
            let mut s = state::lock(&self.shared);
            let cover_version = s.cover_version;
            let cover = if cover_version != self.cover_version_seen {
                s.cover.take()
            } else {
                None
            };
            Snapshot {
                has_session: s.has_session,
                title: s.title.clone(),
                subtitle: match (s.artist.is_empty(), s.album.is_empty()) {
                    (_, true) => s.artist.clone(),
                    (true, false) => s.album.clone(),
                    (false, false) => format!("{} · {}", s.artist, s.album),
                },
                playing: s.playing,
                rate: s.rate,
                duration_ms: s.duration_ms,
                pos_ms: s.position_ms(now),
                lyrics: s.lyrics.clone(),
                cover_version,
                cover,
            }
        };

        // Upload the cover only when it changed (never per frame).
        if snap.cover_version != self.cover_version_seen {
            self.cover_version_seen = snap.cover_version;
            match snap.cover.take() {
                Some(img) => match self.cover.as_mut() {
                    Some(tex) => tex.set(img, TextureOptions::LINEAR),
                    None => self.cover = Some(ctx.load_texture("cover", img, TextureOptions::LINEAR)),
                },
                None => self.cover = None,
            }
        }

        let rect = ui.max_rect();
        ui.painter().rect_filled(rect, PANEL_RADIUS, BG);
        if state::is_moving(&self.shared) {
            // Move mode: outline the card and let a drag move the window.
            ui.painter().rect_stroke(rect.shrink(1.0), PANEL_RADIUS, egui::Stroke::new(2.0, ACCENT), egui::StrokeKind::Inside);
            let resp = ui.interact(rect, ui.scope_id().with("move"), Sense::drag());
            if resp.drag_started() {
                ctx.send_viewport_cmd(ViewportCommand::StartDrag);
            }
        }

        egui::Frame::new().inner_margin(egui::Margin::symmetric(14, 10)).show(ui, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(10.0, 3.0);
            if !snap.has_session || snap.title.is_empty() {
                ui.add_space(30.0);
                ui.vertical_centered(|ui| line(ui, "Nothing playing", 12.0, FG_DIM, false));
                return;
            }

            // Row 1: round cover, then title over artist.
            ui.horizontal(|ui| {
                let size = Vec2::splat(COVER_SIZE);
                match &self.cover {
                    Some(tex) => {
                        ui.add(
                            egui::Image::from_texture(egui::load::SizedTexture::from_handle(tex))
                                .fit_to_exact_size(size)
                                .tint(COVER_TINT)
                                .corner_radius(COVER_RADIUS),
                        );
                    }
                    None => {
                        let (r, _) = ui.allocate_exact_size(size, Sense::hover());
                        ui.painter().rect_filled(r, COVER_RADIUS, Color32::from_white_alpha(18));
                    }
                }
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.add_space(4.0);
                    line(ui, &snap.title, 14.0, FG, true);
                    if !snap.subtitle.is_empty() {
                        line(ui, &snap.subtitle, 11.0, FG_DIM, false);
                    }
                });
            });

            // Row 2: current lyric line (or a quiet status).
            ui.add_space(3.0);
            match &snap.lyrics {
                Lyrics::Synced(lines) => {
                    let cur = line_at(lines, snap.pos_ms).and_then(|i| lines.get(i)).map_or("", |l| l.1.as_str());
                    line(ui, if cur.is_empty() { "· · ·" } else { cur }, 14.0, FG, true);
                }
                Lyrics::Loading => line(ui, "Searching lyrics…", 11.0, FG_FAINT, false),
                Lyrics::PlainOnly | Lyrics::NotFound => line(ui, "No synced lyrics", 11.0, FG_FAINT, false),
                Lyrics::Instrumental => line(ui, "Instrumental", 11.0, FG_FAINT, false),
                Lyrics::Error => line(ui, "Lyrics unavailable (offline?)", 11.0, FG_FAINT, false),
                Lyrics::Idle => line(ui, "", 11.0, FG_FAINT, false),
            }

            // Row 3, pinned to the bottom: slim progress bar with the time.
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let time = if snap.playing { fmt_time(snap.pos_ms) } else { format!("⏸ {}", fmt_time(snap.pos_ms)) };
                    ui.add(Label::new(RichText::new(time).size(10.0).color(FG_FAINT)));
                    let (r, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 3.0), Sense::hover());
                    ui.painter().rect_filled(r, 1.5, Color32::from_white_alpha(28));
                    if snap.duration_ms > 0 {
                        let f = (snap.pos_ms as f32 / snap.duration_ms as f32).clamp(0.0, 1.0);
                        let mut done = r;
                        done.set_width(r.width() * f);
                        ui.painter().rect_filled(done, 1.5, ACCENT);
                    }
                });
            });
        });

        schedule_next_repaint(&ctx, &snap);
    }
}

/// One repaint at the next visible change; nothing at all when paused.
fn schedule_next_repaint(ctx: &egui::Context, snap: &Snapshot) {
    if !snap.has_session || !snap.playing || snap.title.is_empty() {
        return;
    }
    if snap.duration_ms > 0 && snap.pos_ms >= snap.duration_ms {
        return; // at the end; the next track change will wake us
    }
    let pos = snap.pos_ms;
    // Media-time until the displayed mm:ss changes.
    let mut media_ms = 1000 - pos % 1000;
    if let Lyrics::Synced(lines) = &snap.lyrics {
        if let Some(t) = next_line_start(lines, pos) {
            media_ms = media_ms.min(t.saturating_sub(pos));
        }
    }
    // Wall-clock time; +5 ms so we land just after the boundary.
    let wall_ms = (media_ms as f64 / snap.rate.max(0.01)).ceil() as u64 + 5;
    ctx.request_repaint_after(Duration::from_millis(wall_ms.clamp(16, 1100)));
}
