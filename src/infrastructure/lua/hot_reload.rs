//! Shared debounced filesystem watcher for Lua bot script hot-reload.

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::ffi::OsString;
use std::path::Path;
use tokio::sync::mpsc;
use tracing::{info, warn};

/// Watches a target `.lua` script file for modifications with 50ms debouncing.
pub struct ScriptHotReloader {
    _watcher: Option<RecommendedWatcher>,
    rx: mpsc::Receiver<notify::Result<notify::Event>>,
    target_filename: Option<OsString>,
}

impl ScriptHotReloader {
    /// Initializes a filesystem watcher for `script_path`.
    pub fn watch(script_path: Option<&Path>) -> Self {
        let (tx, rx) = mpsc::channel(16);
        let mut watcher = None;
        let target_filename = script_path
            .and_then(|p| p.file_name())
            .map(|n| n.to_os_string());

        if let Some(path) = script_path {
            match notify::recommended_watcher(move |res| {
                let _ = tx.blocking_send(res);
            }) {
                Ok(mut w) => {
                    let watch_target = path.parent().unwrap_or(path);
                    if let Err(e) = w.watch(watch_target, RecursiveMode::NonRecursive) {
                        warn!(error = %e, "Failed to watch directory for script changes");
                    } else {
                        info!(path = %watch_target.display(), "Hot-reload watcher activated");
                        watcher = Some(w);
                    }
                }
                Err(e) => {
                    warn!(error = %e, "Failed to initialize filesystem watcher");
                }
            }
        }

        Self {
            _watcher: watcher,
            rx,
            target_filename,
        }
    }

    /// Awaits a debounced modification or creation event targeting the watched script file.
    /// Suspends indefinitely if the watcher is inactive or its channel closes, preventing
    /// `tokio::select!` busy-spin loops.
    pub async fn wait_change(&mut self) -> bool {
        while let Some(res) = self.rx.recv().await {
            if let Ok(event) = res
                && matches!(event.kind, EventKind::Modify(_) | EventKind::Create(_))
            {
                let matches = self.target_filename.as_ref().is_some_and(|name| {
                    event
                        .paths
                        .iter()
                        .any(|p| p.file_name().is_some_and(|f| f == name.as_os_str()))
                });
                if matches {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    while self.rx.try_recv().is_ok() {}
                    return true;
                }
            }
        }
        std::future::pending().await
    }
}
