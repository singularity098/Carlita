//! The remembered list of scanned plugins, with favorites and filtering.

use crate::discovery::{ScanReport, ScannedFile};
use crate::plugin::{PluginCategory, PluginDescriptor, PluginFormat};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;

/// Scanned plugins plus the user's favorites. Persisted between launches.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginCatalog {
    pub plugins: Vec<PluginDescriptor>,
    /// The files the plugins came from (and those that failed), as they were
    /// when probed, so a quick scan can skip the unchanged ones.
    #[serde(default)]
    pub files: Vec<ScannedFile>,
    #[serde(default)]
    pub favorites: BTreeSet<String>,
    /// Plugins (by key) that run on a hidden display, with the zoom their
    /// editor is shown at, in percent. Kept for the plugin whatever preset
    /// it is in.
    #[serde(default)]
    pub headless: std::collections::BTreeMap<String, u32>,
    /// Plugins (by key) that run in their own process (true) or in
    /// Carlita's (false) whatever Audio options say about isolating
    /// plugins.
    #[serde(default)]
    pub isolate: std::collections::BTreeMap<String, bool>,
    /// Unix time of the last completed scan.
    #[serde(default)]
    pub scanned_at: u64,
}

/// What the "Add plugin" browser is currently showing.
#[derive(Debug, Clone, Default)]
pub struct CatalogFilter {
    pub text: String,
    pub format: Option<PluginFormat>,
    pub category: Option<PluginCategory>,
    pub favorites_only: bool,
    /// Only Windows plugins (bridged with yabridge).
    pub windows_only: bool,
    /// When a plugin comes in several formats, list only the one that comes
    /// first here (formats not listed come last, in their usual order).
    /// Empty: list every format.
    pub format_priority: Vec<PluginFormat>,
}

impl PluginCatalog {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        match crate::read_json(path) {
            Ok(c) => Ok(c.unwrap_or_default()),
            Err(e) => {
                // It also holds the favorites and how plugins are run.
                crate::keep_unreadable(path);
                Err(e)
            }
        }
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        crate::write_json(path, self)
    }

    /// Takes over what a scan found, keeping favorites.
    pub fn apply_scan(&mut self, report: ScanReport) {
        self.files = report.files;
        self.replace_plugins(report.plugins);
    }

    /// Replaces the plugin list after a scan, keeping favorites.
    pub fn replace_plugins(&mut self, mut plugins: Vec<PluginDescriptor>) {
        plugins.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then(a.format.label().cmp(b.format.label()))
        });
        let mut seen = std::collections::HashSet::new();
        plugins.retain(|p| seen.insert(p.key()));
        self.plugins = plugins;
        self.scanned_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
    }

    pub fn is_favorite(&self, p: &PluginDescriptor) -> bool {
        self.favorites.contains(&p.key())
    }

    /// Toggles a favorite; returns the new state.
    pub fn toggle_favorite(&mut self, key: &str) -> bool {
        if !self.favorites.remove(key) {
            self.favorites.insert(key.to_string());
            true
        } else {
            false
        }
    }

    /// The zoom (percent) the plugin's editor is shown at if it runs on a
    /// hidden display.
    pub fn headless_zoom(&self, p: &PluginDescriptor) -> Option<u32> {
        self.headless.get(&p.key()).copied()
    }

    /// Runs the plugin on a hidden display (at `zoom` percent), or not.
    pub fn set_headless(&mut self, p: &PluginDescriptor, zoom: Option<u32>) {
        match zoom {
            Some(z) => {
                self.headless.insert(p.key(), z.clamp(100, 400));
            }
            None => {
                self.headless.remove(&p.key());
            }
        }
    }

    /// Whether the plugin runs in its own process (Some(true)), in
    /// Carlita's (Some(false)), or as Audio options say (None).
    pub fn isolate(&self, p: &PluginDescriptor) -> Option<bool> {
        self.isolate.get(&p.key()).copied()
    }

    pub fn set_isolate(&mut self, p: &PluginDescriptor, isolate: Option<bool>) {
        match isolate {
            Some(v) => {
                self.isolate.insert(p.key(), v);
            }
            None => {
                self.isolate.remove(&p.key());
            }
        }
    }

    pub fn find(&self, key: &str) -> Option<&PluginDescriptor> {
        self.plugins.iter().find(|p| p.key() == key)
    }

    /// Plugins matching `filter`, favorites first.
    pub fn filtered(&self, filter: &CatalogFilter) -> Vec<&PluginDescriptor> {
        let words: Vec<String> = filter
            .text
            .to_lowercase()
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let mut out: Vec<&PluginDescriptor> = self
            .plugins
            .iter()
            .filter(|p| filter.format.is_none_or(|f| p.format == f))
            .filter(|p| filter.category.is_none_or(|c| p.in_category(c)))
            .filter(|p| !filter.favorites_only || self.is_favorite(p))
            .filter(|p| !filter.windows_only || p.yabridge)
            .filter(|p| {
                if words.is_empty() {
                    return true;
                }
                let text = p.search_text();
                words.iter().all(|w| text.contains(w.as_str()))
            })
            .collect();
        if !filter.format_priority.is_empty() {
            out = best_formats(out, &filter.format_priority);
        }
        out.sort_by_key(|p| !self.is_favorite(p));
        out
    }
}

