<div align="center">

<img src="assets/songsider.png" width="120" alt="Songsider logo">

# Songsider

### Your music, on top of your game. Almost for free.

A featherweight now-playing overlay for **YouTube Music** on Windows:
song, artist, cover, progress and **live synced lyrics**, floating over your game
like a Discord overlay, while using close to **zero CPU**.

![Windows 11](https://img.shields.io/badge/Windows-11-0078D4?logo=windows11&logoColor=white)
![Rust](https://img.shields.io/badge/Rust-2021-DEA584?logo=rust&logoColor=black)
![CPU](https://img.shields.io/badge/CPU-~0.2%25%20of%20one%20core-2ea44f)
![RAM](https://img.shields.io/badge/RAM-~45%20MB-2ea44f)
![Size](https://img.shields.io/badge/exe-~6%20MB-2ea44f)

<img src="overlay-preview.png" alt="Songsider overlay" width="420">

</div>

---

## Why Songsider

You are mid-match. A great song comes on. You want to know what it is, and
maybe sing along, without alt-tabbing and without paying for it in frames.

Songsider is built around one rule: **do nothing unless something changed**.

- No polling. Windows tells it when the song, play state or position changes.
- No redraw loop. The card repaints once per second while music plays, and not at all while paused.
- No background network chatter. Lyrics are fetched once per song, then cached on disk forever.

## Features

| | |
|---|---|
| **Now playing** | Title, artist, round cover art and a slim progress bar |
| **Synced lyrics** | The current line, in time with the music, from [LRCLIB](https://lrclib.net) |
| **Click-through** | The card ignores the mouse, so it never steals a click from your game |
| **Drag anywhere** | Move mode lets you drop the card wherever you like; the spot is remembered |
| **Tray icon** | Show, hide, move and quit from the system tray |
| **Global hotkeys** | Control it without leaving the game |
| **Discord Rich Presence** | Optional "Listening to ..." status on your Discord profile |
| **Thai, Latin, CJK, Hangul** | System fonts are loaded on demand, only when a song needs them |

## How light is it?

Measured on the author's machine (Windows 11, 20 logical cores) with music playing:

| Metric | Value |
|---|---|
| CPU | about 30 to 80 ms of CPU time per 30 s, roughly **0.1 to 0.26 % of one core** |
| Private memory | about **45 MB** |
| Executable | about **6 MB**, no installer, no runtime |
| Network | one small request per new song; zero for songs already cached |

While paused or hidden, Songsider schedules no wakeups at all.

## Controls

| Action | Hotkey | Tray menu |
|---|---|---|
| Show / hide the card | `Ctrl` + `Alt` + `S` | **Show** / **Hide** (or left-click the icon) |
| Move mode on / off | `Ctrl` + `Alt` + `M` | **Move (drag)** / **Lock position** |
| Quit | `Ctrl` + `Alt` + `Q` | **Quit Songsider** |

In move mode the card gets a red outline and can be dragged with the mouse.
Leave move mode to lock it in place and make it click-through again.

If another program already owns a hotkey, Songsider falls back to
`Ctrl` + `Alt` + `Shift` + the same key and tells you once.

## Playing games

Set your game to **Borderless Windowed** (sometimes called Windowed Fullscreen).

In exclusive Fullscreen the game owns the whole screen and Windows will not draw
any normal window over it. Discord gets around that by injecting code into the
game; Songsider deliberately does not, so anti-cheat has nothing to object to.

## Discord Rich Presence (optional)

Show what you are listening to on your Discord profile. It talks to the Discord
app on your own PC, so it costs no extra network traffic.

1. Open the [Discord Developer Portal](https://discord.com/developers/applications) and press **New Application**.
   The name you choose is what Discord shows after "Listening to".
2. Copy the **Application ID** from the General Information page.
3. Create a file named `config.txt` next to `songsider.exe` containing:

   ```
   discord_app_id=YOUR_APPLICATION_ID
   ```

4. Restart Songsider.

The Application ID is not a secret. Never put a bot token or client secret in this file; Songsider does not need them.

Discord then shows the song title, the artist and a progress bar. The status is
cleared when you pause. Cover art is not sent; Discord shows your application's
icon instead, which you can upload in the portal.

If nothing appears, check Discord's **Settings > Activity Privacy > Share my activity**,
and look at `discord.log` next to the exe.

## Build from source

You need the Rust toolchain (the GNU toolchain is enough, no Visual Studio required).

```powershell
cargo build --release
```

The result is `target\release\songsider.exe`. Run it; there is nothing to install.

To embed the icon, `windres` from a MinGW install must be on `PATH`. Without it
the build still succeeds, just with the default Windows icon.

```powershell
cargo test --release
```

```powershell
cargo clippy --release --all-targets -- -D warnings
```

## Under the hood

| Part | Choice | Why |
|---|---|---|
| Language | Rust | Small, fast, no runtime |
| UI | `eframe` / `egui` on the `glow` (OpenGL) backend | Repaints only on demand |
| Media info | Windows Media Session (`GlobalSystemMediaTransportControls`) | Event-driven, works with any browser or the YT Music app |
| Lyrics | LRCLIB over `ureq` on plain threads | No async runtime to keep alive |
| TLS | Windows SChannel | Uses the OS certificate store, keeps the exe small |
| Fonts | Memory-mapped system fonts | Nothing embedded, shared with the OS cache |
| Cache | `%LOCALAPPDATA%\Songsider\lyrics` | One fetch per song, ever |

```
src/
  main.rs      startup, single-instance guard, hotkeys, tray icon
  media.rs     Windows Media Session listener (events, no polling)
  lyrics.rs    LRCLIB client, LRC parser, current-line lookup
  cache.rs     on-disk lyrics cache
  overlay.rs   the card: window setup, drawing, repaint scheduling
  discord.rs   Discord Rich Presence over the local Discord pipe
  state.rs     state shared between the threads
```

## FAQ

**It shows "No synced lyrics".**
LRCLIB has no time-synced lyrics for that track, or the title on YouTube Music
is too different from the one in LRCLIB to match.

**The card does not appear over my game.**
The game is in exclusive Fullscreen. Switch it to Borderless Windowed.

**Does it work with Spotify or other players?**
It reads whatever Windows reports as the current media session and prefers
YouTube Music when several are active. Other players have not been tested.

**Does it affect my ping?**
No. It uses the network only to fetch lyrics once per new song, a few kilobytes.

**Where are my settings?**

| File | Purpose |
|---|---|
| `config.txt` next to the exe | Discord Application ID |
| `%LOCALAPPDATA%\Songsider\position.txt` | Where you dropped the card |
| `%LOCALAPPDATA%\Songsider\lyrics\` | Cached lyrics |

**How do I close it? It ignores my mouse.**
`Ctrl` + `Alt` + `Q`, or right-click the tray icon and choose **Quit Songsider**.

## Credits

- Lyrics by [LRCLIB](https://lrclib.net), a free community lyrics database.
- UI by [egui](https://github.com/emilk/egui).

Songsider is not affiliated with YouTube, Google or Discord.
