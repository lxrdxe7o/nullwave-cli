# nullwave

> Ultra-lightweight pure-Soloist terminal UI and scriptable CLI for Spotify.

`nullwave` is a fast, zero-async, single-binary Ratatui player and CLI built exclusively on Spotify's official **Soloist** daemon (`soloist`). No `librespot` reverse-engineering, no Tokio runtime, no OAuth redirect servers—just clean ZeroConf Spotify Connect pairing, native terminal cover art, album-adaptive accents, and a responsive TUI across Linux, macOS, and Windows.

## Why `nullwave`?

- **vs. `spotatui` / `ncspot`:** `nullwave` uses Spotify's official Soloist WebSocket daemon and Connect ZeroConf pairing instead of unofficial client protocols or desktop/web credential scraping.
- **vs. raw `soloist ctl`:** Instead of scripting one-off commands by hand, `nullwave` gives you an interactive Ratatui console, local TOML bookmark crates (`crates.toml`), cached cover art, and a persistent event-driven `watch` stream for Waybar and tmux.
- **Lean by design:** Threaded `std::thread` + `std::sync::mpsc` architecture with adaptive frame pacing—60 fps only during active color/view transitions, ~12.5 fps while playing, and **0 wakeups/sec** (blocking kernel wait) when paused or idle.

---

## Prerequisites & Installing Spotify Soloist

