//! Filesystem watcher for automatic library updates.
//!
//! `notify` callbacks are forwarded into the Tokio runtime, debounced, and
//! translated into incremental scan requests. Directory creation/removal and
//! watcher overflow events trigger a full reconcile instead.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use notify::event::EventKind;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::core::state::SharedState;
use crate::library::scanner::ScanRequest;
use crate::utils::time::now_ms;
use crate::utils::validation::{is_media_file, normalize_canonical};

/// Status of the filesystem watcher, shown in the Folders screen.
#[derive(Debug, Clone, Default)]
pub struct WatcherStatus {
    pub running: bool,
    pub watched_dirs: usize,
    pub last_event_ms: Option<i64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ingest {
    None,
    Dirty,
    Full,
}

fn ingest_event(
    event: &Event,
    changed: &mut HashSet<PathBuf>,
    removed: &mut HashSet<PathBuf>,
) -> Ingest {
    if matches!(event.kind, EventKind::Access(_)) {
        return Ingest::None;
    }
    let mut dirty = false;
    for path in &event.paths {
        let exists = path.exists();
        let is_dir = exists && path.is_dir();
        let is_media = is_media_file(path);
        let has_extension = path.extension().is_some();

        match &event.kind {
            EventKind::Remove(_) => {
                if is_media {
                    if removed.insert(path.clone()) {
                        dirty = true;
                    }
                } else if !exists && !has_extension {
                    // A directory disappeared; its indexed files must be pruned.
                    return Ingest::Full;
                }
            }
            EventKind::Create(_) | EventKind::Modify(_) | EventKind::Any | EventKind::Other => {
                if is_dir {
                    // New directory or directory metadata change: a reconcile
                    // picks up files that were moved in as a directory.
                    return Ingest::Full;
                }
                if is_media {
                    if exists {
                        removed.remove(path);
                        if changed.insert(path.clone()) {
                            dirty = true;
                        }
                    } else if removed.insert(path.clone()) {
                        dirty = true;
                    }
                } else if !exists && !has_extension {
                    return Ingest::Full;
                }
            }
            _ => {}
        }
    }
    if dirty {
        Ingest::Dirty
    } else {
        Ingest::None
    }
}

/// Watch all enabled library directories until cancelled.
pub async fn run_watcher(
    shared: Arc<SharedState>,
    request_tx: UnboundedSender<ScanRequest>,
    cancel: CancellationToken,
) {
    let dirs: Vec<(PathBuf, bool)> = {
        let cfg = shared.config.read();
        cfg.library
            .directories
            .iter()
            .filter(|d| d.enabled)
            .map(|d| (normalize_canonical(Path::new(&d.path)), d.recursive))
            .collect()
    };

    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<notify::Result<Event>>();
    let watcher_result = notify::recommended_watcher(move |res| {
        let _ = event_tx.send(res);
    });

    let mut watcher: RecommendedWatcher = match watcher_result {
        Ok(w) => w,
        Err(err) => {
            let message = format!("Filesystem watcher could not be created: {err}");
            tracing::error!(target: "dlna_luna::watcher", "{}", message);
            let mut status = shared.watcher.write();
            status.running = false;
            status.error = Some(message);
            shared.bump_ui();
            return;
        }
    };

    let mut watched = 0usize;
    let mut first_error: Option<String> = None;
    for (dir, recursive) in &dirs {
        if !dir.is_dir() {
            let message = format!("Not watching missing directory: {}", dir.display());
            tracing::warn!(target: "dlna_luna::watcher", "{}", message);
            if first_error.is_none() {
                first_error = Some(message);
            }
            continue;
        }
        let mode = if *recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        match watcher.watch(dir, mode) {
            Ok(()) => {
                watched += 1;
                tracing::info!(
                    target: "dlna_luna::watcher",
                    "Watching {} ({})",
                    dir.display(),
                    if *recursive { "recursive" } else { "top-level" }
                );
            }
            Err(err) => {
                let message = format!("Cannot watch {}: {err}", dir.display());
                tracing::warn!(target: "dlna_luna::watcher", "{}", message);
                if first_error.is_none() {
                    first_error = Some(message);
                }
            }
        }
    }

    {
        let mut status = shared.watcher.write();
        status.running = watched > 0;
        status.watched_dirs = watched;
        status.error = first_error;
    }
    shared.bump_ui();

    let debounce = Duration::from_millis(1500);
    let mut changed: HashSet<PathBuf> = HashSet::new();
    let mut removed: HashSet<PathBuf> = HashSet::new();
    let mut full_rescan = false;
    let mut deadline: Option<tokio::time::Instant> = None;

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            event = event_rx.recv() => {
                match event {
                    Some(Ok(event)) => {
                        match ingest_event(&event, &mut changed, &mut removed) {
                            Ingest::None => {}
                            Ingest::Dirty => {
                                deadline = Some(tokio::time::Instant::now() + debounce);
                            }
                            Ingest::Full => {
                                full_rescan = true;
                                deadline = Some(tokio::time::Instant::now() + debounce);
                            }
                        }
                    }
                    Some(Err(err)) => {
                        tracing::warn!(target: "dlna_luna::watcher", "Filesystem watcher error: {}", err);
                        full_rescan = true;
                        deadline = Some(tokio::time::Instant::now() + debounce);
                        let mut status = shared.watcher.write();
                        status.error = Some(err.to_string());
                    }
                    None => break,
                }
            }
            _ = async {
                match deadline {
                    Some(when) => tokio::time::sleep_until(when).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                deadline = None;
                let sent = if full_rescan {
                    tracing::info!(target: "dlna_luna::watcher", "Directory change detected; rescanning library");
                    request_tx.send(ScanRequest::ScanAll).is_ok()
                } else if !changed.is_empty() || !removed.is_empty() {
                    let request = ScanRequest::Incremental {
                        changed: changed.iter().cloned().collect(),
                        removed: removed.iter().cloned().collect(),
                    };
                    tracing::debug!(
                        target: "dlna_luna::watcher",
                        "Filesystem change: {} changed, {} removed",
                        changed.len(),
                        removed.len()
                    );
                    request_tx.send(request).is_ok()
                } else {
                    true
                };
                changed.clear();
                removed.clear();
                full_rescan = false;
                if sent {
                    let mut status = shared.watcher.write();
                    status.last_event_ms = Some(now_ms());
                    drop(status);
                    shared.bump_ui();
                } else {
                    break;
                }
            }
        }
    }

