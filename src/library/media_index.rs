//! In-memory media library snapshot and folder hierarchy.
//!
//! The snapshot is immutable once published. The scanner rebuilds it after
//! each database change and swaps the `Arc` in [`SharedState`], so HTTP
//! handlers and the GUI can read a consistent view without blocking writers.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::utils::validation::path_object_id;

/// Coarse media classification used for UPnP classes and UI filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaKind {
    Video,
    Audio,
    Image,
    Other,
}

impl MediaKind {
    pub fn from_mime(mime: &str) -> Self {
        if mime.starts_with("video/") {
            Self::Video
        } else if mime.starts_with("audio/") {
            Self::Audio
        } else if mime.starts_with("image/") {
            Self::Image
        } else {
            Self::Other
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Image => "image",
            Self::Other => "other",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "video" => Self::Video,
            "audio" => Self::Audio,
            "image" => Self::Image,
            _ => Self::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Video => "Video",
            Self::Audio => "Audio",
            Self::Image => "Image",
            Self::Other => "Other",
        }
    }

    pub fn upnp_class(self) -> &'static str {
        match self {
            Self::Video => "object.item.videoItem",
            Self::Audio => "object.item.audioItem.musicTrack",
            Self::Image => "object.item.imageItem.photo",
            Self::Other => "object.item",
        }
    }
}

/// One indexed media file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaItem {
    /// SQLite row id (stable across rescans).
    pub id: i64,
    /// ContentDirectory object id (`file:<id>`).
    pub object_id: String,
    /// Parent folder object id.
    pub parent_id: String,
    pub path: PathBuf,
    /// Configured root directory that owns this file.
    pub root: PathBuf,
    pub name: String,
    pub title: String,
    pub size: u64,
    pub modified_ms: i64,
    pub mime: String,
    pub kind: MediaKind,
    pub duration_ms: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub container: Option<String>,
    pub bitrate: Option<u64>,
    pub frame_rate: Option<f64>,
}

impl MediaItem {
    pub fn resolution_label(&self) -> String {
        match (self.width, self.height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => format!("{w}×{h}"),
            _ => "—".to_string(),
        }
    }

    pub fn codecs_label(&self) -> String {
        match (&self.video_codec, &self.audio_codec) {
            (Some(v), Some(a)) => format!("{v} / {a}"),
            (Some(v), None) => v.clone(),
            (None, Some(a)) => a.clone(),
            (None, None) => "—".to_string(),
        }
    }

    pub fn folder_display(&self) -> String {
        self.path
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    }

    /// DLNA profile name only when we are confident it is accurate. Unknown
    /// combinations deliberately omit `DLNA.ORG_PN` rather than overclaiming.
    pub fn dlna_profile(&self) -> Option<&'static str> {
        let video = self.video_codec.as_deref().unwrap_or("");
        let audio = self.audio_codec.as_deref().unwrap_or("");
        let ext = self
            .path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "mp4" || ext == "m4v" {
            if video == "H.264" && audio == "AAC" {
                let h = self.height.unwrap_or(0);
                if h >= 720 {
                    return Some("AVC_MP4_MP_HD_720p_AAC");
                }
                if h > 0 {
                    return Some("AVC_MP4_MP_SD_AAC_MULT5");
                }
            }
        }
        None
    }
}

/// A virtual container (configured root or subdirectory).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaFolder {
    pub object_id: String,
    pub parent_id: String,
    pub path: PathBuf,
    pub title: String,
    pub root: PathBuf,
    pub child_folders: usize,
    pub child_items: usize,
}

impl MediaFolder {
    pub fn child_count(&self) -> usize {
        self.child_folders + self.child_items
    }
}

/// Reference to an object inside a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectRef {
    Folder(usize),
    Item(usize),
}

/// Stable folder object id derived from its path.
pub fn folder_object_id(path: &Path) -> String {
    path_object_id("dir", path)
}

/// Stable file object id derived from its database id.
pub fn file_object_id(id: i64) -> String {
    format!("file:{id}")
}

/// Find the most specific root containing `path`.
pub fn owning_root(path: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    roots
        .iter()
        .filter(|r| path.starts_with(r))
        .max_by_key(|r| r.components().count())
        .cloned()
}

#[derive(Default)]
struct FolderTemp {
    object_id: String,
    parent_id: String,
    path: PathBuf,
    title: String,
    root: PathBuf,
}

fn folder_title(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.display().to_string())
}

