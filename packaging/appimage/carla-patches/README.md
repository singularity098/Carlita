# Patches to Carla

`packaging/build-carla.sh` applies these to the Carla it builds. When
`build-appimage.sh` bundles a Carla from `CARLA_PREFIX` instead, it
rebuilds `carla-bridge-native` from that Carla version with these patches.

- `bridge-ui-scale.patch`: Carla does not hand its UI scale
  (`ENGINE_OPTION_FRONTEND_UI_SCALE`) to plugin bridges, so editors of
  plugins running in their own process were told a scale of 1.0 however
  the desktop is scaled. The patched bridge reads the scale from the
  `CARLA_BRIDGE_UI_SCALE` environment variable, which Carlita sets before
  starting the engine (bridges inherit its environment).
- `vst2-ui-scale.patch`: Carla tells every VST2 editor its UI scale
  (Studio One's `PreS`/`AeCs` call), even when the scale is 1.0. REAPER
  says nothing, and a plugin that is told nothing keeps its own scaling.
  Windows plugins under yabridge (which passes the call on) scale with
  Wine's DPI setting, and an explicit 1.0 overrides that, so they came out
  smaller than in REAPER (Superior Drummer, for one). The patched Carla
  only tells VST2 editors a scale other than 1.0. With `CARLA_PREFIX`, only
  the bridge is rebuilt, so this holds for plugins in their own process.
- `vst3-ui-scale.patch`: Carla's VST3 host never told editors its UI scale
  (a TODO in its code), so the *plugin editor size* in Display options did
  nothing for VST3 plugins. The patched Carla calls
  `IPlugViewContentScaleSupport::setContentScaleFactor` before attaching
  the editor, again only for a scale other than 1.0. yabridge passes it on
  to Windows plugins.
- `vst3-ui-size.patch`: when a VST3 editor answers a new window size with
  another one (`checkSizeConstraint`: Modometer keeps its 16:9 shape),
  Carla resized its window to that size but never called the editor's
  `onSize`, so the editor went on drawing at its old size. It also left the
  plugin's own window at the size it turned down, and Carla's window
  follows that window, so it went back to that size, was asked about it
  again, and the window went back and forth between the two sizes for a
  while. The patched Carla resizes the plugin's window along with its own,
  remembers the size, and calls `onSize` with the size the editor took, as
  the VST3 SDK says a host does.
- `jack-patchbay-ports.patch`: in patchbay mode, Carla's JACK client has
  two audio inputs and two outputs, so a single client could not take every
  input of an interface (Carlita's *One JACK client* mode). The patched
  Carla registers as many as `CARLA_JACK_PATCHBAY_INS` and
  `CARLA_JACK_PATCHBAY_OUTS` say (up to 64 each; 2 when unset), and its
  internal graph gets as many. Carlita sets them while the engine starts.
  This is the engine library, so it only holds for the Carla that
  `build-carla.sh` builds, not for one from `CARLA_PREFIX`.
