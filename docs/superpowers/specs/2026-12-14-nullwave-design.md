# nullwave — Design Document

**Date:** 2026-12-14  
**Repository:** `nullwave-cli` (binary name: `nullwave` — *design call, confirm if you prefer `nullwave-cli`*)  
**Status:** Draft for review (no code written until approved)

---

## 1. Intent & Why

Terminal Spotify users today face an awkward gap:

- **`spotatui`** (and legacy `spotify-tui` forks) has evolved into a heavy multi-source media hub — desktop GUI, YouTube, Subsonic/Navidrome, Qobuz, Apple Music, local audio decoders, Lua plugin runtime, MCP/AI DJ, and a bundled `librespot` fork.
- **`soloist ctl`** is Spotify's official companion CLI for **Spotify Soloist**, which is lightweight and official (supporting lossless 24-bit/44.1 kHz audio), but offers no interactive TUI, no album art, no local library/bookmarks, and only bare-bones one-shot commands.

**nullwave** bridges that exact gap: a single, ultra-lean, cross-platform (Linux, macOS, Windows) Rust binary combining a **one-of-a-kind Ratatui TUI** and a **scriptable CLI**, built exclusively around **Spotify Soloist** using each user's own Soloist API key.

The project is built to be open-sourced and genuinely loved by the terminal community — not just for speed and visual craft, but for having an **authentic, organic, readable Rust codebase** with a tiny dependency graph that another developer can read end-to-end in one sitting.

---

## 2. Goals, Non-Goals & Anti-Goals

### Goals
- **Peak, distinctive terminal UI:** Break away from the generic "boxes-inside-boxes" Spotify web-clone stereotype with borderless/corner-bracket hierarchy, native terminal album art, smooth album-derived palette morphing, transparent-terminal friendliness, and **three togglable full views (`Signal`, `Deck`, `Sleeve`)** plus an automatic micro **`Strip`** view for small panes.
- **Tiny binary & extreme efficiency:**
  - Target stripped release binary: **~4–6 MB** (vs ~25–50 MB for multi-source players).
  - Target steady-state TUI RAM: **~8–15 MB RSS** (excluding transient OS image decode buffers).
  - **0 wakeups/sec (~0% CPU)** when paused or idle; adaptive frame pacing only while playing or running an active transition.
  - CLI control subcommands complete in **<15 ms** against a local Soloist daemon.
- **Pure Soloist, zero OAuth:** One personal Soloist API key in config (or `SOLOIST_API_KEY` env var). No Spotify Web API Client ID, no browser OAuth redirect dance, no Personal Tier rate limits.
- **Practical daily driver despite pure-Soloist limits:** Offline local **Crates** (`crates.toml`) for bookmarking and launching favorite tracks/albums/playlists, instant URL/URI pasting, interactive 80-track Queue + History browsing, guided first-run Connect pairing, 90-day Soloist binary expiry warnings, and zero-poll status-bar streaming (`nullwave watch`).
- **Cross-platform parity:** First-class support on Linux, macOS, and Windows.
- **Clean seams for v2 features:** Ready out of the box for complex Ratatui animations (`tachyonfx`), live synced lyrics (`lrclib.net`), podcasts/audiobooks, and Discord Rich Presence without re-architecting.

