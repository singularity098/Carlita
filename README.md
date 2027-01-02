<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/branding/carlita-logo.svg">
    <img src="assets/branding/carlita-logo-light.svg" alt="Carlita" width="420">
  </picture>
</p>

# Carlita

A touch-first plugin chain host for a pedalboard: a Rust app built on the
[Carla](https://kx.studio/Applications:Carla) engine with a
[Slint](https://slint.dev) UI, made for a small Linux PC with a ~12"
touchscreen.

<p align="center">
  <img src="docs/images/start-screen.webp" alt="Carlita's start screen: the track bar with one track, the presets to load, and the Open chain and Options buttons" width="720">
</p>

* Several tracks of plugins playing at once (LV2, VST2, VST3, CLAP, LADSPA,
  Carla internals, and Windows plugins bridged with yabridge). Audio and MIDI
  flow from each plugin into the next, and parallel blocks split the signal
  into lanes (one can stay dry) and mix them back together.
* Each track picks its own hardware inputs (any of an interface's
  channels: one for mono, two for a stereo pair) and its own MIDI devices.
  While picking, each input lights up when it hears something, and each
  MIDI device when it sends something, and the options set how many inputs
  the interface has.
* Add, remove or replace (with Undo), drag to reorder, split and bypass
  plugins while audio keeps running. Replace swaps a plugin for another one
  picked in the browser, in the same place in the chain. Each track has its own volume and Mute, and **Flip**
  (next to Mute) turns every plugin on the track that's on off, and every
  bypassed one on, so one tap swaps between two plugins.
* The plugin browser searches by name and filters by favorites, format,
  category (instruments included) and Windows plugins (yabridge). **Best
  format** lists a plugin that comes in several formats once, in the format
  that comes first in the order set on the System page.
* Tracks are tabs in the top bar, which Carlita draws itself in place of the
  window manager's title bar. In fullscreen, it comes down when the mouse
  rests at the **top** edge (and goes when the mouse leaves it), or swipe
  down from the top edge.
* Swipe in from the **left** edge for the chain and from the **right** edge
  for options (Audio, Presets, MIDI learn, WiFi, Bluetooth, Display, Record,
  System), and up from the **bottom** edge for the on-screen piano (Display
  options set how far in a side swipe can start). With a mouse, resting the
  pointer at the very edge brings a tab or the sidebar in (in a window with a
  frame, just inside the resize border); a sidebar brought in that way goes
  again when the pointer leaves it, unless something in it was clicked. Each
  panel has a button that folds it away again. A switch beside each edge's
  tab, and beside the open panel or on the piano, says whether resting the
  mouse there opens it (on for the sides, off for the piano to start with).
* A preset can be starred to load at startup. Without one, the start screen
  (above) lists the presets: tap one to load it. Presets can be hidden from
  the list (Show hidden presets brings them back).
* The selected plugin's editor is shown inside Carlita's window, in the main
  area (editors that can resize fill it, and when an editor is resized by
  its own resize corner, a window that is not maximized or fullscreen
  grows or shrinks to fit it). Display options draw editors larger
  for touch (the plugin editor size), and a plugin with no editor of its own
  gets sliders and switches for its parameters.
* Old plugins whose editors are small and cannot be scaled can run on a
  **hidden display** (Display options, per plugin): the plugin runs on an Xvfb
  of its own, and Carlita shows a magnified copy of its editor and passes taps,
  clicks and the wheel on to it. This needs `Xvfb` (package `xvfb`).
* New and updated plugins are found at startup, in the background; unchanged
  ones are skipped. The System page can look again, or do a full rescan of
  every plugin from scratch. It also sets the plugin format order, and quits or
  restarts Carlita or the computer. The Audio page picks the driver, devices,
  input channels, sample rate (JACK and PipeWire set their own) and buffer
  size, and shows DSP load, latency and xruns (with a reset).
* A flat dark look and a choice of themes (Display options).
* Each plugin can run in its own process (Audio options → Isolate plugins,
  or per plugin), so a crashing plugin is swapped for a pass-through and the
  rest of the chain keeps playing.
* Under JACK/PipeWire, **One JACK client** (Audio options) runs the whole rig
  in one client, as a DAW does, which is steadier at small buffers (MIDI
  devices then reach every track). Each xrun is logged with what happened
  just before it in `~/.cache/carlita/xruns.log`.
* Stem recording (under JACK/PipeWire): at the foot of the chain sidebar,
  open or name a project (projects go in `~/Music/Carlita` unless you pick
  another folder in options → Record), then record, pause, resume and stop
  there or with the record button in the top bar. Each take is a `Take NN` folder holding one file per track (what
  the track plays, after its plugins), all starting at the same sample, and
  optionally each track's dry inputs for re-amping. Files are 32-bit float
  WAV (RF64 past 4 GB, so takes can run as long as the disk allows) or
  24-bit FLAC, about half the size.

The full requirements are in [docs/requirements.md](docs/requirements.md).
[docs/architecture.md](docs/architecture.md) describes the design and
the current state of each requirement.

## Download

No GitHub account needed:

- [Latest release](https://github.com/singularity098/carlita/releases/latest)
- [Development build](https://github.com/singularity098/carlita/releases/tag/dev): the newest code, less tested

Once a day Carlita looks whether there's a newer build and shows a notice that opens its release
page; turn that off, pick development builds or check at once with **Check Now** in About. It never downloads
or installs anything.

## Building

Ubuntu 24.04 / Debian:

```bash
sudo apt install carla carla-dev clang libclang-dev libasound2-dev libxkbcommon-dev libfontconfig-dev \
  pkg-config libjack-jackd2-dev
```

```bash
cargo run --release -- --windowed
```

`xvfb` is only needed at run time for the hidden display, and for the tests.

Carla's headers and library are found with `pkg-config` (`carla-standalone`).
The `jack` crate's build also needs `jack.pc` (from `libjack-jackd2-dev`, or
PipeWire's `pipewire-jack` dev package), even though libjack is loaded at run time.

Ubuntu's Carla (2.5.8) has no CLAP support and fails to scan some native
VST3 plugins. The AppImage and CI use Carla's main branch instead, built by
`packaging/build-carla.sh` (it needs the Carla build dependencies listed in
the CI workflow). To build against it:

```bash
prefix="$(packaging/build-carla.sh)"
export CARLA_INCLUDE_DIR="$prefix/include/carla" CARLA_LIB_DIR="$prefix/lib/carla"
```

### AppImage

```bash
packaging/appimage/build-appimage.sh
```

It writes `dist/Carlita-<version>-linux-x86_64.AppImage`. CI builds the
AppImage on every push and pull request (download it from the run's
`Carlita-<version>-linux-x86_64` artifact), publishes each passing build of
main to the `dev` pre-release, and makes a release for `v*` tags.

This bundles Carla (engine, plugin bridges and the scanner) next to
Carlita: a pinned commit of Carla's main branch, built by
`packaging/build-carla.sh` with the patches in
`packaging/appimage/carla-patches` (UI scale for VST2, VST3 and bridged
editors, and VST3 editor resizing). `CARLA_PREFIX=/usr` bundles an
installed Carla instead. When PipeWire is running, the AppImage uses PipeWire's JACK
library, so Carlita talks to PipeWire directly and no `jackd` is needed.

### Tests

```bash
jackd --no-realtime -d dummy -r 48000 -p 256 &
```

```bash
xvfb-run -a -s "-screen 0 1280x800x24" cargo test --workspace
```

The engine test runs the real Carla engine against JACK. The editor-embedding
test creates X11 windows and checks that an editor is moved into the main
window, cut down to the part an overlay leaves uncovered (with a snapshot),
hidden, shown and handed back, and that clicks on the edge strips, F11 and the
keyboard focus reach the main window while an editor is shown.
Further embedding tests cover editors that keep their own shape or size and
Windows (Wine) editors being told where they are on screen after a move. The
mirror test starts an Xvfb, copies a window on it and plays clicks on it, as
the hidden display does.
These tests skip themselves when JACK, X or Xvfb is not available, unless
`CARLITA_REQUIRE_ENGINE=1` is set (CI sets it). They need `jackd2` and `xvfb`
installed.

## Running

| Option | Effect |
| --- | --- |
| `--windowed` / `--fullscreen` | Override the saved window mode (F11 toggles it; Display options can make fullscreen a maximized window instead of the window manager's fullscreen) |
| `--kiosk` | Same as `--fullscreen`; used by the boot-to-app setup in `packaging/kiosk/` |
| `--no-preset` | Do not load the default preset at startup (the start screen lists the presets instead) |
| `--version` / `--help` | Print the version, or the options and environment variables |
| `CARLITA_HOME=dir` | Keep settings, presets, the plugin cache and recording projects below `dir` (in `config/`, `data/`, `cache/` and `projects/`) |
| `CARLA_LIB_DIR=dir` | The folder with `libcarla_standalone2` and Carla's bridges, when it is not found on its own |
| `CARLITA_WAYLAND=1` | Open as a native Wayland window instead of through XWayland (plugin editors then open in windows of their own) |
| `SLINT_BACKEND=winit-software` | Software rendering on machines without OpenGL |
| `SLINT_BACKEND=winit-femtovg` | The lighter femtovg GPU renderer instead of the default Skia over OpenGL (rougher edges on curves) |

Files are stored in `~/.config/carlita/settings.json`,
`~/.local/share/carlita/presets/*.json` and `~/.cache/carlita/plugins.json`
(next to `scan.log`, which says what the last plugin scan that had anything
to do found, and why plugins failed). Settings or a plugin list that cannot
be read are kept as `<name>.unreadable` before a new file takes their place.
Recording projects go in
`~/Music/Carlita` (the XDG music folder) unless another folder is picked in
options → Record.

Carlita opens its window through X11 (XWayland on a Wayland desktop), since
plugin editors are X11 windows and are shown inside it by reparenting.

## Layout

| Crate | Purpose |
| --- | --- |
| `crates/carla-sys` | bindgen bindings to `libcarla_standalone2` |
| `crates/carlita-core` | Rig model (tracks, chains, parallel blocks, routing), presets, settings, plugin catalog and scanner, MIDI learn. Contains no FFI and has full unit tests. |
| `crates/carlita-engine` | Engine thread that owns the Carla host: commands in, events and meters out. Also starts the hidden displays (Xvfb) |
| `crates/carlita-x11` | Finds plugin editor windows and shows them inside the main window (reparenting), and mirrors editors on hidden displays |
| `crates/carlita-system` | NetworkManager, BlueZ and logind over D-Bus |
| `crates/carlita` | The Slint app (`ui/*.slint`) and the glue between all of the above |

## License

Carlita's own code is under the [MIT license](LICENSE). The app as a whole is
under the GPL 3 ([licenses/GPL-3.0.txt](licenses/GPL-3.0.txt)): it is built on
Carla, which is GPL-2.0-or-later, and Slint is used under its GPL-3.0 option.
The `carla-sys` crate, the bindings to Carla, stays GPL-2.0-or-later.

The Jost font in `assets/fonts/` is under the SIL Open Font License
(`assets/fonts/OFL.txt`). The look and themes come from
[Xythos](https://github.com/singularity098/xythos).

<p align="center">
  <sub>Carlita is free software by</sub><br><br>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/lunar-magma/lunar-magma-dark.svg">
    <img src="assets/lunar-magma/lunar-magma-light.svg" alt="Lunar Magma" width="200">
  </picture>
</p>
