# Architecture

```
            ┌──────────── UI thread (Slint event loop) ────────────┐
 touch ───► │ ui/*.slint ◄──► app.rs (App state, 16 ms poll timer) │
            └───▲───────────────▲──────────────▲────────────▲──────┘
      commands/ │ events   area/│events   D-Bus│      MIDI  │ scan results
    ┌───────────┴──┐  ┌─────────┴───┐  ┌───────┴──────┐ ┌───┴────┐ ┌──────────┐
    │ engine thread│  │ x11 editor  │  │ system worker│ │ midir  │ │ scanner  │
    │ Carla host   │  │ embedding   │  │ NM/BlueZ/    │ │ (learn)│ │ carla-   │
    │ (patchbay)   │  │ (reparent)  │  │ logind       │ │        │ │ discovery│
    └──────┬───────┘  └─────────────┘  └──────────────┘ └────────┘ └──────────┘
           │ Carla owns the realtime audio thread and plugin bridge processes
```

* **The UI never blocks on audio work.** Every Carla call happens on the engine
  thread (`carlita-engine`). The UI sends `Command`s and polls `Event`s.
  Loading a preset adds one plugin per engine tick, so the UI keeps
  updating while it loads.
* **Tracks and parallel blocks.** The rig (`carlita-core::rig`) holds
  several tracks that play at once. Each track is a chain of blocks; a block
  is a plugin or a *parallel* block whose lanes each hold a serial chain of
  plugins (an empty lane is a dry path). Parallel blocks hold plain plugins
  only, which keeps the list readable on a touchscreen.

  ```
  in 1+2 ──► comp ─► ┌ A: amp ─► cab ┐ ─► reverb ─► [Guitar bus] ─┬─► output
                     └ B: (dry) ─────┘                           │
  in 5 ────► eq ─────────────────────────────────► [Vocals bus] ─┘
  KeyStep ─► synth ──────────────────────────────► [Keys bus] ───┘
  ```
* **Track inputs.** Each track picks any of the hardware input channels
  (one plays on both sides of a stereo plugin, two make a stereo pair) and
  any MIDI devices, or all of them (the default, which also takes devices
  plugged in later). Devices are stored by their port name ("client:port").
  Old presets' "stereo", "left", "right" and "none" read as inputs 1+2, 1,
  2 and none.
  The options set how many inputs the interface really has (*Input
  channels*, "All" by default), so tracks are not offered every port the
  audio system reports. While a track's input page is open, the engine
  meters each offered input on its own (`Command::ProbeInputs`) and the
  page lights the inputs that hear something, so playing shows where an
  instrument comes in. Under JACK, the inputs are metered by Carlita's own
  JACK client, `Carlita.meters` (`jack_side.rs`), with an input port per
  hardware input, hanging off the hardware; a track's input level is the
  level of the inputs it takes. With other drivers, the probe buses
  `Carlita.probe-<n>` (two inputs each) and a bus per track do it.
  The MIDI devices light up the same way while they send something (notes,
  controls; not clock or active sensing). Carlita listens to every ALSA
  sequencer port itself while the page is open (`src/midi_in.rs`, the
  client "Carlita MIDI activity"), and matches a port to a track's JACK
  device by the port's name, which PipeWire and a2j name the JACK port
  after (`midi_port_matches` in `src/app.rs`).
* **Wiring.** Under JACK (and PipeWire), Carla runs in *multiple clients*
  mode by default: every plugin and bus is a JACK client of its own, named
  `Carlita.<slot> <plugin>` (`Carlita.track-<id>`, `Carlita.out` for
  buses), and the rig is wired in the JACK graph, from the hardware ports
  straight to each track's first plugins. Each track can take its own MIDI
  devices. But every client is a thread the audio server wakes in turn each
  cycle, and each wake-up can come late, so at small buffers this is less
  steady than one client running the whole rig, as a DAW does.
  With *One JACK client* (Audio options, `single_client`), Carla runs in
  *patchbay* mode as a single JACK client, `Carlita`, and the rig is wired
  in its internal graph, as with other drivers. Carla's own client has two
  audio inputs; the patched Carla (`jack-patchbay-ports.patch`) takes the
  number of inputs and outputs from `CARLA_JACK_PATCHBAY_INS` / `_OUTS`, and
  Carlita asks for one input per hardware input and 2 + 2 × 16 outputs: the
  rig's two, and two per track for the stem recorder (the first 16 tracks
  can be recorded). `Carlita.meters` wires that client to the hardware, the
  MIDI devices (merged into Carla's one MIDI input, so every track hears
  every device) and the recorder, by port name. With a Carla without the
  patch, tracks can only take the first two inputs (logged).
  With other drivers (ALSA), Carla runs in *patchbay* mode and the rig is
  wired in its internal graph, whose inputs are the device's channels; MIDI
  devices are merged there.
  Either way, the UI sends the rig's layout (`Command::SetLayout`) and
  `rig::route` turns it into links between nodes. The engine resolves each
  node to ports and changes only the connections that differ, making new
  ones before removing old ones, so adding, moving and bypassing plugins
  happen while audio keeps running. In the JACK graph it only touches
  connections into its own clients and from its output bus to the output
  device; connections other programs make (say, recording Carlita's
  output) are left alone. A plugin without audio outputs (a tuner) passes audio
  on, and a plugin without MIDI outputs passes MIDI on, as in a rack.