fn ensure_folder(map: &mut BTreeMap<PathBuf, FolderTemp>, path: &Path, root: &Path) {
    if map.contains_key(path) {
        return;
    }
    let parent_id = if path == root {
        "0".to_string()
    } else {
        match path.parent() {
            Some(parent) if parent != path && parent.starts_with(root) => {
                ensure_folder(map, parent, root);
                folder_object_id(parent)
            }
            _ => "0".to_string(),
        }
    };
    map.insert(
        path.to_path_buf(),
        FolderTemp {
            object_id: folder_object_id(path),
            parent_id,
            path: path.to_path_buf(),
            title: folder_title(path),
            root: root.to_path_buf(),
        },
    );
}

/// Immutable published view of the library.
#[derive(Debug, Clone, Default)]
pub struct LibrarySnapshot {
    pub items: Vec<MediaItem>,
    pub folders: Vec<MediaFolder>,
    pub by_object: HashMap<String, ObjectRef>,
    pub children: HashMap<String, Vec<ObjectRef>>,
    pub total_bytes: u64,
    pub revision: u64,
}

impl LibrarySnapshot {
    /// Build a snapshot and folder hierarchy from database rows.
    ///
    /// `roots` are the enabled configured directories. Items outside every
    /// root are dropped. Each root becomes a top-level container.
    pub fn build(mut items: Vec<MediaItem>, roots: &[PathBuf], revision: u64) -> Self {
        let mut snapshot = Self {
            revision,
            ..Self::default()
        };

        // Assign owning root, drop orphaned items, normalize object ids.
        let mut kept: Vec<MediaItem> = Vec::with_capacity(items.len());
        for mut item in items.drain(..) {
            let Some(root) = owning_root(&item.path, roots) else {
                continue;
            };
            item.root = root;
            item.object_id = file_object_id(item.id);
            kept.push(item);
        }
        kept.sort_by(|a, b| {
            a.title
                .to_lowercase()
                .cmp(&b.title.to_lowercase())
                .then_with(|| a.path.cmp(&b.path))
        });

        let mut folder_map: BTreeMap<PathBuf, FolderTemp> = BTreeMap::new();
        for root in roots {
            ensure_folder(&mut folder_map, root, root);
        }
        for item in &mut kept {
            let Some(parent) = item.path.parent() else {
                continue;
            };
            let root = item.root.clone();
            if !parent.starts_with(&root) {
                continue;
            }
            ensure_folder(&mut folder_map, parent, &root);
            item.parent_id = folder_object_id(parent);
        }

        let mut folders: Vec<MediaFolder> = Vec::with_capacity(folder_map.len());
        let mut folder_index: HashMap<PathBuf, usize> = HashMap::with_capacity(folder_map.len());
        for temp in folder_map.into_values() {
            let idx = folders.len();
            folder_index.insert(temp.path.clone(), idx);
            snapshot.by_object.insert(temp.object_id.clone(), ObjectRef::Folder(idx));
            snapshot
                .children
                .entry(temp.parent_id.clone())
                .or_default()
                .push(ObjectRef::Folder(idx));
            folders.push(MediaFolder {
                object_id: temp.object_id,
                parent_id: temp.parent_id,
                path: temp.path,
                title: temp.title,
                root: temp.root,
                child_folders: 0,
                child_items: 0,
            });
        }

        let mut total_bytes = 0u64;
        for (idx, item) in kept.iter().enumerate() {
            total_bytes = total_bytes.saturating_add(item.size);
            snapshot
                .by_object
                .insert(item.object_id.clone(), ObjectRef::Item(idx));
            snapshot
                .children
                .entry(item.parent_id.clone())
                .or_default()
                .push(ObjectRef::Item(idx));
        }

        // Sort every child list: folders first, then case-insensitive title.
        let mut children = std::mem::take(&mut snapshot.children);
        for list in children.values_mut() {
            list.sort_by(|a, b| {
                let key = |r: &ObjectRef| -> (u8, String) {
                    match r {
                        ObjectRef::Folder(i) => (0, folders[*i].title.to_lowercase()),
                        ObjectRef::Item(i) => (1, kept[*i].title.to_lowercase()),
                    }
                };
                key(a).cmp(&key(b))
            });
        }
        snapshot.children = children;

        // Child counts.
        for folder in &mut folders {
            if let Some(list) = snapshot.children.get(&folder.object_id) {
                let mut f = 0;
                let mut i = 0;
                for r in list {
                    match r {
                        ObjectRef::Folder(_) => f += 1,
                        ObjectRef::Item(_) => i += 1,
                    }
                }
                folder.child_folders = f;
                folder.child_items = i;
            }
        }

        snapshot.items = kept;
        snapshot.folders = folders;
        snapshot.total_bytes = total_bytes;
        let _ = folder_index;
        snapshot
    }

