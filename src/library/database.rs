//! SQLite persistence for the media index.
//!
//! WAL mode keeps readers non-blocking. All access is serialized through a
//! mutex and invoked from `spawn_blocking` or the library worker task.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use parking_lot::Mutex;
use rusqlite::{params, Connection};

use crate::core::errors::{AppError, AppResult};
use crate::library::media_index::{file_object_id, MediaItem, MediaKind};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS media (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    path         TEXT NOT NULL UNIQUE,
    root         TEXT NOT NULL,
    name         TEXT NOT NULL,
    title        TEXT NOT NULL,
    size         INTEGER NOT NULL,
    modified_ms  INTEGER NOT NULL,
    mime         TEXT NOT NULL,
    kind         TEXT NOT NULL,
    duration_ms  INTEGER,
    width        INTEGER,
    height       INTEGER,
    video_codec  TEXT,
    audio_codec  TEXT,
    container    TEXT,
    bitrate      INTEGER,
    frame_rate   REAL
);
CREATE INDEX IF NOT EXISTS idx_media_root ON media(root);
PRAGMA user_version = 1;
"#;

/// SQLite-backed media index.
pub struct LibraryDatabase {
    conn: Mutex<Connection>,
}

impl LibraryDatabase {
    /// Open (or create) the database at `path`.
    pub fn open(path: &Path) -> AppResult<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| AppError::io(parent, e))?;
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Load every indexed item.
    pub fn load_all(&self) -> AppResult<Vec<MediaItem>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, path, root, name, title, size, modified_ms, mime, kind,
                    duration_ms, width, height, video_codec, audio_codec, container,
                    bitrate, frame_rate
             FROM media ORDER BY title COLLATE NOCASE, path",
        )?;
        let rows = stmt.query_map([], |row| {
            let id: i64 = row.get(0)?;
            let path: String = row.get(1)?;
            let root: String = row.get(2)?;
            let size: i64 = row.get(5)?;
            let kind_str: String = row.get(8)?;
            let duration: Option<i64> = row.get(9)?;
            let width: Option<i64> = row.get(10)?;
            let height: Option<i64> = row.get(11)?;
            let bitrate: Option<i64> = row.get(15)?;
            Ok(MediaItem {
                id,
                object_id: file_object_id(id),
                parent_id: String::new(),
                path: PathBuf::from(path),
                root: PathBuf::from(root),
                name: row.get(3)?,
                title: row.get(4)?,
                size: size.max(0) as u64,
                modified_ms: row.get(6)?,
                mime: row.get(7)?,
                kind: MediaKind::parse(&kind_str),
                duration_ms: duration.map(|d| d.max(0) as u64),
                width: width.map(|w| w.max(0) as u32),
                height: height.map(|h| h.max(0) as u32),
                video_codec: row.get::<_, Option<String>>(12)?.filter(|s| !s.is_empty()),
                audio_codec: row.get::<_, Option<String>>(13)?.filter(|s| !s.is_empty()),
                container: row.get::<_, Option<String>>(14)?.filter(|s| !s.is_empty()),
                bitrate: bitrate.map(|b| b.max(0) as u64),
                frame_rate: row.get(16)?,
            })
        })?;
        let mut items = Vec::new();
        for row in rows {
            items.push(row?);
        }
        Ok(items)
    }

    /// Insert or replace one item, returning its row id.
    pub fn upsert(&self, item: &MediaItem) -> AppResult<i64> {
        let conn = self.conn.lock();
        upsert_with_conn(&conn, item)?;
        let id: i64 = conn.query_row(
            "SELECT id FROM media WHERE path = ?1",
            params![path_to_string(&item.path)],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    /// Insert or replace many items in one transaction.
    pub fn upsert_batch(&self, items: &[MediaItem]) -> AppResult<usize> {
        if items.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(UPSERT_SQL)?;
            for item in items {
                execute_upsert(&mut stmt, item)?;
            }
        }
        tx.commit()?;
        Ok(items.len())
    }

    /// Delete items by their absolute path strings.
    pub fn delete_paths(&self, paths: &[String]) -> AppResult<usize> {
        if paths.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let mut deleted = 0usize;
        {
            let mut stmt = tx.prepare_cached("DELETE FROM media WHERE path = ?1")?;
            for path in paths {
                deleted += stmt.execute(params![path])?;
            }
        }
        tx.commit()?;
        Ok(deleted)
    }

    /// Delete items whose `root` column equals `root` exactly.
    pub fn delete_by_root(&self, root: &str) -> AppResult<usize> {
        let conn = self.conn.lock();
        let n = conn.execute("DELETE FROM media WHERE root = ?1", params![root])?;
        Ok(n)
    }

    /// Distinct root directories currently referenced by rows.
    pub fn distinct_roots(&self) -> AppResult<Vec<String>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT DISTINCT root FROM media")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Remove everything (used when clearing the library).
    pub fn clear(&self) -> AppResult<usize> {
        let conn = self.conn.lock();
        let n = conn.execute("DELETE FROM media", [])?;
        Ok(n)
    }

    pub fn count(&self) -> AppResult<u64> {
        let conn = self.conn.lock();
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM media", [], |row| row.get(0))?;
        Ok(n.max(0) as u64)
    }

    /// Compare the database with the given set of existing paths and delete
    /// rows that are no longer present under the supplied roots.
    pub fn prune_missing(&self, valid_paths: &HashSet<String>, roots: &[String]) -> AppResult<usize> {
        if roots.is_empty() {
            return Ok(0);
        }
        let existing: Vec<String> = {
            let conn = self.conn.lock();
            let mut stmt = conn.prepare("SELECT path, root FROM media")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (path, root) = row?;
                if roots.iter().any(|r| r == &root) && !valid_paths.contains(&path) {
                    out.push(path);
                }
            }
            out
        };
        self.delete_paths(&existing)
    }
}

fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

fn opt_string(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|s| !s.is_empty())
}

const UPSERT_SQL: &str = "INSERT INTO media (path, root, name, title, size, modified_ms, mime, kind,
                            duration_ms, width, height, video_codec, audio_codec,
                            container, bitrate, frame_rate)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
         ON CONFLICT(path) DO UPDATE SET
            root = excluded.root,
            name = excluded.name,
            title = excluded.title,
            size = excluded.size,
            modified_ms = excluded.modified_ms,
            mime = excluded.mime,
            kind = excluded.kind,
            duration_ms = excluded.duration_ms,
            width = excluded.width,
            height = excluded.height,
            video_codec = excluded.video_codec,
            audio_codec = excluded.audio_codec,
            container = excluded.container,
            bitrate = excluded.bitrate,
            frame_rate = excluded.frame_rate";

fn execute_upsert(stmt: &mut rusqlite::Statement<'_>, item: &MediaItem) -> rusqlite::Result<usize> {
    let path = path_to_string(&item.path);
    let root = path_to_string(&item.root);
    let video_codec = opt_string(&item.video_codec);
    let audio_codec = opt_string(&item.audio_codec);
    let container = opt_string(&item.container);
    stmt.execute(params![
        path,
        root,
        item.name,
        item.title,
        item.size as i64,
        item.modified_ms,
        item.mime,
        item.kind.as_str(),
        item.duration_ms.map(|d| d as i64),
        item.width.map(|w| w as i64),
        item.height.map(|h| h as i64),
        video_codec,
        audio_codec,
        container,
        item.bitrate.map(|b| b as i64),
        item.frame_rate,
    ])
}

fn upsert_with_conn(conn: &Connection, item: &MediaItem) -> AppResult<()> {
    let mut stmt = conn.prepare_cached(UPSERT_SQL)?;
    execute_upsert(&mut stmt, item)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(path: &str, title: &str) -> MediaItem {
        MediaItem {
            id: 0,
            object_id: String::new(),
            parent_id: String::new(),
            path: PathBuf::from(path),
            root: PathBuf::from("/media"),
            name: format!("{title}.mp4"),
            title: title.into(),
            size: 1234,
            modified_ms: 1000,
            mime: "video/mp4".into(),
            kind: MediaKind::Video,
            duration_ms: Some(60_000),
            width: Some(1280),
            height: Some(720),
            video_codec: Some("H.264".into()),
            audio_codec: Some("AAC".into()),
            container: Some("MP4".into()),
            bitrate: Some(2_000_000),
            frame_rate: Some(30.0),
        }
    }

    #[test]
    fn upsert_load_and_prune() {
        let dir = tempfile::tempdir().unwrap();
        let db = LibraryDatabase::open(&dir.path().join("lib.sqlite3")).unwrap();
        let id1 = db.upsert(&sample("/media/a.mp4", "A")).unwrap();
        let id2 = db.upsert(&sample("/media/b.mp4", "B")).unwrap();
        assert_ne!(id1, id2);
        assert_eq!(db.count().unwrap(), 2);

        // Update by unique path keeps the same id.
        let mut updated = sample("/media/a.mp4", "A renamed");
        updated.size = 4321;
        let id1b = db.upsert(&updated).unwrap();
        assert_eq!(id1, id1b);

        let all = db.load_all().unwrap();
        assert_eq!(all.len(), 2);
        let a = all.iter().find(|i| i.path == PathBuf::from("/media/a.mp4")).unwrap();
        assert_eq!(a.title, "A renamed");
        assert_eq!(a.size, 4321);
        assert_eq!(a.width, Some(1280));
        assert_eq!(a.kind, MediaKind::Video);

        let mut valid = HashSet::new();
        valid.insert("/media/a.mp4".to_string());
        let removed = db
            .prune_missing(&valid, &["/media".to_string()])
            .unwrap();
        assert_eq!(removed, 1);
        assert_eq!(db.count().unwrap(), 1);
    }

    #[test]
    fn batch_and_delete_by_root() {
        let dir = tempfile::tempdir().unwrap();
        let db = LibraryDatabase::open(&dir.path().join("lib.sqlite3")).unwrap();
        let items = vec![
            sample("/media/a.mp4", "A"),
            sample("/media/sub/b.mp4", "B"),
        ];
        db.upsert_batch(&items).unwrap();
        assert_eq!(db.count().unwrap(), 2);
        assert_eq!(db.delete_by_root("/media").unwrap(), 2);
        assert_eq!(db.count().unwrap(), 0);
    }
}
