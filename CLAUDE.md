# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Commands

A `Justfile` wraps the common tasks (`just` lists them):

```bash
just build / test / run   # dev loop, run inside the 26.08 Flatpak SDK
just cargo <args>         # any cargo command inside the SDK
just sources              # generate the untracked generated-sources.json from Cargo.lock
just ci                   # every CI job locally: ci-build, flatpak-bundle
just ci-build             # CI's Wolfi build+test, reading packages/command from ci.yml, in podman
just flatpak-test         # build the bundle, install it for your user, and launch it
just flatpak-run          # launch the installed Flatpak
```

The Flatpak manifests target `org.freedesktop.Platform 26.08`. `xyz.mooshq.GuestInfoDisplay.json`
(release) and `xyz.mooshq.GuestInfoDisplay.Devel.json` (builds of `main`) differ only in `id`; both
pull in the shared app module `build-aux/guest-info-display.json`, which holds the build commands
and sources. `build-aux/install-data.sh` installs the desktop file, metainfo and icon renamed to
`${FLATPAK_ID}`, and the window reads its app ID from `FLATPAK_ID`, so the two install side by side.

### Publishing

CI publishes a signed Flatpak repository to GitHub Pages (the `publish` job in `ci.yml`,
running `build-aux/publish-flatpak-repo.sh`). Pushes to `main` update
`xyz.mooshq.GuestInfoDisplay.Devel//master`; a `vX.Y.Z` tag updates
`xyz.mooshq.GuestInfoDisplay//stable` and fails unless it matches the `Cargo.toml` version and the
metainfo has a `<release version="X.Y.Z">`. Pages keeps no state between deploys, so each publish
mirrors the live repository down, commits the new bundle on top, and redeploys the whole thing.
Publishes are serialized by the `flatpak-repo` concurrency group (builds for `main` and tags still
run in parallel). Tag runs also attach the bundle to a GitHub Release, and every publish re-feeds
the highest release's bundle; an unchanged bundle is skipped, so this only matters when a tag
publish was cancelled while waiting for the lock, and the next publish restores it.

Skia comes from a prebuilt archive, never a source build: `freya-skia-bindings` is
pinned with `no-compile`, so a missing or mismatched prebuilt fails the build in
seconds. Online builds download it from `marc2332/rust-skia` releases; the Flatpak
build fetches it as a source of the app module and points `SKIA_BINARIES_URL` at it. Bumping
Freya means bumping `freya-skia-bindings` and the app module's URLs and checksums
together — see `plans/freya-skia-port.md`.

Plain host `cargo build` works only where the linker finds `libstdc++`, EGL/GL, GStreamer,
Wayland and fontconfig dev libraries; otherwise use the SDK recipes above.

## Architecture

