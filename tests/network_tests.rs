//! Integration tests for network URL validation, interface selection and
//! snapshots, configuration validation/persistence and diagnostics.

mod common;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::Arc;

use common::TestServer;
use dlna_luna::core::config::{
    add_media_directory, default_toml, load_or_create, save, AppConfig, AppPaths,
    MediaDirectoryConfig, NetworkConfig,
};
use dlna_luna::network::connectivity::{
    resolve_device_url, run_diagnostics, same_host, validate_device_ip, validate_device_url,
    DiagnosticStatus,
};
use dlna_luna::network::interfaces::{
    bind_address_is_local, build_snapshot, enumerate_interfaces, netmask_to_prefix,
    prefix_to_netmask, resolve_bind_ip, select_interface, subnet_contains, InterfaceInfo, Ipv4Info,
    NetworkManager, NetworkSnapshot,
};
use url::Url;

// ---------------------------------------------------------------------------
// URL safety
// ---------------------------------------------------------------------------

fn url(raw: &str) -> Url {
    Url::parse(raw).unwrap_or_else(|e| panic!("invalid test URL {raw}: {e}"))
}

#[test]
fn device_urls_accept_only_literal_lan_http_addresses() {
    let allowed = [
        "http://127.0.0.1:8200/rootDesc.xml",
        "http://127.0.0.1/",
        "http://192.168.1.20:1400/desc.xml",
        "http://10.0.0.5:49152/AVTransport/control",
        "http://172.16.0.1/",
        "http://172.31.255.254:8200/x",
        "http://169.254.10.20:8200/x",
        "http://100.64.0.1:8200/x",
        "http://100.127.255.254/x",
        "http://[::1]:8200/x",
        "http://[fd00::1234]:8200/x",
        "http://[fe80::1]/x",
    ];
    for raw in allowed {
        assert!(validate_device_url(&url(raw)).is_ok(), "should accept {raw}");
    }

    let rejected: &[(&str, &str)] = &[
        ("https://127.0.0.1:8200/x", "scheme"),
        ("https://192.168.1.20/desc.xml", "scheme"),
        ("ftp://192.168.1.20/desc.xml", "scheme"),
        ("file:///etc/passwd", "scheme"),
        ("http://example.com/desc.xml", "hostname"),
        ("http://localhost:8200/desc.xml", "hostname"),
        ("http://192.168.1.20.nip.io/desc.xml", "hostname"),
        ("http://8.8.8.8/desc.xml", "private"),
        ("http://1.1.1.1/", "private"),
        ("http://93.184.216.34/", "private"),
        ("http://172.32.0.1/", "private"),
        ("http://100.128.0.1/", "private"),
        ("http://192.0.2.10/", "private"),
        ("http://224.0.0.1/", "unicast"),
        ("http://239.255.255.250:1900/", "unicast"),
        ("http://255.255.255.255/", "unicast"),
        ("http://0.0.0.0:8200/", "unicast"),
        ("http://127.0.0.1:0/", "port 0"),
        ("http://[::]:8200/", "unicast"),
        ("http://[ff02::1]/", "unicast"),
        ("http://[2001:db8::1]/", "private"),
        ("http://[2001:4860:4860::8888]/", "private"),
    ];
    for (raw, needle) in rejected {
        let err = validate_device_url(&url(raw)).expect_err(&format!("should reject {raw}"));
        assert!(
            err.to_ascii_lowercase().contains(&needle.to_ascii_lowercase()),
            "URL {raw}: expected error containing '{needle}', got '{err}'"
        );
    }

    // Direct IP validation mirrors URL validation.
    assert!(validate_device_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))).is_ok());
    assert!(validate_device_ip(IpAddr::V6("fd12::1".parse::<Ipv6Addr>().unwrap())).is_ok());
    assert!(validate_device_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))).is_err());
    assert!(validate_device_ip(IpAddr::V4(Ipv4Addr::BROADCAST)).is_err());
    assert!(validate_device_ip(IpAddr::V6(Ipv6Addr::UNSPECIFIED)).is_err());
}

