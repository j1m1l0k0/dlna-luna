//! Media library: persistence, metadata extraction, scanning and file watching.

pub mod database;
pub mod media_index;
pub mod metadata;
pub mod scanner;
pub mod watcher;

pub use database::LibraryDatabase;
pub use media_index::{LibrarySnapshot, MediaItem, MediaKind};
pub use scanner::{ScanProgress, ScanRequest};
pub use watcher::WatcherStatus;