A modular Rust desktop application using [Freya](https://freyaui.dev/) (0.4.3, Skia + winit) for rendering.

### Module Structure

- `src/main.rs`: Entry point and UI orchestration. Owns the `Model`, starts the Freya tasks for clock/Spotify/pairing, and renders the top-level view.
- `src/spotify.rs`: Integration with Spotify Connect via `librespot`. Runs a background Tokio runtime for discovery and playback events, exposing a `SharedSpotifyState` (Mutex-protected) and an event channel to the UI.
- `src/multi_screen.rs`: iroh-based pairing and state mirroring between a primary and its reflections. `multi_screen/videos.rs` mirrors video files over iroh-blobs: the primary hashes them in place into an `FsStore` and serves them only to trusted reflections (connection-intercepting provider events); a reflection keeps a `videos/<hash>.<ext>` cache, pruned to each layout's hashes, with resumable per-hash incoming stores.
- `src/persistence.rs`: SQLite-backed settings storage using `rusqlite` (bundled). Stores Wi-Fi credentials, role, audio device, paired peers and the iroh identity.
- `src/qr_code.rs`: Wi-Fi QR code generation using `qrcodegen`, drawn with Skia calls in a Freya `canvas`.
- `src/settings_dialog.rs`: The settings form, rendered inside a Freya `Popup`.
- `src/inhibitor.rs`: XDG idle-inhibit portal, held while Spotify or any video is playing, or the layout is counting down (one `Source` each).
- `src/video/`: `video` layout nodes. `VideoView` (a Freya component per node) owns a GStreamer `playbin3` pipeline (`player.rs`) and paints its frames into a canvas (`paint.rs`); `playlist.rs` is the pure play-order logic.

### UI Structure

```
Window (native decorations, toggled by the "Hide titlebar" setting)
Header (horizontal, space-between)
  ├── Date label (left)
  └── 24-hour clock (right, Adwaita Mono font)
Body (horizontal, flex 1)
  ├── Spotify card (horizontal, flex 1)
  │   ├── Left column (flex 1)
  │   │   ├── "Now Playing" section header
  │   │   └── 220px Cover Art (ImageViewer over encoded bytes) + Song/Artist stack
  │   └── Right column (280px)
  │       ├── "Up Next" section header
  │       └── Queue item list (top 5 tracks)
  └── WiFi sidebar (320px, space-between)
      ├── WiFi label + 220px QR code (generated from persistence)
      └── Settings gear button (bottom)
Footer: role · short endpoint id
Popups: pairing approval, settings
```

### State and Live Updates

- **Model**: the root component holds a single `State<Model>`. Event handlers and tasks mutate it with `model.write()`, which re-renders readers. Tasks that must outlive the component that started them (backend listener, pairing) use `spawn_forever`.
- **Clock**: a separate `State<DateTime<Local>>` updated every second by a Freya task sleeping on `tokio::time` (`main` enters a small Tokio runtime for this).
- **Spotify**: `rebuild_backend` starts the primary (librespot) or reflection backend and a listener task forwarding its events (StateChanged, CoverLoaded, …) into the model. Covers are kept as encoded bytes keyed by URL.
- **UI scale**: `use_ui_zoom` sets Freya's per-window zoom from the physical window width (`DESIGN_WIDTH` 1280, capped by the theme's `max-scale`, 1.75 by default), so layout code uses plain design sizes.
- **Video**: frames take a zero-copy path when VA-API is present and Freya is on its OpenGL renderer — `vapostproc` exports packed-RGB DMA-BUFs (radeonsi offers only tiled modifiers, so the `drm-format` is read from its pad template) and `paint.rs` imports them with `eglCreateImage` on Freya's current EGL context, then has Skia borrow the GL texture. `main` therefore defaults `FREYA_RENDERER=opengl` (Freya defaults to Vulkan on Linux). Under X11 glutin puts Freya on GLX, not EGL (Steam's gaming mode runs the app on Gamescope's Xwayland), so `player_frame_kind` checks for a current EGL context when the first player starts. Otherwise frames are copied as RGBA. The appsink must advertise `GstVideoMeta` in its allocation query or vapostproc refuses DMA-BUF output. Gapless `about-to-finish` cuts are only used when muted or when a file loops onto itself: an unmuted cut between clips with different stream sets stalls playbin3.
- **Synced video**: `video/clock.rs` keeps a private GStreamer clock; a reflection calibrates it to the primary's from Snapcast-style `Time` round trips over irpc (median of the quickest quarter). The primary's players run on it and publish a `video::sync::Cue` (node id, clip, `pos0` = clock time of position 0) at each clip's first frame, with the next clip pre-picked. Followers set `start_time` NONE and choose `base_time` from the cue — seek-and-lock when joining, prepare-then-play at cuts — and nudge base time on drift. Clip starts are keyed on (restart count, segment); cuts between different files restart from NULL (gapless only for self-loops: codec swaps stall playbin3 on VA). `wait-for-reflections`: the primary prerolls its first clip and publishes a `pending` cue; reflections prepare it and send `Ready` reports (download progress included) until the primary — counting subscribers, plus paired-but-absent ones for a 10 s grace — schedules the start 500 ms ahead. Subscriptions are dropped as soon as their stream closes (`Sender::closed`), not only on a failed send. Each subscription's irpc sender is owned by one forwarding task (`service::forward`) fed by a local queue: a remote irpc `Sender::closed()` holds the sender's lock while pending, so sending on a clone from elsewhere deadlocks.
- **zbus**: `ashpd` must stay on its `async-io` feature. Its default `tokio` feature switches zbus to Tokio process-wide and Freya's own zbus threads panic.

### Visual Design

- Background: linear gradient `#0a1033 → #3b1d6e` top to bottom (Freya angle `0°`; its angles run opposite to CSS).
- Cards/panels: white at alpha 15 fill with alpha 31 borders (translucent white).
- Muted text: white at alpha 140.
- Typography: Uses `Adwaita Mono` for the clock if available.
- Components use Freya's `dark_theme()`.
