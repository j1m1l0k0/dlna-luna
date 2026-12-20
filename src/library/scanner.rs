//! Media library scanner.
//!
//! A single worker task owns all scan operations (serialized through a
//! channel): full scans, single-directory scans, incremental updates from the
//! filesystem watcher, and directory removals. Files are probed in
//! `spawn_blocking`, database writes are batched in transactions, and the
//! immutable [`LibrarySnapshot`] is republished after each operation.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc::UnboundedReceiver;
use tokio_util::sync::CancellationToken;

use crate::core::config::StreamingConfig;
use crate::core::errors::AppResult;
use crate::core::state::SharedState;
use crate::library::database::LibraryDatabase;
use crate::library::media_index::{
    owning_root, LibrarySnapshot, MediaItem, MediaKind,
};
use crate::library::metadata::probe_file;
use crate::utils::time::{now_ms, system_time_to_ms};
use crate::utils::validation::{
    is_indexable_file, media_mime, normalize_canonical,
};

/// Live progress of the library worker, shown in Folders and Dashboard.
#[derive(Debug, Clone, Default)]
pub struct ScanProgress {
    pub running: bool,
    pub mode: String,
    pub files_seen: u64,
    pub files_indexed: u64,
    pub files_removed: u64,
    pub errors: u64,
    pub current_path: String,
    pub started_ms: i64,
    pub finished_ms: i64,
    pub last_error: Option<String>,
    pub roots_total: usize,
    pub roots_done: usize,
}

impl ScanProgress {
    pub fn summary(&self) -> String {
        if self.running {
            format!(
                "{} — {} seen, {} indexed, {} errors",
                self.mode, self.files_seen, self.files_indexed, self.errors
            )
        } else if self.mode.is_empty() {
            "Idle".to_string()
        } else {
            format!(
                "{} — {} seen, {} indexed, {} removed, {} errors",
                self.mode, self.files_seen, self.files_indexed, self.files_removed, self.errors
            )
        }
    }
}

/// Requests handled by the library worker.
#[derive(Debug, Clone)]
pub enum ScanRequest {
    /// Reconcile the entire library with the configured directories.
    ScanAll,
    /// Reconcile one configured directory.
    ScanDirectory(PathBuf),
    /// Apply filesystem watcher events without walking directories.
    Incremental {
        changed: Vec<PathBuf>,
        removed: Vec<PathBuf>,
    },
    /// Delete all rows belonging to a root directory.
    RemoveDirectory(PathBuf),
}

#[derive(Debug, Clone)]
struct DirSetting {
    path: PathBuf,
    enabled: bool,
    recursive: bool,
}

fn load_settings(shared: &SharedState) -> (Vec<DirSetting>, u64, u64, StreamingConfig) {
    let cfg = shared.config_snapshot();
    let mut seen = HashSet::new();
    let mut dirs = Vec::new();
    for dir in &cfg.library.directories {
        let path = normalize_canonical(Path::new(&dir.path));
        if !seen.insert(path.clone()) {
            continue;
        }
        dirs.push(DirSetting {
            path,
            enabled: dir.enabled,
            recursive: dir.recursive,
        });
    }
    let max_size = cfg.library.max_file_size_mb.saturating_mul(1024 * 1024);
    (dirs, cfg.library.stability_delay_ms, max_size, cfg.streaming)
}

async fn db_task<T, F>(f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> AppResult<T> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(err.to_string()),
        Err(err) => Err(format!("background task failed: {err}")),
    }
}

/// Load all rows from SQLite and publish a fresh immutable snapshot.
pub async fn publish_snapshot(
    shared: &Arc<SharedState>,
    db: &Arc<LibraryDatabase>,
) -> Result<usize, String> {
    let roots: Vec<PathBuf> = {
        let cfg = shared.config.read();
        let mut seen = HashSet::new();
        cfg.library
            .directories
            .iter()
            .filter(|d| d.enabled)
            .map(|d| normalize_canonical(Path::new(&d.path)))
            .filter(|p| seen.insert(p.clone()))
            .collect()
    };
    let db2 = Arc::clone(db);
    let items = db_task(move || db2.load_all()).await?;
    let revision = shared.media.read().revision + 1;
    let snapshot = LibrarySnapshot::build(items, &roots, revision);
    let count = snapshot.items.len();
    *shared.media.write() = Arc::new(snapshot);
    shared.bump_ui();
    Ok(count)
}

