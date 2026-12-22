//! Plugin scanning on a background thread.

use carlita_core::discovery::{scan, ScanProgress, ScanReport};
use carlita_core::{PluginCatalog, PluginFormat};
use crossbeam_channel::{unbounded, Receiver};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanMode {
    /// The quick scan at startup: like `Quick`, but says nothing.
    Startup,
    /// Only new and updated plugins.
    Quick,
    /// Every plugin from scratch.
    Full,
}

pub enum ScanMsg {
    Progress(ScanProgress),
    Done(ScanReport),
}

/// Scans everything, or with the `previous` catalog only what has changed.
pub fn start(discovery_tool: PathBuf, previous: Option<PluginCatalog>) -> Receiver<ScanMsg> {
    let (tx, rx) = unbounded();
    std::thread::Builder::new()
        .name("carlita-scan".into())
        .spawn(move || {
            let progress_tx = tx.clone();
            let report = scan(
                &discovery_tool,
                &PluginFormat::ALL,
                Duration::from_secs(20),
                previous.as_ref(),
                move |p| {
                    let _ = progress_tx.send(ScanMsg::Progress(p));
                },
            );
            let _ = tx.send(ScanMsg::Done(report));
        })
        .expect("spawn scan thread");
    rx
}
