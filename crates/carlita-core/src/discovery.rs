//! Plugin scanning through Carla's `carla-discovery-native` tool.
//!
//! Every plugin binary is probed in a separate `carla-discovery` process with
//! a timeout, so a plugin that crashes or hangs while being scanned cannot
//! take the app down; it is simply reported as failed.

use crate::catalog::PluginCatalog;
use crate::plugin::{PluginCategory, PluginDescriptor, PluginFormat};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const PREFIX: &str = "carla-discovery::";

/// Carla's `PLUGIN_IS_SYNTH` hint.
const HINT_IS_SYNTH: u32 = 0x004;
/// Carla's `PLUGIN_HAS_CUSTOM_UI` hint.
const HINT_HAS_CUSTOM_UI: u32 = 0x008;

/// Parses the text printed by `carla-discovery-*` into plugin descriptors.
///
/// `filename` is the path that was probed (empty for `:all` scans).
pub fn parse_discovery_output(
    format: PluginFormat,
    filename: &str,
    output: &str,
) -> Vec<PluginDescriptor> {
    let mut plugins = Vec::new();
    let mut current: Option<PluginDescriptor> = None;

    for line in output.lines() {
        let Some(rest) = line.trim().strip_prefix(PREFIX) else {
            continue;
        };
        let (key, value) = rest.split_once("::").unwrap_or((rest, ""));
        match key {
            "init" => current = Some(empty_descriptor(format, filename)),
            "end" => {
                if let Some(mut p) = current.take() {
                    finish(&mut p);
                    plugins.push(p);
                }
            }
            _ => {
                let Some(p) = current.as_mut() else { continue };
                let num = || value.trim().parse::<i64>().unwrap_or(0);
                match key {
                    "name" => p.name = value.to_string(),
                    "label" => p.label = value.to_string(),
                    "maker" => p.maker = value.to_string(),
                    "category" => p.category = PluginCategory::from_discovery(value),
                    "uniqueId" => p.unique_id = num(),
                    "hints" => {
                        let hints = num() as u32;
                        p.is_synth = hints & HINT_IS_SYNTH != 0;
                        p.has_custom_ui = hints & HINT_HAS_CUSTOM_UI != 0;
                    }
                    "audio.ins" => p.audio_ins = num() as u32,
                    "audio.outs" => p.audio_outs = num() as u32,
                    "midi.ins" => p.midi_ins = num() as u32,
                    "midi.outs" => p.midi_outs = num() as u32,
                    "parameters.ins" => p.parameters = num() as u32,
                    _ => {}
                }
            }
        }
    }
    plugins
}

fn empty_descriptor(format: PluginFormat, filename: &str) -> PluginDescriptor {
    PluginDescriptor {
        format,
        arch: Default::default(),
        name: String::new(),
        label: String::new(),
        maker: String::new(),
        filename: filename.to_string(),
        unique_id: 0,
        category: PluginCategory::Other,
        audio_ins: 0,
        audio_outs: 0,
        midi_ins: 0,
        midi_outs: 0,
        parameters: 0,
        is_synth: false,
        has_custom_ui: false,
        yabridge: is_yabridge_path(filename),
    }
}

fn finish(p: &mut PluginDescriptor) {
    if p.format == PluginFormat::Lv2 {
        // Discovery prints LV2 labels as "<bundle>/<uri>"; Carla loads LV2
        // plugins by URI alone.
        if let Some((bundle, uri)) = p.label.split_once('/') {
            if !bundle.contains(':') {
                p.label = uri.to_string();
            }
        }
    }
    if p.is_synth {
        p.category = PluginCategory::Synth;
    }
    if p.name.is_empty() {
        p.name = if !p.label.is_empty() {
            p.label.clone()
        } else {
            Path::new(&p.filename)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Unnamed plugin".into())
        };
    }
}