/// Build a snapshot synchronously (used at startup before the runtime starts).
pub fn load_initial_snapshot(
    db: &LibraryDatabase,
    config: &crate::core::config::AppConfig,
) -> AppResult<LibrarySnapshot> {
    let items = db.load_all()?;
    let mut seen = HashSet::new();
    let roots: Vec<PathBuf> = config
        .library
        .directories
        .iter()
        .filter(|d| d.enabled)
        .map(|d| normalize_canonical(Path::new(&d.path)))
        .filter(|p| seen.insert(p.clone()))
        .collect();
    Ok(LibrarySnapshot::build(items, &roots, 1))
}

/// Run the library worker until cancelled.
pub async fn run_library_worker(
    shared: Arc<SharedState>,
    db: Arc<LibraryDatabase>,
    mut rx: UnboundedReceiver<ScanRequest>,
    cancel: CancellationToken,
) {
    tracing::info!(target: "dlna_luna::library", "Library worker started");
    if shared.config.read().library.auto_scan {
        do_scan(
            &shared,
            &db,
            &cancel,
            "Full scan",
            None,
            true,
        )
        .await;
    } else {
        let mut progress = shared.scan.write();
        progress.mode = "Automatic scanning disabled".into();
        progress.running = false;
    }

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            request = rx.recv() => {
                let Some(request) = request else { break };
                match request {
                    ScanRequest::ScanAll => {
                        do_scan(&shared, &db, &cancel, "Full scan", None, true).await;
                    }
                    ScanRequest::ScanDirectory(root) => {
                        do_scan(&shared, &db, &cancel, "Directory scan", Some(vec![root]), false).await;
                    }
                    ScanRequest::Incremental { changed, removed } => {
                        do_incremental(&shared, &db, &cancel, changed, removed).await;
                    }
                    ScanRequest::RemoveDirectory(root) => {
                        do_remove_directory(&shared, &db, root).await;
                    }
                }
            }
        }
    }

    let mut progress = shared.scan.write();
    if progress.running {
        progress.running = false;
        progress.finished_ms = now_ms();
        progress.mode = "Stopped".into();
    }
    drop(progress);
    shared.bump_ui();
    tracing::info!(target: "dlna_luna::library", "Library worker stopped");
}

struct ScanContext {
    shared: Arc<SharedState>,
    db: Arc<LibraryDatabase>,
    cancel: CancellationToken,
    stability_ms: u64,
    max_size_bytes: u64,
    probe_cfg: StreamingConfig,
    enabled_roots: Vec<PathBuf>,
    existing: HashMap<PathBuf, MediaItem>,
    seen: HashSet<String>,
    pending: Vec<MediaItem>,
    progress: ScanProgress,
    ticks: u64,
    logged_errors: usize,
}

impl ScanContext {
    fn new(
        shared: &Arc<SharedState>,
        db: &Arc<LibraryDatabase>,
        cancel: &CancellationToken,
        mode: &str,
        stability_ms: u64,
        max_size_bytes: u64,
        probe_cfg: StreamingConfig,
        dirs: &[DirSetting],
        existing: HashMap<PathBuf, MediaItem>,
        roots_total: usize,
    ) -> Self {
        let enabled_roots: Vec<PathBuf> = dirs
            .iter()
            .filter(|d| d.enabled)
            .map(|d| d.path.clone())
            .collect();
        let progress = ScanProgress {
            running: true,
            mode: mode.to_string(),
            started_ms: now_ms(),
            roots_total,
            ..ScanProgress::default()
        };
        *shared.scan.write() = progress.clone();
        shared.bump_ui();
        Self {
            shared: Arc::clone(shared),
            db: Arc::clone(db),
            cancel: cancel.clone(),
            stability_ms,
            max_size_bytes,
            probe_cfg,
            enabled_roots,
            existing,
            seen: HashSet::new(),
            pending: Vec::new(),
            progress,
            ticks: 0,
            logged_errors: 0,
        }
    }