#[test]
fn resolve_device_url_resolves_relative_references_and_rejects_unsafe_ones() {
    let base = url("http://192.168.1.20:1400/upnp/desc.xml");
    assert_eq!(
        resolve_device_url(&base, "/AVTransport/control").unwrap().as_str(),
        "http://192.168.1.20:1400/AVTransport/control"
    );
    assert_eq!(
        resolve_device_url(&base, "AVTransport/control").unwrap().as_str(),
        "http://192.168.1.20:1400/upnp/AVTransport/control"
    );
    assert_eq!(
        resolve_device_url(&base, "../ctl/av").unwrap().as_str(),
        "http://192.168.1.20:1400/ctl/av"
    );
    assert_eq!(
        resolve_device_url(&base, "  /trimmed  ").unwrap().as_str(),
        "http://192.168.1.20:1400/trimmed"
    );
    assert_eq!(
        resolve_device_url(&base, "http://192.168.1.99:1400/ctl").unwrap().as_str(),
        "http://192.168.1.99:1400/ctl"
    );

    let too_long = format!("/{}", "a".repeat(3000));
    for (reference, needle) in [
        ("", "empty"),
        ("   ", "empty"),
        ("http://example.com/ctl", "hostname"),
        ("//example.com/ctl", "hostname"),
        ("https://192.168.1.20/ctl", "scheme"),
        ("http://8.8.8.8/ctl", "private"),
        ("http://[::1", "invalid URL"),
        (too_long.as_str(), "too long"),
    ] {
        let err = resolve_device_url(&base, reference).expect_err(&format!("must reject {reference:?}"));
        assert!(
            err.to_ascii_lowercase().contains(&needle.to_ascii_lowercase()),
            "reference {reference:?}: expected '{needle}' in '{err}'"
        );
    }

    // Base URLs that are not LAN IP literals are rejected too.
    let public_base = url("http://8.8.8.8/desc.xml");
    assert!(resolve_device_url(&public_base, "/ctl").is_err());
    let host_base = url("http://example.com/desc.xml");
    assert!(resolve_device_url(&host_base, "/ctl").is_err());
}

#[test]
fn same_host_compares_literal_addresses_only() {
    let a = url("http://192.168.1.20:1400/desc.xml");
    assert!(same_host(&a, &url("http://192.168.1.20:5000/ctl")));
    assert!(!same_host(&a, &url("http://192.168.1.21:1400/ctl")));
    assert!(!same_host(&a, &url("http://127.0.0.1:1400/ctl")));
    let v6 = url("http://[fd00::1]:1400/desc.xml");
    assert!(same_host(&v6, &url("http://[fd00::1]:9999/ctl")));
    assert!(!same_host(&v6, &url("http://[fd00::2]:1400/ctl")));
    assert!(!same_host(&v6, &a));
    let host = url("http://example.com/desc.xml");
    assert!(!same_host(&host, &host), "hostnames never compare equal");
    assert!(!same_host(&a, &host));
}

// ---------------------------------------------------------------------------
// Interface enumeration and selection
// ---------------------------------------------------------------------------

fn ipv4(addr: &str) -> Ipv4Addr {
    addr.parse().expect("test IPv4 literal")
}

fn synthetic_iface(name: &str, v4: &[&str], is_loopback: bool) -> InterfaceInfo {
    InterfaceInfo {
        name: name.to_string(),
        friendly_name: name.to_string(),
        index: None,
        mac: None,
        ipv4: v4
            .iter()
            .map(|addr| Ipv4Info {
                address: ipv4(addr),
                netmask: prefix_to_netmask(24),
                prefix_len: 24,
                broadcast: None,
            })
            .collect(),
        ipv6: Vec::new(),
        is_loopback,
        is_up: true,
    }
}

#[test]
fn interface_selection_prefers_explicit_then_gateway_then_private_lan() {
    let interfaces = vec![
        synthetic_iface("lo", &["127.0.0.1"], true),
        synthetic_iface("eth0", &["192.168.1.10"], false),
        synthetic_iface("wlan0", &["10.0.0.5"], false),
    ];

    // Automatic mode: the gateway interface wins when it exists.
    let auto = NetworkConfig::default();
    assert!(auto.auto_interface);
    let picked = select_interface(&interfaces, &auto, Some("wlan0")).unwrap();
    assert_eq!(picked.name, "wlan0");
    // Unknown gateway hint falls back to the first non-loopback private adapter.
    let picked = select_interface(&interfaces, &auto, Some("ppp9")).unwrap();
    assert_eq!(picked.name, "eth0");
    let picked = select_interface(&interfaces, &auto, None).unwrap();
    assert_eq!(picked.name, "eth0");

    // Explicit interface wins regardless of the gateway and is case-insensitive.
    let mut manual = NetworkConfig::default();
    manual.auto_interface = false;
    manual.interface_name = "WLAN0".into();
    let picked = select_interface(&interfaces, &manual, Some("eth0")).unwrap();
    assert_eq!(picked.name, "wlan0");
    manual.interface_name = "lo".into();
    assert_eq!(select_interface(&interfaces, &manual, Some("eth0")).unwrap().name, "lo");

    // Missing explicit interface falls back to automatic selection.
    manual.interface_name = "missing0".into();
    assert_eq!(
        select_interface(&interfaces, &manual, Some("eth0")).unwrap().name,
        "eth0"
    );

    // Without any private adapter, a non-loopback adapter with an address is
    // still preferred over loopback; loopback is the last resort.
    let no_private = vec![
        synthetic_iface("lo", &["127.0.0.1"], true),
        synthetic_iface("wan0", &["203.0.113.5"], false),
    ];
    assert_eq!(select_interface(&no_private, &auto, None).unwrap().name, "wan0");
    let loopback_only = vec![synthetic_iface("lo", &["127.0.0.1"], true)];
    assert_eq!(select_interface(&loopback_only, &auto, None).unwrap().name, "lo");
    assert!(select_interface(&[], &auto, None).is_none());
}