/// Default search paths for one format, including yabridge's directories.
pub fn default_search_paths(format: PluginFormat) -> Vec<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let env_paths = |var: &str| -> Vec<PathBuf> {
        std::env::var_os(var)
            .map(|v| std::env::split_paths(&v).collect())
            .unwrap_or_default()
    };
    let mut paths = match format {
        PluginFormat::Vst2 => {
            let mut p = env_paths("VST_PATH");
            p.extend([
                home.join(".vst"),
                home.join(".lxvst"),
                "/usr/lib/vst".into(),
                "/usr/local/lib/vst".into(),
                "/usr/lib/lxvst".into(),
            ]);
            p
        }
        PluginFormat::Vst3 => {
            let mut p = env_paths("VST3_PATH");
            p.extend([
                home.join(".vst3"),
                "/usr/lib/vst3".into(),
                "/usr/local/lib/vst3".into(),
            ]);
            p
        }
        PluginFormat::Clap => {
            let mut p = env_paths("CLAP_PATH");
            p.extend([
                home.join(".clap"),
                "/usr/lib/clap".into(),
                "/usr/local/lib/clap".into(),
            ]);
            p
        }
        PluginFormat::Ladspa => {
            let mut p = env_paths("LADSPA_PATH");
            p.extend([
                home.join(".ladspa"),
                "/usr/lib/ladspa".into(),
                "/usr/local/lib/ladspa".into(),
            ]);
            p
        }
        PluginFormat::Lv2 | PluginFormat::Internal => Vec::new(),
    };
    paths.dedup();
    paths
}

/// Finds plugin binaries/bundles for one format below `roots`.
pub fn find_candidates(format: PluginFormat, roots: &[PathBuf]) -> Vec<PathBuf> {
    let ext = match format {
        PluginFormat::Vst2 | PluginFormat::Ladspa => "so",
        PluginFormat::Vst3 => "vst3",
        PluginFormat::Clap => "clap",
        PluginFormat::Lv2 | PluginFormat::Internal => return Vec::new(),
    };
    let mut found = Vec::new();
    for root in roots {
        walk(root, ext, &mut found, 0);
    }
    found.sort();
    found.dedup();
    found
}

fn walk(dir: &Path, ext: &str, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 8 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let matches = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case(ext));
        if matches {
            // VST3/CLAP bundles are directories: take them whole.
            out.push(path);
        } else if path.is_dir() {
            walk(&path, ext, out, depth + 1);
        }
    }
}

/// Result of probing one binary.
#[derive(Debug)]
pub enum ProbeResult {
    Ok(Vec<PluginDescriptor>),
    /// The reason, and the last lines the probe (and what it started, such
    /// as yabridge and Wine) printed.
    Failed(String, String),
    TimedOut(String),
}

/// How many of the last lines of a probe's error output are kept.
const ERROR_LINES: usize = 12;

/// Whether `target` is a Windows plugin run through yabridge. Scanning one
/// starts Wine, which can take far longer than a native plugin.
pub fn is_yabridge_path(target: &str) -> bool {
    target.contains("/yabridge/") || target.contains("/yabridge-")
}

/// How long to wait for the rest of the output once the discovery tool has
/// exited. A process it started (Wine, a yabridge host) can keep the pipe
/// open long after.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// The same for its error output, which is only read for the scan log.
const ERROR_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

/// The last lines of a probe's error output.
#[derive(Default)]
struct ErrorTail {
    lines: std::collections::VecDeque<String>,
    /// What came after the last line break.
    partial: Vec<u8>,
}

impl ErrorTail {
    fn add(&mut self, bytes: &[u8]) {
        self.partial.extend_from_slice(bytes);
        while let Some(i) = self.partial.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.partial.drain(..=i).collect();
            let line = String::from_utf8_lossy(&line).trim_end().to_string();
            if line.is_empty() {
                continue;
            }
            if self.lines.len() == ERROR_LINES {
                self.lines.pop_front();
            }
            self.lines.push_back(line);
        }
    }

    /// The lines, with a last one that has no line break (yet).
    fn text(&self) -> String {
        let partial = String::from_utf8_lossy(&self.partial)
            .trim_end()
            .to_string();
        let mut lines: Vec<&str> = self.lines.iter().map(String::as_str).collect();
        if !partial.is_empty() {
            lines.push(&partial);
        }
        lines[lines.len().saturating_sub(ERROR_LINES)..].join("\n")
    }
}

