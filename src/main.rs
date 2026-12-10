// ไม่เปิดหน้าต่าง console ตอนรันแบบ release
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod cache;
mod discord;
mod lyrics;
mod media;
mod overlay;
mod state;

use eframe::egui::{self, ViewportCommand, ViewportId};

/// Controls (the window is click-through): a tray icon (left click = show/hide,
/// right click = menu) and global hotkeys:
/// Ctrl+Alt+S = show/hide, Ctrl+Alt+Q = quit. If a combo is taken by another
/// program, Ctrl+Alt+Shift+S / Ctrl+Alt+Shift+Q are used instead.
const HOTKEY_TOGGLE: i32 = 1;
const HOTKEY_QUIT: i32 = 2;
/// Ctrl+Alt+M = move mode on/off (drag the overlay, then press again to lock).
const HOTKEY_MOVE: i32 = 3;

/// Matches eframe's AppCreator error type.
type AppCreateError = Box<dyn std::error::Error + Send + Sync>;

fn main() {
    if another_instance_running() {
        return;
    }

    let shared = state::new_shared();
    let options = overlay::native_options();
    let _ = eframe::run_native("Songsider", options, Box::new(move |cc| create_app(cc, shared)));
}

fn create_app(cc: &eframe::CreationContext<'_>, shared: state::Shared) -> Result<Box<dyn eframe::App>, AppCreateError> {
    let ctx = cc.egui_ctx.clone();
    let lyrics = lyrics::LyricsWorker::spawn(shared.clone(), ctx.clone())?;
    // Before media: its first events must already reach the presence thread.
    discord::spawn(shared.clone());
    media::spawn(shared.clone(), ctx.clone(), lyrics)?;
    spawn_hotkeys(ctx, shared.clone());
    Ok(Box::new(overlay::Overlay::new(cc, shared)))
}

/// Named mutex single-instance guard. The handle is intentionally leaked: it
/// must live as long as the process and Windows frees it at exit.
fn another_instance_running() -> bool {
    use windows::core::w;
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;

    // SAFETY: plain Win32 calls with a static, NUL-terminated name.
    unsafe {
        match CreateMutexW(None, false, w!("Local\\Songsider.SingleInstance")) {
            Ok(handle) => {
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    let _ = CloseHandle(handle);
                    true
                } else {
                    false
                }
            }
            // Could not create the mutex: run anyway rather than refuse.
            Err(_) => false,
        }
    }
}

/// RegisterHotKey with no window posts WM_HOTKEY to this thread's queue;
/// GetMessageW blocks, so the thread costs 0 CPU while idle.
fn spawn_hotkeys(ctx: egui::Context, shared: state::Shared) {
    let _ = std::thread::Builder::new()
        .name("songsider-hotkeys".into())
        .spawn(move || hotkey_loop(&ctx, &shared));
}

/// Show an error box and exit: the window is click-through, so without the
/// quit hotkey the user would have no way to close the app.
fn fail_no_quit_hotkey() -> ! {
    use windows::core::w;
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK, MB_TOPMOST};
    // SAFETY: static NUL-terminated strings, no owner window.
    unsafe {
        MessageBoxW(
            None,
            w!("Songsider could not register its quit hotkey (Ctrl+Alt+Q, or Ctrl+Alt+Shift+Q as fallback): another program already uses both.\n\nThe overlay ignores the mouse, so without that hotkey it could not be closed. Songsider will exit now. Close the program that owns the hotkey and start Songsider again."),
            w!("Songsider"),
            MB_OK | MB_ICONERROR | MB_TOPMOST,
        );
    }
    std::process::exit(1);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Combo {
    Primary,
    Fallback,
}

/// Tell the user once which hotkeys are active, only when a fallback was
/// needed. Runs on its own short-lived thread: a MessageBox on the hotkey
/// thread would run a modal loop there that drops our thread-level WM_HOTKEY
/// messages (they have no window to be dispatched to), so the quit hotkey
/// would not work while the box is open. The hotkey loop starts immediately;
/// quitting exits the process, box included.
fn announce_hotkeys(toggle: Option<Combo>, quit: Option<Combo>) {
    let toggle_txt = match toggle {
        Some(Combo::Primary) => "Show/hide: Ctrl+Alt+S",
        Some(Combo::Fallback) => "Show/hide: Ctrl+Alt+Shift+S",
        None => "Show/hide: unavailable (both combinations are taken)",
    };
    let quit_txt = match quit {
        Some(Combo::Primary) => "Quit: Ctrl+Alt+Q",
        Some(Combo::Fallback) => "Quit: Ctrl+Alt+Shift+Q",
        None => "Quit: tray icon menu only (both combinations are taken)",
    };
    let text = format!(
        "Another program already uses some of Songsider's default hotkeys.\n\nActive hotkeys:\n{toggle_txt}\n{quit_txt}"
    );
    let _ = std::thread::Builder::new()
        .name("songsider-hotkey-info".into())
        .spawn(move || {
            use windows::core::{w, HSTRING};
            use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONINFORMATION, MB_OK};
            let text = HSTRING::from(text);
            // SAFETY: HSTRING / w! give valid NUL-terminated wide strings
            // that outlive the call; no owner window.
            unsafe {
                MessageBoxW(None, &text, w!("Songsider"), MB_OK | MB_ICONINFORMATION);
            }
        });
}