#[test]
fn interface_helpers_and_address_math() {
    let iface = InterfaceInfo {
        name: "eth0".into(),
        friendly_name: "Ethernet".into(),
        index: None,
        mac: None,
        ipv4: vec![
            Ipv4Info {
                address: ipv4("169.254.10.20"),
                netmask: prefix_to_netmask(16),
                prefix_len: 16,
                broadcast: None,
            },
            Ipv4Info {
                address: ipv4("192.168.1.50"),
                netmask: prefix_to_netmask(24),
                prefix_len: 24,
                broadcast: None,
            },
        ],
        ipv6: vec![
            dlna_luna::network::interfaces::Ipv6Info {
                address: "fe80::1".parse().unwrap(),
                prefix_len: 64,
                scope_id: None,
            },
            dlna_luna::network::interfaces::Ipv6Info {
                address: "fd00::1234".parse().unwrap(),
                prefix_len: 64,
                scope_id: None,
            },
        ],
        is_loopback: false,
        is_up: true,
    };
    // Link-local addresses are skipped in favour of routable ones.
    assert_eq!(iface.primary_ipv4(), Some(ipv4("192.168.1.50")));
    assert_eq!(iface.primary_ipv6(), Some("fd00::1234".parse::<Ipv6Addr>().unwrap()));
    assert!(iface.has_private_ipv4());
    assert_eq!(iface.display_name(), "Ethernet (eth0)");

    let mut same_name = iface.clone();
    same_name.friendly_name = "eth0".into();
    assert_eq!(same_name.display_name(), "eth0");
    same_name.friendly_name.clear();
    assert_eq!(same_name.display_name(), "eth0");

    let link_local_only = synthetic_iface("ll", &["169.254.1.2"], false);
    assert_eq!(link_local_only.primary_ipv4(), Some(ipv4("169.254.1.2")));
    assert!(!link_local_only.has_private_ipv4(), "link-local is not RFC1918 private");

    // Snapshot helpers.
    let mut snap = NetworkSnapshot::default();
    assert!(snap.is_empty());
    snap.interfaces.push(iface.clone());
    snap.selected_name = Some("ETH0".into());
    assert!(snap.selected_interface().is_none(), "selected_name is matched exactly");
    snap.selected_name = Some("eth0".into());
    assert_eq!(snap.selected_interface().unwrap().name, "eth0");
    assert!(snap.interface_by_name("ETH0").is_some());
    assert_eq!(snap.advertise_ip(), None);
    snap.selected_ipv6 = Some("fd00::1234".parse().unwrap());
    assert_eq!(snap.advertise_ip(), Some(IpAddr::V6("fd00::1234".parse().unwrap())));
    snap.selected_ipv4 = Some(ipv4("192.168.1.50"));
    assert_eq!(snap.advertise_ip(), Some(IpAddr::V4(ipv4("192.168.1.50"))), "IPv4 is preferred");

    // Bind resolution.
    let mut cfg = NetworkConfig::default();
    cfg.bind_address = "0.0.0.0".into();
    assert_eq!(resolve_bind_ip(&cfg, &snap), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    cfg.bind_address = "::".into();
    assert_eq!(resolve_bind_ip(&cfg, &snap), IpAddr::V6(Ipv6Addr::UNSPECIFIED));
    cfg.bind_address = "192.168.1.50".into();
    assert_eq!(resolve_bind_ip(&cfg, &snap), IpAddr::V4(ipv4("192.168.1.50")));
    cfg.bind_address = "not-an-ip".into();
    assert_eq!(resolve_bind_ip(&cfg, &snap), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    cfg.bind_address.clear();
    assert_eq!(resolve_bind_ip(&cfg, &snap), IpAddr::V4(Ipv4Addr::UNSPECIFIED));

    assert!(bind_address_is_local(IpAddr::V4(Ipv4Addr::UNSPECIFIED), &snap));
    assert!(bind_address_is_local(IpAddr::V6(Ipv6Addr::UNSPECIFIED), &snap));
    assert!(bind_address_is_local(IpAddr::V4(ipv4("192.168.1.50")), &snap));
    assert!(bind_address_is_local(IpAddr::V6("fd00::1234".parse().unwrap()), &snap));
    assert!(!bind_address_is_local(IpAddr::V4(ipv4("192.168.1.51")), &snap));
    assert!(!bind_address_is_local(IpAddr::V4(ipv4("203.0.113.9")), &snap));

    // Netmask / prefix conversion and subnet checks.
    assert_eq!(prefix_to_netmask(0), Ipv4Addr::new(0, 0, 0, 0));
    assert_eq!(prefix_to_netmask(8), Ipv4Addr::new(255, 0, 0, 0));
    assert_eq!(prefix_to_netmask(24), Ipv4Addr::new(255, 255, 255, 0));
    assert_eq!(prefix_to_netmask(32), Ipv4Addr::new(255, 255, 255, 255));
    assert_eq!(prefix_to_netmask(40), Ipv4Addr::new(255, 255, 255, 255));
    for prefix in [0u8, 1, 8, 16, 20, 24, 25, 30, 31, 32] {
        assert_eq!(netmask_to_prefix(prefix_to_netmask(prefix)), prefix);
    }
    assert_eq!(netmask_to_prefix(Ipv4Addr::new(255, 255, 0, 0)), 16);
    assert!(subnet_contains(ipv4("192.168.1.0"), 24, ipv4("192.168.1.55")));
    assert!(!subnet_contains(ipv4("192.168.1.0"), 24, ipv4("192.168.2.1")));
    assert!(subnet_contains(ipv4("10.0.0.0"), 8, ipv4("10.255.255.254")));
    assert!(!subnet_contains(ipv4("172.16.0.0"), 12, ipv4("172.32.0.1")));
    assert!(subnet_contains(ipv4("0.0.0.0"), 0, ipv4("203.0.113.1")));
}

#[test]
fn live_network_snapshot_is_consistent_and_change_detected() {
    let config = NetworkConfig::default();
    let mut manager = NetworkManager::default();
    let (snap, changed) = manager.refresh(&config);
    assert!(changed, "the first refresh always reports a change");
    assert!(snap.error.is_none(), "interface enumeration failed: {:?}", snap.error);
    assert!(!snap.interfaces.is_empty(), "expected at least one network interface");
    assert!(!snap.fingerprint.is_empty());
    assert!(snap.refreshed_ms > 0);
    assert_eq!(manager.last_fingerprint(), Some(snap.fingerprint.as_str()));

    let selected = snap
        .selected_interface()
        .expect("an interface should be selected automatically");
    assert_eq!(snap.selected_ipv4, selected.primary_ipv4());
    assert_eq!(snap.selected_ipv6, selected.primary_ipv6());
    if snap.interfaces.iter().any(|i| !i.is_loopback) {
        assert!(!selected.is_loopback, "automatic selection must avoid loopback when possible");
    }
    assert_eq!(
        snap.advertise_ip(),
        snap.selected_ipv4
            .map(IpAddr::V4)
            .or_else(|| snap.selected_ipv6.map(IpAddr::V6))
    );
    // interface_by_name is case-insensitive and the direct enumeration agrees.
    let first = &snap.interfaces[0];
    assert!(snap.interface_by_name(&first.name.to_uppercase()).is_some());
    assert!(snap.interface_by_name("definitely-not-an-interface-xyz").is_none());
    let direct = enumerate_interfaces().expect("enumerate interfaces");
    assert_eq!(direct.len(), snap.interfaces.len());

    // A second refresh without network changes keeps the fingerprint stable.
    let (snap2, changed2) = manager.refresh(&config);
    assert!(!changed2, "fingerprint must be stable when interfaces did not change");
    assert_eq!(snap.fingerprint, snap2.fingerprint);
    assert_eq!(snap.selected_name, snap2.selected_name);

    // Manual selection of the loopback adapter (when present) is honoured.
    if let Some(lo) = snap.interfaces.iter().find(|i| i.is_loopback) {
        let mut manual = NetworkConfig::default();
        manual.auto_interface = false;
        manual.interface_name = lo.name.to_uppercase();
        let manual_snap = build_snapshot(&manual);
        assert_eq!(manual_snap.selected_name.as_deref(), Some(lo.name.as_str()));
        assert_eq!(manual_snap.selected_ipv4, lo.primary_ipv4());
        assert_eq!(manual_snap.selected_ipv6, lo.primary_ipv6());
        // Switching interfaces changes the fingerprint.
        assert_ne!(manual_snap.fingerprint, snap.fingerprint);
    }

    // Unknown explicit interface falls back to automatic selection.
    let mut unknown = NetworkConfig::default();
    unknown.auto_interface = false;
    unknown.interface_name = "no-such-adapter-xyz".into();
    let fallback = build_snapshot(&unknown);
    assert_eq!(fallback.selected_name, snap.selected_name);
}

// ---------------------------------------------------------------------------
// Configuration validation
// ---------------------------------------------------------------------------

fn assert_invalid(mutate: impl FnOnce(&mut AppConfig), needle: &str) {
    let mut config = AppConfig::default();
    config.normalize();
    mutate(&mut config);
    let errors = config
        .validate()
        .expect_err(&format!("expected validation error containing '{needle}'"));
    assert!(
        errors.iter().any(|e| e.contains(needle)),
        "expected error containing '{needle}', got {errors:?}"
    );
}

#[test]
fn validation_rejects_every_out_of_range_setting() {
    assert_invalid(|c| c.server.friendly_name = "   ".into(), "friendly name");
    assert_invalid(|c| c.server.friendly_name = "x".repeat(129), "at most 128");
    assert_invalid(|c| c.server.http_port = 0, "HTTP port");
    assert_invalid(|c| c.network.ssdp_port = c.server.http_port, "must be different");
    for bad in [0usize, 201] {
        assert_invalid(move |c| c.server.max_connections = bad, "Max connections");
    }
    assert_invalid(|c| c.server.uuid = "not-a-uuid".into(), "UUID");
    assert_invalid(
        |c| {
            c.network.auto_interface = false;
            c.network.interface_name = "  ".into();
        },
        "network interface",
    );
    assert_invalid(|c| c.network.bind_address = "not-an-ip".into(), "Bind address");
    assert_invalid(|c| c.network.ssdp_port = 0, "SSDP port");
    for bad in ["192.168.1.1", "not-an-ip", "::1"] {
        assert_invalid(move |c| c.network.multicast_address = bad.into(), "Multicast address");
    }
    for bad in [0u32, 256] {
        assert_invalid(move |c| c.network.multicast_ttl = bad, "Multicast TTL");
    }
    for bad in [59u64, 86_401] {
        assert_invalid(move |c| c.network.advertise_interval_seconds = bad, "Advertisement interval");
    }
    for bad in [4u64, 3601] {
        assert_invalid(move |c| c.discovery.interval_seconds = bad, "Discovery interval");
    }
    for bad in [0u64, 31] {
        assert_invalid(move |c| c.discovery.timeout_seconds = bad, "Discovery timeout");
    }
    assert_invalid(
        |c| {
            c.discovery.interval_seconds = 10;
            c.discovery.timeout_seconds = 10;
        },
        "shorter than",
    );
    for bad in [9u64, 3601] {
        assert_invalid(move |c| c.discovery.offline_after_seconds = bad, "offline timeout");
    }
    for bad in [0usize, 4097] {
        assert_invalid(move |c| c.discovery.max_devices = bad, "Maximum discovered devices");
    }
    for bad in [15usize, 16_385] {
        assert_invalid(move |c| c.streaming.buffer_size_kb = bad, "Streaming buffer");
    }
    for bad in [0usize, 257] {
        assert_invalid(move |c| c.streaming.max_sessions = bad, "Maximum streaming sessions");
    }
    for bad in [0u64, 121] {
        assert_invalid(move |c| c.streaming.probe_timeout_seconds = bad, "FFprobe timeout");
    }
    assert_invalid(
        |c| {
            c.streaming.transcoding_enabled = true;
            c.streaming.ffmpeg_path = "   ".into();
        },
        "FFmpeg path",
    );
    assert_invalid(|c| c.logging.level = "verbose".into(), "Log level");
    for bad in [99usize, 20_001] {
        assert_invalid(move |c| c.logging.ui_lines = bad, "UI log buffer");
    }
}

#[test]
fn validation_checks_media_directories_and_warnings() {
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("media");
    std::fs::create_dir_all(&media).unwrap();
    let file = dir.path().join("file.mp4");
    std::fs::write(&file, b"data").unwrap();
    let missing = dir.path().join("missing");

    let mut base = AppConfig::default();
    base.normalize();
    assert!(base.validate().is_ok());
    let warnings = base.warnings();
    assert!(
        warnings.iter().any(|w| w.contains("No media directories configured")),
        "warnings: {warnings:?}"
    );

    // Nonexistent enabled directory.
    let mut cfg = base.clone();
    cfg.library.directories = vec![MediaDirectoryConfig {
        path: missing.to_string_lossy().to_string(),
        enabled: true,
        recursive: true,
    }];
    let errors = cfg.validate().unwrap_err();
    assert!(errors.iter().any(|e| e.contains("does not exist")), "{errors:?}");

    // Path that is a file, not a directory.
    cfg.library.directories[0].path = file.to_string_lossy().to_string();
    let errors = cfg.validate().unwrap_err();
    assert!(errors.iter().any(|e| e.contains("not a directory")), "{errors:?}");

    // Duplicate enabled directories.
    cfg.library.directories = vec![
        MediaDirectoryConfig {
            path: media.to_string_lossy().to_string(),
            enabled: true,
            recursive: true,
        },
        MediaDirectoryConfig {
            path: media.to_string_lossy().to_string(),
            enabled: true,
            recursive: false,
        },
    ];
    let errors = cfg.validate().unwrap_err();
    assert!(errors.iter().any(|e| e.contains("Duplicate media directory")), "{errors:?}");

    // A disabled missing directory is only a warning, not a validation error.
    cfg.library.directories = vec![MediaDirectoryConfig {
        path: missing.to_string_lossy().to_string(),
        enabled: false,
        recursive: true,
    }];
    assert!(cfg.validate().is_ok());
    let warnings = cfg.warnings();
    assert!(
        warnings.iter().any(|w| w.contains("unavailable")),
        "warnings: {warnings:?}"
    );

    // Missing FFmpeg with transcoding enabled produces a warning.
    let mut transcode = base.clone();
    transcode.streaming.transcoding_enabled = true;
    transcode.streaming.ffmpeg_path = "definitely-missing-ffmpeg-binary-xyz".into();
    assert!(transcode.validate().is_ok());
    assert!(transcode
        .warnings()
        .iter()
        .any(|w| w.contains("FFmpeg was not found")));

    // add_media_directory validates, canonicalizes and rejects duplicates.
    let mut add = base.clone();
    add_media_directory(&mut add, &file, true).unwrap_err();
    add_media_directory(&mut add, &missing, true).unwrap_err();
    add_media_directory(&mut add, &media, false).unwrap();
    assert_eq!(add.library.directories.len(), 1);
    assert!(add.library.directories[0].enabled);
    assert!(!add.library.directories[0].recursive);
    assert_eq!(
        Path::new(&add.library.directories[0].path),
        media.canonicalize().unwrap().as_path()
    );
    let dup = add_media_directory(&mut add, &media, true).unwrap_err();
    assert!(dup.contains("already configured"), "{dup}");
    assert!(add.validate().is_ok());
}

// ---------------------------------------------------------------------------
// Configuration persistence
// ---------------------------------------------------------------------------

#[test]
fn config_round_trip_persists_all_sections() {
    let dir = tempfile::tempdir().unwrap();
    let media1 = dir.path().join("movies");
    let media2 = dir.path().join("music");
    std::fs::create_dir_all(&media1).unwrap();
    std::fs::create_dir_all(&media2).unwrap();
    let path = dir.path().join("config.toml");

    let mut config = AppConfig::default();
    config.normalize();
    config.server.friendly_name = "Living Room Server".into();
    config.server.http_port = 8301;
    config.server.max_connections = 42;
    config.network.auto_interface = false;
    config.network.interface_name = "Ethernet".into();
    config.network.bind_address = "127.0.0.1".into();
    config.network.ipv6_enabled = false;
    config.network.ssdp_enabled = false;
    config.discovery.interval_seconds = 45;
    config.discovery.timeout_seconds = 4;
    config.discovery.offline_after_seconds = 300;
    config.discovery.max_devices = 512;
    config.library.stability_delay_ms = 750;
    config.streaming.buffer_size_kb = 2048;
    config.streaming.range_requests = false;
    config.streaming.max_sessions = 8;
    config.logging.level = "debug".into();
    config.logging.ui_lines = 500;
    config.ui.dark_mode = false;
    config.ui.start_page = "Devices".into();
    add_media_directory(&mut config, &media1, true).unwrap();
    add_media_directory(&mut config, &media2, false).unwrap();
    assert!(config.validate().is_ok(), "{:?}", config.validate().unwrap_err());

    save(&path, &config).unwrap();
    assert!(path.exists());
    assert!(
        !dir.path().join("config.toml.tmp").exists(),
        "temporary file must be renamed into place"
    );
    let text = std::fs::read_to_string(&path).unwrap();
    for section in ["[server]", "[network]", "[discovery]", "[library]", "[streaming]", "[logging]", "[ui]"] {
        assert!(text.contains(section), "missing section {section} in:\n{text}");
    }
    assert!(text.contains("Living Room Server"));
    assert!(text.contains("dark_mode = false"));

    let (loaded, warnings) = load_or_create(&path).unwrap();
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    assert_eq!(loaded, config);
    assert_eq!(loaded.library.directories.len(), 2);
    assert!(loaded.library.directories[0].recursive);
    assert!(!loaded.library.directories[1].recursive);

    // Saving again overwrites cleanly.
    let mut updated = loaded.clone();
    updated.server.friendly_name = "Renamed Server".into();
    save(&path, &updated).unwrap();
    let (reloaded, warnings) = load_or_create(&path).unwrap();
    assert!(warnings.is_empty());
    assert_eq!(reloaded.server.friendly_name, "Renamed Server");
    assert_eq!(reloaded.server.uuid, config.server.uuid, "UUID must be stable");
}

#[test]
fn first_run_generates_defaults_and_persists_uuid() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    assert!(!path.exists());

    let (config, warnings) = load_or_create(&path).unwrap();
    assert!(warnings.is_empty(), "warnings: {warnings:?}");
    assert!(path.exists(), "first run must write config.toml");
    assert!(uuid::Uuid::parse_str(&config.server.uuid).is_ok());
    assert_eq!(config.server.friendly_name, "DLNA-Luna Media Server");
    assert_eq!(config.server.http_port, 8200);
    assert_eq!(config.network.ssdp_port, 1900);
    assert_eq!(config.network.multicast_address, "239.255.255.250");
    assert!(config.network.auto_interface);
    assert!(config.validate().is_ok());

    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains(&config.server.uuid));
    let (again, warnings) = load_or_create(&path).unwrap();
    assert!(warnings.is_empty());
    assert_eq!(again, config, "UUID and settings are stable across reloads");

    // The template parses back into a valid configuration.
    let template = default_toml();
    for section in ["[server]", "[network]", "[discovery]", "[library]", "[streaming]", "[logging]", "[ui]"] {
        assert!(template.contains(section), "template missing {section}");
    }
    let parsed: AppConfig = toml::from_str(&template).unwrap();
    assert!(parsed.validate().is_ok());
    assert!(uuid::Uuid::parse_str(&parsed.server.uuid).is_ok());
}