/// Runs `carla-discovery-native <format> <target>` with a timeout.
pub fn probe(
    discovery_tool: &Path,
    format: PluginFormat,
    target: &str,
    timeout: Duration,
) -> ProbeResult {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new(discovery_tool);
    // SAFETY: the hook only makes system calls (see `limits`).
    unsafe {
        cmd.pre_exec(|| {
            // Wine plugins need more than the usual 1024 open files, and
            // nothing open in Carlita (JACK clients, audio devices, the
            // window) should count against that or reach Wine.
            crate::limits::raise_open_file_limit();
            crate::limits::close_inherited_fds_on_exec();
            Ok(())
        });
    }
    let child = cmd
        .arg(format.discovery_arg())
        .arg(target)
        // Only read the plugin's description, as Carla's own scanner does
        // by default: the processing test instantiates and runs the plugin,
        // which is slow and fragile for yabridge (Wine) plugins and makes
        // them fail or time out.
        .env("CARLA_DISCOVERY_NO_PROCESSING_CHECKS", "true")
        // A group of its own, so a hung probe can be stopped together with
        // whatever it started (Wine, yabridge's host).
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            return ProbeResult::Failed(
                format!("cannot run {}: {e}", discovery_tool.display()),
                String::new(),
            )
        }
    };

    // The error output (yabridge and Wine report there), for the scan log.
    // Only its last lines are kept.
    let mut stderr = child.stderr.take().expect("piped stderr");
    let errors = std::sync::Arc::new(std::sync::Mutex::new(ErrorTail::default()));
    let (all_read_tx, all_read) = std::sync::mpsc::channel::<()>();
    {
        let errors = errors.clone();
        std::thread::spawn(move || {
            // Dropped with the thread: tells `error_text` there is no more.
            let _all_read = all_read_tx;
            let mut buf = [0u8; 8192];
            loop {
                match stderr.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => errors.lock().unwrap().add(&buf[..n]),
                }
            }
        });
    }
    let error_text = move || {
        // The thread above may not have got to the last lines yet, and those
        // are the ones that say what went wrong.
        let _ = all_read.recv_timeout(ERROR_DRAIN_TIMEOUT);
        errors.lock().unwrap().text()
    };

    // Read stdout on a helper thread so a chatty plugin cannot fill the pipe
    // and deadlock while we wait for it. It is passed on in pieces, so the
    // output is not lost when a process the probe started keeps the pipe
    // open after the probe has exited.
    let mut stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut output = Vec::new();
    let start = Instant::now();
    loop {
        while let Ok(chunk) = rx.try_recv() {
            output.extend(chunk);
        }
        match child.try_wait() {
            Ok(Some(_status)) => break,
            Ok(None) if start.elapsed() > timeout => {
                kill_group(child.id());
                let _ = child.kill();
                let _ = child.wait();
                return ProbeResult::TimedOut(error_text());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return ProbeResult::Failed(e.to_string(), error_text()),
        }
    }
    let deadline = Instant::now() + DRAIN_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(chunk) => output.extend(chunk),
            Err(_) => break,
        }
    }
    let output = String::from_utf8_lossy(&output);
    let plugins = parse_discovery_output(format, probed_filename(target), &output);
    if plugins.is_empty() {
        let err = output
            .lines()
            .find_map(|l| l.trim().strip_prefix("carla-discovery::error::"))
            .unwrap_or("no plugins found");
        ProbeResult::Failed(err.to_string(), error_text())
    } else {
        ProbeResult::Ok(plugins)
    }
}

/// The `filename` of the plugins found by probing `target`.
fn probed_filename(target: &str) -> &str {
    if target.starts_with(':') {
        ""
    } else {
        target
    }
}