    fn record_error(&mut self, path: &Path, message: String, log: bool) {
        self.progress.errors += 1;
        let detail = if path.as_os_str().is_empty() {
            message
        } else {
            format!("{}: {}", path.display(), message)
        };
        self.progress.last_error = Some(detail.clone());
        if log && self.logged_errors < 25 {
            self.logged_errors += 1;
            tracing::warn!(target: "dlna_luna::library", "Scan error: {}", detail);
            if self.logged_errors == 25 {
                tracing::warn!(target: "dlna_luna::library", "Further scan errors are counted but not logged individually");
            }
        }
    }

    async fn tick(&mut self) {
        self.ticks += 1;
        *self.shared.scan.write() = self.progress.clone();
        if self.ticks % 16 == 0 {
            self.shared.bump_ui();
        }
    }

    async fn finish(&mut self) {
        self.progress.running = false;
        self.progress.finished_ms = now_ms();
        *self.shared.scan.write() = self.progress.clone();
        self.shared.bump_ui();
        tracing::info!(
            target: "dlna_luna::library",
            "{} finished: {} seen, {} indexed, {} removed, {} error(s) in {:.1}s",
            self.progress.mode,
            self.progress.files_seen,
            self.progress.files_indexed,
            self.progress.files_removed,
            self.progress.errors,
            (self.progress.finished_ms - self.progress.started_ms).max(0) as f64 / 1000.0
        );
    }

