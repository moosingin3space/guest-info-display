# Guest Info Display

A sleek, modern Linux desktop dashboard designed for guest rooms, home offices, or common areas. Built with Rust and the [Freya](https://freyaui.dev/) framework (Skia + winit), it provides essential information and media control to visitors at a glance.

![Screenshot of Guest Info Display](data/xyz.mooshq.GuestInfoDisplay.svg) *(Note: Placeholder icon)*

## Features

- **Dynamic Clock & Date**: A prominent, real-time display of the current time and date.
- **WiFi Guest Access**: Generates a scan-to-connect QR code for your guest WiFi. Credentials can be updated via the built-in settings and are persisted in a local database.
- **Spotify Connect Dashboard**: Acts as a Spotify Connect target ("Guest Info Display"). Shows "Now Playing" metadata, live cover art fetching, and the upcoming track queue.
- **Glassmorphism UI**: A beautiful, translucent interface with deep gradients, optimized for high-resolution displays and kiosks.
- **Configurable Layouts**: The whole screen is described by a KDL file you can edit in any text editor. Reloads live, and mirrors to paired displays.
- **Video Playlists**: Loop a clip or a whole playlist anywhere in a layout, muted or with sound, hardware-decoded so 4K plays smoothly on an integrated GPU.
- **Offline-First Packaging**: Distributed as a Flatpak for cross-distro compatibility and security.

## Installation

### Flatpak (Recommended)

The preferred way to install Guest Info Display is via Flatpak. This bundles all necessary system libraries and provides a secure sandbox.

Builds are published to a Flatpak repository at
<https://moosingin3space.github.io/guest-info-display/>:

```bash
# Latest release
flatpak install --user https://moosingin3space.github.io/guest-info-display/xyz.mooshq.GuestInfoDisplay.flatpakref
# Latest build of main, installable alongside the release
flatpak install --user https://moosingin3space.github.io/guest-info-display/xyz.mooshq.GuestInfoDisplay.Devel.flatpakref
```

To build and install the Flatpak locally:

1. Ensure you have `flatpak` and `flatpak-builder` installed.
2. Run the build script:
   ```bash
   ./scripts/make-flatpak.sh
   ```

The build script generates the temporary Cargo source manifest from
`Cargo.lock` before invoking Flatpak Builder. It uses `uv` when available,
or the `flatpak-cargo-generator` command from `org.flatpak.Builder`.

### Building from Source

A plain `cargo build` works wherever the linker can find `libstdc++`, EGL/GL,
Wayland, fontconfig and GStreamer development libraries.

```bash
# Install dependencies (Example for Fedora/RHEL)
sudo dnf install libstdc++-devel mesa-libEGL-devel wayland-devel fontconfig-devel \
    gstreamer1-devel gstreamer1-plugins-base-devel

# Run the application
cargo run
```

Otherwise use the `Justfile`, which runs the same commands inside the Flatpak
SDK — `just build`, `just test`, `just run`. Run `just` on its own to list the
rest.

## Configuration

- **WiFi**: Click the **Settings (Gear)** icon in the bottom right of the WiFi sidebar to configure your network credentials.
- **Spotify**: The application appears as "Guest Info Display" in your Spotify app's device list. It uses a persistent device ID to maintain its identity across restarts.

Settings are persisted in a local SQLite database at `~/.local/share/xyz.mooshq.GuestInfoDisplay/guest-info-display.db`.

## Layouts

Everything on screen — the widgets, where they sit, the colours, the fonts —
comes from a single KDL document. There is no second code path: the built-in
look is itself a layout file, parsed through the same parser as yours.

### Getting one onto the display

Open **Settings → Layout**. `Copy default to config` writes the built-in layout
out as a starting point; `Import folder…` opens a chooser so you can point at a
folder on a USB stick without ever learning where the config directory is.

Put the `.kdl` and the images and videos it references in one folder and pick
that folder. The app reads the document first and copies in only the files it
actually names, keeping any subdirectories — so a folder with a hundred holiday
photos and a layout that uses two of them costs you two files, not a hundred. Exactly
one `.kdl` per folder: with none there is nothing to import, and with several
the import is refused rather than guessing which party you meant.

The file itself lives at `~/.config/xyz.mooshq.GuestInfoDisplay/layout.kdl`.
Under Flatpak that becomes
`~/.var/app/xyz.mooshq.GuestInfoDisplay/config/xyz.mooshq.GuestInfoDisplay/layout.kdl`
— the app id really does appear twice, once for the sandbox's config root and
once for our directory inside it. Edits are picked up within a couple of
seconds, with no restart.

**A broken file cannot break a running display.** A document that fails to
parse leaves whatever is on screen exactly where it is and reports the problem
in Settings with a line number. Smaller mistakes are narrower still: an unknown
widget or property skips that one node and renders everything around it.

Worked examples live in [`assets/examples/`](assets/examples/) — a photo-led
wedding screen, a quiet guest-room panel, an artwork-forward music screen, a
Halloween screen built around a looping video playlist, and a New Year's Eve
countdown.

### The shape of a document

```kdl
theme {
    background {
        gradient to="bottom" {
            stop "#0a1033" 0
            stop "#3b1d6e" 100
        }
    }
    text       "#ffffff"
    muted-text "#ffffff8c"
}

root {
    row width="fill" padding="20 32" main-align="space-between" {
        date font-size=24
        clock font-size=30 weight="bold" mono=#true
    }

    card flex=1 padding=24 {
        now-playing cover-size=220
    }
}
```

Both blocks are optional. A document with only a `theme` re-colours the
built-in arrangement, which is the cheapest useful edit there is.

### Widgets

| Node | Arguments and properties |
| --- | --- |
| `column` `row` `card` | Containers. `card` draws the translucent surface; `column` and `card` take `direction="row"` to flip. |
| `spacer` | Eats the leftover space. Usually `flex=1`. |
| `clock` | `format` (strftime, default `%H:%M:%S`) |
| `date` | `format` (default `%A, %B %-d`) |
| `countdown` | The moment to count to as the first argument, `"2027-01-01 00:00"` (a date alone means midnight); `heading`, `done` (what to show once it arrives, default `"0"`). See [Countdowns](#countdowns). |
| `now-playing` | `heading`, `cover-size` (220), `show-artist` |
| `up-next` | `heading`, `count` (5) |
| `now-playing-strip` | A compact track line — small cover, title, artist and the next track. `direction="row"` (default) or `"column"`, `cover-size` (64), `show-next` (`#true`), `next-label` (`"Up next"`). Made for a strip above or below a `video`, or under the Wi-Fi code. |
| `cover-art` | `size` — the artwork alone, with no text |
| `wifi-qr` | `heading` (`""` for none), `size` (220) |
| `qr` | The text to encode — usually a URL — as the first argument; `heading`, `caption` (small text under the code), `size` (220) |
| `text` | The string to show, as the first argument |
| `image` | Path as the first argument, `fit="cover"` or `"contain"` |
| `video` | Paths as arguments and/or `item` children; `fit`, `muted` (`#true`), `loop` (`#true`), `shuffle` (`#false`), `wait-for-reflections` (`#false`), `switch-every` (seconds; cut to the next clip after that long and resume each where it left off) |
| `role-label` | This device's role and short id |
| `settings-button` | `size` (24) |

### Styling

Every widget accepts `width`, `height` (a number, `"fill"` or `"auto"`),
`flex`, `padding` (one number, or a string of 1, 2 or 4), `spacing`,
`main-align` and `cross-align` (`start` `center` `end` `space-between`
`space-around`).

Anything that draws text also takes `font-size`, `weight` (`normal` `semibold`
`bold`), `color`, `align` (`start` `center` `end`) and `mono`.

`theme` takes `background` (a colour, or a `gradient` with `to=` and `stop`
entries), `surface`, `surface-border`, `placeholder`, `text`, `muted-text`,
`font-family` and `mono-font-family`. Font families have to be installed in the
runtime already; an unavailable one falls back silently.

Everything scales up with the width of the screen, but only so far: past about
2240 pixels it stops, so a 4K monitor on a desk isn't filled with giant text.
For a 4K TV across the room, put `max-scale 3` in `theme` (the default is 1.75)
and it fills the screen just as it would at 1080p.

`ghosts` sends a ghost drifting across the background now and then, behind
everything else (an opaque `video` or image hides it as it passes). `every`
is the average number of seconds between them (30), and each gap is random,
from half to one and a half times that; `opacity` (0.3) and `color` set how
they look. Each screen picks its own moments.

`fireworks` sends rockets up behind everything else, to burst across the
background. On its own it never stops; with `at` it waits, then goes off as a
show:

```kdl
theme {
    fireworks "#ffd76a" "#ffffff" at="2027-01-01 00:00" lasts=600
}
```

The first shells burst on the stroke of `at`, rockets come thick for twenty
seconds, and the show goes on for `lasts` seconds (300). `every` is the average
number of seconds between rockets (2), `opacity` (1) dims them behind text, and
any colours given as arguments replace the built-in mix. An opaque `video` or
image hides them. To rehearse, set `at` to a minute from now and save: the file
reloads on its own.

### Showing things conditionally

Any node takes `when=`, and renders only in that state: `playing`, `idle`,
`connected`, `disconnected`, `wifi-configured`, `wifi-unconfigured`, or
`always`. One document can therefore be a photo frame while the music is off
and a player while it is on.

### Countdowns

```kdl
countdown "2027-01-01 00:00" heading="2027 begins in" done="Happy\nNew Year!" font-size=160 mono=#true
```

A `countdown` shows only the units still in play — `1d 05:03:09`, `5:03:09`,
`3:09`, then bare seconds through the last minute — and swaps itself for `done`
on the stroke. `font-size` and the other text properties style the digits and
`done`; `mono=#true` keeps the digits from shifting as they change. Break a long
`done` where you want it with `\n`, as here.

The time is each device's own local time, so screens agree as closely as their
system clocks do: leave network time on.

A countdown keeps the screen from blanking for its last six hours and ten
minutes after, even with no music playing, and timed `fireworks` do while they
go off.

### Images

`image` takes a path relative to the layout file, which must stay inside the
config directory — `..` and absolute paths are refused. Subdirectories are fine:
`image "photos/ana.jpg"` imports and renders as written.

An image that is not there renders a placeholder naming the file rather than
failing the document, and Settings lists it with a **Locate…** button that opens
a chooser and files your pick under the name the layout expects. That is the way
to fix one image later without re-importing the whole folder.

### Videos

```kdl
video flex=1 fit="cover" shuffle=#true {
    item "clips/graveyard.mp4"
    item "clips/bats.mkv"
    item "clips/fog.webm"
}
```

A `video` plays its files back to back. Give it paths as arguments
(`video "ghosts.mp4"`), as `item` children, or both — arguments play first. By
default it loops the whole list forever; `loop=#false` stops on the last frame
instead, and `shuffle=#true` picks a fresh random order on every pass, never
opening a pass on the clip that just ended.

Paths follow the same rules as images, and missing files get the same
**Locate…** treatment. A missing clip is skipped rather than stopping the
playlist, so one forgotten file costs you that clip, not the screen — and once
you locate it, it joins the rotation without restarting what is playing. A file
that will not decode is skipped the same way.

**Sound.** Videos are muted by default — the music is the party's soundtrack.
`muted=#false` plays the clip's audio as its own stream, labelled *Guest Info
Display* in your system mixer (`pavucontrol`, GNOME Settings, `wpctl`), so you
balance it against Spotify there rather than in the app. Like the music, a
video's sound plays from the primary only: reflections always show it silent.
Muted clips skip decoding their audio entirely.

**Hardware decoding.** On a machine with working VA-API — AMD and Intel GPUs,
including integrated ones — frames are decoded and converted on the GPU and
handed straight to the renderer without passing through the CPU, which is what
makes 4K smooth on modest hardware. Anything else falls back to copying every
frame through the CPU, which always works but costs many times the CPU — keep
clips small on such machines. To use the zero-copy path the app runs Freya's
OpenGL renderer; set `FREYA_RENDERER=vulkan` to opt out.

A playing video keeps the screen from blanking, the same as playing music. A
`video` hidden by `when=` stops, and starts its playlist over when it comes
back.

### Multiple displays

A **primary** owns the layout. Pair a **reflection** to it and the document is
pushed across, with its images and videos, and re-pushed on every edit — so
re-theming a party means editing one file on one machine.

A reflection ignores its own `layout.kdl` entirely, and remembers the last one
it was sent, so a display that reboots before its primary is up still comes
back in the party's colours instead of flashing the built-in default.

Videos travel separately from the rest, because they are big. The primary
fingerprints each clip where it sits — no copy — and serves it only to its
paired reflections; each reflection downloads the clips it is missing, keeps
them in its own data directory, and deletes any the current layout no longer
uses. It fetches the clip the primary is playing first, then the one it will
play next, then the rest — and if the primary moves on mid-download, it pauses
that download for the clip now needed and resumes it afterwards. Until a clip
arrives the screen shows how far along it is. An interrupted download resumes
where it stopped, and a clip shared by two layouts is fetched once. A reflection's video starts as soon as its first
clip arrives, and the rest join the rotation as they land without interrupting
the clip on screen.

**Playback is synchronised.** Every screen tracks the primary's clock over the
same connection that carries the layout, and the primary — which runs the
playlist, shuffle included — announces each clip and the instant it started.
Reflections play the same clip on the same frame, queue the clip the primary
picked next, and nudge themselves back if they drift. A reflection that joins
mid-clip locks straight on. One still waiting for a clip the primary is
playing keeps showing what it has, and locks on at the next clip it can follow.
The screens agree to within one refresh of the displays themselves; what a TV
adds afterwards — its own processing delay — is beyond the app's reach, so set
matching picture modes ("Game" mode usually minimises the delay) on TVs that
can be seen together.

**Starting together.** Give a `video` `wait-for-reflections=#true` and the
primary holds its first clip on the first frame — captioned "Waiting for 1
screen… 40%" — until every connected reflection has that clip downloaded and
loaded, then starts them all on the same instant. It waits as long as that
takes, but never for a screen that has disconnected, and only for the very
first start: the rest of the playlist keeps downloading while it plays. At a
cold start it also gives paired reflections that have not connected yet ten
seconds to arrive.

**A few minutes of each.** With `switch-every=240`, a `video` cuts to the next
clip every four minutes instead of playing each to its end, and picks each clip
up where it was left the next time it comes round, from a few seconds earlier
so the thread is easy to pick back up. With `shuffle=#true` that channel-surfs
a playlist of films, so everyone at the party catches some of each. A clip seen
to its end, or left with under half a minute to go, starts over next time.
Positions are kept in memory, so they reset when the app restarts.
Reflections follow each cut like any other.

The Wi-Fi network mirrors too: a reflection's QR code offers the primary's
network, and its settings say so instead of showing Wi-Fi fields. What does
*not* mirror is anything local to a device: each screen shows its own clock and
its own role label.

> Primary and reflection negotiate a protocol version on connect. Upgrade both
> ends together; a reflection on an older build will report "Primary
> unavailable" rather than mis-render.

## Tech Stack

- **[Rust](https://www.rust-lang.org/)**: Core application logic.
- **[Freya](https://freyaui.dev/)**: GPU-accelerated UI rendering, on Skia and winit.
- **[KDL](https://kdl.dev/)**: The layout document format.
- **[GStreamer](https://gstreamer.freedesktop.org/)**: Video playback, hardware-decoded through VA-API.
- **[iroh](https://www.iroh.computer/)**: Peer-to-peer mirroring between displays.
- **[librespot](https://github.com/librespot-org/librespot)**: Spotify Connect integration.
- **[SQLite](https://sqlite.org/)**: Local data persistence.
- **[Flatpak](https://flatpak.org/)**: Distribution and sandboxing.

## Releasing

Every push to `main` publishes `xyz.mooshq.GuestInfoDisplay.Devel`. To publish a release:

1. Set `version` in `Cargo.toml` and add a matching `<release>` to
   `data/xyz.mooshq.GuestInfoDisplay.metainfo.xml`.
2. Tag the commit `vX.Y.Z` and push the tag. CI refuses a tag that doesn't match both,
   attaches the bundle to a GitHub Release, and publishes it to the stable branch.

One-time repository setup:

1. `just repo-key`, then store the key with the `gh secret set` command it prints.
2. In **Settings → Pages**, set the source to **GitHub Actions**.
3. In **Settings → Environments → github-pages**, allow deployments from tags matching `v*`
   as well as `main`.

## License

Dual MIT/Apache-2.0.