// ---------------------------------------------------------------------------
// Tray icon (lives on the hotkey thread; no extra thread, no polling)

/// Callback message the shell sends to our hidden window for tray events.
const WM_TRAY: u32 = 0x8000 + 1; // WM_APP + 1
/// The window procedure forwards WM_TRAY to the thread queue under this id,
/// so the handling code can live in hotkey_loop (which owns ctx and shared).
const WM_TRAY_FWD: u32 = 0x8000 + 2;
const MENU_TOGGLE: usize = 1;
const MENU_QUIT: usize = 2;
const MENU_MOVE: usize = 3;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};

unsafe extern "system" fn tray_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{DefWindowProcW, PostThreadMessageW};
    if msg == WM_TRAY {
        // SAFETY: posts to our own thread's queue.
        let _ = unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_TRAY_FWD, wparam, lparam) };
        return LRESULT(0);
    }
    // SAFETY: default handling with the arguments we were given.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// 32x32 icon drawn in code (red disc, white play triangle): no resource file.
fn make_icon() -> Option<windows::Win32::UI::WindowsAndMessaging::HICON> {
    use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
    use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, ICONINFO};
    const N: i32 = 32;
    let mut px = vec![0u8; (N * N * 4) as usize]; // BGRA, premultiplied
    for y in 0..N {
        for x in 0..N {
            let (dx, dy) = (x as f32 - 15.5, y as f32 - 15.5);
            if dx * dx + dy * dy > 15.5 * 15.5 {
                continue;
            }
            // Triangle pointing right: x from 12 to 23, narrowing towards 23.
            let half = (23.0 - x as f32) * 0.62;
            let white = (12..=23).contains(&x) && dy.abs() <= half;
            let (b, g, r) = if white { (255, 255, 255) } else { (80, 80, 255) };
            let i = ((y * N + x) * 4) as usize;
            px[i..i + 4].copy_from_slice(&[b, g, r, 255]);
        }
    }
    let mask = vec![0u8; (N * N / 8) as usize];
    // SAFETY: the buffers match the bitmap sizes given; the bitmaps are
    // deleted after CreateIconIndirect has copied them.
    unsafe {
        let color = CreateBitmap(N, N, 1, 32, Some(px.as_ptr().cast()));
        let mono = CreateBitmap(N, N, 1, 1, Some(mask.as_ptr().cast()));
        let info = ICONINFO { fIcon: true.into(), xHotspot: 0, yHotspot: 0, hbmMask: mono, hbmColor: color };
        let icon = CreateIconIndirect(&info).ok();
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mono.into());
        icon
    }
}

/// Icon resource 1 embedded by build.rs (None if the exe was built without it).
fn embedded_icon() -> Option<windows::Win32::UI::WindowsAndMessaging::HICON> {
    use windows::core::PCWSTR;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{LoadImageW, HICON, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED};
    // SAFETY: PCWSTR(1) is MAKEINTRESOURCE(1); the shared icon is owned by the system.
    unsafe {
        let module = GetModuleHandleW(None).ok()?;
        let h = LoadImageW(Some(module.into()), PCWSTR(std::ptr::without_provenance(1)), IMAGE_ICON, 0, 0, LR_DEFAULTSIZE | LR_SHARED).ok()?;
        Some(HICON(h.0))
    }
}

struct Tray {
    hwnd: HWND,
    data: windows::Win32::UI::Shell::NOTIFYICONDATAW,
}

impl Tray {
    /// Hidden owner window + tray icon. None if anything fails (the hotkeys
    /// still work then).
    fn create() -> Option<Tray> {
        use windows::core::w;
        use windows::Win32::UI::Shell::{Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NOTIFYICONDATAW};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW,
        };