    async fn flush_pending(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending);
        for chunk in pending.chunks(200) {
            let batch = chunk.to_vec();
            let db = Arc::clone(&self.db);
            if let Err(err) = db_task(move || db.upsert_batch(&batch)).await {
                self.record_error(Path::new(""), format!("database write failed: {err}"), true);
            }
        }
        *self.shared.scan.write() = self.progress.clone();
    }

    /// Index one candidate file. `scan_root` is the root currently being
    /// walked; files owned by a more specific nested root are skipped.
    async fn process_file(&mut self, path: PathBuf, scan_root: &Path, log_each: bool) {
        if self.cancel.is_cancelled() || !is_indexable_file(&path) {
            return;
        }
        let Some(root) = owning_root(&path, &self.enabled_roots) else {
            return;
        };
        if root != scan_root {
            return;
        }
        let Some(path_str) = path.to_str().map(|s| s.to_string()) else {
            self.record_error(&path, "path is not valid UTF-8".into(), true);
            return;
        };
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(err) => {
                self.record_error(&path, err.to_string(), true);
                return;
            }
        };
        if !meta.is_file() {
            return;
        }
        // Mark as seen before stability checks so an in-progress rewrite never
        // causes an existing row to be pruned.
        self.seen.insert(path_str.clone());
        self.progress.files_seen += 1;
        self.progress.current_path = path_str;

        let mut size = meta.len();
        if size == 0 {
            return;
        }
        if self.max_size_bytes > 0 && size > self.max_size_bytes {
            return;
        }
        let mut modified_ms = meta.modified().map(system_time_to_ms).unwrap_or(0);

        // Files modified very recently may still be copying. Wait until their
        // size and mtime have been stable for the configured delay.
        if self.stability_ms > 0 {
            let age = now_ms() - modified_ms;
            if age < self.stability_ms as i64 {
                let wait = Duration::from_millis((self.stability_ms as i64 - age).max(0) as u64 + 50);
                tokio::select! {
                    _ = self.cancel.cancelled() => return,
                    _ = tokio::time::sleep(wait) => {}
                }
                let Ok(meta2) = std::fs::metadata(&path) else { return };
                if !meta2.is_file() {
                    return;
                }
                let size2 = meta2.len();
                let modified2 = meta2.modified().map(system_time_to_ms).unwrap_or(0);
                if size2 != size || modified2 != modified_ms || size2 == 0 {
                    tracing::debug!(
                        target: "dlna_luna::library",
                        "Skipping file still being written: {}",
                        path.display()
                    );
                    return;
                }
                size = size2;
                modified_ms = modified2;
            }
        }

        let existing = self.existing.get(&path);
        if let Some(existing) = existing {
            if existing.size == size && existing.modified_ms == modified_ms && existing.root == root {
                self.tick().await;
                return;
            }
        }

        let cfg = self.probe_cfg.clone();
        let probe_path = path.clone();
        let probe = tokio::task::spawn_blocking(move || probe_file(&probe_path, &cfg))
            .await
            .unwrap_or_default();

        let mime = media_mime(&path);
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("media")
            .to_string();
        let title = path
            .file_stem()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| name.clone());
        let kind = MediaKind::from_mime(mime);
        let item = MediaItem {
            id: existing.map(|e| e.id).unwrap_or(0),
            object_id: String::new(),
            parent_id: String::new(),
            path: path.clone(),
            root,
            name,
            title,
            size,
            modified_ms,
            mime: mime.to_string(),
            kind,
            duration_ms: probe.duration_ms,
            width: probe.width,
            height: probe.height,
            video_codec: probe.video_codec,
            audio_codec: probe.audio_codec,
            container: probe.container,
            bitrate: probe.bitrate,
            frame_rate: probe.frame_rate,
        };
        let is_new = existing.is_none();
        self.pending.push(item);
        self.progress.files_indexed += 1;
        if log_each {
            if is_new {
                tracing::info!(target: "dlna_luna::library", "Indexed new media: {}", path.display());
            } else {
                tracing::info!(target: "dlna_luna::library", "Updated media: {}", path.display());
            }
        } else if self.progress.files_indexed <= 20 || self.progress.files_indexed % 100 == 0 {
            tracing::info!(
                target: "dlna_luna::library",
                "{}: {}",
                if is_new { "Indexed" } else { "Updated" },
                path.display()
            );
        }
        if self.pending.len() >= 200 {
            self.flush_pending().await;
        }
        self.tick().await;
    }

    async fn walk_root(&mut self, root: &Path, recursive: bool) -> bool {
        let mut complete = true;
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            if self.cancel.is_cancelled() {
                return false;
            }
            match list_directory(&dir).await {
                Ok(entries) => {
                    for (path, is_dir, is_file) in entries {
                        if self.cancel.is_cancelled() {
                            return false;
                        }
                        if is_dir {
                            if recursive && !skip_directory(&path) {
                                stack.push(path);
                            }
                        } else if is_file {
                            self.process_file(path, root, false).await;
                        }
                    }
                }
                Err(err) => {
                    complete = false;
                    self.record_error(&dir, err, true);
                }
            }
        }
        complete
    }
}

async fn list_directory(dir: &Path) -> Result<Vec<(PathBuf, bool, bool)>, String> {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let reader = std::fs::read_dir(&dir).map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for entry in reader {
            let Ok(entry) = entry else { continue };
            let Ok(file_type) = entry.file_type() else { continue };
            if file_type.is_symlink() {
                continue;
            }
            out.push((entry.path(), file_type.is_dir(), file_type.is_file()));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    })
    .await
    .map_err(|e| format!("directory listing task failed: {e}"))?
}

fn skip_directory(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name.starts_with('.') || name.starts_with('$') {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "system volume information" | "@eadir" | "#recycle" | "lost+found" | "recycler"
    )
}