* **Buses.** The engine adds Carla's internal `audiogain_s` as an output bus
  and two buses per track: one at its end, which carries the track volume
  (the gain parameter), mute (the bus is disconnected from the output) and
  the track's level, and, without JACK, one that only meters the inputs the
  track takes.
  The output bus feeds the first two hardware outputs.
* **Two graphs.** Carla reports either its internal graph or the JACK graph
  through the same callbacks. The engine puts a marker into the callback
  queue before a refresh, so every callback is filed under the right graph;
  under JACK it switches to the JACK graph once, at start. Plugin clients
  are matched to plugins by name: the plugin ids in JACK's metadata go stale
  when a plugin before them is removed.
* **Bypass.** Plugins that can mix dry and wet are set fully dry, so audio
  passes straight through. Plugins that cannot (synths, mono→stereo) are
  deactivated and routed around.
* **Crash isolation.** With *Isolate plugins* on, every plugin runs in a
  Carla bridge process. That costs time every cycle (each buffer goes to the
  bridge and back), so it is off by default, and a plugin can be set to run
  in its own process or in Carlita's whatever the setting says (Audio
  options, *Selected plugin runs in*; kept per plugin in the plugin
  catalog, like the hidden display). When a bridge crashes or hangs, the slot is
  replaced in place by a unity-gain pass-through (`audiogain_s`), which is
  wired where the plugin was, so the rest of the rig keeps sounding. The slot shows
  "Crashed – tap to reload", and reloading restores its last known state.
  Plugins that fail to load get the same placeholder.
* **Losing the audio server.** When the JACK server goes away, the engine
  keeps every plugin's state and closes its JACK clients at once, before
  anything opens a new one: libjack would otherwise end the whole process.
  The chain stays on screen ("Not running"). Once the app has closed the
  recorder's client too (a take is saved as far as it got), it has the engine
  look for a server every second, without starting one, and starts again on
  it by itself. `tests/jack_gone.rs` does this to a server of its own.
* **More inputs than at the start.** As one JACK client, Carla gets its
  inputs when it starts. When the input device has more later (it was plugged
  in after Carlita started), the app restarts the engine, after the take if
  one is being recorded. With a client per plugin nothing has to restart.
* **Xrun log.** The engine notes each command it gets, and the UI notes
  what the user does that the engine does not see (sidebars sliding,
  options pages), in `Command::Note`. When the xrun count goes up, a line
  goes into `xruns.log` in the cache folder (`~/.cache/carlita`) with the
  time, the DSP load, how the engine runs and what happened in the three
  seconds before. Each engine start writes the kernel and its real-time
  options, the CPU governor, the real-time limits and, a few seconds in,
  which of Carlita's threads run at real-time priority (`xrun_log.rs`).
* **Presets** are JSON files that contain the whole rig, each plugin's
  Carla state (`.carxs` XML from `carla_save_plugin_state`), per-plugin
  and MIDI-learn mappings, and which plugin was shown (`selected`, plus
  `track_selections` for the other tracks), which is shown again on load.
  File writes are atomic. Version 1 presets (a single chain) load as a
  one-track rig.