/// Kills every process in the group led by `pid`.
fn kill_group(pid: u32) {
    let _ = Command::new("kill")
        .arg("-KILL")
        .arg("--")
        .arg(format!("-{pid}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Progress reported while scanning.
#[derive(Debug, Clone)]
pub struct ScanProgress {
    pub done: usize,
    pub total: usize,
    pub current: String,
}

/// One plugin file (or bundle, or everything of a format scanned at once) a
/// scan probed, remembered so a quick scan can tell whether it has changed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScannedFile {
    pub format: PluginFormat,
    /// The path, or ":all".
    pub target: String,
    /// The state of the files on disk when they were probed (see [`stamp`]).
    pub stamp: u64,
    /// Why no plugin could be read from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The last lines the failed probe printed, for the scan log.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error_output: String,
}

/// Outcome of a scan.
#[derive(Debug, Default)]
pub struct ScanReport {
    /// Every plugin there is, those of unchanged files included.
    pub plugins: Vec<PluginDescriptor>,
    /// Every file there is, for the next quick scan.
    pub files: Vec<ScannedFile>,
    /// What this scan probed and could not read.
    pub failures: Vec<(String, String)>,
    /// Whether anything was probed, or has gone since the last scan.
    pub changed: bool,
    /// A readable account of the scan: the folders searched, and what each
    /// probe found or why it failed (with its error output).
    pub log: String,
}

/// Where Carla looks for LV2 bundles.
fn lv2_roots() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    match std::env::var_os("LV2_PATH").filter(|v| !v.is_empty()) {
        Some(v) => std::env::split_paths(&v)
            .map(|p| match p.strip_prefix("~") {
                Ok(rest) => home.join(rest),
                Err(_) => p,
            })
            .collect(),
        None => vec![
            home.join(".lv2"),
            "/usr/lib/lv2".into(),
            "/usr/local/lib/lv2".into(),
        ],
    }
}

/// A number that changes when the files behind a scan target do: a hash of
/// their paths, sizes and modification times. Nothing is opened, so this
/// takes microseconds per plugin. Symlinks are followed, since yabridge's
/// folders link to the Windows plugins.
fn stamp(discovery_tool: &Path, format: PluginFormat, target: &str, lv2: &[PathBuf]) -> u64 {
    let mut files = Vec::new();
    let path = Path::new(target);
    match format {
        // Carla's own plugins are built into the scanner.
        PluginFormat::Internal => files.push(discovery_tool.to_path_buf()),
        // The files directly in each bundle: its descriptions and binaries.
        PluginFormat::Lv2 => {
            for root in lv2 {
                collect_files(root, 1, &mut files);
            }
        }
        _ if path.is_dir() => collect_files(path, 8, &mut files),
        _ => {
            files.push(path.to_path_buf());
            // The Windows plugin yabridge keeps beside its own library.
            files.push(path.with_extension("dll"));
            files.push(path.with_extension("clap-win"));
        }
    }
    // The order of a folder's entries is not fixed.
    files.sort();

    // FNV-1a: unlike the standard library's hasher, the same in every build.
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut add = |bytes: &[u8]| {
        for b in bytes {
            hash = (hash ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
        }
    };
    for f in files {
        let Ok(meta) = std::fs::metadata(&f) else {
            continue;
        };
        // The AppImage is mounted somewhere else on every launch.
        if format != PluginFormat::Internal {
            add(f.as_os_str().as_encoded_bytes());
        }
        add(&[0]);
        add(&meta.len().to_le_bytes());
        add(&meta.mtime().to_le_bytes());
        add(&meta.mtime_nsec().to_le_bytes());
    }
    hash
}

/// The files in `dir` and in up to `depth` levels of folders below it.
/// Skips bundles' `Resources` (presets, pictures, samples), which can hold
/// thousands of files and says nothing about the plugin.
fn collect_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_dir = match entry.file_type() {
            Ok(t) if t.is_symlink() => path.is_dir(),
            Ok(t) => t.is_dir(),
            Err(_) => false,
        };
        if !is_dir {
            out.push(path);
        } else if depth > 0 && entry.file_name() != "Resources" {
            collect_files(&path, depth - 1, out);
        }
    }
}