async fn do_scan(
    shared: &Arc<SharedState>,
    db: &Arc<LibraryDatabase>,
    cancel: &CancellationToken,
    mode: &str,
    only_roots: Option<Vec<PathBuf>>,
    clean_roots: bool,
) {
    let (dirs, stability_ms, max_size, probe_cfg) = load_settings(shared);
    let enabled_roots: Vec<PathBuf> = dirs
        .iter()
        .filter(|d| d.enabled)
        .map(|d| d.path.clone())
        .collect();

    if clean_roots {
        let configured: Vec<PathBuf> = dirs.iter().map(|d| d.path.clone()).collect();
        let disabled: Vec<String> = dirs
            .iter()
            .filter(|d| !d.enabled)
            .map(|d| d.path.to_string_lossy().to_string())
            .collect();
        let db2 = Arc::clone(db);
        let cleanup = db_task(move || {
            let mut to_delete: Vec<String> = disabled;
            for root in db2.distinct_roots()? {
                let known = configured
                    .iter()
                    .any(|p| p.to_string_lossy().as_ref() == root.as_str());
                if !known {
                    to_delete.push(root);
                }
            }
            to_delete.sort();
            to_delete.dedup();
            let mut removed = 0usize;
            for root in to_delete {
                removed += db2.delete_by_root(&root)?;
            }
            Ok(removed)
        })
        .await;
        match cleanup {
            Ok(n) if n > 0 => tracing::info!(
                target: "dlna_luna::library",
                "Removed {} entries from disabled or removed directories",
                n
            ),
            Err(err) => tracing::warn!(target: "dlna_luna::library", "Library cleanup failed: {}", err),
            _ => {}
        }
    }

    let roots_to_scan: Vec<DirSetting> = match only_roots {
        None => dirs.iter().filter(|d| d.enabled).cloned().collect(),
        Some(list) => {
            let wanted: HashSet<PathBuf> = list.iter().map(|p| normalize_canonical(p)).collect();
            let selected: Vec<DirSetting> = dirs
                .iter()
                .filter(|d| d.enabled && wanted.contains(&d.path))
                .cloned()
                .collect();
            if selected.is_empty() {
                tracing::warn!(target: "dlna_luna::library", "Requested directory is not an enabled configured root");
            }
            selected
        }
    };

    let existing: HashMap<PathBuf, MediaItem> = shared
        .media_snapshot()
        .items
        .iter()
        .map(|i| (i.path.clone(), i.clone()))
        .collect();

    let mut ctx = ScanContext::new(
        shared,
        db,
        cancel,
        mode,
        stability_ms,
        max_size,
        probe_cfg,
        &dirs,
        existing,
        roots_to_scan.len(),
    );
    tracing::info!(target: "dlna_luna::library", "{} started ({} root(s))", mode, roots_to_scan.len());

    let mut prune_roots: Vec<String> = Vec::new();
    for root in &roots_to_scan {
        if cancel.is_cancelled() {
            break;
        }
        if !root.path.is_dir() {
            ctx.record_error(
                &root.path,
                "media directory does not exist or is not accessible".into(),
                true,
            );
            ctx.progress.roots_done += 1;
            ctx.tick().await;
            continue;
        }
        let complete = ctx.walk_root(&root.path, root.recursive).await;
        if complete && !cancel.is_cancelled() {
            prune_roots.push(root.path.to_string_lossy().to_string());
        }
        ctx.progress.roots_done += 1;
        ctx.tick().await;
    }

    ctx.flush_pending().await;

    if !cancel.is_cancelled() && !prune_roots.is_empty() {
        let seen = ctx.seen.clone();
        let roots = prune_roots.clone();
        let db2 = Arc::clone(db);
        match db_task(move || db2.prune_missing(&seen, &roots)).await {
            Ok(n) => {
                ctx.progress.files_removed += n as u64;
                if n > 0 {
                    tracing::info!(target: "dlna_luna::library", "Removed {} missing item(s) from the index", n);
                }
            }
            Err(err) => ctx.record_error(Path::new(""), format!("prune failed: {err}"), true),
        }
    }

    match publish_snapshot(shared, db).await {
        Ok(count) => {
            ctx.progress.current_path = format!("{count} items indexed");
        }
        Err(err) => ctx.record_error(Path::new(""), format!("snapshot reload failed: {err}"), true),
    }
    let _ = enabled_roots;
    ctx.finish().await;
}