### Non-Goals (v1)
- Spotify catalog search, cloud playlist editing, or "Liked Songs" syncing (requires Spotify Web API + OAuth).
- Native OS media-key hooks (`souvlaki` / SMTC / `MPNowPlayingInfoCenter`) in v1 — on Windows and macOS these require spawning a hidden Win32 `HWND` message pump or `NSRunLoop` inside a terminal app (*design call*: users can bind desktop/WM/AutoHotkey/Raycast media keys to `nullwave toggle`/`next`/`prev`, which also works when the TUI is closed; optional Linux MPRIS can be revisited post-v1).
- Bundling or redistributing the `soloist` binary (prohibited by Spotify's license).

### Anti-Goals (Failure Conditions Even If Working)
- **Feature/dependency bloat:** Never adding YouTube/Subsonic/Qobuz/local-file backends, embedded `librespot`, a desktop GUI, Lua/WASM plugin runtimes, MCP/AI agents, or OS audio-loopback FFT capture.
- **Busy-loop rendering:** Never running an unconditional 60 FPS spin loop when idle or paused.
- **Over-engineered codebase:** Avoid trait-object indirection layers, enterprise DI patterns, or deeply nested async `select!` machinery where straightforward Rust modules and channels are clearer.
- **Opaque box-clutter UI:** Never forcing opaque background fills that clash with transparent terminals, or wrapping every widget in redundant `┌──┐` borders.

---

## 3. Technical Constraints & Spotify Soloist Realities

1. **Soloist capability boundary:** Spotify Soloist is a headless Spotify Connect receiver + local WebSocket server (`--ws ADDR:PORT`). It supports playback control, URI playback (`track`, `album`, `playlist`, `episode`), queueing tracks, live state events, and queue observation (up to 80 upcoming tracks + recently played history). It exposes **no search, no saved library, and no playlist listing**.
2. **Soloist licensing & 90-day expiry:** Users install `soloist` directly from Spotify for Developers. Soloist binaries expire **90 days from build date**. `nullwave` must check `soloist --version` on daemon startup/status and display a gentle warning when expiry is approaching (e.g., <= 14 days) or a clear actionable error when expired.
3. **Platform matrix for Soloist binaries:**
   - Linux: `x86_64`, `aarch64`, `armv7`
   - macOS: **Apple Silicon (`osx_arm64`, macOS 13+) only** (Intel Macs can still run `nullwave` cleanly by attaching to a remote Soloist via `--ws`, e.g., over an SSH tunnel to a Linux box/Raspberry Pi).
   - Windows: `x86_64`
4. **Authentication flow:** Soloist requires a Spotify Premium account to generate a personal `SOLOIST_API_KEY`. Initial account pairing happens via **Spotify Connect ZeroConf** from an official Spotify app on the same local network; Soloist then caches an encrypted session in its data directory.
5. **Local WebSocket security:** Soloist's WebSocket has **no authentication, TLS, or Origin check**. When `nullwave` spawns `soloist`, it must bind strictly to loopback (`127.0.0.1:0` or configured `127.0.0.1:<port>`), never `0.0.0.0` by default.
6. **Multi-client WebSocket support:** Soloist supports multiple concurrent local WebSocket clients, enabling `nullwave` TUI, one-shot `nullwave` CLI calls, `nullwave watch` status bars, and a future `nullwave presence` Discord watcher to run simultaneously without a custom middleware daemon.
7. **Cover art without OAuth:** Soloist's entity envelope includes `decorations.visual_identity.cover[]` with direct public Spotify CDN URLs (`https://i.scdn.co/image/...`, sizes `small`, `default`, `large`, `xlarge`), plus `decorations.identity.name`, `decorations.creators[]`, `decorations.parent.entity` (album), and `decorations.playback.duration_ms`.
8. **No PCM audio tap:** Soloist outputs directly to PipeWire/PulseAudio, CoreAudio, and WASAPI with no PCM/FIFO tap. Scrubber visuals are driven deterministically from playback position/URI/state, not audio loopback capture.
9. **Verified Soloist WebSocket wire protocol** *(builder must double-check exact field edge cases against installed `soloist` binary / `soloist ctl trace`)*:
   - Outbound commands always set `"type": "command"`:
     - `{"type":"command","command":"play"}` / `{"type":"command","command":"play","uri":"..."}`
     - `{"type":"command","command":"pause"}`
     - `{"type":"command","command":"skip_next"}`
     - `{"type":"command","command":"skip_prev"}`
     - `{"type":"command","command":"seek","position_ms":30000}`
     - `{"type":"command","command":"set_volume","volume":50}` (`0..=100`)
     - `{"type":"command","command":"set_shuffle","enabled":true}`
     - `{"type":"command","command":"set_repeat","mode":"off"|"context"|"track"}`
     - `{"type":"command","command":"add_to_queue","uri":"spotify:track:..."}`
     - `{"type":"command","command":"get_queue","limit":80}`
     - `{"type":"command","command":"activate"}` / `{"type":"command","command":"deactivate"}`
     - *Note:* `play` takes only `"uri"` (optional) — Soloist exposes no context `offset` or `skip_to_uid` field.
   - Inbound events: `auth_state`, `playback_state`, `track_changed`, `playback_changed`, `position_sync`, `device_changed`, `context_changed`, `queue_changed` (with `previous[]` and `upcoming[]`, each carrying `uid`, `source`: `"context"|"queue"|"autoplay"`, and `item`).

---

## 4. Approaches Considered & Selected Architecture

Three architectures were evaluated:

1. **Approach 1 — Zero-Tokio Threaded Core (Selected):** `std::thread` + channels (`crossbeam-channel` or `std::sync::mpsc`), `ratatui` + `crossterm`, `ratatui-image` (`image` with jpeg/png only), `tungstenite` (plain TCP `ws://` for local Soloist), `ureq` + `rustls` (cover art & future `lrclib.net`), `clap`, `serde`/`toml`.
   - *Trade-offs:* Smallest binary (~4–6 MB), lowest RAM (~8–15 MB), fastest clean builds (~20s, <100 crates), true 0% idle CPU, zero async boilerplate, and every planned v2 feature (`tachyonfx`, `lrclib.net`, podcasts, `discord-rich-presence`) is natively synchronous. Only drawback: adding async-only crates later (e.g., `zbus`) takes minor extra glue.
2. **Approach 2 — Lean Single-Thread Tokio:** `tokio` (`current_thread`), `tokio-tungstenite`, `reqwest`.
   - *Trade-offs:* Familiar async ecosystem for future async-only crates, but roughly ~2× binary size (~8–10 MB), ~2× crate count (~200+), slower compiles, and `tokio::select!` cancellation boilerplate unnecessary for one local WebSocket.
3. **Approach 3 — Split Bridge Daemon (`nullwaved`) + Thin Client:** Separate persistent Rust daemon sitting between `nullwave` and `soloist` over Unix sockets / Windows named pipes.
   - *Trade-offs:* Pre-warmed caches and always-on hook host, but duplicates Soloist's own local WebSocket daemon and adds cross-platform IPC + stale-PID complexity.

**Why Approach 1 won:** Soloist *already is* the local multi-client daemon, and every planned v1 + v2 capability (complex Ratatui animations, live lyrics, podcasts, Discord Rich Presence via optional `nullwave presence` watcher directly on Soloist's WS) runs cleanly and synchronously without Tokio or a second IPC daemon.

---

## 5. Product & Technical Design

### 5.1 Threading & Event Loop Architecture (Approach 1)

A single `nullwave` binary serves both the interactive TUI (default when invoked with no subcommand) and synchronous one-shot/streaming CLI subcommands.

In **TUI mode**, the process runs a tiny, deterministic 4-part topology:
1. **Main UI Thread:** Owns `Terminal`, `AppState`, active `ViewMode`, `ThemeState` (including smooth RGB morph interpolator), and an optional post-render effect hook (v2 `tachyonfx` seam). Receives `AppEvent` on a single channel (`mpsc` / `crossbeam_channel`):
   - **Adaptive frame pacing:**
     - When an animation/RGB morph is running → `recv_timeout(~16–33 ms)` (30–60 FPS).
     - When playing (active wave motion & progress interpolation) → `recv_timeout(~80 ms)` (~12.5 FPS, configurable; ultra-low CPU, butter-smooth Braille wave & 1-second timer updates).
     - When paused, idle, or waiting for pairing and all transitions settled → blocking `recv()` (**0 wakeups/sec, ~0% CPU**).
2. **Terminal Input Thread:** Blocks on `crossterm::event::read()` and forwards `Key`/`Resize` events to the main channel (zero polling).
3. **Soloist WebSocket Thread:** Connects via `tungstenite` to `ws://ADDR:PORT`, forwards parsed `SoloistEvent`s to the main channel, drains outbound `SoloistCommand`s, and automatically reconnects with capped exponential backoff (`250ms` → `5s`) if Soloist restarts. Requests `get_queue(80)` on connect and on queue/track updates.
4. **Background Asset Worker Thread:** Receives `AssetRequest` (e.g., cover URL for current `track_uri`), fetches via `ureq` with `rustls` (with small LRU disk/memory cache keyed by cover URL hash so repeated tracks load instantaneously), decodes via `image` (jpeg/png only), runs a lightweight **~50-line median-cut / dominant-color extractor** to derive a tasteful muted accent color (clamped to readable terminal luminance/saturation), prepares the `ratatui-image` protocol state, and sends `AppEvent::ArtReady { uri, protocol, accent_rgb }` back to the UI thread. Stale responses (if the user skipped again mid-fetch) are dropped cleanly by URI check.

### 5.2 Soloist Discovery, Configuration & Daemon Lifecycle

**Configuration file** (*design call: standard OS config path via `directories`, overridable with `--config` / `NULLWAVE_CONFIG`*):
- Linux: `$XDG_CONFIG_HOME/nullwave/config.toml` (default `~/.config/nullwave/config.toml`)
- macOS: `~/Library/Application Support/nullwave/config.toml` (or `$XDG_CONFIG_HOME/nullwave/config.toml` if set)
- Windows: `%APPDATA%\nullwave\config.toml`

```toml
[soloist]
# Optional if SOLOIST_API_KEY env var is set (env var always takes precedence)
api_key = ""
device_name = "nullwave"
# Optional explicit binary path; defaults to searching PATH
binary = ""
# Optional fixed loopback WS address, or "127.0.0.1:0" for OS-assigned free port
ws_addr = "127.0.0.1:0"
# Optional alternate data dir (used for ws.addr / ws.port discovery & session storage)
data_dir = ""
# Optional extra flags passed through (e.g. ["--pipewire-device", "..."])
extra_args = []
# Keep soloist running in the background after closing the TUI (default: true)
persist_daemon = true

[ui]
# Default view: "signal" | "deck" | "sleeve"
default_view = "signal"
# "adaptive" (cover-art RGB morph) | "ansi" (terminal palette) | "mono" | built-in preset
theme = "adaptive"
# Auto-detect native terminal graphics (kitty/sixel/iterm2/halfblocks) or force one
art_protocol = "auto"
# Respect transparent terminals (no opaque canvas fill)
transparent = true
```

**Security rules for `api_key`:**
- `SOLOIST_API_KEY` environment variable overrides `config.toml`.
- Soloist natively expects `--api-key <KEY>` on startup (and does not auto-read `SOLOIST_API_KEY` unless newer releases add it; `daemon.rs` may check `soloist --help` and pass `--api-key` cleanly while redacting it from all logs, error messages, and `daemon status` output).
- `nullwave init` creates `config.toml` with `0600` permissions on Unix and never logs the API key.

**Discovery & startup order** (*design call*):
- **TUI (`nullwave`) and `nullwave daemon up`:**
  1. If `--ws ADDR:PORT` (or `NULLWAVE_WS`) is passed: attach directly to that endpoint (ideal for remote/SSH-tunneled Soloist on a Pi or Intel Mac); never spawn a local daemon.
  2. Otherwise, check Soloist's data directory for active `ws.addr` + `ws.port` files and attempt a quick loopback connect. If reachable, attach seamlessly.
  3. Otherwise, if `soloist` is found (config `binary` or `PATH`) and an API key is configured:
     - Check `soloist --version` for approaching/past 90-day expiry.
     - Spawn `soloist` **detached** (Unix: new session / process group + redirected stdio to log file; Windows: `CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW` via `creation_flags`) with `--device-name`, `--ws <ws_addr>`, `--api-key`, and `--data-dir` (if set).
     - Poll `ws.addr` / `ws.port` (or fixed port) for up to 5 seconds, then connect.
  4. If `soloist` binary is missing or API key is unset, render a crisp, friendly onboarding/error screen showing exact steps to install Soloist and run `nullwave init` (or set `SOLOIST_API_KEY`).
- **One-shot CLI subcommands** (`play`, `toggle`, `now`, `queue`, etc.) strictly attach via `--ws` or `ws.addr`/`ws.port` and **fail fast (<15 ms, exit code `1`)** without spawning `soloist`, unless `--spawn` is explicitly passed on playback commands.

**Connection & Connect session states** (*design call*):
1. **Unpaired** (`auth_state` logged out): render a calm centered ZeroConf pairing screen inside the TUI: *"Waiting for Spotify Connect — open Spotify on your phone or desktop and pick `<device_name>`."* Automatically transitions once paired.
2. **Paired-Idle / Standby** (`auth_state` logged in, `is_active == false`): never auto-hijack active playback from a user's phone/other speaker on TUI launch. Render the full TUI normally with a calm `○ standby · [A] activate` telemetry badge so Crates, Paste (`p`), and Palette (`/`) remain immediately usable; pressing `A` sends `activate`, pressing `D` sends `deactivate`, and launching a Crate/URI directly starts playback.
3. **Active** (`is_active == true`): normal live playback state.

**Quit semantics** (*design call*):
- `q`: Quit TUI immediately; if `persist_daemon = true`, leave `soloist` playing cleanly in the background.
- `Q`: Quit TUI **and** stop the `nullwave`-managed `soloist` daemon (prompts/only stops if `nullwave` started it or confirms).

### 5.3 Visual System & All Togglable Views

Every view is a pure render module over shared `AppState` + `Palette` tokens. Pressing **`v`** cycles smoothly through the 3 full views (with a subtle fade/morph transition); terminals narrower than ~56 cols or shorter than ~12 rows automatically switch into **Strip** mode without broken layouts.

#### Shared Visual Foundations
- **Zero boxes-in-boxes:** Hairline dividers (`─`, `│`), subtle open corner brackets (`┌  ┐` / `└  ┘`, `⌜  ⌝`), negative space, and strict typographic hierarchy (bold bright primary title, normal secondary artist/album, dim muted telemetry).
- **Transparent-terminal native:** Default background uses `Color::Reset` so terminal transparency and themes shine through cleanly.
- **Adaptive Album-Palette Morph (~40 lines of Rust):** Extract a dominant, saturation/luminance-clamped accent RGB from each track's cover art. On track switch, smoothly interpolate `current_accent` → `target_accent` over ~200ms (~12 frames). Apply the accent *sparingly* (playhead, active wave segment, active list marker, highlight dot) so the UI feels expensive and calm rather than neon. Supports instant toggle to `ansi` (uses terminal's own 16-color palette) or `mono`.
- **Native cover art (`ratatui-image`):** Auto-detects Kitty (Kitty, Ghostty, WezTerm, Konsole), Sixel (Foot, Windows Terminal, Xterm), iTerm2, and falls back gracefully to crisp Unicode half-blocks (`▀`/`▄`) on Alacritty and legacy terminals.

#### View 1: `Signal` *(Default — signature nullwave identity)*
- Top telemetry line: `⌜ nullwave ⌝`, live status indicator (`● playing` / `○ paused` / `◌ connecting`), device name, optional expiry badge, compact segmented volume bar (`▮▮▮▮▯ 72%`), shuffle/repeat indicators.
- Main stage: Left column displays cover art framed in open corner brackets; right column displays crisp Track Title, Artist · Album, and a compact live rail toggled between `UP NEXT` (queue), `HISTORY`, and `CRATES` (`1`/`2`/`3` or `Tab`), with distinct source badges:
  - `▸` manually queued (`source == "queue"`)
  - `·` context album/playlist (`source == "context"`)
  - `~` autoplay (`source == "autoplay"`)
- Bottom signature scrubber: **Living Braille sine/interference wave** (`2×4` sub-cell Braille dots) that gently ripples across the elapsed segment while playing and **smoothly dampens to a razor-flat `null` line (`────`) when paused**.

#### View 2: `Deck` *(Hi-Fi Hardware — Braun / Teenage Engineering)*
- Clean full-width top hardware readout bar (`nullwave · <device>` + hairline rule + `VOL ▮▮▮▮▮▮▯▯ 72%` + `SHUF`/`RPT`).
- Compact precision split: flush cover art beside bold track header and dense tabular queue/history rows with right-aligned track durations and crisp index numbers (`01`, `02`, `03`).
- Bottom tactile **2-row Braille waveform scrubber** (`⣀⣤⣶⣿⣶⣤⣀`) deterministically shaped from the track URI/duration (zero audio capture), with a sharp playhead marker and elapsed/remaining timestamps, plus a whisper-quiet keyhint footer.

#### View 3: `Sleeve` *(Editorial Vinyl Gallery / Zen)*
- Borderless, museum-calm centered composition with generous breathing room: prominent cover art, prominent centered/editorial track title and artist/album metadata, and a clean minimal hairline progress bar.
- Dedicated central stage beneath metadata: in v1 displays clean album/context & up-next preview (2–3 whispered lines); in v2 serves as the **cinema-style live synced lyrics stage** (dimmed previous line, crisp highlighted current line, soft next line).
- Relies on sleek floating overlays (`/` palette, `u` queue drawer, `?` help) so zero chrome competes with the artwork.

#### Auto View 4: `Strip` *(Compact Tmux / Editor Split)*
- Automatically activates when terminal height < 12 rows or width < 56 cols (can also be pinned via `--strip`).
- 3–5 line ultra-clean layout: `● Track — Artist` + right-aligned `1:42/4:03` + `VOL 72%`, full-width thin progress bar, and optional 1-line next-up whisper. Zero broken borders or truncation soup.

### 5.4 Interactive UX, Keybindings & Local Crates

**Core Keybindings** (*design call, standard Vim ergonomics*):
- `Space`: play / pause toggle
- `n` / `N` (or `>` / `<`): next / previous track
- `h` / `l` or `[` / `]`: seek `-5s` / `+5s` (`H` / `L` for `-30s` / `+30s` — doubles cleanly for podcasts)
- `-` / `+` (or `_` / `=`): volume `-5` / `+5`
- `s`: toggle shuffle · `r`: cycle repeat (`off` → `context` → `track`)
- `v`: cycle view (`Signal` → `Deck` → `Sleeve`)
- `t`: cycle color mode (`adaptive` → `ansi` → `mono`)
- `j` / `k` + `Enter` / `P` / `a`: navigate active list (`Queue` / `History` / `Crates`):
  - On `Queue` (`UP NEXT`): `Enter` steps forward via bounded sequential `skip_next` (up to 15 tracks, paced cleanly so active album/playlist context and manual queue stay intact; shows a subtle status notice if beyond cap), while `P` plays the selected track standalone via `play(uri)` *(design call)*.
  - On `History` and `Crates`: `Enter` (or `P`) starts playback via `play(uri)`.
  - `a`: append selected track URI to queue (`add_to_queue`).
- `A` / `D`: activate / deactivate Soloist as the active Spotify Connect device *(design call)*.
- `1` / `2` / `3`: switch list panel (`Queue` / `History` / `Crates`)
- `/`: open floating **Quick Palette** (fuzzy-filter Crates, Queue, and History, or jump directly by typing/pasting a Spotify URL/URI)
- `b`: **Bookmark** currently playing track *or* current playback context (album/playlist) into `crates.toml` (quick choice modal: `[t] Track` / `[c] Context` + optional tags)
- `p`: **Paste & Play/Queue** modal — accepts any `https://open.spotify.com/...` URL (strips locale segments like `/intl-en/` and `?si=...` query params) or `spotify:<type>:<id>` URI; `Enter` plays, `a` queues
- `?`: floating keybinding cheatsheet overlay
- `q`: quit TUI (daemon keeps playing if `persist_daemon = true`) · `Q`: quit TUI and stop managed daemon

**Local Crates (`crates.toml`):**
Stored alongside `config.toml` as a plain, git-syncable TOML file so users can version-control their terminal music library in their dotfiles:
```toml
[[crate]]
name = "Hurry Up, We're Dreaming"
subtitle = "M83"
kind = "album" # track | album | playlist | episode | show
uri = "spotify:album:6R0ynY7ELXiVWq321y0634"
tags = ["synth", "focus"]
added_at = "2026-12-14"
```

### 5.5 Scriptable CLI Surface

All one-shot subcommands share the same `soloist` client module, connect synchronously to an existing Soloist WS endpoint (`--ws` or `ws.addr`/`ws.port`), and exit immediately (`<15 ms`) with standard exit codes (`0` success, `1` daemon unreachable / error, `2` not authenticated / invalid input). When Soloist is paired-idle (`is_active == false` with no current item), `now` and `queue` exit `0` with clean idle/empty output (*design call*):

- `nullwave` — launch interactive TUI (`--view signal|deck|sleeve|strip`, `--ws ADDR:PORT`)
- `nullwave init` — interactive first-run config setup (device name, Soloist API key or env var reminder, validates `soloist` binary)
- `nullwave play [url|uri]` — resume or start playing a Spotify URL/URI (`--spawn` optionally starts daemon if unreachable)
- `nullwave pause` / `nullwave toggle`
- `nullwave next` / `nullwave prev`
- `nullwave seek <pos>` — supports absolute (`1:30`, `90s`, `90000ms`) and relative (`+10s`, `-15s`)
- `nullwave vol <val>` — supports absolute (`65`) and relative (`+5`, `-5`)
- `nullwave shuffle [on|off|toggle]`
- `nullwave repeat [off|context|track|cycle]`
- `nullwave queue [url|uri]` — with no arg prints upcoming queue (`--limit`, `--json`); with URL/URI appends to queue
- `nullwave now [--json | --format "{artist} — {title} [{status}]"]` — one-shot playback snapshot
- `nullwave watch [--json | --format "..."]` — **persistent, daemon-resilient** event stream for **Waybar, Polybar, SketchyBar, tmux, Zellij, Starship, and Windows Terminal** (*design call*): emits an offline/standby line immediately when Soloist is unreachable and automatically re-discovers `ws.addr`/`ws.port` with backoff across daemon restarts; emits strictly on discrete WS events by default (0 wakeups when unchanged), adding a lightweight 1-second playing-only timer when `--format` contains `{elapsed}` or `{remaining}`
- `nullwave crate add [url|uri] [--context] [--name ...] [--tag ...]` / `list [--tag ...]` / `play <query>` / `rm <query>` — omitting `[url|uri]` snapshots the currently playing track (or album/playlist with `--context`) from a running Soloist daemon; passing `[url|uri]` runs strictly offline (never scrapes `open.spotify.com`) and falls back to a clean `<kind>:<id>` placeholder label when `--name` is omitted (*design call*)
- `nullwave daemon up | down | status | activate | deactivate` — explicit lifecycle & Connect state management + Soloist binary expiry status

### 5.6 Organic Codebase Layout

Small, flat, readable module tree (no unnecessary workspace/multi-crate split in v1):

```text
src/
  main.rs            # CLI dispatch (clap) + TUI bootstrap
  config.rs          # config.toml loading, env overrides, OS paths
  crates_store.rs    # crates.toml read/write, Spotify URL/URI normalizer
  soloist/
    mod.rs           # Wire types (commands, events, entity/decorations)
    client.rs        # Sync tungstenite client + reconnect + discovery
    daemon.rs        # Cross-platform detached spawn, PID/ws lookup, expiry check
  assets/
    mod.rs           # Off-thread cover fetch/cache worker (ureq + image)
    palette.rs       # Lightweight cover-art accent extraction + RGB morpher
  cli/
    mod.rs           # Subcommand handlers + --format / --json / watch stream
  tui/
    mod.rs           # Event loop, adaptive frame pacing, input/WS wiring
    state.rs         # Pure AppState + smooth playback position interpolation
    input.rs         # Keybinding dispatch & modal/palette state machine
    theme.rs         # Adaptive / ANSI / mono tokens
    widgets/
      art.rs         # ratatui-image wrapper + corner-bracket framing
      scrubber.rs    # Braille living nullwave rail, Deck waveform, Sleeve bar
      overlay.rs     # Floating Quick Palette (/), Bookmark (b), Paste (p), Help (?)
    views/
      signal.rs      # Signal view
      deck.rs        # Deck view
      sleeve.rs      # Sleeve / Zen view
      strip.rs       # Compact auto-Strip view
```

### 5.7 Planned v2+ Extension Seams (Built In Without v1 Bloat)

1. **Complex animations (`tachyonfx`):** `tui/mod.rs` already maintains per-frame `Duration` deltas and adaptive 60 FPS ramp-up during active transitions, exposing a clean post-render buffer hook so `tachyonfx` shaders/dissolves/view transitions drop straight in.
2. **Live synced lyrics (`lrclib.net`):** `assets/` worker thread is already decoupled from rendering; adding `AssetRequest::Lyrics { track, artist, album, duration_ms }` + local `.lrc` cache and feeding lines into `Sleeve`'s central stage (and a `Lyrics` panel tab) requires zero loop changes.
3. **Podcasts & audiobooks:** `soloist/mod.rs` parses `entity_type` (`track`, `episode`, `audiobook`, etc.) and `position.speed` from day one; v2 adds episode-aware badges, show metadata formatting, and ±15s/±30s default jump mode when `entity_type == "episode"`.
4. **Discord Rich Presence:** Because `soloist/client.rs` is reusable and Soloist supports multiple concurrent WS clients, v2 adds `discord-rich-presence` (synchronous cross-platform IPC) both as an optional worker thread inside the TUI and as a standalone `nullwave presence` subcommand (using Soloist's `i.scdn.co` cover URL directly as the Discord activity artwork).

---

## 6. What's Left to the Builder

- Exact crate versions and feature-flag trimming in `Cargo.toml` (including release profile LTO/`opt-level`/`strip` tuning to hit the ~4–6 MB binary budget).
- Verifying exact `soloist --version` output format (for 90-day expiry parsing) and `--help` flags against an installed Soloist binary.
- Exact fuzzy-matching algorithm for `/` Quick Palette (small built-in subsequence scorer vs lightweight crate like `nucleo-matcher`).
- Exact median-cut / quantization tuning and WCAG-friendly luminance/saturation clamping in `assets/palette.rs`.
- Exact `--format` placeholder dictionary (e.g., `{title}`, `{artist}`, `{album}`, `{status}`, `{icon}`, `{elapsed}`, `{duration}`, `{volume}`, `{uri}`) and Waybar JSON payload fields.
- Automated test suite using a mock local WebSocket server (testing protocol parsing, reconnect handling, URL→URI normalization, `crates.toml` round-trip, `--format` rendering, and view rendering into Ratatui `TestBackend` across wide, narrow, and tiny terminal sizes).
- Packaging & release automation (GitHub Actions cross-builds for Linux/macOS/Windows, AUR/Homebrew/Winget/Scoop later).