#[test]
fn malformed_config_is_backed_up_and_replaced_with_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let broken = "[server\nfriendly_name = \"unterminated\n";
    std::fs::write(&path, broken).unwrap();

    let (config, warnings) = load_or_create(&path).unwrap();
    assert!(
        warnings.iter().any(|w| w.contains("parse error")),
        "expected parse warning, got {warnings:?}"
    );
    assert!(uuid::Uuid::parse_str(&config.server.uuid).is_ok());
    assert_eq!(config.server.http_port, 8200);

    // The original bytes are preserved in a timestamped backup.
    let backups: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|name| name.starts_with("config.invalid-") && name.ends_with(".toml"))
        .collect();
    assert_eq!(backups.len(), 1, "expected exactly one backup, found {backups:?}");
    assert_eq!(std::fs::read_to_string(dir.path().join(&backups[0])).unwrap(), broken);

    // The replacement file is valid and loads without warnings.
    let replaced = std::fs::read_to_string(&path).unwrap();
    assert_ne!(replaced, broken);
    let (again, warnings) = load_or_create(&path).unwrap();
    assert!(warnings.is_empty(), "warnings after replacement: {warnings:?}");
    assert_eq!(again, config);
}

#[test]
fn partial_config_gets_missing_uuid_and_keeps_invalid_values_for_review() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");

    // Partial file without a UUID: defaults fill the rest and a UUID is added
    // and persisted.
    std::fs::write(&path, "[server]\nfriendly_name = \"Portable\"\nhttp_port = 8300\n").unwrap();
    let (config, warnings) = load_or_create(&path).unwrap();
    assert!(warnings.is_empty(), "warnings: {warnings:?}");
    assert_eq!(config.server.friendly_name, "Portable");
    assert_eq!(config.server.http_port, 8300);
    assert_eq!(config.network.ssdp_port, 1900);
    assert_eq!(config.streaming.max_sessions, 20);
    assert!(uuid::Uuid::parse_str(&config.server.uuid).is_ok());
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains(&config.server.uuid), "generated UUID must be saved");
    let (again, _) = load_or_create(&path).unwrap();
    assert_eq!(again.server.uuid, config.server.uuid);

    // Parseable but invalid values are reported as warnings; the file is left
    // untouched (the GUI shows the errors and the user decides).
    let invalid = format!(
        "[server]\nuuid = \"{}\"\nhttp_port = 1900\nfriendly_name = \"Bad\"\n",
        config.server.uuid
    );
    let path2 = dir.path().join("invalid-values.toml");
    std::fs::write(&path2, &invalid).unwrap();
    let (loaded, warnings) = load_or_create(&path2).unwrap();
    assert_eq!(loaded.server.http_port, 1900);
    assert!(
        warnings.iter().any(|w| w.contains("must be different")),
        "warnings: {warnings:?}"
    );
    assert_eq!(std::fs::read_to_string(&path2).unwrap(), invalid);
}