* **Scanning** runs `carla-discovery-native` once per binary, in a separate
  process with a timeout. The results are cached in `plugins.json`, with a
  stamp per file or bundle (a hash of its files' paths, sizes and
  modification times, following yabridge's links to the Windows plugins).
  A quick scan probes only what has a new stamp, and drops what is gone;
  files that failed are not tried again until they change. LV2 is one probe
  for all bundles, so a change to one scans all of LV2 again. The quick scan
  runs at every start, once the startup preset has loaded, and leaves the
  cache and `scan.log` alone when nothing has changed. A full rescan (System
  page) probes everything.
  yabridge's `~/.vst/yabridge` and `~/.vst3/yabridge` folders are part of the
  standard search paths, and plugins found there are marked "yabridge".
  As in Carla's own scanner, the probe only reads each plugin's description
  (`CARLA_DISCOVERY_NO_PROCESSING_CHECKS`) rather than running it. yabridge
  plugins get six times the timeout, since each one starts Wine, and a probe
  that times out is killed with everything it started. Each scan that
  changes anything writes `scan.log` next to `plugins.json`: the folders
  searched, how many plugins each held, and every probe's result with the
  error output of failures (where yabridge and Wine report). In the AppImage, Carlita gives the
  programs it starts the desktop's own `LD_LIBRARY_PATH` back, so Wine does
  not load the AppImage's bundled libraries.
* **Audio I/O.** Under JACK or PipeWire, the "input device" is the JACK
  client whose outputs are the input channels tracks pick from, and the
  "output device" the client the output bus feeds. The monitor ports
  PipeWire adds to a device's playback side are left out of the inputs,
  unless the device has nothing else. The default is the
  physical `system` ports. The MIDI devices tracks pick from are the ports
  of `system`, PipeWire's `Midi-Bridge` and a2jmidid's `a2j`. Under
  ALSA, sample rate and buffer size are passed to the driver. A plain JACK
  server sets both. Under PipeWire, Carlita takes the rate the graph runs at
  (read by `Carlita.meters`, which is wired to the interface before Carla
  starts) and never asks for another, which could make PipeWire switch the
  interface; the buffer size is requested (not forced, so other apps such as
  a DAW can share the interface) with `PIPEWIRE_LATENCY` for Carla's own
  client. When the server runs another size (`node.force-quantum`, a plain
  JACK server), the Audio page shows that size instead of offering one.

## Status against the requirements

| Requirement | Status |
| --- | --- |
| Serial chain, audio + MIDI passed down the chain | Done (Carla patchbay mode, wired by the engine) |
| Parallel branches | Done: parallel blocks with any number of lanes, empty lanes are dry. Lanes are summed; Carla does not compensate latency between lanes, so lanes with different PDC drift apart by that delay. |
| Several chains at once (tracks) | Done: each track takes any hardware inputs (up to 64) and any MIDI devices (under JACK/PipeWire; with ALSA every track gets all MIDI), and has volume, mute and meters. |
| JACK / PipeWire, device, sample rate, buffer size | Done. PipeWire goes through pipewire-jack. |
| One-tap bypass | Done |
| Add / remove / reorder while running | Done, covered by the engine test |
| Plugin scan, remembered list | Done |
| yabridge plugins | Done (they appear as native plugins; the browser's *Windows* chip lists only them). Their editors are looked for for 120 s instead of 30 s: under Wine a large editor can take well over 15 s to open, and Carla shows its window only once the plugin is done. |
| Named presets, default preset at startup | Done. The default is optional: without one, the empty main area lists the presets at launch, one tap to load one. A preset can be hidden (`hidden_presets` in the settings); hidden presets are left out of both lists unless *Show hidden presets* is on (off at each start). |
| Crash/hang isolation | Done with bridges. The crash is detected from Carla's error callbacks. |
| Level meters, DSP load, per-plugin PDC | Done. The meters read the input and output buses, and each track's bus, once per display frame (`Command::SetMeterInterval`); the bars jump up and fall back smoothly between reports (`src/meters.rs`). The DSP load and latency texts change at most four times a second, since any property change redraws the whole window on the GPU renderers. Total latency uses the longest path. |
| MIDI learn for bypass | Done: toggle or momentary, CC, note or program change, saved per preset |
| Top bar: track tabs with levels, app-drawn window controls (no WM decorations), docked when windowed, swipe-down from the top edge in fullscreen | Done. Moving and resizing go through winit's `drag_window` / `drag_resize_window`, so the window manager still snaps the window. |
| Left sidebar: edge swipe, hover tab, list, drag reorder (into and out of lanes), swipe/long-press remove with undo, browser with search/format/category/favorites/Windows-only/best-format, bypass, close gestures, 48 px+ targets | Done. The left and right strips are 16 px wide for touch (Display options: *Edge swipe area*, 8 to 32 px), since a finger swiping in from the bezel is often first seen some way in; the mouse still brings a tab or sidebar in only within 6 px of the edge (`hover-width` in `ui/main.slint`). A sidebar opens once the finger has come 80 px in (or a third of the panel, if less), or on a quick flick (24 px in under 300 ms). Carla's "Synth" category is shown as *Instrument*, and takes every plugin that says it is a synth. *Best format* lists a plugin that comes in several formats (the same name, letters and digits only) once, in the first format of the order set on the System page (`settings.browser`); a native build comes before a Windows one of the same format. Adding a plugin folds the chain away and shows the new plugin. |
| Right sidebar: audio, presets, WiFi (NetworkManager), Bluetooth (BlueZ), display, record, on-screen keyboard toggle; a System page with Rescan plugins, Full rescan, Quit Carlita, Restart Carlita, Restart computer and Shut down computer (icon and text buttons; all but the rescans ask first) | Done. WiFi and Bluetooth are untested on real hardware. |
| Hover tips | Done (`ui/tooltip.slint`): a control holds a `Tip` bound to its TouchArea; the window draws the one tip (`TooltipLayer`) after 600 ms. A press hides it until the mouse leaves the control (so a control that goes away when clicked leaves no tip behind), and touch never shows one. Nothing draws over a plugin editor, so a tip that reaches over one (a tab's, under the track bar) cuts the editor back from the side that keeps the most of it, with its snapshot under the tip. |
| On-screen text keyboard (WiFi passwords, names) | Done. A hardware keyboard types into the same prompt (Return accepts, Escape cancels). |
| Virtual piano → plugins | Done. Notes go to the selected plugin if it takes MIDI, otherwise to the first plugin that does. Sliding across the keys plays each key passed over. Opens from a strip on the bottom edge (hover tab), folds away with its own button. Single touch only. |
| Fullscreen default, windowed, F11, size remembered | Done. Real fullscreen needs a window manager (kiosk setup uses matchbox). Display options can make fullscreen a maximized window instead (`fullscreen_maximized`): the window has no title bar, so with the desktop panel hidden it covers the screen without the window manager's fullscreen. The window's size, place and maximized state are saved as soon as they change (checked twice a second), not only at exit: by then the window is off screen, and a window manager takes the maximized state off a window it no longer shows. At start, the place and maximizing are asked for again once the window is on screen (`App::restore_window`), since a window manager ignores maximizing a window not yet shown. |
| Editor shown in the main area, native resize | Done: editors are reparented into the main window, at their own size; resizable editors fill the area. Scaling was dropped. Sidebars and the track bar cut the editor down instead of hiding it, with a snapshot under them; the snapshot is dropped as soon as the editor changes size, and the editor's windows get Carlita's grey as background while it does, so no old picture shows behind it. See [editor-embedding.md](editor-embedding.md). |
| Old editors that cannot scale | Done: *Hidden display* (Display options, for the selected plugin; remembered per plugin in `plugins.json`, whatever the preset). The engine starts an Xvfb for the plugin and adds it in a bridge whose `carla-bridge-native` is a script setting `DISPLAY` (`carlita-engine/src/hidden.rs`: Carla takes the bridge path from its binary-folder option when a plugin is added, so the option points at a folder of links for that moment). The editor is never on the real screen; `carlita-x11/src/mirror.rs` copies it 30 times a second and the main area draws it magnified (200% by default, shrunk to fit), and taps, the mouse buttons and the wheel are played on the hidden display with XTest. No keyboard input. |
| Generic parameter page for plugins without editors | Done |
| Stem recording | Done (JACK/PipeWire only): `src/recorder.rs` is Carlita's own JACK client, `Carlita.recorder`, with an input per channel of each track's bus output (and of the inputs the track takes, for dry stems); the engine wires it like its own clients (`Command::SetRecorder`, ports named by `recorder_port`). All its ports are in one client, so every stem gets the same cycles and they line up to the sample; when the writer falls behind, a whole cycle is left out of every stem alike. The audio thread only copies into `rtrb` ring buffers; a writer thread per file (`src/stem_file.rs`) writes a 32-bit float WAV or a 24-bit FLAC (`flacenc`; peaks over 0 dBFS are clipped), as picked on the Record page, and updates its header every 2 s, so a crash leaves files that play. A take is a `Take NN` folder in the project. Pause stops writing and resume carries on in the same files. Tracks added during a take are recorded from the next one. A WAV file turns into RF64 (EBU Tech 3306: its JUNK chunk becomes ds64) when it passes 4 GB, about 1.5 hours of a stereo stem at 96 kHz, so takes have no length limit; FLAC has none either (2^36 frames). |
| Dark theme, 60 fps sidebar slides that follow the finger | Done. The look and themes come from Xythos (`ui/theme.slint`, flat dark background; Jost in `assets/fonts/`). Drawn with Slint's Skia renderer over OpenGL (only the `renderer-skia-opengl` feature: plain `renderer-skia` also builds Skia over wgpu and prefers it, which dropped frames on a discrete GPU; femtovg left round buttons visibly jagged on some GPUs; it stays selectable with `SLINT_BACKEND=winit-femtovg`). Skia's GPU backends still draw `Path` elements with hard edges, so round buttons are rounded rectangles and the line icons are SVG images rasterised on the CPU at their drawn size and tinted (`ui/icons.slint`, `src/icons.rs`); avoid `Path` for anything visible. The theme gradients need a GPU renderer; the software renderer draws gradient fills without rounded corners. |
| Kiosk mode | Example systemd and xinit files in `packaging/kiosk/` |
| AppImage | `packaging/appimage/build-appimage.sh` and a CI job on tags.  |
| CLAP | Done: Ubuntu's Carla 2.5.8 has none, so the AppImage and CI build a pinned commit of Carla's main branch (`packaging/build-carla.sh`), which also has Carla's own VST3 host instead of JUCE's (JUCE's failed to scan several native VST3 plugins). |