async fn do_incremental(
    shared: &Arc<SharedState>,
    db: &Arc<LibraryDatabase>,
    cancel: &CancellationToken,
    changed: Vec<PathBuf>,
    removed: Vec<PathBuf>,
) {
    if changed.is_empty() && removed.is_empty() {
        return;
    }
    let (dirs, stability_ms, max_size, probe_cfg) = load_settings(shared);
    let existing: HashMap<PathBuf, MediaItem> = shared
        .media_snapshot()
        .items
        .iter()
        .map(|i| (i.path.clone(), i.clone()))
        .collect();
    let mut ctx = ScanContext::new(
        shared,
        db,
        cancel,
        "Incremental update",
        stability_ms,
        max_size,
        probe_cfg,
        &dirs,
        existing,
        0,
    );

    if !removed.is_empty() {
        let mut removed_strings: Vec<String> = removed
            .iter()
            .map(|p| normalize_canonical(p).to_string_lossy().to_string())
            .collect();
        removed_strings.sort();
        removed_strings.dedup();
        let db2 = Arc::clone(db);
        match db_task(move || db2.delete_paths(&removed_strings)).await {
            Ok(n) => {
                ctx.progress.files_removed += n as u64;
                if n > 0 {
                    tracing::info!(target: "dlna_luna::library", "Removed {} deleted item(s) from the index", n);
                }
            }
            Err(err) => ctx.record_error(Path::new(""), format!("delete failed: {err}"), true),
        }
    }

    for raw_path in changed {
        if cancel.is_cancelled() {
            break;
        }
        let path = normalize_canonical(&raw_path);
        if !path.is_file() {
            continue;
        }
        let Some(root) = owning_root(&path, &ctx.enabled_roots) else {
            continue;
        };
        ctx.process_file(path, &root, true).await;
    }

    ctx.flush_pending().await;
    match publish_snapshot(shared, db).await {
        Ok(count) => {
            ctx.progress.current_path = format!("{count} items indexed");
        }
        Err(err) => ctx.record_error(Path::new(""), format!("snapshot reload failed: {err}"), true),
    }
    ctx.finish().await;
}

async fn do_remove_directory(shared: &Arc<SharedState>, db: &Arc<LibraryDatabase>, root: PathBuf) {
    let root = normalize_canonical(&root);
    let root_str = root.to_string_lossy().to_string();
    let mut progress = ScanProgress {
        running: true,
        mode: "Remove directory".into(),
        started_ms: now_ms(),
        ..ScanProgress::default()
    };
    *shared.scan.write() = progress.clone();
    shared.bump_ui();

    let db2 = Arc::clone(db);
    match db_task(move || db2.delete_by_root(&root_str)).await {
        Ok(n) => {
            progress.files_removed = n as u64;
            tracing::info!(
                target: "dlna_luna::library",
                "Removed directory {} ({} indexed item(s))",
                root.display(),
                n
            );
        }
        Err(err) => {
            progress.errors = 1;
            progress.last_error = Some(err);
        }
    }
    if let Err(err) = publish_snapshot(shared, db).await {
        progress.errors += 1;
        progress.last_error = Some(err);
    }
    progress.running = false;
    progress.finished_ms = now_ms();
    *shared.scan.write() = progress;
    shared.bump_ui();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_directories_are_skipped() {
        assert!(skip_directory(Path::new("/media/.hidden")));
        assert!(skip_directory(Path::new("C:/$RECYCLE.BIN")));
        assert!(skip_directory(Path::new("/media/System Volume Information")));
        assert!(!skip_directory(Path::new("/media/Movies")));
    }

    #[test]
    fn progress_summary() {
        let p = ScanProgress {
            running: false,
            mode: "Full scan".into(),
            files_seen: 10,
            files_indexed: 4,
            files_removed: 1,
            ..Default::default()
        };
        assert!(p.summary().contains("4 indexed"));
    }
}