#[test]
fn app_paths_derive_from_explicit_config_location() {
    let dir = tempfile::tempdir().unwrap();

    // A directory argument resolves to <dir>/config.toml.
    let cfg_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let paths = AppPaths::resolve(Some(cfg_dir.clone())).unwrap();
    assert_eq!(paths.config_path, cfg_dir.join("config.toml"));
    assert_eq!(paths.data_dir, cfg_dir);
    assert_eq!(paths.log_dir, cfg_dir.join("logs"));
    assert_eq!(paths.database_path, cfg_dir.join("library.sqlite3"));
    paths.ensure_directories().unwrap();
    assert!(cfg_dir.is_dir());
    assert!(cfg_dir.join("logs").is_dir());

    // A file argument is used verbatim; data lives next to it.
    let file = dir.path().join("custom.toml");
    let paths = AppPaths::resolve(Some(file.clone())).unwrap();
    assert_eq!(paths.config_path, file);
    assert_eq!(paths.data_dir, dir.path());
    assert_eq!(paths.log_dir, dir.path().join("logs"));
    assert_eq!(paths.database_path, dir.path().join("library.sqlite3"));
}

// ---------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------

#[tokio::test]
async fn diagnostics_report_covers_core_checks() {
    let server = TestServer::start(&[]).await;
    let shared = Arc::clone(&server.shared);
    let config = shared.config_snapshot();
    let snapshot = build_snapshot(&config.network);
    let advertise = snapshot.advertise_ip();
    *shared.network.write() = snapshot;
    {
        let mut status = shared.server.write();
        status.running = true;
        status.http_port = server.addr.port();
        status.ssdp_running = true;
        status.advertise_ip = advertise;
    }

    let report = run_diagnostics(&shared).await;
    let names: Vec<&str> = report.entries.iter().map(|e| e.name.as_str()).collect();
    for expected in [
        "Interfaces",
        "Selected interface",
        "Default gateway",
        "HTTP server",
        "SSDP listener",
        "SSDP multicast probe",
        "Firewall",
        "Hostname",
    ] {
        assert!(names.contains(&expected), "missing diagnostic '{expected}': {names:?}");
    }
    assert!(report.last_run_ms.is_some());

    let entry = |name: &str| report.entries.iter().find(|e| e.name == name).unwrap();
    assert_eq!(entry("Interfaces").status, DiagnosticStatus::Ok);
    assert_eq!(entry("Selected interface").status, DiagnosticStatus::Ok);
    assert_eq!(entry("HTTP server").status, DiagnosticStatus::Ok);
    assert!(entry("HTTP server").detail.contains(&server.addr.port().to_string()));
    assert_eq!(entry("SSDP listener").status, DiagnosticStatus::Ok);
    assert!(entry("Firewall").detail.contains("TCP 8200"));
    assert_eq!(entry("SSDP multicast probe").status != DiagnosticStatus::Info, true);

    // The report is stored in shared state for the GUI and log export.
    let stored = shared.diagnostics.read().clone();
    assert_eq!(stored.entries.len(), report.entries.len());
    assert_eq!(stored.last_run_ms, report.last_run_ms);

    server.stop().await;
}