/// Scans all formats. With the `previous` catalog, files that have not
/// changed since they were last probed are skipped and keep their plugins
/// (or their failure); without it everything is probed. `progress` is called
/// before each probe.
pub fn scan(
    discovery_tool: &Path,
    formats: &[PluginFormat],
    timeout: Duration,
    previous: Option<&PluginCatalog>,
    mut progress: impl FnMut(ScanProgress),
) -> ScanReport {
    use std::collections::HashMap;
    use std::fmt::Write;
    let mut report = ScanReport::default();
    let log = &mut report.log;
    let _ = writeln!(log, "Scanner: {}", discovery_tool.display());
    let _ = writeln!(
        log,
        "Scan: {}",
        match previous {
            Some(_) => "new and updated plugins only",
            None => "full",
        }
    );
    let mut jobs: Vec<(PluginFormat, String)> = Vec::new();
    for &format in formats {
        match format {
            PluginFormat::Lv2 | PluginFormat::Internal => jobs.push((format, ":all".into())),
            _ => {
                let roots = default_search_paths(format);
                let found = find_candidates(format, &roots);
                let _ = writeln!(log, "\n{}: {} found", format.label(), found.len());
                for r in &roots {
                    let n = found.iter().filter(|c| c.starts_with(r)).count();
                    let state = if r.is_dir() {
                        format!("{n}")
                    } else {
                        "missing".into()
                    };
                    let _ = writeln!(log, "  {:>7}  {}", state, r.display());
                }
                for c in found {
                    jobs.push((format, c.to_string_lossy().into_owned()));
                }
            }
        }
    }
    let yabridge = jobs.iter().filter(|(_, t)| is_yabridge_path(t)).count();
    let _ = writeln!(log, "\nyabridge plugins found: {yabridge}\n");

    let mut known: HashMap<(PluginFormat, &str), &ScannedFile> = HashMap::new();
    let mut known_plugins: HashMap<(PluginFormat, &str), Vec<&PluginDescriptor>> = HashMap::new();
    if let Some(c) = previous {
        for f in &c.files {
            known.insert((f.format, &f.target), f);
        }
        for p in &c.plugins {
            known_plugins
                .entry((p.format, &p.filename))
                .or_default()
                .push(p);
        }
    }

    // Unchanged files first, so the progress counts only what is probed.
    let lv2 = lv2_roots();
    let mut to_probe = Vec::new();
    for (format, target) in &jobs {
        let format = *format;
        let stamp = stamp(discovery_tool, format, target, &lv2);
        // Taken out: what is left at the end is gone from the disk.
        let Some(old) = known
            .remove(&(format, target.as_str()))
            .filter(|old| old.stamp == stamp)
        else {
            to_probe.push((format, target.clone(), stamp));
            continue;
        };
        let _ = match &old.error {
            None => writeln!(log, "[{}] {target}: unchanged", format.label()),
            Some(e) => writeln!(
                log,
                "[{}] {target}: unchanged, FAILED before: {e}",
                format.label()
            ),
        };
        log_error_output(log, &old.error_output);
        if let Some(p) = known_plugins.get(&(format, probed_filename(target))) {
            report.plugins.extend(p.iter().map(|p| (*p).clone()));
        }
        report.files.push(old.clone());
    }
    for (format, target) in known.keys() {
        let _ = writeln!(log, "[{}] {target}: gone", format.label());
    }
    report.changed = previous.is_none() || !to_probe.is_empty() || !known.is_empty();

    let total = to_probe.len();
    for (i, (format, target, stamp)) in to_probe.into_iter().enumerate() {
        progress(ScanProgress {
            done: i,
            total,
            current: target.clone(),
        });
        // LV2 ":all" scans everything at once, and a yabridge plugin starts
        // Wine first (the first one can take very long), so give them longer.
        let t = if target.starts_with(':') || is_yabridge_path(&target) {
            timeout * 6
        } else {
            timeout
        };
        let started = Instant::now();
        let result = probe(discovery_tool, format, &target, t);
        let secs = started.elapsed().as_secs_f32();
        let (outcome, error, error_output) = match result {
            ProbeResult::Ok(p) => {
                let outcome = format!("ok, {} plugin(s)", p.len());
                report.plugins.extend(p);
                (outcome, None, String::new())
            }
            ProbeResult::Failed(e, out) => (format!("FAILED: {e}"), Some(e), out),
            ProbeResult::TimedOut(out) => (
                format!("TIMED OUT after {}s", t.as_secs()),
                Some("timed out".to_string()),
                out,
            ),
        };
        let log = &mut report.log;
        let _ = writeln!(log, "[{}] {target}: {outcome} ({secs:.1}s)", format.label());
        // The error output of failed probes only: plugins that load fine
        // can be chatty.
        log_error_output(log, &error_output);
        if let Some(e) = &error {
            report.failures.push((target.clone(), e.clone()));
        }
        report.files.push(ScannedFile {
            format,
            target,
            stamp,
            error,
            error_output,
        });
    }
    report
}

