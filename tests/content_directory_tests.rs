//! Integration tests for ContentDirectory (Browse/Search/DIDL-Lite), the
//! ConnectionManager and registrar SOAP services, SOAP error handling and the
//! non-media HTTP routes.

mod common;

use std::path::{Path, PathBuf};

use common::{
    field, raw_soap_post, soap_post, xml_attrs, xml_text, xml_texts, TestServer, CD_CONTROL,
    CD_SERVICE, CM_CONTROL, CM_SERVICE, REGISTRAR_CONTROL, REGISTRAR_SERVICE,
};
use dlna_luna::core::errors::UpnpErrorCode;
use dlna_luna::dlna::content_directory::{
    browse, direct_media_url, item_metadata_xml, search, ContentDirectoryContext, BROWSE_DIRECT_CHILDREN,
    BROWSE_METADATA,
};
use dlna_luna::library::media_index::{folder_object_id, LibrarySnapshot};
use dlna_luna::streaming::controller::parse_soap_response;

// ---------------------------------------------------------------------------
// Fixture for pure ContentDirectory tests
// ---------------------------------------------------------------------------

fn fixture() -> LibrarySnapshot {
    let root = PathBuf::from("/media");

    let mut video = common::media_item(
        1,
        &root,
        Path::new("/media/b movie.mp4"),
        "b movie",
        "video/mp4",
        2_000_000,
        1_700_000_001_000,
    );
    video.duration_ms = Some(65_000);
    video.width = Some(1920);
    video.height = Some(1080);
    video.video_codec = Some("H.264".into());
    video.audio_codec = Some("AAC".into());
    video.container = Some("MP4".into());
    video.bitrate = Some(8_000_000);

    let mut audio = common::media_item(
        2,
        &root,
        Path::new("/media/a & c.mp3"),
        "a & c",
        "audio/mpeg",
        5_000_000,
        1_700_000_003_000,
    );
    audio.duration_ms = Some(180_000);
    audio.audio_codec = Some("MP3".into());
    audio.container = Some("MP3".into());

    let mut clip = common::media_item(
        3,
        &root,
        Path::new("/media/sub/z clip.mp4"),
        "z clip",
        "video/mp4",
        1_000_000,
        1_700_000_002_000,
    );
    clip.duration_ms = Some(30_000);
    clip.width = Some(1280);
    clip.height = Some(720);
    clip.video_codec = Some("H.264".into());
    clip.audio_codec = Some("AAC".into());

    let mut mkv = common::media_item(
        4,
        &root,
        Path::new("/media/sub/alpha.mkv"),
        "alpha",
        "video/x-matroska",
        3_000_000,
        1_700_000_004_000,
    );
    mkv.duration_ms = Some(300_000);
    mkv.width = Some(1920);
    mkv.height = Some(1080);
    mkv.video_codec = Some("H.265/HEVC".into());
    mkv.audio_codec = Some("AC-3".into());

    // Not under any configured root: must be dropped by the snapshot builder.
    let orphan = common::media_item(
        5,
        &PathBuf::from("/elsewhere"),
        Path::new("/elsewhere/orphan.mp4"),
        "orphan",
        "video/mp4",
        100,
        1_700_000_000_000,
    );

    LibrarySnapshot::build(
        vec![video, audio, clip, mkv, orphan],
        &[root],
        7,
    )
}

fn ctx<'a>(snapshot: &'a LibrarySnapshot, base_url: &'a str, transcoding: bool) -> ContentDirectoryContext<'a> {
    ContentDirectoryContext::new(snapshot, base_url, "Test Library", transcoding)
}

// ---------------------------------------------------------------------------
// Browse
// ---------------------------------------------------------------------------

#[test]
fn browse_root_lists_configured_roots_as_folders() {
    let snap = fixture();
    assert_eq!(snap.items.len(), 4, "orphan item must be dropped");
    let root_id = folder_object_id(Path::new("/media"));
    let sub_id = folder_object_id(Path::new("/media/sub"));
    let c = ctx(&snap, "http://192.168.1.10:8200", false);

    // Root container: metadata.
    let meta = browse(&c, "0", BROWSE_METADATA, 0, 0, "").unwrap();
    assert_eq!(meta.number_returned, 1);
    assert_eq!(meta.total_matches, 1);
    assert_eq!(meta.update_id, 7);
    let containers = xml_attrs(&meta.didl, "container");
    assert_eq!(containers.len(), 1);
    assert_eq!(containers[0].get("id").unwrap(), "0");
    assert_eq!(containers[0].get("parentID").unwrap(), "-1");
    assert_eq!(containers[0].get("childCount").unwrap(), "1");
    assert_eq!(xml_text(&meta.didl, "title").as_deref(), Some("Test Library"));

    // Root container: children = the single configured root folder.
    let listing = browse(&c, "0", BROWSE_DIRECT_CHILDREN, 0, 0, "").unwrap();
    assert_eq!(listing.number_returned, 1);
    assert_eq!(listing.total_matches, 1);
    assert_eq!(xml_texts(&listing.didl, "title"), vec!["media"]);
    let containers = xml_attrs(&listing.didl, "container");
    assert_eq!(containers[0].get("id").unwrap(), &root_id);
    assert_eq!(containers[0].get("parentID").unwrap(), "0");
    assert_eq!(containers[0].get("childCount").unwrap(), "3");
    assert_eq!(
        xml_text(&listing.didl, "class").as_deref(),
        Some("object.container.storageFolder")
    );

    // Root folder: subfolder first, then items sorted by title; XML escaping.
    let folder = browse(&c, &root_id, BROWSE_DIRECT_CHILDREN, 0, 0, "").unwrap();
    assert_eq!(folder.number_returned, 3);
    assert_eq!(folder.total_matches, 3);
    assert_eq!(
        xml_texts(&folder.didl, "title"),
        vec!["sub", "a & c", "b movie"]
    );
    assert!(folder.didl.contains("<dc:title>a &amp; c</dc:title>"));
    let containers = xml_attrs(&folder.didl, "container");
    assert_eq!(containers.len(), 1);
    assert_eq!(containers[0].get("id").unwrap(), &sub_id);
    assert_eq!(containers[0].get("parentID").unwrap(), &root_id);
    assert_eq!(containers[0].get("childCount").unwrap(), "2");
    let items = xml_attrs(&folder.didl, "item");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].get("id").unwrap(), "file:2");
    assert_eq!(items[0].get("parentID").unwrap(), &root_id);
    assert_eq!(items[1].get("id").unwrap(), "file:1");

    // Subfolder: its two items.
    let sub = browse(&c, &sub_id, BROWSE_DIRECT_CHILDREN, 0, 0, "").unwrap();
    assert_eq!(sub.number_returned, 2);
    assert_eq!(xml_texts(&sub.didl, "title"), vec!["alpha", "z clip"]);
    let classes = xml_texts(&sub.didl, "class");
    assert_eq!(classes, vec!["object.item.videoItem", "object.item.videoItem"]);
}