1. **Spotify account + Spotify app** (phone or desktop) on the same local network for initial ZeroConf pairing.
2. **Official `soloist` binary** from [Spotify for Developers](https://developer.spotify.com/) placed on your `PATH` (or configured via `soloist.binary` in `config.toml`).
3. **Personal Soloist API key** exported as `SOLOIST_API_KEY` or saved via `nullwave init`.

> [!NOTE]
> **90-day Soloist build lifespan:** Official Soloist builds expire 90 days after their build date (`soloist --version` / exit code `10`). `nullwave` checks expiry automatically and shows a warning in the **`Signal`** and **`Deck`** headers within 14 days of expiration.

> [!TIP]
> **Intel Macs & headless machines:** Official macOS Soloist builds target Apple Silicon. If you're on an Intel Mac or want playback on a remote Linux/Apple Silicon host, run `soloist` there, forward the loopback WebSocket port over SSH, and pass `--ws`:
> ```bash
> ssh -N -L 4242:127.0.0.1:4242 user@audio-host
> nullwave --ws 127.0.0.1:4242
> ```
> You can also set `NULLWAVE_WS=127.0.0.1:4242` in your environment.

---

## Quick Start

### 1. Build or Install

```bash
# Install `nullwave` into Cargo's bin directory
cargo install --path .

# Or build a stripped size-optimized binary
cargo build --release
```

### 2. Configure Your API Key

Provide your Soloist API key using **either** option:

- **Option A — Environment variable (nothing written to disk):**

  ```bash
  export SOLOIST_API_KEY="your-personal-soloist-key"
  ```

- **Option B — Interactive setup wizard (saves `0600` `config.toml` on Unix):**

  ```bash
  nullwave init
  ```

`SOLOIST_API_KEY` in the environment always takes precedence over `soloist.api_key` in `config.toml` if both are set.

### 3. Launch & Pair via Spotify Connect

```bash
nullwave
```

If `soloist` is not already running, `nullwave` starts it bound to `127.0.0.1:0` (OS-assigned loopback port). When the pairing screen appears:

1. Open Spotify on your phone or desktop on the same Wi-Fi / LAN.
2. Open the **Devices** (Spotify Connect) picker and select `nullwave` (or your configured `device_name`).
3. Playback state, queue, and cover art appear automatically.

---

## Views, Cover Art & Adaptive Palette

Press `v` to cycle through the interactive views (or launch directly with `--view <signal|deck|sleeve|strip>` or `--strip`):

| View | Role | Layout |
| --- | --- | --- |
| **`Signal`** | Default minimalist player | Hairline telemetry header, bracketed cover art, track/context info, `[1] UP NEXT / [2] HISTORY / [3] CRATES` tabs, and a live Braille null-wave scrubber (oscillates while playing, flatlines when paused) |
| **`Deck`** | Hardware telemetry rack | Tabular `01 ▸` queue indices with track durations and a deterministic Braille waveform keyed to the current track URI |
| **`Sleeve`** | Focused listening stage | Centered artwork, generous negative space, whispered next-up preview, and clean progress rail |
| **`Strip`** | Ultra-compact ticker | 1–4 row status + hairline progress bar; **auto-activates** whenever terminal dimensions drop below `56×12` (or via `--strip`) |

### Native Terminal Cover Art & Palette Morphing

- **Graphics protocols (`ui.art_protocol`):** `auto` (default) probes terminal stdio for **Kitty**, **Ghostty**, **WezTerm**, **iTerm2**, and **Sixel**, falling back gracefully to Unicode **`halfblocks`**. You can also pin `"kitty"`, `"sixel"`, `"iterm2"`, or `"halfblocks"` explicitly in `config.toml`.
- **Adaptive accent morphing (`ui.theme`):** Extracts a readable dominant accent color from cached album artwork (`64`-file LRU cache) and eases across track changes over `200ms`. Press `t` to cycle `adaptive → ansi → mono`.
- **Transparent by default (`ui.transparent = true`):** Inherits your terminal's native background and compositor blur.

---

## Keybindings & Local Crates

### TUI Keybindings

| Key | Action |
| --- | --- |
| `Space` | Play / pause |
| `n` / `>` · `N` / `<` | Next / previous track |
| `h` / `[` · `l` / `]` | Seek `-5s` / `+5s` (`H` / `L` for `±30s`) |
| `-` / `_` · `+` / `=` | Volume `-5%` / `+5%` |
| `s` / `r` | Toggle shuffle / cycle repeat (`off → context → track`) |
| `v` / `t` | Cycle view (`Signal → Deck → Sleeve`) / theme (`Adaptive → ANSI → Mono`) |
| `1` / `2` / `3` / `Tab` / `Shift+Tab` | Switch panel (`Queue` / `History` / `Crates`) |
| `j` / `↓` · `k` / `↑` | Move selection |
| `Enter` | Queue: jump up to 15 tracks via `skip_next` · History/Crates: play |
| `P` | Play selected item standalone |
| `a` | Append selected track to queue |
| `A` / `D` | Activate / deactivate Spotify Connect device |
| `/` | Quick Palette (fuzzy search across Crates, Queue, History, or paste URI) |
| `b` | Bookmark current track or context to `crates.toml` |
| `p` | Paste Spotify URL or `spotify:` URI (`Enter` play, `Ctrl+A` queue track) |
| `?` | Toggle keybindings help overlay |
| `q` | Quit TUI (keeps managed daemon alive when `persist_daemon = true`) |
| `Q` | Confirm stopping managed daemon and quit |
| `Ctrl+C` | Close active modal, or quit TUI |

### Local Crates (`crates.toml`)

Because Soloist focuses on real-time playback rather than library browsing, `nullwave` includes a lightweight local bookmark library stored alongside `config.toml` in `crates.toml`:

```bash
# Bookmark the currently playing track with tags
nullwave crate add --tag synth --tag night

# Bookmark the active album/playlist context with a custom title
nullwave crate add --context --name "Late Night Coding" --tag focus

# Bookmark any Spotify URL or URI offline
nullwave crate add "https://open.spotify.com/album/6R0ynY7ELXiVWq321y0634" --tag ambient

# Search & play from your crates
nullwave crate list --tag focus
nullwave crate play "Late Night"
```

---

## Scriptable CLI & Status Bar Integration

Every control works one-shot from the shell (pass `--spawn` on `play` / `crate play`, or run `nullwave daemon up` first):

```bash
nullwave play "https://open.spotify.com/track/4ziqqoW1o3P5EhNqK6CPb1" --spawn
nullwave toggle
nullwave next
nullwave seek +15s         # supports 1:30, 90s, 90000ms, +15s, -10s
nullwave vol +5            # supports 0..100, +N, -N
nullwave shuffle on
nullwave repeat context
nullwave queue --limit 10
nullwave now --format "{icon} {title} — {artist} [{elapsed}/{duration}]"
nullwave daemon status
```

Template placeholders for `now` and `watch --format`:
`{title}`, `{artist}`, `{album}`, `{status}`, `{icon}`, `{elapsed}`, `{remaining}`, `{duration}`, `{volume}`, `{uri}`.

### Waybar (`custom/spotify`)

`nullwave watch --json` maintains a persistent reconnecting WebSocket stream with deduplicated JSON output (`text`, `tooltip`, `class`, `alt`, `status`, `title`, `artist`, `album`, `uri`, `volume`, `is_active`, `elapsed_ms`, `duration_ms`):

```jsonc
"custom/spotify": {
  "exec": "nullwave watch --json",
  "return-type": "json",
  "on-click": "nullwave toggle",
  "on-scroll-up": "nullwave next",
  "on-scroll-down": "nullwave prev"
}
```

### tmux (`status-right`)

```tmux
set -g status-interval 5
set -g status-right '#(nullwave now --format "{icon} {title} — {artist}")  %H:%M'
```

---

## Configuration

| Platform | Config & Crates Directory |
| --- | --- |
| **Linux** | `$XDG_CONFIG_HOME/nullwave/` (`~/.config/nullwave/`) |
| **macOS** | `~/Library/Application Support/nullwave/` (or `$XDG_CONFIG_HOME/nullwave/` if absolute) |
| **Windows** | `%APPDATA%\nullwave\config\` |

Pass `--config <PATH>` or set `NULLWAVE_CONFIG` to override `config.toml` and place `crates.toml` beside it; cover cache (`cache`), logs (`soloist.log`), and PID files (`soloist.pid`) stay in the OS app cache, state, and runtime directories. Example `config.toml`:

```toml
[soloist]
device_name = "nullwave"
ws_addr = "127.0.0.1:0"
persist_daemon = true
# binary = "/path/to/soloist"
# data_dir = "/path/to/soloist/data"
# extra_args = []

[ui]
default_view = "signal"   # signal | deck | sleeve | strip
theme = "adaptive"        # adaptive | ansi | mono
art_protocol = "auto"     # auto | kitty | sixel | iterm2 | halfblocks
transparent = true
```

---

## Roadmap (v2+)

- **`tachyonfx` post-render animations:** Smooth dissolve/slide transitions and subtle ambient shaders plugged into the `PostRenderHook` trait.
- **Synced lyrics (`lrclib.net`):** Real-time timed lyric scroll view synced against Soloist's interpolated playback clock.
- **Podcast-tuned UX:** Episode-aware scrub intervals, playback speed toggles, and show-note metadata formatting.
- **Discord Rich Presence:** Optional lightweight IPC presence publisher synced with live Soloist playback state.
