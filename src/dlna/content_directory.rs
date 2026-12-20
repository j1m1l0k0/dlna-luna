//! ContentDirectory service: Browse, Search, capabilities and DIDL-Lite output.

use std::path::Path;

use chrono::{DateTime, Utc};

use crate::core::errors::{UpnpErrorCode, UpnpFault};
use crate::dlna::xml::{escape_attr, escape_text};
use crate::library::media_index::{
    LibrarySnapshot, MediaFolder, MediaItem, MediaKind, ObjectRef,
};
use crate::utils::time::format_upnp_duration;
use crate::utils::validation::encode_url_segment;

pub const ROOT_OBJECT_ID: &str = "0";
/// Upper bound for a single Browse/Search response. `RequestedCount=0` means
/// "all remaining", but the result is still capped so a huge library cannot
/// exhaust memory; clients paginate using TotalMatches.
pub const MAX_RESULT_ITEMS: usize = 5000;

const DIDL_FLAGS: &str = "DLNA.ORG_FLAGS=01700000000000000000000000000000";

/// Everything ContentDirectory needs to render a response.
pub struct ContentDirectoryContext<'a> {
    pub snapshot: &'a LibrarySnapshot,
    pub base_url: &'a str,
    pub friendly_name: &'a str,
    pub transcoding_enabled: bool,
    pub system_update_id: u32,
}

impl<'a> ContentDirectoryContext<'a> {
    pub fn new(
        snapshot: &'a LibrarySnapshot,
        base_url: &'a str,
        friendly_name: &'a str,
        transcoding_enabled: bool,
    ) -> Self {
        let system_update_id = snapshot.revision.clamp(1, u32::MAX as u64) as u32;
        Self {
            snapshot,
            base_url: base_url.trim_end_matches('/'),
            friendly_name,
            transcoding_enabled,
            system_update_id,
        }
    }
}

/// Result of a Browse or Search action.
#[derive(Debug, Clone)]
pub struct ListingResult {
    pub didl: String,
    pub number_returned: u32,
    pub total_matches: u32,
    pub update_id: u32,
}

/// Browse flags.
pub const BROWSE_METADATA: &str = "BrowseMetadata";
pub const BROWSE_DIRECT_CHILDREN: &str = "BrowseDirectChildren";

/// Search capabilities advertised via GetSearchCapabilities.
pub fn search_capabilities() -> &'static str {
    "dc:title,upnp:class"
}

/// Sort capabilities advertised via GetSortCapabilities.
pub fn sort_capabilities() -> &'static str {
    "dc:title,dc:date,upnp:class"
}

// ---------------------------------------------------------------------------
// Sorting
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortField {
    Title,
    Date,
    Class,
}

#[derive(Debug, Clone, Copy)]
struct SortKey {
    field: SortField,
    descending: bool,
}

fn parse_sort(criteria: &str) -> Result<Vec<SortKey>, UpnpFault> {
    let criteria = criteria.trim();
    if criteria.is_empty() {
        return Ok(Vec::new());
    }
    let mut keys = Vec::new();
    for raw in criteria.split(',') {
        let part = raw.trim();
        if part.is_empty() {
            continue;
        }
        let (descending, rest) = match part.chars().next() {
            Some('+') => (false, &part[1..]),
            Some('-') => (true, &part[1..]),
            _ => {
                return Err(UpnpFault::with_description(
                    UpnpErrorCode::UnsupportedSortCriteria,
                    format!("Sort criterion '{part}' must start with '+' or '-'"),
                ))
            }
        };
        let field = match rest.trim().to_ascii_lowercase().as_str() {
            "dc:title" => SortField::Title,
            "dc:date" => SortField::Date,
            "upnp:class" => SortField::Class,
            other => {
                return Err(UpnpFault::with_description(
                    UpnpErrorCode::UnsupportedSortCriteria,
                    format!("Unsupported sort property '{other}'"),
                ))
            }
        };
        keys.push(SortKey { field, descending });
        if keys.len() >= 4 {
            break;
        }
    }
    Ok(keys)
}