    drop(watcher);
    let mut status = shared.watcher.write();
    status.running = false;
    status.watched_dirs = 0;
    drop(status);
    shared.bump_ui();
    tracing::info!(target: "dlna_luna::watcher", "Filesystem watcher stopped");
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{CreateKind, ModifyKind, RemoveKind};
    use notify::Event;

    #[test]
    fn media_file_events_are_incremental() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("movie.mp4");
        std::fs::write(&file, b"x").unwrap();
        let mut changed = HashSet::new();
        let mut removed = HashSet::new();
        let ev = Event::new(EventKind::Create(CreateKind::File)).add_path(file.clone());
        assert_eq!(ingest_event(&ev, &mut changed, &mut removed), Ingest::Dirty);
        assert!(changed.contains(&file));

        std::fs::remove_file(&file).unwrap();
        let ev = Event::new(EventKind::Remove(RemoveKind::File)).add_path(file.clone());
        assert_eq!(ingest_event(&ev, &mut changed, &mut removed), Ingest::Dirty);
        assert!(removed.contains(&file));

        let ev = Event::new(EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Any)))
            .add_path(dir.path().join("movie.mp4.part"));
        assert_eq!(ingest_event(&ev, &mut changed, &mut removed), Ingest::None);
    }

    #[test]
    fn directory_events_trigger_full_rescan() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("new_folder");
        std::fs::create_dir(&sub).unwrap();
        let mut changed = HashSet::new();
        let mut removed = HashSet::new();
        let ev = Event::new(EventKind::Create(CreateKind::Folder)).add_path(sub);
        assert_eq!(ingest_event(&ev, &mut changed, &mut removed), Ingest::Full);
    }
}