#[test]
fn browse_pagination_sorting_and_faults() {
    let snap = fixture();
    let root_id = folder_object_id(Path::new("/media"));
    let c = ctx(&snap, "http://192.168.1.10:8200", false);

    // Pagination keeps folders first.
    let page = browse(&c, &root_id, BROWSE_DIRECT_CHILDREN, 1, 1, "").unwrap();
    assert_eq!(page.number_returned, 1);
    assert_eq!(page.total_matches, 3);
    assert_eq!(xml_texts(&page.didl, "title"), vec!["a & c"]);

    // Starting past the end returns no objects but the real total.
    let empty = browse(&c, &root_id, BROWSE_DIRECT_CHILDREN, 10, 5, "").unwrap();
    assert_eq!(empty.number_returned, 0);
    assert_eq!(empty.total_matches, 3);
    assert!(xml_attrs(&empty.didl, "item").is_empty());
    assert!(xml_attrs(&empty.didl, "container").is_empty());

    // RequestedCount=0 means "all remaining".
    let all = browse(&c, &root_id, BROWSE_DIRECT_CHILDREN, 0, 0, "").unwrap();
    assert_eq!(all.number_returned, 3);

    // Descending title sort keeps folders first but reverses items.
    let desc = browse(&c, &root_id, BROWSE_DIRECT_CHILDREN, 0, 0, "-dc:title").unwrap();
    assert_eq!(
        xml_texts(&desc.didl, "title"),
        vec!["sub", "b movie", "a & c"]
    );

    // Sorting by class puts audio before video.
    let by_class = browse(&c, &root_id, BROWSE_DIRECT_CHILDREN, 0, 0, "+upnp:class").unwrap();
    assert_eq!(
        xml_texts(&by_class.didl, "title"),
        vec!["sub", "a & c", "b movie"]
    );

    // Sorting by date (modified_ms): 1 -> ...001000, 2 -> ...003000.
    let by_date = browse(&c, &root_id, BROWSE_DIRECT_CHILDREN, 0, 0, "-dc:date").unwrap();
    assert_eq!(
        xml_texts(&by_date.didl, "title"),
        vec!["sub", "a & c", "b movie"]
    );

    // Unsupported sort property -> 709.
    let err = browse(&c, &root_id, BROWSE_DIRECT_CHILDREN, 0, 0, "+dc:creator").unwrap_err();
    assert_eq!(err.code, UpnpErrorCode::UnsupportedSortCriteria);
    assert_eq!(err.code as u16, 709);
    let err = browse(&c, &root_id, BROWSE_DIRECT_CHILDREN, 0, 0, "dc:title").unwrap_err();
    assert_eq!(err.code as u16, 709);

    // Unknown object -> 701.
    let err = browse(&c, "file:999", BROWSE_METADATA, 0, 0, "").unwrap_err();
    assert_eq!(err.code, UpnpErrorCode::NoSuchObject);
    assert_eq!(err.code as u16, 701);

    // Items have no children.
    let err = browse(&c, "file:1", BROWSE_DIRECT_CHILDREN, 0, 0, "").unwrap_err();
    assert_eq!(err.code as u16, 701);

    // Invalid BrowseFlag -> 402.
    let err = browse(&c, "0", "BrowseEverything", 0, 0, "").unwrap_err();
    assert_eq!(err.code, UpnpErrorCode::InvalidArgs);
    assert_eq!(err.code as u16, 402);

    // Item metadata.
    let item = browse(&c, "file:1", BROWSE_METADATA, 0, 0, "").unwrap();
    assert_eq!(item.number_returned, 1);
    let items = xml_attrs(&item.didl, "item");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].get("id").unwrap(), "file:1");
    assert_eq!(items[0].get("parentID").unwrap(), &root_id);
    assert_eq!(items[0].get("restricted").unwrap(), "1");
}