        let class = w!("SongsiderTray");
        let wc = WNDCLASSW { lpfnWndProc: Some(tray_wndproc), lpszClassName: class, ..Default::default() };
        // SAFETY: wc is fully initialised; class name is a static string.
        if unsafe { RegisterClassW(&wc) } == 0 {
            return None;
        }
        // SAFETY: never-shown top-level window of our own class.
        let hwnd = unsafe {
            CreateWindowExW(WINDOW_EX_STYLE(0), class, w!("Songsider"), WINDOW_STYLE(0), 0, 0, 0, 0, None, None, None, None)
        }
        .ok()?;

        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: embedded_icon().or_else(make_icon)?,
            ..Default::default()
        };
        for (dst, src) in data.szTip.iter_mut().zip("Songsider".encode_utf16()) {
            *dst = src;
        }
        // SAFETY: data is a valid, fully initialised NOTIFYICONDATAW.
        if !unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool() {
            return None;
        }
        Some(Tray { hwnd, data })
    }

    fn remove(&self) {
        use windows::Win32::UI::Shell::{Shell_NotifyIconW, NIM_DELETE};
        // SAFETY: same data the icon was added with.
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &self.data) };
    }

    /// Right-click menu at the cursor; returns the chosen MENU_* id (0 = none).
    fn menu(&self, hidden: bool, moving: bool) -> usize {
        use windows::core::w;
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::{
            AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, PostMessageW, SetForegroundWindow,
            TrackPopupMenu, MF_STRING, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_NULL,
        };
        // SAFETY: menu handle is created and destroyed here; hwnd is ours.
        unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return 0;
            };
            let toggle = if hidden { w!("Show") } else { w!("Hide") };
            let _ = AppendMenuW(menu, MF_STRING, MENU_TOGGLE, toggle);
            let mv = if moving { w!("Lock position") } else { w!("Move (drag)") };
            let _ = AppendMenuW(menu, MF_STRING, MENU_MOVE, mv);
            let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT, w!("Quit Songsider"));
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            // Needed so the menu closes when the user clicks elsewhere.
            let _ = SetForegroundWindow(self.hwnd);
            let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, pt.x, pt.y, None, self.hwnd, None);
            let _ = PostMessageW(Some(self.hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
            cmd.0 as usize
        }
    }
}

fn hotkey_loop(ctx: &egui::Context, shared: &state::Shared) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        RegisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, VK_M, VK_Q, VK_S,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, MSG, WM_HOTKEY, WM_LBUTTONUP, WM_RBUTTONUP,
    };

    let tray = Tray::create();

    let primary = MOD_CONTROL | MOD_ALT | MOD_NOREPEAT;
    let fallback = primary | MOD_SHIFT;
    // Ctrl+Alt+<key>, else Ctrl+Alt+Shift+<key>.
    let register = |id: i32, vk: u16| -> Option<Combo> {
        [(primary, Combo::Primary), (fallback, Combo::Fallback)]
            .into_iter()
            .find(|(mods, _)| {
                // SAFETY: thread-bound hotkey (hwnd = None) on this thread.
                unsafe { RegisterHotKey(None, id, *mods, u32::from(vk)) }.is_ok()
            })
            .map(|(_, c)| c)
    };
    let toggle = register(HOTKEY_TOGGLE, VK_S.0);
    let quit = register(HOTKEY_QUIT, VK_Q.0);
    // Best effort: move mode is also in the tray menu.
    let _ = register(HOTKEY_MOVE, VK_M.0);
    // No quit hotkey and no tray icon: nothing could close the app.
    if quit.is_none() && tray.is_none() {
        fail_no_quit_hotkey();
    }
    if toggle != Some(Combo::Primary) || quit != Some(Combo::Primary) {
        announce_hotkeys(toggle, quit);
    }

    let do_toggle = || {
        // Not ViewportCommand::Visible: see state::SharedInner::hidden.
        state::toggle_hidden(shared);
        ctx.request_repaint();
    };
    let do_move = || {
        state::toggle_moving(shared);
        ctx.request_repaint();
    };
    let do_quit = || -> ! {
        if let Some(t) = &tray {
            t.remove();
        }
        // send_viewport_cmd_to calls request_repaint() *before* it queues the
        // command, so the woken UI thread may finish its pass without seeing
        // Close. A second request_repaint() guarantees one more pass.
        ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Close);
        ctx.request_repaint();
        // Safety net (nothing needs flushing: cache writes are atomic): exit
        // directly if the UI does not shut down soon.
        std::thread::sleep(std::time::Duration::from_millis(1500));
        std::process::exit(0);
    };

    let mut msg = MSG::default();
    loop {
        // SAFETY: msg is a valid out pointer; hwnd None = all thread messages.
        let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if r.0 <= 0 {
            return; // 0 = WM_QUIT, -1 = error
        }
        match msg.message {
            WM_HOTKEY => match msg.wParam.0 as i32 {
                HOTKEY_TOGGLE => do_toggle(),
                HOTKEY_QUIT => do_quit(),
                HOTKEY_MOVE => do_move(),
                _ => {}
            },
            // Tray event forwarded by tray_wndproc; lParam is the mouse message.
            WM_TRAY_FWD => match msg.lParam.0 as u32 {
                WM_LBUTTONUP => do_toggle(),
                WM_RBUTTONUP => {
                    if let Some(t) = &tray {
                        match t.menu(state::is_hidden(shared), state::is_moving(shared)) {
                            MENU_TOGGLE => do_toggle(),
                            MENU_QUIT => do_quit(),
                            MENU_MOVE => do_move(),
                            _ => {}
                        }
                    }
                }
                _ => {}
            },
            _ => {
                // Window messages for the hidden tray window.
                // SAFETY: msg came from GetMessageW.
                unsafe { DispatchMessageW(&msg) };
            }
        }
    }
}