fn sort_items<'a>(items: &mut Vec<&'a MediaItem>, keys: &[SortKey]) {
    items.sort_by(|a, b| {
        for key in keys {
            let ord = match key.field {
                SortField::Title => a.title.to_lowercase().cmp(&b.title.to_lowercase()),
                SortField::Date => a.modified_ms.cmp(&b.modified_ms),
                SortField::Class => a.kind.upnp_class().cmp(b.kind.upnp_class()),
            };
            let ord = if key.descending { ord.reverse() } else { ord };
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        a.title
            .to_lowercase()
            .cmp(&b.title.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn sort_refs(snapshot: &LibrarySnapshot, refs: &mut Vec<ObjectRef>, keys: &[SortKey]) {
    let mut folders: Vec<usize> = Vec::new();
    let mut items: Vec<usize> = Vec::new();
    for r in refs.drain(..) {
        match r {
            ObjectRef::Folder(i) => folders.push(i),
            ObjectRef::Item(i) => items.push(i),
        }
    }
    folders.sort_by(|a, b| {
        snapshot.folders[*a]
            .title
            .to_lowercase()
            .cmp(&snapshot.folders[*b].title.to_lowercase())
            .then_with(|| snapshot.folders[*a].object_id.cmp(&snapshot.folders[*b].object_id))
    });
    let mut item_refs: Vec<&MediaItem> = items.iter().map(|i| &snapshot.items[*i]).collect();
    sort_items(&mut item_refs, keys);
    // Preserve sorted item order by mapping item ids back to snapshot indices.
    refs.extend(folders.into_iter().map(ObjectRef::Folder));
    let mut id_to_index = std::collections::HashMap::with_capacity(snapshot.items.len());
    for (idx, item) in snapshot.items.iter().enumerate() {
        id_to_index.insert(item.id, idx);
    }
    for item in item_refs {
        if let Some(idx) = id_to_index.get(&item.id) {
            refs.push(ObjectRef::Item(*idx));
        }
    }
}

fn paginate<'a, T>(list: &'a [T], starting_index: usize, requested_count: usize) -> &'a [T] {
    if starting_index >= list.len() {
        return &[];
    }
    let wanted = if requested_count == 0 {
        MAX_RESULT_ITEMS
    } else {
        requested_count.min(MAX_RESULT_ITEMS)
    };
    let end = starting_index.saturating_add(wanted).min(list.len());
    &list[starting_index..end]
}

// ---------------------------------------------------------------------------
// DIDL-Lite
// ---------------------------------------------------------------------------

fn didl_wrap(inner: &str) -> String {
    format!(
        r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" xmlns:dlna="urn:schemas-dlna-org:metadata-1-0/">{inner}</DIDL-Lite>"#
    )
}

fn iso8601_utc(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default()
}

fn didl_container(object_id: &str, parent_id: &str, title: &str, child_count: usize) -> String {
    format!(
        r#"<container id="{id}" parentID="{parent}" restricted="1" childCount="{count}"><dc:title>{title}</dc:title><upnp:class>object.container.storageFolder</upnp:class></container>"#,
        id = escape_attr(object_id),
        parent = escape_attr(parent_id),
        count = child_count,
        title = escape_text(title),
    )
}

/// DLNA additional-info field (4th protocolInfo component).
pub fn dlna_features(item: &MediaItem, transcoded: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !transcoded {
        if let Some(profile) = item.dlna_profile() {
            parts.push(format!("DLNA.ORG_PN={profile}"));
        }
    }
    parts.push(format!(
        "DLNA.ORG_OP={}",
        if transcoded { "00" } else { "01" }
    ));
    parts.push(format!(
        "DLNA.ORG_CI={}",
        if transcoded { "1" } else { "0" }
    ));
    parts.push(DIDL_FLAGS.to_string());
    parts.join(";")
}

/// Full `protocolInfo` value for a resource.
pub fn protocol_info(item: &MediaItem, transcoded: bool) -> String {
    let mime = if transcoded { "video/mp4" } else { item.mime.as_str() };
    format!("http-get:*:{mime}:{}", dlna_features(item, transcoded))
}

/// Public URL for the original file (with filename suffix for client compatibility).
pub fn direct_media_url(base_url: &str, item: &MediaItem) -> String {
    format!(
        "{}/media/{}/{}",
        base_url.trim_end_matches('/'),
        item.id,
        encode_url_segment(&item.name)
    )
}

/// DIDL-Lite document describing one item. Used as `CurrentURIMetaData` when
/// pushing media to a renderer through AVTransport.
pub fn item_metadata_xml(ctx: &ContentDirectoryContext<'_>, item: &MediaItem) -> String {
    didl_wrap(&didl_item(ctx, item))
}

fn didl_item(ctx: &ContentDirectoryContext<'_>, item: &MediaItem) -> String {
    let mut attrs = String::new();
    attrs.push_str(&format!(
        r#" protocolInfo="{}""#,
        escape_attr(&protocol_info(item, false))
    ));
    attrs.push_str(&format!(r#" size="{}""#, item.size));
    if let Some(duration) = item.duration_ms {
        if duration > 0 {
            attrs.push_str(&format!(r#" duration="{}""#, format_upnp_duration(duration)));
        }
    }
    if let (Some(w), Some(h)) = (item.width, item.height) {
        if w > 0 && h > 0 {
            attrs.push_str(&format!(r#" resolution="{w}x{h}""#));
        }
    }
    if let Some(bitrate) = item.bitrate {
        if bitrate > 0 {
            // DIDL-Lite `bitrate` is in bytes per second.
            attrs.push_str(&format!(r#" bitrate="{}""#, bitrate / 8));
        }
    }

    let mut inner = format!(
        "<dc:title>{}</dc:title><dc:date>{}</dc:date><upnp:class>{}</upnp:class>",
        escape_text(&item.title),
        iso8601_utc(item.modified_ms),
        item.kind.upnp_class()
    );
    inner.push_str(&format!(
        "<res{attrs}>{}</res>",
        escape_text(&direct_media_url(ctx.base_url, item))
    ));

    // Optional transcoded resource for devices that cannot decode the original.
    if ctx.transcoding_enabled && item.kind == MediaKind::Video && item.mime != "video/mp4" {
        let transcode_url = format!(
            "{}/transcode/{}/{}",
            ctx.base_url,
            item.id,
            encode_url_segment(&format!("{}.mp4", item.title))
        );
        let mut t_attrs = format!(
            r#" protocolInfo="{}""#,
            escape_attr(&protocol_info(item, true))
        );
        if let Some(duration) = item.duration_ms {
            if duration > 0 {
                t_attrs.push_str(&format!(r#" duration="{}""#, format_upnp_duration(duration)));
            }
        }
        inner.push_str(&format!(
            "<res{t_attrs}>{}</res>",
            escape_text(&transcode_url)
        ));
    }

    format!(
        r#"<item id="{id}" parentID="{parent}" restricted="1">{inner}</item>"#,
        id = escape_attr(&item.object_id),
        parent = escape_attr(&item.parent_id),
    )
}

fn object_didl(ctx: &ContentDirectoryContext<'_>, object_ref: ObjectRef) -> String {
    match object_ref {
        ObjectRef::Folder(i) => {
            let folder = &ctx.snapshot.folders[i];
            didl_container(
                &folder.object_id,
                &folder.parent_id,
                &folder.title,
                folder.child_count(),
            )
        }
        ObjectRef::Item(i) => didl_item(ctx, &ctx.snapshot.items[i]),
    }
}

fn root_didl(ctx: &ContentDirectoryContext<'_>) -> String {
    let count = ctx.snapshot.children_of(ROOT_OBJECT_ID).len();
    didl_container(ROOT_OBJECT_ID, "-1", ctx.friendly_name, count)
}

// ---------------------------------------------------------------------------
// Browse
// ---------------------------------------------------------------------------

/// Execute a Browse action.
pub fn browse(
    ctx: &ContentDirectoryContext<'_>,
    object_id: &str,
    browse_flag: &str,
    starting_index: usize,
    requested_count: usize,
    sort_criteria: &str,
) -> Result<ListingResult, UpnpFault> {
    let sort_keys = parse_sort(sort_criteria)?;
    let object_id = object_id.trim();

    if browse_flag != BROWSE_METADATA && browse_flag != BROWSE_DIRECT_CHILDREN {
        return Err(UpnpFault::with_description(
            UpnpErrorCode::InvalidArgs,
            format!("Invalid BrowseFlag '{browse_flag}'"),
        ));
    }

    if object_id == ROOT_OBJECT_ID {
        if browse_flag == BROWSE_METADATA {
            return Ok(ListingResult {
                didl: didl_wrap(&root_didl(ctx)),
                number_returned: 1,
                total_matches: 1,
                update_id: ctx.system_update_id,
            });
        }
        let mut children: Vec<ObjectRef> = ctx.snapshot.children_of(ROOT_OBJECT_ID).to_vec();
        sort_refs(ctx.snapshot, &mut children, &sort_keys);
        let total = children.len();
        let page = paginate(&children, starting_index, requested_count);
        let inner: String = page
            .iter()
            .map(|r| object_didl(ctx, *r))
            .collect::<Vec<_>>()
            .join("");
        return Ok(ListingResult {
            didl: didl_wrap(&inner),
            number_returned: page.len() as u32,
            total_matches: total as u32,
            update_id: ctx.system_update_id,
        });
    }

    let Some(object_ref) = ctx.snapshot.by_object.get(object_id).copied() else {
        return Err(UpnpFault::with_description(
            UpnpErrorCode::NoSuchObject,
            format!("Object '{object_id}' was not found"),
        ));
    };

    match object_ref {
        ObjectRef::Item(i) => {
            if browse_flag != BROWSE_METADATA {
                return Err(UpnpFault::with_description(
                    UpnpErrorCode::NoSuchObject,
                    "Items have no children",
                ));
            }
            let item = &ctx.snapshot.items[i];
            Ok(ListingResult {
                didl: didl_wrap(&didl_item(ctx, item)),
                number_returned: 1,
                total_matches: 1,
                update_id: ctx.system_update_id,
            })
        }
        ObjectRef::Folder(i) => {
            let folder: &MediaFolder = &ctx.snapshot.folders[i];
            if browse_flag == BROWSE_METADATA {
                let inner = didl_container(
                    &folder.object_id,
                    &folder.parent_id,
                    &folder.title,
                    folder.child_count(),
                );
                return Ok(ListingResult {
                    didl: didl_wrap(&inner),
                    number_returned: 1,
                    total_matches: 1,
                    update_id: ctx.system_update_id,
                });
            }
            let mut children: Vec<ObjectRef> =
                ctx.snapshot.children_of(&folder.object_id).to_vec();
            sort_refs(ctx.snapshot, &mut children, &sort_keys);
            let total = children.len();
            let page = paginate(&children, starting_index, requested_count);
            let inner: String = page
                .iter()
                .map(|r| object_didl(ctx, *r))
                .collect::<Vec<_>>()
                .join("");
            Ok(ListingResult {
                didl: didl_wrap(&inner),
                number_returned: page.len() as u32,
                total_matches: total as u32,
                update_id: ctx.system_update_id,
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum SearchTerm {
    TitleContains(String),
    ClassEquals { value: String, derived: bool },
    Never,
}

#[derive(Debug, Clone)]
struct SearchQuery {
    any: bool,
    /// OR of AND groups.
    groups: Vec<Vec<SearchTerm>>,
}

fn extract_quoted(input: &str) -> Option<String> {
    let start = input.find('"')?;
    let mut out = String::new();
    let mut chars = input[start + 1..].chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            }
            '"' => return Some(out),
            c => out.push(c),
        }
    }
    None
}

fn parse_search(criteria: &str) -> Result<SearchQuery, UpnpFault> {
    let trimmed = criteria.trim();
    if trimmed.is_empty() || trimmed == "*" {
        return Ok(SearchQuery {
            any: true,
            groups: Vec::new(),
        });
    }
    let lower = trimmed.to_ascii_lowercase();
    let or_parts = split_keyword(&lower, " or ");
    let mut groups = Vec::new();
    for group in or_parts {
        let and_parts = split_keyword(&group, " and ");
        let mut terms = Vec::new();
        for clause in and_parts {
            let clause = clause.trim().trim_start_matches('(').trim_end_matches(')').trim();
            if clause == "*" {
                continue;
            }
            if clause.starts_with("dc:title") {
                if !clause.contains("contains") && !clause.contains('=') {
                    return Err(UpnpFault::new(UpnpErrorCode::UnsupportedSearchCriteria));
                }
                let Some(value) = extract_quoted(clause) else {
                    return Err(UpnpFault::new(UpnpErrorCode::UnsupportedSearchCriteria));
                };
                let value = value.trim().to_lowercase();
                if value.is_empty() {
                    return Err(UpnpFault::new(UpnpErrorCode::UnsupportedSearchCriteria));
                }
                terms.push(SearchTerm::TitleContains(value));
            } else if clause.starts_with("upnp:class") {
                let derived = clause.contains("derivedfrom");
                if !derived && !clause.contains('=') {
                    return Err(UpnpFault::new(UpnpErrorCode::UnsupportedSearchCriteria));
                }
                let Some(value) = extract_quoted(clause) else {
                    return Err(UpnpFault::new(UpnpErrorCode::UnsupportedSearchCriteria));
                };
                terms.push(SearchTerm::ClassEquals {
                    value: value.trim().to_lowercase(),
                    derived,
                });
            } else if clause.starts_with("dc:creator") || clause.starts_with("upnp:artist") {
                // Supported syntax but no creator metadata is indexed: matches nothing.
                terms.push(SearchTerm::Never);
            } else {
                return Err(UpnpFault::with_description(
                    UpnpErrorCode::UnsupportedSearchCriteria,
                    format!("Unsupported search clause: {clause}"),
                ));
            }
        }
        groups.push(terms);
    }
    Ok(SearchQuery { any: false, groups })
}

fn split_keyword<'a>(input: &'a str, keyword: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut rest = input;
    while let Some(pos) = rest.find(keyword) {
        parts.push(rest[..pos].to_string());
        rest = &rest[pos + keyword.len()..];
    }
    parts.push(rest.to_string());
    parts
}

fn matches_query(item: &MediaItem, query: &SearchQuery) -> bool {
    if query.any {
        return true;
    }
    let title = item.title.to_lowercase();
    let name = item.name.to_lowercase();
    let class = item.kind.upnp_class().to_lowercase();
    query.groups.iter().any(|group| {
        !group.is_empty()
            && group.iter().all(|term| match term {
                SearchTerm::TitleContains(value) => title.contains(value) || name.contains(value),
                SearchTerm::ClassEquals { value, derived } => {
                    if *derived {
                        class == *value
                            || class.starts_with(&format!("{value}."))
                            || value.starts_with(&format!("{class}."))
                    } else {
                        class == *value
                    }
                }
                SearchTerm::Never => false,
            })
    })
}

/// Execute a Search action.
pub fn search(
    ctx: &ContentDirectoryContext<'_>,
    container_id: &str,
    criteria: &str,
    starting_index: usize,
    requested_count: usize,
    sort_criteria: &str,
) -> Result<ListingResult, UpnpFault> {
    let sort_keys = parse_sort(sort_criteria)?;
    let query = parse_search(criteria)?;

    let container_path: Option<&Path> = if container_id.trim() == ROOT_OBJECT_ID {
        None
    } else {
        match ctx.snapshot.by_object.get(container_id.trim()) {
            Some(ObjectRef::Folder(i)) => Some(ctx.snapshot.folders[*i].path.as_path()),
            Some(ObjectRef::Item(_)) => {
                return Err(UpnpFault::with_description(
                    UpnpErrorCode::NoSuchContainer,
                    "Search container must be a container object",
                ))
            }
            None => {
                return Err(UpnpFault::with_description(
                    UpnpErrorCode::NoSuchContainer,
                    format!("Container '{container_id}' was not found"),
                ))
            }
        }
    };

    let mut matches: Vec<&MediaItem> = ctx
        .snapshot
        .items
        .iter()
        .filter(|item| {
            container_path
                .map(|p| item.path.starts_with(p))
                .unwrap_or(true)
                && matches_query(item, &query)
        })
        .collect();
    sort_items(&mut matches, &sort_keys);
    let total = matches.len();
    let page = paginate(&matches, starting_index, requested_count);
    let inner: String = page.iter().map(|item| didl_item(ctx, item)).collect();
    Ok(ListingResult {
        didl: didl_wrap(&inner),
        number_returned: page.len() as u32,
        total_matches: total as u32,
        update_id: ctx.system_update_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::media_index::LibrarySnapshot;
    use std::path::PathBuf;

    fn item(id: i64, root: &str, rel: &str, title: &str, modified_ms: i64) -> MediaItem {
        let path = PathBuf::from(root).join(rel);
        MediaItem {
            id,
            object_id: format!("file:{id}"),
            parent_id: String::new(),
            name: path.file_name().unwrap().to_string_lossy().to_string(),
            path,
            root: PathBuf::from(root),
            title: title.into(),
            size: 1_000_000,
            modified_ms,
            mime: "video/mp4".into(),
            kind: MediaKind::Video,
            duration_ms: Some(65_000),
            width: Some(1280),
            height: Some(720),
            video_codec: Some("H.264".into()),
            audio_codec: Some("AAC".into()),
            container: Some("MP4".into()),
            bitrate: Some(4_000_000),
            frame_rate: Some(30.0),
        }
    }

    fn fixture() -> LibrarySnapshot {
        let root = PathBuf::from("/media");
        let items = vec![
            item(1, "/media", "b movie.mp4", "B Movie", 2000),
            item(2, "/media", "a & c.mp4", "A & C", 3000),
            item(3, "/media", "sub/z clip.mp4", "Z Clip", 1000),
            item(4, "/media", "sub/alpha.mp4", "Alpha", 4000),
        ];
        LibrarySnapshot::build(items, &[root], 42)
    }

    fn ctx(snapshot: &LibrarySnapshot) -> ContentDirectoryContext<'_> {
        ContentDirectoryContext::new(snapshot, "http://192.168.1.10:8200/", "Test Server", false)
    }

    #[test]
    fn browse_root_lists_folders_first() {
        let snap = fixture();
        let c = ctx(&snap);
        // The root container lists the configured media roots as top-level folders.
        let res = browse(&c, "0", BROWSE_DIRECT_CHILDREN, 0, 0, "").unwrap();
        assert_eq!(res.total_matches, 1);
        assert_eq!(res.number_returned, 1);
        assert_eq!(res.update_id, 42);
        assert!(res.didl.starts_with("<DIDL-Lite"));
        assert_eq!(res.didl.matches("<container").count(), 1);

        let root_folder = snap
            .folders
            .iter()
            .find(|f| f.path == PathBuf::from("/media"))
            .unwrap();
        let children = browse(&c, &root_folder.object_id, BROWSE_DIRECT_CHILDREN, 0, 0, "").unwrap();
        assert_eq!(children.total_matches, 3); // sub folder + 2 root items
        assert_eq!(children.number_returned, 3);
        // Folder must come before items.
        let folder_pos = children.didl.find("<container").unwrap();
        let item_pos = children.didl.find("<item").unwrap();
        assert!(folder_pos < item_pos);
        assert!(children.didl.contains("A &amp; C"));
    }

    #[test]
    fn browse_metadata_and_paging() {
        let snap = fixture();
        let c = ctx(&snap);
        let meta = browse(&c, "0", BROWSE_METADATA, 0, 0, "").unwrap();
        assert!(meta.didl.contains("parentID=\"-1\""));
        assert!(meta.didl.contains("Test Server"));
        assert_eq!(meta.number_returned, 1);

        let sub = snap.folders.iter().find(|f| f.title == "sub").unwrap();
        let all = browse(&c, &sub.object_id, BROWSE_DIRECT_CHILDREN, 0, 0, "").unwrap();
        assert_eq!(all.total_matches, 2);
        assert!(all.didl.find("Alpha").unwrap() < all.didl.find("Z Clip").unwrap());

        let sorted =
            browse(&c, &sub.object_id, BROWSE_DIRECT_CHILDREN, 0, 0, "-dc:title").unwrap();
        assert!(sorted.didl.find("Z Clip").unwrap() < sorted.didl.find("Alpha").unwrap());

        let page = browse(&c, &sub.object_id, BROWSE_DIRECT_CHILDREN, 1, 1, "+dc:title").unwrap();
        assert_eq!(page.number_returned, 1);
        assert_eq!(page.total_matches, 2);
        assert!(page.didl.contains("Z Clip"));
        assert!(!page.didl.contains("Alpha"));
    }

    #[test]
    fn browse_item_metadata_has_dlna_res() {
        let snap = fixture();
        let c = ctx(&snap);
        let item = snap.items.iter().find(|i| i.title == "A & C").unwrap();
        let res = browse(&c, &item.object_id, BROWSE_METADATA, 0, 0, "").unwrap();
        assert!(res.didl.contains("protocolInfo=\"http-get:*:video/mp4:DLNA.ORG_PN=AVC_MP4_MP_HD_720p_AAC;DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS="));
        assert!(res.didl.contains("duration=\"0:01:05.000\""));
        assert!(res.didl.contains("resolution=\"1280x720\""));
        assert!(res.didl.contains("/media/2/a%20%26%20c.mp4"));
        assert!(res.didl.contains("bitrate=\"500000\""));
    }

    #[test]
    fn browse_errors() {
        let snap = fixture();
        let c = ctx(&snap);
        let err = browse(&c, "dir:missing", BROWSE_DIRECT_CHILDREN, 0, 0, "").unwrap_err();
        assert_eq!(err.code, UpnpErrorCode::NoSuchObject);
        let err = browse(&c, "0", BROWSE_DIRECT_CHILDREN, 0, 0, "+dc:creator").unwrap_err();
        assert_eq!(err.code, UpnpErrorCode::UnsupportedSortCriteria);
        let item_id = &snap.items[0].object_id;
        let err = browse(&c, item_id, BROWSE_DIRECT_CHILDREN, 0, 0, "").unwrap_err();
        assert_eq!(err.code, UpnpErrorCode::NoSuchObject);
    }

    #[test]
    fn search_title_class_and_sort() {
        let snap = fixture();
        let c = ctx(&snap);
        let res = search(&c, "0", "dc:title contains \"movie\"", 0, 0, "").unwrap();
        assert_eq!(res.total_matches, 1);
        assert!(res.didl.contains("B Movie"));

        let res = search(
            &c,
            "0",
            "upnp:class derivedfrom \"object.item.videoItem\" and dc:title contains \"a\"",
            0,
            0,
            "-dc:date",
        )
        .unwrap();
        // "Alpha" (in sub) and "A & C" and "B Movie" contain 'a'; newest first.
        assert!(res.total_matches >= 2);
        let first = res.didl.find("<item").unwrap();
        let alpha = res.didl[first..].find("Alpha");
        let bmovie = res.didl[first..].find("B Movie");
        if let (Some(a), Some(b)) = (alpha, bmovie) {
            assert!(a < b);
        }

        let res = search(&c, "0", "dc:title = \"A & C\"", 0, 0, "").unwrap();
        assert_eq!(res.total_matches, 1);
    }

    #[test]
    fn search_unsupported_criteria() {
        let snap = fixture();
        let c = ctx(&snap);
        let err = search(&c, "0", "foo:bar = \"x\"", 0, 0, "").unwrap_err();
        assert_eq!(err.code, UpnpErrorCode::UnsupportedSearchCriteria);
        let err = search(&c, "dir:nope", "*", 0, 0, "").unwrap_err();
        assert_eq!(err.code, UpnpErrorCode::NoSuchContainer);
    }

    #[test]
    fn transcode_resource_is_optional() {
        let snap = fixture();
        let mut c = ContentDirectoryContext::new(&snap, "http://10.0.0.2:8200", "S", true);
        let item = &snap.items[0];
        let didl = didl_item(&c, item);
        assert_eq!(didl.matches("<res ").count(), 1);
        // Only non-MP4 video gets a transcoded resource.
        c.transcoding_enabled = true;
        let mut mkv = item.clone();
        mkv.mime = "video/x-matroska".into();
        mkv.path = PathBuf::from("/media/a.mkv");
        let didl = didl_item(&c, &mkv);
        assert_eq!(didl.matches("<res ").count(), 2);
        assert!(didl.contains("/transcode/"));
        assert!(didl.contains("DLNA.ORG_CI=1"));
    }
}