#[test]
fn item_metadata_reflects_dlna_profile_and_resources() {
    let snap = fixture();
    let base = "http://192.168.1.10:8200/";
    let c = ctx(&snap, base, false);
    let flags = "DLNA.ORG_FLAGS=01700000000000000000000000000000";

    // H.264 + AAC 1080p MP4: confident DLNA profile, full metadata.
    let mp4 = snap.item_by_id(1).unwrap();
    let xml = item_metadata_xml(&c, mp4);
    assert!(xml.starts_with("<DIDL-Lite"));
    let res = xml_attrs(&xml, "res");
    assert_eq!(res.len(), 1);
    assert_eq!(
        res[0].get("protocolInfo").unwrap(),
        &format!("http-get:*:video/mp4:DLNA.ORG_PN=AVC_MP4_MP_HD_720p_AAC;DLNA.ORG_OP=01;DLNA.ORG_CI=0;{flags}")
    );
    assert_eq!(res[0].get("size").unwrap(), "2000000");
    assert_eq!(res[0].get("duration").unwrap(), "0:01:05.000");
    assert_eq!(res[0].get("resolution").unwrap(), "1920x1080");
    assert_eq!(res[0].get("bitrate").unwrap(), "1000000");
    assert_eq!(
        xml_text(&xml, "res").as_deref(),
        Some("http://192.168.1.10:8200/media/1/b%20movie.mp4")
    );
    assert_eq!(direct_media_url(base, mp4), "http://192.168.1.10:8200/media/1/b%20movie.mp4");
    assert_eq!(xml_text(&xml, "class").as_deref(), Some("object.item.videoItem"));
    assert_eq!(xml_text(&xml, "title").as_deref(), Some("b movie"));
    assert_eq!(xml_text(&xml, "date").as_deref(), Some("2023-11-14T22:13:21Z"));

    // Audio class and MIME.
    let mp3 = snap.item_by_id(2).unwrap();
    let audio_xml = item_metadata_xml(&c, mp3);
    assert_eq!(xml_text(&audio_xml, "class").as_deref(), Some("object.item.audioItem.musicTrack"));
    let audio_res = xml_attrs(&audio_xml, "res");
    assert!(audio_res[0]
        .get("protocolInfo")
        .unwrap()
        .starts_with("http-get:*:audio/mpeg:DLNA.ORG_OP=01;DLNA.ORG_CI=0;"));
    assert!(!audio_res[0].get("protocolInfo").unwrap().contains("DLNA.ORG_PN="));

    // MKV with HEVC: never claims a DLNA profile; single resource without transcoding.
    let mkv = snap.item_by_id(4).unwrap();
    let mkv_xml = item_metadata_xml(&c, mkv);
    let mkv_res = xml_attrs(&mkv_xml, "res");
    assert_eq!(mkv_res.len(), 1);
    assert_eq!(
        mkv_res[0].get("protocolInfo").unwrap(),
        &format!("http-get:*:video/x-matroska:DLNA.ORG_OP=01;DLNA.ORG_CI=0;{flags}")
    );
    assert!(xml_text(&mkv_xml, "res").unwrap().ends_with("/media/4/alpha.mkv"));

    // With transcoding enabled a second, transcoded resource appears for
    // non-MP4 video only.
    let ct = ctx(&snap, base, true);
    let mkv_t = item_metadata_xml(&ct, mkv);
    let mkv_t_res = xml_attrs(&mkv_t, "res");
    assert_eq!(mkv_t_res.len(), 2);
    assert_eq!(
        mkv_t_res[1].get("protocolInfo").unwrap(),
        &format!("http-get:*:video/mp4:DLNA.ORG_OP=00;DLNA.ORG_CI=1;{flags}")
    );
    let res_texts = xml_texts(&mkv_t, "res");
    assert_eq!(res_texts[0], "http://192.168.1.10:8200/media/4/alpha.mkv");
    assert_eq!(res_texts[1], "http://192.168.1.10:8200/transcode/4/alpha.mp4");
    assert!(mkv_t_res[1].get("size").is_none());
    assert_eq!(mkv_t_res[1].get("duration").unwrap(), "0:05:00.000");

    assert_eq!(xml_attrs(&item_metadata_xml(&ct, mp4), "res").len(), 1);
    assert_eq!(xml_attrs(&item_metadata_xml(&ct, mp3), "res").len(), 1);
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

#[test]
fn search_supports_title_class_and_scoping() {
    let snap = fixture();
    let root_id = folder_object_id(Path::new("/media"));
    let sub_id = folder_object_id(Path::new("/media/sub"));
    let c = ctx(&snap, "http://192.168.1.10:8200", false);

    // Title contains.
    let r = search(&c, "0", r#"dc:title contains "clip""#, 0, 0, "").unwrap();
    assert_eq!(r.total_matches, 1);
    assert_eq!(xml_texts(&r.didl, "title"), vec!["z clip"]);

    // Title equality uses the same (case-insensitive contains) match.
    let r = search(&c, "0", r#"dc:title = "b movie""#, 0, 0, "").unwrap();
    assert_eq!(xml_texts(&r.didl, "title"), vec!["b movie"]);

    // Class derivedfrom.
    let r = search(&c, "0", r#"upnp:class derivedfrom "object.item.videoItem""#, 0, 0, "").unwrap();
    assert_eq!(r.total_matches, 3);
    assert_eq!(xml_texts(&r.didl, "title"), vec!["alpha", "b movie", "z clip"]);

    // Exact class.
    let r = search(
        &c,
        "0",
        r#"upnp:class = "object.item.audioItem.musicTrack""#,
        0,
        0,
        "",
    )
    .unwrap();
    assert_eq!(xml_texts(&r.didl, "title"), vec!["a & c"]);

    // Creator/artist clauses are accepted syntactically but match nothing.
    for criteria in [
        r#"dc:creator = "someone""#,
        r#"upnp:artist contains "someone""#,
    ] {
        let r = search(&c, "0", criteria, 0, 0, "").unwrap();
        assert_eq!(r.total_matches, 0, "criteria {criteria}");
        assert!(xml_attrs(&r.didl, "item").is_empty());
    }

    // AND / OR combinations.
    let r = search(
        &c,
        "0",
        r#"dc:title contains "alpha" and upnp:class derivedfrom "object.item.videoItem""#,
        0,
        0,
        "",
    )
    .unwrap();
    assert_eq!(xml_texts(&r.didl, "title"), vec!["alpha"]);
    let r = search(
        &c,
        "0",
        r#"dc:title contains "alpha" or dc:title contains "clip""#,
        0,
        0,
        "",
    )
    .unwrap();
    assert_eq!(xml_texts(&r.didl, "title"), vec!["alpha", "z clip"]);

    // Wildcard and empty criteria return everything.
    for criteria in ["*", ""] {
        let r = search(&c, "0", criteria, 0, 0, "").unwrap();
        assert_eq!(r.total_matches, 4, "criteria {criteria:?}");
    }

    // Unsupported criteria -> 708.
    for criteria in [
        r#"upnp:album = "x""#,
        r#"dc:title contains "x" and upnp:album = "y""#,
        "dc:title contains",
        "dc:title contains \"\"",
    ] {
        let err = search(&c, "0", criteria, 0, 0, "").unwrap_err();
        assert_eq!(err.code, UpnpErrorCode::UnsupportedSearchCriteria, "criteria {criteria}");
        assert_eq!(err.code as u16, 708);
    }

    // Container scoping.
    let r = search(&c, &sub_id, r#"upnp:class derivedfrom "object.item""#, 0, 0, "").unwrap();
    assert_eq!(xml_texts(&r.didl, "title"), vec!["alpha", "z clip"]);
    let r = search(&c, &root_id, r#"dc:title contains "alpha""#, 0, 0, "").unwrap();
    assert_eq!(r.total_matches, 1);

    // Invalid containers -> 720.
    let err = search(&c, "file:1", "*", 0, 0, "").unwrap_err();
    assert_eq!(err.code, UpnpErrorCode::NoSuchContainer);
    assert_eq!(err.code as u16, 720);
    let err = search(&c, "dir:missing", "*", 0, 0, "").unwrap_err();
    assert_eq!(err.code as u16, 720);

    // Pagination and sorting.
    let r = search(&c, "0", "*", 1, 2, "+dc:title").unwrap();
    assert_eq!(r.number_returned, 2);
    assert_eq!(r.total_matches, 4);
    assert_eq!(xml_texts(&r.didl, "title"), vec!["alpha", "b movie"]);
    let r = search(&c, "0", "*", 0, 0, "-dc:title").unwrap();
    assert_eq!(
        xml_texts(&r.didl, "title"),
        vec!["z clip", "b movie", "alpha", "a & c"]
    );
    let err = search(&c, "0", "*", 0, 0, "+dc:creator").unwrap_err();
    assert_eq!(err.code as u16, 709);
}

// ---------------------------------------------------------------------------
// SOAP over HTTP
// ---------------------------------------------------------------------------

async fn soap_fields(
    response: reqwest::Response,
    expected_status: u16,
) -> (Vec<(String, String)>, String) {
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let ext = response.headers().get("ext").is_some();
    let server = response
        .headers()
        .get("server")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = response.text().await.expect("SOAP response body");
    assert_eq!(status, expected_status, "unexpected status; body: {body}");
    assert!(
        content_type.starts_with("text/xml"),
        "content type: {content_type}"
    );
    assert!(ext, "EXT header missing");
    assert!(server.starts_with("Windows/10.0 UPnP/1.0"));
    let fields = parse_soap_response(&body).unwrap_or_else(|e| panic!("bad SOAP response: {e}\n{body}"));
    (fields, body)
}

async fn soap_fault(response: reqwest::Response, expected_code: u16) -> String {
    let status = response.status().as_u16();
    let body = response.text().await.expect("fault body");
    assert_eq!(status, 500, "expected UPnP fault; body: {body}");
    let err = parse_soap_response(&body).expect_err("fault must not parse as success");
    assert!(
        err.contains(&expected_code.to_string()),
        "expected fault code {expected_code}, got: {err}\n{body}"
    );
    assert_eq!(
        xml_text(&body, "errorCode").as_deref(),
        Some(expected_code.to_string().as_str()),
        "body: {body}"
    );
    assert!(xml_text(&body, "faultstring").as_deref() == Some("UPnPError"));
    err
}

#[tokio::test]
async fn soap_browse_search_and_capabilities_over_http() {
    let video = vec![0u8; 2048];
    let audio = vec![1u8; 1024];
    let server = TestServer::start(&[
        ("Movies/Alpha.mp4", video.as_slice()),
        ("song.mp3", audio.as_slice()),
        ("clip.mkv", video.as_slice()),
    ])
    .await;
    let base = &server.base_url;
    let root_id = folder_object_id(&server.root);

    // Browse root container.
    let resp = soap_post(
        &server.client,
        base,
        CD_CONTROL,
        CD_SERVICE,
        "Browse",
        &[
            ("ObjectID", "0"),
            ("BrowseFlag", "BrowseDirectChildren"),
            ("Filter", "*"),
            ("StartingIndex", "0"),
            ("RequestedCount", "10"),
            ("SortCriteria", ""),
        ],
    )
    .await;
    let (fields, _) = soap_fields(resp, 200).await;
    assert_eq!(field(&fields, "NumberReturned"), Some("1"));
    assert_eq!(field(&fields, "TotalMatches"), Some("1"));
    assert_eq!(field(&fields, "UpdateID"), Some("1"));
    let didl = field(&fields, "Result").expect("Result field").to_string();
    assert!(didl.contains(&format!(r#"<container id="{root_id}" parentID="0""#)));
    assert_eq!(xml_text(&didl, "title").as_deref(), Some("media"));

    // Browse the root folder: folder first, then items sorted by title.
    let resp = soap_post(
        &server.client,
        base,
        CD_CONTROL,
        CD_SERVICE,
        "Browse",
        &[
            ("ObjectID", &root_id),
            ("BrowseFlag", "BrowseDirectChildren"),
            ("Filter", "*"),
            ("StartingIndex", "0"),
            ("RequestedCount", "0"),
            ("SortCriteria", "+dc:title"),
        ],
    )
    .await;
    let (fields, _) = soap_fields(resp, 200).await;
    assert_eq!(field(&fields, "NumberReturned"), Some("3"));
    assert_eq!(field(&fields, "TotalMatches"), Some("3"));
    let didl = field(&fields, "Result").unwrap().to_string();
    assert_eq!(xml_texts(&didl, "title"), vec!["Movies", "clip", "song"]);
    let item_ids: Vec<String> = xml_attrs(&didl, "item")
        .iter()
        .map(|a| a.get("id").cloned().unwrap())
        .collect();
    assert_eq!(item_ids, vec!["file:3", "file:2"]);

    // Browse into the Movies subfolder.
    let movies_id = folder_object_id(&server.root.join("Movies"));
    let resp = soap_post(
        &server.client,
        base,
        CD_CONTROL,
        CD_SERVICE,
        "Browse",
        &[
            ("ObjectID", &movies_id),
            ("BrowseFlag", "BrowseDirectChildren"),
            ("Filter", "*"),
            ("StartingIndex", "0"),
            ("RequestedCount", "10"),
            ("SortCriteria", ""),
        ],
    )
    .await;
    let (fields, _) = soap_fields(resp, 200).await;
    let didl = field(&fields, "Result").unwrap().to_string();
    assert_eq!(xml_texts(&didl, "title"), vec!["Alpha"]);
    let res = xml_attrs(&didl, "res");
    assert!(res[0]
        .get("protocolInfo")
        .unwrap()
        .starts_with("http-get:*:video/mp4:DLNA.ORG_OP=01;DLNA.ORG_CI=0;"));
    assert_eq!(
        xml_text(&didl, "res").as_deref(),
        Some(format!("{base}/media/1/Alpha.mp4").as_str())
    );

    // Search by title over HTTP.
    let resp = soap_post(
        &server.client,
        base,
        CD_CONTROL,
        CD_SERVICE,
        "Search",
        &[
            ("ContainerID", "0"),
            ("SearchCriteria", r#"dc:title contains "alpha""#),
            ("Filter", "*"),
            ("StartingIndex", "0"),
            ("RequestedCount", "10"),
            ("SortCriteria", ""),
        ],
    )
    .await;
    let (fields, _) = soap_fields(resp, 200).await;
    assert_eq!(field(&fields, "NumberReturned"), Some("1"));
    assert_eq!(field(&fields, "TotalMatches"), Some("1"));
    let didl = field(&fields, "Result").unwrap();
    assert_eq!(xml_texts(didl, "title"), vec!["Alpha"]);

    // Search by class over HTTP.
    let resp = soap_post(
        &server.client,
        base,
        CD_CONTROL,
        CD_SERVICE,
        "Search",
        &[
            ("ContainerID", "0"),
            ("SearchCriteria", r#"upnp:class = "object.item.audioItem.musicTrack""#),
            ("Filter", "*"),
            ("StartingIndex", "0"),
            ("RequestedCount", "10"),
            ("SortCriteria", ""),
        ],
    )
    .await;
    let (fields, _) = soap_fields(resp, 200).await;
    assert_eq!(xml_texts(field(&fields, "Result").unwrap(), "title"), vec!["song"]);

    // GetSystemUpdateID and capabilities.
    let (fields, _) = soap_fields(
        soap_post(&server.client, base, CD_CONTROL, CD_SERVICE, "GetSystemUpdateID", &[]).await,
        200,
    )
    .await;
    assert_eq!(field(&fields, "Id"), Some("1"));
    let (fields, _) = soap_fields(
        soap_post(&server.client, base, CD_CONTROL, CD_SERVICE, "GetSearchCapabilities", &[]).await,
        200,
    )
    .await;
    assert_eq!(field(&fields, "SearchCaps"), Some("dc:title,upnp:class"));
    let (fields, _) = soap_fields(
        soap_post(&server.client, base, CD_CONTROL, CD_SERVICE, "GetSortCapabilities", &[]).await,
        200,
    )
    .await;
    assert_eq!(field(&fields, "SortCaps"), Some("dc:title,dc:date,upnp:class"));

    // Search with unsupported criteria -> UPnP 708.
    let resp = soap_post(
        &server.client,
        base,
        CD_CONTROL,
        CD_SERVICE,
        "Search",
        &[
            ("ContainerID", "0"),
            ("SearchCriteria", r#"upnp:album = "x""#),
            ("Filter", "*"),
            ("StartingIndex", "0"),
            ("RequestedCount", "10"),
            ("SortCriteria", ""),
        ],
    )
    .await;
    let err = soap_fault(resp, 708).await;
    assert!(err.contains("708"));

    // Browse unknown object -> 701.
    let resp = soap_post(
        &server.client,
        base,
        CD_CONTROL,
        CD_SERVICE,
        "Browse",
        &[
            ("ObjectID", "file:424242"),
            ("BrowseFlag", "BrowseMetadata"),
            ("Filter", "*"),
            ("StartingIndex", "0"),
            ("RequestedCount", "0"),
            ("SortCriteria", ""),
        ],
    )
    .await;
    soap_fault(resp, 701).await;

    server.stop().await;
}

#[tokio::test]
async fn soap_connection_manager_over_http() {
    let server = TestServer::start(&[("clip.mp4", &[0u8; 128])]).await;
    let base = &server.base_url;

    let (fields, _) = soap_fields(
        soap_post(&server.client, base, CM_CONTROL, CM_SERVICE, "GetProtocolInfo", &[]).await,
        200,
    )
    .await;
    let source = field(&fields, "Source").expect("Source");
    assert!(source.contains("http-get:*:video/mp4:"), "source: {source}");
    assert!(source.contains("http-get:*:audio/mpeg:"), "source: {source}");
    assert!(source.contains("http-get:*:image/jpeg:"), "source: {source}");
    assert!(source.contains("DLNA.ORG_OP=01"));
    assert_eq!(source.matches("http-get:*:video/mp4:").count(), 1);
    assert_eq!(field(&fields, "Sink"), Some(""));

    let (fields, _) = soap_fields(
        soap_post(&server.client, base, CM_CONTROL, CM_SERVICE, "GetCurrentConnectionIDs", &[]).await,
        200,
    )
    .await;
    assert_eq!(field(&fields, "ConnectionIDs"), Some("0"));

    let (fields, _) = soap_fields(
        soap_post(
            &server.client,
            base,
            CM_CONTROL,
            CM_SERVICE,
            "GetCurrentConnectionInfo",
            &[("ConnectionID", "0")],
        )
        .await,
        200,
    )
    .await;
    assert_eq!(field(&fields, "Direction"), Some("Output"));
    assert_eq!(field(&fields, "Status"), Some("OK"));
    assert_eq!(field(&fields, "PeerConnectionID"), Some("-1"));
    assert_eq!(field(&fields, "AVTransportID"), Some("-1"));

    // Unknown connection -> 706; non-numeric -> 706 as well.
    let resp = soap_post(
        &server.client,
        base,
        CM_CONTROL,
        CM_SERVICE,
        "GetCurrentConnectionInfo",
        &[("ConnectionID", "7")],
    )
    .await;
    soap_fault(resp, 706).await;
    let resp = soap_post(
        &server.client,
        base,
        CM_CONTROL,
        CM_SERVICE,
        "GetCurrentConnectionInfo",
        &[("ConnectionID", "abc")],
    )
    .await;
    soap_fault(resp, 706).await;

    // Missing required argument -> 402.
    let resp = soap_post(
        &server.client,
        base,
        CM_CONTROL,
        CM_SERVICE,
        "GetCurrentConnectionInfo",
        &[],
    )
    .await;
    soap_fault(resp, 402).await;

    // Unknown action -> 401.
    let resp = soap_post(
        &server.client,
        base,
        CM_CONTROL,
        CM_SERVICE,
        "PrepareForConnection",
        &[],
    )
    .await;
    soap_fault(resp, 401).await;

    server.stop().await;
}

#[tokio::test]
async fn soap_registrar_over_http() {
    let server = TestServer::start(&[("clip.mp4", &[0u8; 64])]).await;
    let base = &server.base_url;

    for action in ["IsAuthorized", "IsValidated"] {
        let (fields, _) = soap_fields(
            soap_post(
                &server.client,
                base,
                REGISTRAR_CONTROL,
                REGISTRAR_SERVICE,
                action,
                &[("DeviceID", "windows-media-player")],
            )
            .await,
            200,
        )
        .await;
        assert_eq!(field(&fields, "Result"), Some("1"), "action {action}");
    }

    let (fields, _) = soap_fields(
        soap_post(
            &server.client,
            base,
            REGISTRAR_CONTROL,
            REGISTRAR_SERVICE,
            "RegisterDevice",
            &[("RegistrationReqMsg", "dGVzdA==")],
        )
        .await,
        200,
    )
    .await;
    assert_eq!(field(&fields, "RegistrationRespMsg"), Some(""));

    let resp = soap_post(
        &server.client,
        base,
        REGISTRAR_CONTROL,
        REGISTRAR_SERVICE,
        "IsAuthorized",
        &[],
    )
    .await;
    soap_fault(resp, 402).await;

    let resp = soap_post(
        &server.client,
        base,
        REGISTRAR_CONTROL,
        REGISTRAR_SERVICE,
        "DeleteDevice",
        &[],
    )
    .await;
    soap_fault(resp, 401).await;

    server.stop().await;
}

#[tokio::test]
async fn soap_security_and_error_handling() {
    let server = TestServer::start(&[("clip.mp4", &[0u8; 64])]).await;
    let base = &server.base_url;
    let cd_url = format!("{base}{CD_CONTROL}");
    let cm_url = format!("{base}{CM_CONTROL}");

    let browse_args = [
        ("ObjectID", "0"),
        ("BrowseFlag", "BrowseDirectChildren"),
        ("Filter", "*"),
        ("StartingIndex", "0"),
        ("RequestedCount", "10"),
        ("SortCriteria", ""),
    ];

    // Action sent to the wrong control endpoint -> 401.
    let resp = soap_post(
        &server.client,
        base,
        CM_CONTROL,
        CD_SERVICE,
        "Browse",
        &browse_args,
    )
    .await;
    soap_fault(resp, 401).await;

    // SOAPAction header naming a different action than the body -> 401.
    let browse_body = format!(
        "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><u:Browse xmlns:u=\"{CD_SERVICE}\"><ObjectID>0</ObjectID><BrowseFlag>BrowseMetadata</BrowseFlag><Filter>*</Filter><StartingIndex>0</StartingIndex><RequestedCount>0</RequestedCount><SortCriteria></SortCriteria></u:Browse></s:Body></s:Envelope>"
    );
    let resp = raw_soap_post(
        &server.client,
        &cd_url,
        Some(&format!("\"{CD_SERVICE}#Search\"")),
        &browse_body,
    )
    .await;
    soap_fault(resp, 401).await;

    // Malformed SOAPAction header -> 401.
    let resp = raw_soap_post(&server.client, &cd_url, Some("garbage"), &browse_body).await;
    soap_fault(resp, 401).await;

    // No SOAPAction header at all is tolerated when the body declares the
    // service namespace.
    let resp = raw_soap_post(&server.client, &cd_url, None, &browse_body).await;
    let (fields, _) = soap_fields(resp, 200).await;
    assert_eq!(field(&fields, "NumberReturned"), Some("1"));

    // Malformed XML -> 401.
    let resp = raw_soap_post(&server.client, &cd_url, None, "<not-xml").await;
    soap_fault(resp, 401).await;

    // Wrong envelope root -> 401.
    let resp = raw_soap_post(
        &server.client,
        &cd_url,
        None,
        "<foo><bar/></foo>",
    )
    .await;
    soap_fault(resp, 401).await;

    // DOCTYPE / XXE payload -> rejected with 401.
    let xxe = format!(
        "<?xml version=\"1.0\"?><!DOCTYPE foo [<!ENTITY xxe SYSTEM \"file:///etc/passwd\">]><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><u:Browse xmlns:u=\"{CD_SERVICE}\"><ObjectID>&xxe;</ObjectID><BrowseFlag>BrowseMetadata</BrowseFlag><Filter>*</Filter><StartingIndex>0</StartingIndex><RequestedCount>0</RequestedCount><SortCriteria></SortCriteria></u:Browse></s:Body></s:Envelope>"
    );
    let resp = raw_soap_post(&server.client, &cd_url, None, &xxe).await;
    let body = resp.text().await.unwrap();
    assert_eq!(xml_text(&body, "errorCode").as_deref(), Some("401"));
    assert!(xml_text(&body, "errorDescription").unwrap().contains("DOCTYPE"));

    // Unknown action on a valid endpoint -> 401.
    let resp = soap_post(&server.client, base, CD_CONTROL, CD_SERVICE, "DestroyObject", &[]).await;
    soap_fault(resp, 401).await;

    // Missing required argument -> 402.
    let resp = soap_post(
        &server.client,
        base,
        CD_CONTROL,
        CD_SERVICE,
        "Browse",
        &[("BrowseFlag", "BrowseDirectChildren"), ("Filter", "*")],
    )
    .await;
    soap_fault(resp, 402).await;

    // Non-numeric StartingIndex -> 402.
    let resp = soap_post(
        &server.client,
        base,
        CD_CONTROL,
        CD_SERVICE,
        "Browse",
        &[
            ("ObjectID", "0"),
            ("BrowseFlag", "BrowseDirectChildren"),
            ("Filter", "*"),
            ("StartingIndex", "abc"),
            ("RequestedCount", "10"),
            ("SortCriteria", ""),
        ],
    )
    .await;
    soap_fault(resp, 402).await;

    // Invalid BrowseFlag -> 402.
    let resp = soap_post(
        &server.client,
        base,
        CD_CONTROL,
        CD_SERVICE,
        "Browse",
        &[
            ("ObjectID", "0"),
            ("BrowseFlag", "Everything"),
            ("Filter", "*"),
            ("StartingIndex", "0"),
            ("RequestedCount", "10"),
            ("SortCriteria", ""),
        ],
    )
    .await;
    soap_fault(resp, 402).await;

    // Oversized SOAP body (> 64 KiB) is rejected by the body limit.
    let big_body = format!(
        "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><u:Browse xmlns:u=\"{CD_SERVICE}\"><ObjectID>{}</ObjectID></u:Browse></s:Body></s:Envelope>",
        "a".repeat(70 * 1024)
    );
    let resp = raw_soap_post(
        &server.client,
        &cd_url,
        Some(&format!("\"{CD_SERVICE}#Browse\"")),
        &big_body,
    )
    .await;
    assert_eq!(resp.status(), 413);

    // GET on a control endpoint is not allowed.
    let resp = server.client.get(&cd_url).send().await.unwrap();
    assert_eq!(resp.status(), 405);
    let resp = server.client.get(&cm_url).send().await.unwrap();
    assert_eq!(resp.status(), 405);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// Non-media HTTP routes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn http_routes_descriptions_health_and_icon() {
    let server = TestServer::start(&[
        ("Movies/Alpha.mp4", &[0u8; 512]),
        ("song.mp3", &[1u8; 256]),
        ("clip.mkv", &[2u8; 128]),
    ])
    .await;
    let base = &server.base_url;

    // Presentation page.
    let resp = server.client.get(format!("{base}/")).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert!(resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("text/html"));
    assert_eq!(resp.headers().get("x-content-type-options").unwrap(), "nosniff");
    assert!(resp.headers().get("server").unwrap().to_str().unwrap().contains("DLNALuna"));
    let html = resp.text().await.unwrap();
    assert!(html.contains("Integration Test Server"));
    assert!(html.contains("DLNA-Luna"));
    assert!(html.contains("3</strong> media item"));

    // Health JSON.
    let resp = server.client.get(format!("{base}/health")).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert!(resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("application/json"));
    let health: serde_json::Value = serde_json::from_str(&resp.text().await.unwrap()).unwrap();
    assert_eq!(health["status"], "ok");
    assert_eq!(health["product"], "DLNA-Luna");
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(health["server_running"], false);
    assert_eq!(health["media_items"], 3);
    assert_eq!(health["active_sessions"], 0);
    assert!(health["uptime_seconds"].is_number());

    // Icon: valid PNG signature.
    let resp = server.client.get(format!("{base}/icon.png")).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers().get("content-type").unwrap(), "image/png");
    let icon = resp.bytes().await.unwrap();
    assert!(icon.len() > 64, "icon too small: {}", icon.len());
    assert_eq!(&icon[..8], b"\x89PNG\r\n\x1a\n");

    // Device description.
    let resp = server
        .client
        .get(format!("{base}/rootDesc.xml"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("text/xml"));
    assert!(resp.headers().get("ext").is_some());
    let desc = resp.text().await.unwrap();
    assert!(desc.contains("<friendlyName>Integration Test Server</friendlyName>"));
    assert!(desc.contains("urn:schemas-upnp-org:device:MediaServer:1"));
    assert!(desc.contains("urn:schemas-upnp-org:service:ContentDirectory:1"));
    assert!(desc.contains("urn:schemas-upnp-org:service:ConnectionManager:1"));
    assert!(desc.contains("urn:microsoft.com:service:X_MS_MediaReceiverRegistrar:1"));
    // Service and icon URLs are relative; UPnP clients resolve them against
    // the LOCATION (the rootDesc.xml URL).
    assert!(desc.contains("<SCPDURL>/scpd/ContentDirectory.xml</SCPDURL>"));
    assert!(desc.contains("<controlURL>/ctl/ContentDirectory</controlURL>"));
    assert!(desc.contains("<controlURL>/ctl/ConnectionManager</controlURL>"));
    assert!(desc.contains("<url>/icon.png</url>"));
    assert!(desc.contains("<presentationURL>/</presentationURL>"));
    assert!(desc.contains("<dlna:X_DLNADOC>DMS-1.50</dlna:X_DLNADOC>"));
    let uuid = &server.config.server.uuid;
    assert!(desc.contains(&format!("uuid:{uuid}")));

    // Service descriptions.
    for (path, needle) in [
        ("/scpd/ContentDirectory.xml", "Browse"),
        ("/scpd/ConnectionManager.xml", "GetProtocolInfo"),
        ("/scpd/X_MS_MediaReceiverRegistrar.xml", "IsAuthorized"),
    ] {
        let resp = server.client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(resp.status(), 200, "path {path}");
        assert!(resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/xml"));
        let body = resp.text().await.unwrap();
        assert!(body.contains("<scpd"), "path {path}");
        assert!(body.contains(needle), "path {path}");
    }
    let cd_scpd = server
        .client
        .get(format!("{base}/scpd/ContentDirectory.xml"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    for action in ["Browse", "Search", "GetSystemUpdateID", "GetSearchCapabilities", "GetSortCapabilities"] {
        assert!(cd_scpd.contains(&format!("<name>{action}</name>")), "missing {action}");
    }

    // Unknown paths are 404.
    let resp = server.client.get(format!("{base}/does-not-exist")).send().await.unwrap();
    assert_eq!(resp.status(), 404);

    // Request counter increased.
    assert!(server.shared.http.requests.load(std::sync::atomic::Ordering::Relaxed) >= 8);

    server.stop().await;
}