    pub fn total_items(&self) -> usize {
        self.items.len()
    }

    pub fn item_by_id(&self, id: i64) -> Option<&MediaItem> {
        self.items.iter().find(|i| i.id == id)
    }

    pub fn item_by_object(&self, object_id: &str) -> Option<&MediaItem> {
        match self.by_object.get(object_id) {
            Some(ObjectRef::Item(i)) => self.items.get(*i),
            _ => None,
        }
    }

    pub fn folder_by_object(&self, object_id: &str) -> Option<&MediaFolder> {
        match self.by_object.get(object_id) {
            Some(ObjectRef::Folder(i)) => self.folders.get(*i),
            _ => None,
        }
    }

    pub fn children_of(&self, object_id: &str) -> &[ObjectRef] {
        self.children
            .get(object_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Resolve a folder id for an absolute path (used by the GUI).
    pub fn folder_id_for_path(&self, path: &Path) -> Option<String> {
        self.folders
            .iter()
            .find(|f| f.path == path)
            .map(|f| f.object_id.clone())
    }

    /// Resolve an object ref to its title.
    pub fn object_title(&self, object_ref: ObjectRef) -> &str {
        match object_ref {
            ObjectRef::Folder(i) => &self.folders[i].title,
            ObjectRef::Item(i) => &self.items[i].title,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: i64, path: &str, root: &str) -> MediaItem {
        let p = PathBuf::from(path);
        MediaItem {
            id,
            object_id: file_object_id(id),
            parent_id: String::new(),
            path: p.clone(),
            root: PathBuf::from(root),
            name: p.file_name().unwrap().to_string_lossy().to_string(),
            title: p.file_stem().unwrap().to_string_lossy().to_string(),
            size: 100,
            modified_ms: 1,
            mime: "video/mp4".into(),
            kind: MediaKind::Video,
            duration_ms: Some(1000),
            width: Some(1920),
            height: Some(1080),
            video_codec: Some("H.264".into()),
            audio_codec: Some("AAC".into()),
            container: Some("MP4".into()),
            bitrate: None,
            frame_rate: None,
        }
    }

    #[test]
    fn builds_hierarchy_with_folders_first() {
        let root = PathBuf::from("/media");
        let items = vec![
            item(1, "/media/b.mp4", "/media"),
            item(2, "/media/sub/a.mp4", "/media"),
            item(3, "/media/sub/c.mp4", "/media"),
            item(4, "/other/skip.mp4", "/other"),
        ];
        let snap = LibrarySnapshot::build(items, std::slice::from_ref(&root), 7);
        assert_eq!(snap.items.len(), 3);
        assert_eq!(snap.folders.len(), 2);
        assert_eq!(snap.revision, 7);
        let root_id = folder_object_id(&root);
        let root_children = snap.children_of(&root_id);
        assert_eq!(root_children.len(), 2);
        assert!(matches!(root_children[0], ObjectRef::Folder(_)));
        assert!(matches!(root_children[1], ObjectRef::Item(_)));
        let folder = snap.folder_by_object(&root_id).unwrap();
        assert_eq!(folder.child_folders, 1);
        assert_eq!(folder.child_items, 1);
        let root_children = snap.children_of("0");
        assert_eq!(root_children.len(), 1);
    }

    #[test]
    fn nested_roots_use_longest_match() {
        let roots = vec![PathBuf::from("/media"), PathBuf::from("/media/kids")];
        let items = vec![item(1, "/media/kids/cartoon.mp4", "/media")];
        let snap = LibrarySnapshot::build(items, &roots, 1);
        assert_eq!(snap.items.len(), 1);
        assert_eq!(snap.items[0].root, PathBuf::from("/media/kids"));
        assert_eq!(snap.children_of("0").len(), 2);
    }

    #[test]
    fn dlna_profile_is_conservative() {
        let it = item(1, "/m/a.mp4", "/m");
        assert_eq!(it.dlna_profile(), Some("AVC_MP4_MP_HD_720p_AAC"));
        let mut mkv = item(2, "/m/a.mkv", "/m");
        assert_eq!(mkv.dlna_profile(), None);
        mkv.path = PathBuf::from("/m/a.mp4");
        mkv.video_codec = Some("H.265/HEVC".into());
        assert_eq!(mkv.dlna_profile(), None);
    }
}