/// How a name is compared: letters and digits only, lowercase.
fn plain(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// How a plugin's name is compared across formats ("Archetype: Gojira" and
/// "archetype gojira" match).
fn same_plugin_key(p: &PluginDescriptor) -> String {
    plain(&p.name)
}

/// Of the plugins that are the same plugin in several formats (the same
/// name), keeps only the version whose format comes first in `priority`.
/// A native build comes before a Windows one (yabridge) of the same format.
/// Plugins in the same format by different makers only share a name, so all
/// of them stay. The order of the list is kept.
pub fn best_formats<'a>(
    plugins: Vec<&'a PluginDescriptor>,
    priority: &[PluginFormat],
) -> Vec<&'a PluginDescriptor> {
    use std::collections::HashMap;
    let rank = |p: &PluginDescriptor| {
        let f = priority.iter().position(|f| *f == p.format).unwrap_or(
            priority.len()
                + PluginFormat::ALL
                    .iter()
                    .position(|f| *f == p.format)
                    .unwrap_or(0),
        );
        (f, p.yabridge)
    };
    let mut best: HashMap<String, (usize, bool)> = HashMap::new();
    for p in &plugins {
        let r = rank(p);
        best.entry(same_plugin_key(p))
            .and_modify(|b| *b = (*b).min(r))
            .or_insert(r);
    }
    let mut seen = std::collections::HashSet::new();
    plugins
        .into_iter()
        .filter(|p| {
            let k = same_plugin_key(p);
            best.get(&k) == Some(&rank(p)) && seen.insert((k, rank(p), plain(&p.maker)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin(name: &str, format: PluginFormat, category: PluginCategory) -> PluginDescriptor {
        PluginDescriptor {
            format,
            arch: Default::default(),
            name: name.into(),
            label: name.to_lowercase(),
            maker: "Acme".into(),
            filename: String::new(),
            unique_id: 0,
            category,
            audio_ins: 2,
            audio_outs: 2,
            midi_ins: 0,
            midi_outs: 0,
            parameters: 0,
            is_synth: false,
            has_custom_ui: false,
            yabridge: false,
        }
    }

    #[test]
    fn filters_and_puts_favorites_first() {
        let mut c = PluginCatalog::default();
        c.replace_plugins(vec![
            plugin("Reverb", PluginFormat::Lv2, PluginCategory::Delay),
            plugin("Amp Sim", PluginFormat::Vst3, PluginCategory::Distortion),
            plugin("Delay", PluginFormat::Vst3, PluginCategory::Delay),
        ]);
        let delay_key = c.plugins.iter().find(|p| p.name == "Delay").unwrap().key();
        assert!(c.toggle_favorite(&delay_key));

        let all = c.filtered(&CatalogFilter::default());
        assert_eq!(all[0].name, "Delay");
        assert_eq!(all.len(), 3);

        let vst3 = c.filtered(&CatalogFilter {
            format: Some(PluginFormat::Vst3),
            ..Default::default()
        });
        assert_eq!(vst3.len(), 2);

        let text = c.filtered(&CatalogFilter {
            text: "acme amp".into(),
            ..Default::default()
        });
        assert_eq!(text.len(), 1);
        assert_eq!(text[0].name, "Amp Sim");

        let favs = c.filtered(&CatalogFilter {
            favorites_only: true,
            ..Default::default()
        });
        assert_eq!(favs.len(), 1);

        let cat = c.filtered(&CatalogFilter {
            category: Some(PluginCategory::Delay),
            ..Default::default()
        });
        assert_eq!(cat.len(), 2);
    }

    #[test]
    fn keeps_only_the_preferred_format() {
        let mut c = PluginCatalog::default();
        let mut win = plugin("Amp: Sim", PluginFormat::Vst3, PluginCategory::Distortion);
        win.yabridge = true;
        win.filename = "win".into();
        c.replace_plugins(vec![
            plugin("Amp Sim", PluginFormat::Vst3, PluginCategory::Distortion),
            plugin("amp sim", PluginFormat::Lv2, PluginCategory::Distortion),
            win.clone(),
            plugin("Delay", PluginFormat::Clap, PluginCategory::Delay),
        ]);
        let mut f = CatalogFilter {
            format_priority: vec![PluginFormat::Lv2, PluginFormat::Vst3],
            ..Default::default()
        };
        let names: Vec<_> = c
            .filtered(&f)
            .iter()
            .map(|p| (p.format, p.yabridge))
            .collect();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&(PluginFormat::Lv2, false)));
        assert!(names.contains(&(PluginFormat::Clap, false)));

        // VST3 first: the native VST3 wins over the Windows one.
        f.format_priority = vec![PluginFormat::Vst3, PluginFormat::Lv2];
        let amp: Vec<_> = c
            .filtered(&f)
            .into_iter()
            .filter(|p| p.category == PluginCategory::Distortion)
            .collect();
        assert_eq!(amp.len(), 1);
        assert_eq!(amp[0].format, PluginFormat::Vst3);
        assert!(!amp[0].yabridge);

        // Windows only, then the only version left is the Windows one.
        f.windows_only = true;
        let w = c.filtered(&f);
        assert_eq!(w.len(), 1);
        assert!(w[0].yabridge);
    }

    #[test]
    fn plugins_that_only_share_a_name_all_stay() {
        let mut c = PluginCatalog::default();
        let mut other = plugin("Reverb", PluginFormat::Lv2, PluginCategory::Delay);
        other.maker = "Other".into();
        other.filename = "other".into();
        let mut twice = plugin("Reverb", PluginFormat::Lv2, PluginCategory::Delay);
        twice.filename = "installed twice".into();
        c.replace_plugins(vec![
            plugin("Reverb", PluginFormat::Lv2, PluginCategory::Delay),
            twice,
            other,
            plugin("Reverb", PluginFormat::Vst3, PluginCategory::Delay),
        ]);
        let shown = c.filtered(&CatalogFilter {
            format_priority: vec![PluginFormat::Lv2, PluginFormat::Vst3],
            ..Default::default()
        });
        let makers: Vec<_> = shown.iter().map(|p| p.maker.as_str()).collect();
        assert_eq!(makers, ["Acme", "Other"]);
        assert!(shown.iter().all(|p| p.format == PluginFormat::Lv2));
    }

    #[test]
    fn instruments_include_plugins_that_say_they_are_synths() {
        let mut c = PluginCatalog::default();
        let mut drums = plugin("Drums", PluginFormat::Vst3, PluginCategory::Other);
        drums.is_synth = true;
        c.replace_plugins(vec![
            drums,
            plugin("Delay", PluginFormat::Lv2, PluginCategory::Delay),
        ]);
        let i = c.filtered(&CatalogFilter {
            category: PluginCategory::from_label("Instrument"),
            ..Default::default()
        });
        assert_eq!(i.len(), 1);
        assert_eq!(i[0].name, "Drums");
    }

    #[test]
    fn round_trips_to_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugins.json");
        let mut c = PluginCatalog::default();
        c.replace_plugins(vec![plugin(
            "Reverb",
            PluginFormat::Lv2,
            PluginCategory::Delay,
        )]);
        c.save(&path).unwrap();
        let loaded = PluginCatalog::load(&path).unwrap();
        assert_eq!(loaded.plugins, c.plugins);
        assert!(PluginCatalog::load(&dir.path().join("missing.json"))
            .unwrap()
            .plugins
            .is_empty());
    }
}