fn log_error_output(log: &mut String, output: &str) {
    for l in output.lines() {
        log.push_str("      | ");
        log.push_str(l);
        log.push('\n');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
carla-discovery::init::-----------
carla-discovery::build::2
carla-discovery::hints::2
carla-discovery::category::utility
carla-discovery::name::Audio Gain (Mono)
carla-discovery::maker::falkTX
carla-discovery::label::audiogain
carla-discovery::audio.ins::1
carla-discovery::audio.outs::1
carla-discovery::midi.ins::0
carla-discovery::parameters.ins::1
carla-discovery::end::------------
carla-discovery::init::-----------
carla-discovery::hints::12
carla-discovery::category::other
carla-discovery::name::Big Synth
carla-discovery::uniqueId::1234
carla-discovery::midi.ins::1
carla-discovery::audio.outs::2
carla-discovery::end::------------
";

    #[test]
    fn parses_multiple_plugins() {
        let p = parse_discovery_output(PluginFormat::Internal, "", SAMPLE);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].name, "Audio Gain (Mono)");
        assert_eq!(p[0].label, "audiogain");
        assert_eq!(p[0].category, PluginCategory::Utility);
        assert_eq!(p[0].audio_ins, 1);
        assert!(!p[0].is_synth);
        assert!(p[1].is_synth);
        assert!(p[1].has_custom_ui);
        assert_eq!(p[1].category, PluginCategory::Synth);
        assert_eq!(p[1].unique_id, 1234);
    }

    #[test]
    fn lv2_label_is_reduced_to_uri() {
        let out = "carla-discovery::init::-\ncarla-discovery::label::foo.lv2/http://example.org/foo\ncarla-discovery::end::-\n";
        let p = parse_discovery_output(PluginFormat::Lv2, "", out);
        assert_eq!(p[0].label, "http://example.org/foo");
        assert_eq!(p[0].name, "http://example.org/foo");
    }

    #[test]
    fn yabridge_paths_are_flagged() {
        let out =
            "carla-discovery::init::-\ncarla-discovery::name::Win Plug\ncarla-discovery::end::-\n";
        let p = parse_discovery_output(PluginFormat::Vst3, "/home/u/.vst3/yabridge/Plug.vst3", out);
        assert!(p[0].yabridge);
    }

    #[test]
    fn finds_bundles_without_descending_into_them() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("vendor/Thing.vst3/Contents/x86_64-linux");
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::write(bundle.join("Thing.so"), b"").unwrap();
        let found = find_candidates(PluginFormat::Vst3, &[dir.path().to_path_buf()]);
        assert_eq!(found, vec![dir.path().join("vendor/Thing.vst3")]);
    }

    fn stamp_of(format: PluginFormat, path: &Path) -> u64 {
        stamp(
            Path::new("/nonexistent"),
            format,
            path.to_str().unwrap(),
            &[],
        )
    }

    #[test]
    fn stamp_follows_yabridge_links_to_the_windows_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let win = dir.path().join("prefix");
        std::fs::create_dir_all(&win).unwrap();
        let dll = win.join("Amp.bin");
        std::fs::write(&dll, b"one").unwrap();

        // VST3: the Windows module is linked inside the bundle.
        let bundle = dir.path().join("Amp.vst3");
        let arch = bundle.join("Contents/x86_64-win");
        std::fs::create_dir_all(&arch).unwrap();
        std::fs::create_dir_all(bundle.join("Contents/Resources")).unwrap();
        std::os::unix::fs::symlink(&dll, arch.join("Amp.vst3")).unwrap();
        // VST2 and CLAP: beside yabridge's library.
        let vst2 = dir.path().join("Amp.so");
        std::fs::write(&vst2, b"yabridge").unwrap();
        std::os::unix::fs::symlink(&dll, dir.path().join("Amp.dll")).unwrap();
        let clap = dir.path().join("Amp.clap");
        std::fs::write(&clap, b"yabridge").unwrap();
        std::os::unix::fs::symlink(&dll, dir.path().join("Amp.clap-win")).unwrap();

        let all = || {
            [
                stamp_of(PluginFormat::Vst3, &bundle),
                stamp_of(PluginFormat::Vst2, &vst2),
                stamp_of(PluginFormat::Clap, &clap),
            ]
        };
        let before = all();
        std::fs::write(bundle.join("Contents/Resources/preset"), b"x").unwrap();
        assert_eq!(all(), before);
        std::fs::write(&dll, b"three").unwrap();
        for (a, b) in all().iter().zip(before) {
            assert_ne!(*a, b);
        }
    }

    /// Scans a folder of CLAP files with a stand-in for Carla's tool that
    /// notes each run, fails for "bad" files and names a plugin after the
    /// file's contents.
    #[test]
    fn failed_probe_keeps_its_last_words() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("probe.sh");
        std::fs::write(
            &tool,
            "#!/bin/sh\nfor i in 1 2 3 4 5 6 7 8 9 10 11 12 13; do echo \"line $i\" >&2; done\n\
             printf 'cannot open shared object file' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let ProbeResult::Failed(_, errors) = probe(
            &tool,
            PluginFormat::Vst3,
            "/x.vst3",
            Duration::from_secs(10),
        ) else {
            panic!("the probe fails");
        };
        let lines: Vec<&str> = errors.lines().collect();
        assert_eq!(lines.len(), ERROR_LINES);
        assert_eq!(lines[0], "line 3");
        assert_eq!(lines[ERROR_LINES - 1], "cannot open shared object file");
    }

    #[test]
    fn quick_scan_probes_only_what_changed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let plugins = dir.path().join("clap");
        std::fs::create_dir_all(&plugins).unwrap();
        let runs = dir.path().join("runs");
        let tool = dir.path().join("tool.sh");
        std::fs::write(
            &tool,
            format!(
                "#!/bin/sh\nbasename \"$2\" >> '{}'\n\
                 case \"$2\" in *bad*) echo broken >&2; exit 1;; esac\n\
                 echo carla-discovery::init::-\n\
                 echo \"carla-discovery::name::$(cat \"$2\")\"\n\
                 echo carla-discovery::end::-\n",
                runs.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        for (file, name) in [("a.clap", "A"), ("b.clap", "B"), ("bad.clap", "")] {
            std::fs::write(plugins.join(file), name).unwrap();
        }

        let mut catalog = PluginCatalog::default();
        // Scans, and returns the files probed, the plugins known and
        // whether anything changed.
        let mut run = |full: bool| {
            let _ = std::fs::remove_file(&runs);
            // Only this test uses CLAP_PATH.
            std::env::set_var("CLAP_PATH", &plugins);
            let report = scan(
                &tool,
                &[PluginFormat::Clap],
                Duration::from_secs(10),
                (!full).then_some(&catalog),
                |_| {},
            );
            let log = report.log.clone();
            let changed = report.changed;
            catalog.apply_scan(report);
            let in_dir = |f: &str| Path::new(f).starts_with(&plugins);
            let names: Vec<String> = catalog
                .plugins
                .iter()
                .filter(|p| in_dir(&p.filename))
                .map(|p| p.name.clone())
                .collect();
            let probed = std::fs::read_to_string(&runs).unwrap_or_default();
            let probed: Vec<String> = probed.lines().map(str::to_owned).collect();
            (probed.join(" "), names.join(" "), changed, log)
        };

        // Nothing remembered yet (or a cache from before this was kept).
        let (probed, names, changed, _) = run(false);
        assert_eq!(probed, "a.clap b.clap bad.clap");
        assert_eq!((names.as_str(), changed), ("A B", true));

        // Nothing changed: not even the failed one is tried again, but the
        // log still says why it failed.
        let (probed, names, changed, log) = run(false);
        assert_eq!(probed, "");
        assert_eq!((names.as_str(), changed), ("A B", false));
        assert!(log.contains("| broken"));

        // One updated, one new, one removed.
        std::fs::write(plugins.join("a.clap"), "A2").unwrap();
        std::fs::write(plugins.join("c.clap"), "C").unwrap();
        std::fs::remove_file(plugins.join("b.clap")).unwrap();
        let (probed, names, changed, _) = run(false);
        assert_eq!(probed, "a.clap c.clap");
        assert_eq!((names.as_str(), changed), ("A2 C", true));

        // Only a removal.
        std::fs::remove_file(plugins.join("c.clap")).unwrap();
        let (probed, names, changed, _) = run(false);
        assert_eq!(probed, "");
        assert_eq!((names.as_str(), changed), ("A2", true));

        let (probed, names, changed, _) = run(true);
        assert_eq!(probed, "a.clap bad.clap");
        assert_eq!((names.as_str(), changed), ("A2", true));
    }
}
