//! Core, engine-independent logic for Carlita.
//!
//! Nothing in this crate talks to Carla, X11 or D-Bus, so all of it can be
//! unit-tested on any machine.

pub mod catalog;
pub mod chain;
pub mod discovery;
pub mod limits;
pub mod midi;
pub mod paths;
pub mod plugin;
pub mod preset;
pub mod rig;
pub mod settings;

pub use catalog::{CatalogFilter, PluginCatalog};
pub use chain::{Chain, ChainSlot, SlotId};
pub use plugin::{BinaryArch, PluginCategory, PluginDescriptor, PluginFormat};
pub use preset::{Preset, PresetStore};
pub use rig::{Rig, Track, TrackId, TrackInput, TrackMidi};
pub use settings::Settings;

use std::io::Write;

/// Reads a JSON file, returning `Ok(None)` when it does not exist.
pub(crate) fn read_json<T: serde::de::DeserializeOwned>(
    path: &std::path::Path,
) -> anyhow::Result<Option<T>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Writes a JSON file atomically (write to a temp file, then rename), so a
/// power cut on stage never leaves a half-written preset or settings file.
/// The data is on the disk before the rename: without that, a power cut
/// shortly after a save could leave the new name on an empty file.
pub(crate) fn write_json<T: serde::Serialize>(
    path: &std::path::Path,
    value: &T,
) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec_pretty(value)?)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)?;
    // And the rename itself. Not every file system can do this; the file is
    // whole either way.
    if let Some(dir) = path.parent() {
        let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
    }
    Ok(())
}

/// Sets a file that cannot be read aside (as `<name>.unreadable`) before it
/// is replaced by a fresh one, so what was in it can still be rescued.
pub(crate) fn keep_unreadable(path: &std::path::Path) {
    let mut name = path.as_os_str().to_owned();
    name.push(".unreadable");
    if let Err(e) = std::fs::copy(path, &name) {
        log::warn!("could not keep a copy of {}: {e}", path.display());
    }
}
