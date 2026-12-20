//! Desktop entry point and background service runtime.
//!
//! The GUI runs on the main thread and communicates with a Tokio runtime on a
//! dedicated background thread through an unbounded [`Command`] channel and
//! the shared state. The runtime owns every long-lived service: the HTTP
//! server, SSDP advertiser/discoverer, device scanner/monitor, library worker,
//! filesystem watcher, playback poller and diagnostics.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use chrono::Local;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::core::config::{self, AppConfig, AppPaths};
use crate::core::events::{Command, TransportAction};
use crate::core::state::{format_base_url, SharedState};
use crate::discovery::device_monitor::run_device_monitor;
use crate::discovery::device_scanner::run_scanner;
use crate::discovery::ssdp::{
    run_discoverer, AdvertiserConfig, DiscovererConfig, DiscoveryHint, SsdpAdvertiser,
    SSDP_MULTICAST_ADDR,
};
use crate::library::database::LibraryDatabase;
use crate::library::media_index::LibrarySnapshot;
use crate::library::scanner::{
    load_initial_snapshot, run_library_worker, ScanRequest,
};
use crate::library::watcher::run_watcher;
use crate::network::connectivity::run_diagnostics;
use crate::network::interfaces::{
    bind_address_is_local, resolve_bind_ip, NetworkManager, NetworkSnapshot,
};
use crate::server::http_server::{bind_http, run_http_server, HttpState};
use crate::streaming::controller::{
    play_media, refresh_renderer, report_error, seek, select_renderer, send_transport, set_mute,
    set_volume, ControlPointClient,
};
use crate::streaming::ffmpeg_install;
use crate::utils::logging;
use crate::utils::time::{format_local, now_ms};
use crate::utils::validation::normalize_canonical;
use crate::{PRODUCT_NAME, UPNP_SERVER, VERSION};

const TARGET: &str = "dlna_luna::app";
const NETWORK_POLL_INTERVAL: Duration = Duration::from_secs(5);
const PLAYBACK_POLL_INTERVAL: Duration = Duration::from_secs(2);

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

enum CliAction {
    Run,
    Help,
    Version,
}

struct CliOptions {
    config: Option<PathBuf>,
    action: CliAction,
}

fn parse_cli() -> Result<CliOptions, String> {
    let mut config = None;
    let mut action = CliAction::Run;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let text = arg.to_string_lossy();
        if text == "--help" || text == "-h" {
            action = CliAction::Help;
        } else if text == "--version" || text == "-V" {
            action = CliAction::Version;
        } else if text == "--config" {
            let value = args
                .next()
                .ok_or_else(|| "--config requires a file path".to_string())?;
            config = Some(PathBuf::from(value));
        } else if let Some(rest) = text.strip_prefix("--config=") {
            if rest.is_empty() {
                return Err("--config requires a file path".to_string());
            }
            config = Some(PathBuf::from(rest));
        } else {
            return Err(format!("Unknown argument: {text}"));
        }
    }
    Ok(CliOptions { config, action })
}

fn usage() -> String {
    format!(
        "{PRODUCT_NAME} {VERSION}\n\
         UPnP/DLNA media server, discovery engine and control point.\n\n\
         USAGE:\n    dlna-luna [OPTIONS]\n\n\
         OPTIONS:\n    --config <PATH>    Use this configuration file (or directory)\n    -h, --help         Show this help\n    -V, --version      Show the version\n\n\
         ENVIRONMENT:\n    RDLNA_CONFIG       Configuration file path (overridden by --config)\n"
    )
}

fn fatal(message: &str) -> ExitCode {
    eprintln!("{message}");
    ExitCode::FAILURE
}

/// Launch the desktop application. Blocks until the window closes.
pub fn run_desktop() -> ExitCode {
    let cli = match parse_cli() {
        Ok(cli) => cli,
        Err(err) => return fatal(&format!("{err}\n\n{}", usage())),
    };
    match cli.action {
        CliAction::Help => {
            println!("{}", usage());
            return ExitCode::SUCCESS;
        }
        CliAction::Version => {
            println!("{PRODUCT_NAME} {VERSION}");
            return ExitCode::SUCCESS;
        }
        CliAction::Run => {}
    }

    let paths = match AppPaths::resolve(cli.config) {
        Ok(paths) => paths,
        Err(err) => return fatal(&format!("Cannot resolve application paths: {err}")),
    };
    if let Err(err) = paths.ensure_directories() {
        return fatal(&format!("Cannot create application directories: {err}"));
    }
    // Make downloaded helper binaries (<data_dir>/bin) resolvable by name
    // before any worker thread starts.
    ffmpeg_install::register_tool_dir(&paths.bin_dir);

    let (config, mut warnings) = match config::load_or_create(&paths.config_path) {
        Ok(result) => result,
        Err(err) => {
            return fatal(&format!(
                "Cannot load configuration at {}: {err}",
                paths.config_path.display()
            ))
        }
    };

    let db = match LibraryDatabase::open(&paths.database_path) {
        Ok(db) => Arc::new(db),
        Err(err) => {
            return fatal(&format!(
                "Cannot open media database at {}: {err}",
                paths.database_path.display()
            ))
        }
    };
    let snapshot = match load_initial_snapshot(&db, &config) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            warnings.push(format!("Could not load the media index: {err}"));
            LibrarySnapshot::default()
        }
    };

    let shared = SharedState::new(config, paths, snapshot);
    let log_guard = logging::init(
        Arc::clone(&shared),
        &shared.paths,
        &shared.config.read().logging,
    );
    tracing::info!(
        target: TARGET,
        "{} {} starting (config: {}, data: {})",
        PRODUCT_NAME,
        VERSION,
        shared.paths.config_path.display(),
        shared.paths.data_dir.display()
    );
    for warning in &warnings {
        tracing::warn!(target: "dlna_luna::config", "{}", warning);
    }
    drop(warnings);

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<Command>();
    let gui_tx = cmd_tx.clone();
    let shutdown_tx = cmd_tx.clone();
    drop(cmd_tx);

    let runtime_shared = Arc::clone(&shared);
    let runtime_db = Arc::clone(&db);
    let runtime_thread = std::thread::Builder::new()
        .name("dlna-runtime".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_name("dlna-worker")
                .build()
            {
                Ok(runtime) => runtime,
                Err(err) => {
                    tracing::error!(target: TARGET, "Cannot start async runtime: {}", err);
                    return;
                }
            };
            runtime.block_on(async move {
                ServiceRuntime::new(runtime_shared, runtime_db, cmd_rx).run().await;
            });
        });
    let runtime_thread = match runtime_thread {
        Ok(handle) => handle,
        Err(err) => return fatal(&format!("Cannot start background runtime thread: {err}")),
    };

    let icon = crate::utils::icon::window_icon();
    let native_options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title(PRODUCT_NAME)
            .with_app_id("dlna-luna")
            .with_inner_size([1320.0, 860.0])
            .with_min_inner_size([1000.0, 660.0])
            .with_icon(Arc::new(icon)),
        ..Default::default()
    };

    let gui_shared = Arc::clone(&shared);
    let run_result = eframe::run_native(
        PRODUCT_NAME,
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(crate::gui::DesktopApp::new(
                cc, gui_shared, gui_tx,
            )))
        }),
    );

    // Ask the runtime to stop even if the window was closed by the user or
    // the GUI failed to start, then wait for a clean shutdown (byebye, DB).
    shared.request_shutdown();
    let _ = shutdown_tx.send(Command::Shutdown);
    drop(shutdown_tx);
    if runtime_thread.join().is_err() {
        tracing::error!(target: TARGET, "Background runtime thread panicked during shutdown");
    }
    drop(log_guard);

    match run_result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => fatal(&format!("GUI error: {err}")),
    }
}

// ---------------------------------------------------------------------------
// Service runtime
// ---------------------------------------------------------------------------

struct TaskHandle {
    token: CancellationToken,
    task: JoinHandle<()>,
}

impl TaskHandle {
    async fn stop(mut self, grace: Duration) {
        self.token.cancel();
        if tokio::time::timeout(grace, &mut self.task).await.is_err() {
            self.task.abort();
            let _ = self.task.await;
        }
    }
}

struct ServerHandles {
    token: CancellationToken,
    http: Option<JoinHandle<()>>,
    ssdp: Option<JoinHandle<()>>,
}

struct ServiceRuntime {
    shared: Arc<SharedState>,
    db: Arc<LibraryDatabase>,
    commands: UnboundedReceiver<Command>,
    shutdown: CancellationToken,
    network: NetworkManager,
    hints_tx: UnboundedSender<DiscoveryHint>,
    hints_rx: Option<UnboundedReceiver<DiscoveryHint>>,
    scan_tx: UnboundedSender<ScanRequest>,
    scan_rx: Option<UnboundedReceiver<ScanRequest>>,
    services: Option<ServerHandles>,
    discoverer: Option<TaskHandle>,
    watcher: Option<TaskHandle>,
    playback_poller: Option<TaskHandle>,
    scanner_task: Option<JoinHandle<()>>,
    library_task: Option<JoinHandle<()>>,
    monitor_task: Option<JoinHandle<()>>,
    control: Option<Arc<ControlPointClient>>,
}

impl ServiceRuntime {
    fn new(
        shared: Arc<SharedState>,
        db: Arc<LibraryDatabase>,
        commands: UnboundedReceiver<Command>,
    ) -> Self {
        let (hints_tx, hints_rx) = mpsc::unbounded_channel();
        let (scan_tx, scan_rx) = mpsc::unbounded_channel();
        Self {
            shared,
            db,
            commands,
            shutdown: CancellationToken::new(),
            network: NetworkManager::default(),
            hints_tx,
            hints_rx: Some(hints_rx),
            scan_tx,
            scan_rx: Some(scan_rx),
            services: None,
            discoverer: None,
            watcher: None,
            playback_poller: None,
            scanner_task: None,
            library_task: None,
            monitor_task: None,
            control: None,
        }
    }

    async fn run(mut self) {
        self.refresh_network(false);
        self.start_scanner();
        self.start_library_worker();
        self.start_device_monitor();
        self.start_playback_poller();
        self.restart_watcher().await;
        self.start_tool_installer();

        if self.shared.config.read().server.enabled {
            self.start_services().await;
        } else {
            tracing::info!(target: TARGET, "Media server is disabled in configuration");
        }
        self.start_discoverer().await;

        // Initial diagnostics run in the background so commands are handled
        // immediately (the multicast probe can take a couple of seconds).
        {
            let shared = Arc::clone(&self.shared);
            tokio::spawn(async move {
                run_diagnostics(&shared).await;
            });
        }

        tracing::info!(target: TARGET, "Background services ready");

        let mut net_ticker = tokio::time::interval(NETWORK_POLL_INTERVAL);
        net_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        net_ticker.tick().await;

        loop {
            tokio::select! {
                biased;
                command = self.commands.recv() => {
                    match command {
                        Some(Command::Shutdown) | None => break,
                        Some(command) => self.handle_command(command).await,
                    }
                }
                _ = net_ticker.tick() => {
                    if self.refresh_network(true) {
                        self.on_network_changed().await;
                    }
                }
            }
        }

        self.shutdown_all().await;
    }

    // -- network -----------------------------------------------------------

    fn refresh_network(&mut self, log_changes: bool) -> bool {
        let net_cfg = self.shared.config.read().network.clone();
        let (snapshot, changed) = self.network.refresh(&net_cfg);
        if log_changes {
            if let Some(err) = &snapshot.error {
                tracing::warn!(target: "dlna_luna::network", "Interface enumeration failed: {}", err);
            }
        }
        *self.shared.network.write() = snapshot.clone();
        self.shared.bump_ui();
        if log_changes && changed {
            tracing::info!(
                target: "dlna_luna::network",
                "Network change detected: interface={} ipv4={} ipv6={} gateway={}",
                snapshot.selected_name.as_deref().unwrap_or("none"),
                snapshot
                    .selected_ipv4
                    .map(|i| i.to_string())
                    .unwrap_or_else(|| "none".into()),
                snapshot
                    .selected_ipv6
                    .map(|i| i.to_string())
                    .unwrap_or_else(|| "none".into()),
                snapshot
                    .default_gateway
                    .map(|i| i.to_string())
                    .unwrap_or_else(|| "none".into()),
            );
        }
        changed
    }

    async fn on_network_changed(&mut self) {
        let (server_enabled, discovery_enabled) = {
            let cfg = self.shared.config.read();
            (cfg.server.enabled, cfg.discovery.enabled)
        };
        if server_enabled && self.services.is_some() {
            tracing::info!(
                target: TARGET,
                "Restarting HTTP/SSDP services to follow the new network configuration"
            );
            self.restart_services().await;
        }
        if discovery_enabled {
            self.start_discoverer().await;
        }
    }

    // -- HTTP / SSDP advertiser -------------------------------------------

    async fn start_services(&mut self) {
        if self.services.is_some() {
            return;
        }
        self.refresh_network(false);
        let cfg = self.shared.config_snapshot();

        // Validate everything except library directories: a temporarily
        // missing media folder must not prevent the server from starting.
        let mut check = cfg.clone();
        check.library.directories.clear();
        if let Err(errors) = check.validate() {
            let message = format!("Server not started: {}", errors.join(" "));
            tracing::error!(target: TARGET, "{}", message);
            let mut server = self.shared.server.write();
            server.running = false;
            server.ssdp_running = false;
            server.advertise_ip = None;
            server.error = Some(message);
            drop(server);
            self.shared.bump_ui();
            return;
        }

        let snapshot = self.shared.network.read().clone();
        let bind_ip = resolve_bind_ip(&cfg.network, &snapshot);
        if !bind_ip.is_unspecified() && !bind_address_is_local(bind_ip, &snapshot) {
            let message = format!(
                "Bind address {bind_ip} is not assigned to any local interface"
            );
            tracing::error!(target: TARGET, "{}", message);
            let mut server = self.shared.server.write();
            server.running = false;
            server.ssdp_running = false;
            server.advertise_ip = None;
            server.error = Some(message);
            drop(server);
            self.shared.bump_ui();
            return;
        }

        let advertise_ip = if !bind_ip.is_unspecified() {
            bind_ip
        } else {
            match snapshot.advertise_ip() {
                Some(ip) => ip,
                None => {
                    tracing::warn!(
                        target: "dlna_luna::network",
                        "No LAN address detected; advertising loopback (reachable on this machine only)"
                    );
                    IpAddr::V4(Ipv4Addr::LOCALHOST)
                }
            }
        };
        let base_url = format_base_url(advertise_ip, cfg.server.http_port);

        let listener = match bind_http(bind_ip, cfg.server.http_port).await {
            Ok(listener) => listener,
            Err(err) => {
                tracing::error!(target: TARGET, "{}", err);
                let mut server = self.shared.server.write();
                server.running = false;
                server.ssdp_running = false;
                server.advertise_ip = None;
                server.started_at_ms = None;
                server.error = Some(err);
                drop(server);
                self.shared.bump_ui();
                return;
            }
        };

        {
            let mut server = self.shared.server.write();
            server.running = true;
            server.http_port = cfg.server.http_port;
            server.bind_address = bind_ip.to_string();
            server.advertise_ip = Some(advertise_ip);
            server.ssdp_port = cfg.network.ssdp_port;
            server.ssdp_running = false;
            server.ssdp_error = None;
            server.error = None;
            server.started_at_ms = Some(now_ms());
            server.friendly_name = cfg.server.friendly_name.clone();
            server.device_uuid = cfg.server.uuid.clone();
        }
        self.shared.bump_ui();
        tracing::info!(
            target: TARGET,
            "Media server starting: {} (bind {}, SSDP advertising {})",
            base_url,
            bind_ip,
            if cfg.network.ssdp_enabled { "enabled" } else { "disabled" }
        );

        let token = CancellationToken::new();
        let http_token = token.child_token();
        let state = HttpState {
            shared: Arc::clone(&self.shared),
            base_url: base_url.clone(),
        };
        let http_shared = Arc::clone(&self.shared);
        let http_task = tokio::spawn(async move {
            if let Err(err) = run_http_server(listener, state, http_token).await {
                tracing::error!(target: "dlna_luna::http", "{}", err);
                let mut server = http_shared.server.write();
                server.running = false;
                server.error = Some(err);
                drop(server);
                http_shared.bump_ui();
            }
        });

        let mut ssdp_task = None;
        if !cfg.network.ssdp_enabled {
            tracing::info!(target: "dlna_luna::ssdp", "SSDP advertising is disabled in settings");
        } else if !advertise_ip.is_ipv4() {
            let message = "SSDP advertising requires an IPv4 address; the HTTP server is still running"
                .to_string();
            tracing::warn!(target: "dlna_luna::ssdp", "{}", message);
            let mut server = self.shared.server.write();
            server.ssdp_running = false;
            server.ssdp_error = Some(message);
            drop(server);
            self.shared.bump_ui();
        } else {
            let iface = match advertise_ip {
                IpAddr::V4(v4) => v4,
                IpAddr::V6(_) => unreachable!("checked is_ipv4 above"),
            };
            let multicast = cfg
                .network
                .multicast_address
                .parse::<Ipv4Addr>()
                .unwrap_or(SSDP_MULTICAST_ADDR);
            let advertiser_cfg = AdvertiserConfig {
                udn: format!("uuid:{}", cfg.server.uuid),
                location: format!("{base_url}/rootDesc.xml"),
                server: UPNP_SERVER.to_string(),
                friendly_name: cfg.server.friendly_name.clone(),
                multicast_addr: multicast,
                port: cfg.network.ssdp_port,
                ttl: cfg.network.multicast_ttl,
                interface: iface,
                advertise_interval_secs: cfg.network.advertise_interval_seconds,
            };
            match SsdpAdvertiser::bind(advertiser_cfg) {
                Ok(advertiser) => {
                    {
                        let mut server = self.shared.server.write();
                        server.ssdp_running = true;
                        server.ssdp_error = None;
                    }
                    self.shared.bump_ui();
                    let ssdp_token = token.child_token();
                    let hints = self.hints_tx.clone();
                    let task = tokio::spawn(async move {
                        advertiser.run(ssdp_token, hints).await;
                    });
                    ssdp_task = Some(task);
                }
                Err(err) => {
                    tracing::warn!(
                        target: "dlna_luna::ssdp",
                        "SSDP advertising unavailable (HTTP server continues): {}",
                        err
                    );
                    let mut server = self.shared.server.write();
                    server.ssdp_running = false;
                    server.ssdp_error = Some(err);
                    drop(server);
                    self.shared.bump_ui();
                }
            }
        }

        self.services = Some(ServerHandles {
            token,
            http: Some(http_task),
            ssdp: ssdp_task,
        });
    }

    async fn stop_services(&mut self) {
        if let Some(mut handles) = self.services.take() {
            handles.token.cancel();
            if let Some(mut http) = handles.http.take() {
                if tokio::time::timeout(Duration::from_secs(2), &mut http)
                    .await
                    .is_err()
                {
                    tracing::debug!(
                        target: TARGET,
                        "HTTP server did not stop gracefully in time; aborting remaining connections"
                    );
                    http.abort();
                    let _ = http.await;
                }
            }
            if let Some(mut ssdp) = handles.ssdp.take() {
                if tokio::time::timeout(Duration::from_millis(1000), &mut ssdp)
                    .await
                    .is_err()
                {
                    ssdp.abort();
                    let _ = ssdp.await;
                }
            }
            tracing::info!(target: TARGET, "Media server stopped");
        }
        {
            let mut server = self.shared.server.write();
            server.running = false;
            server.ssdp_running = false;
            server.advertise_ip = None;
            server.started_at_ms = None;
        }
        self.shared.bump_ui();
    }

    async fn restart_services(&mut self) {
        self.stop_services().await;
        self.start_services().await;
    }

    // -- SSDP discovery ----------------------------------------------------

    async fn start_discoverer(&mut self) {
        if let Some(handle) = self.discoverer.take() {
            handle.stop(Duration::from_millis(800)).await;
        }
        let cfg = self.shared.config_snapshot();
        if !cfg.discovery.enabled {
            tracing::info!(target: "dlna_luna::ssdp", "SSDP discovery is disabled in settings");
            return;
        }
        let snapshot = self.shared.network.read().clone();
        let Some(interface) = snapshot.selected_ipv4 else {
            tracing::warn!(
                target: "dlna_luna::ssdp",
                "SSDP discovery skipped: no IPv4 interface is selected"
            );
            return;
        };
        let multicast_addr = cfg
            .network
            .multicast_address
            .parse::<Ipv4Addr>()
            .unwrap_or(SSDP_MULTICAST_ADDR);
        let discoverer_cfg = DiscovererConfig {
            multicast_addr,
            port: cfg.network.ssdp_port,
            interface,
            ttl: cfg.network.multicast_ttl,
            interval: Duration::from_secs(cfg.discovery.interval_seconds.max(1)),
            timeout: Duration::from_secs(cfg.discovery.timeout_seconds.max(1)),
            user_agent: format!("Windows/10.0 UPnP/1.0 {PRODUCT_NAME}/{VERSION}"),
        };
        let token = CancellationToken::new();
        let task_token = token.clone();
        let hints = self.hints_tx.clone();
        let task = tokio::spawn(async move {
            if let Err(err) = run_discoverer(discoverer_cfg, task_token, hints).await {
                tracing::warn!(target: "dlna_luna::ssdp", "SSDP discovery stopped: {}", err);
            }
        });
        self.discoverer = Some(TaskHandle { token, task });
    }

    // -- persistent background tasks --------------------------------------

    fn start_scanner(&mut self) {
        let Some(hints_rx) = self.hints_rx.take() else {
            return;
        };
        let own_udn = format!("uuid:{}", self.shared.config.read().server.uuid);
        let shared = Arc::clone(&self.shared);
        let token = self.shutdown.child_token();
        let task = tokio::spawn(async move {
            run_scanner(shared, own_udn, hints_rx, token).await;
        });
        self.scanner_task = Some(task);
    }

    fn start_library_worker(&mut self) {
        let Some(scan_rx) = self.scan_rx.take() else {
            return;
        };
        let shared = Arc::clone(&self.shared);
        let db = Arc::clone(&self.db);
        let token = self.shutdown.child_token();
        let task = tokio::spawn(async move {
            run_library_worker(shared, db, scan_rx, token).await;
        });
        self.library_task = Some(task);
    }

    fn start_device_monitor(&mut self) {
        let shared = Arc::clone(&self.shared);
        let token = self.shutdown.child_token();
        let task = tokio::spawn(async move {
            run_device_monitor(shared, token).await;
        });
        self.monitor_task = Some(task);
    }

    fn start_playback_poller(&mut self) {
        let shared = Arc::clone(&self.shared);
        let token = CancellationToken::new();
        let task_token = token.clone();
        let task = tokio::spawn(async move {
            let client = match ControlPointClient::new() {
                Ok(client) => client,
                Err(err) => {
                    tracing::error!(target: "dlna_luna::control", "Control point unavailable: {}", err);
                    return;
                }
            };
            let mut ticker = tokio::time::interval(PLAYBACK_POLL_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = task_token.cancelled() => break,
                    _ = ticker.tick() => {
                        let selected = shared.playback.read().renderer_udn.is_some();
                        if selected {
                            refresh_renderer(&client, &shared).await;
                        }
                    }
                }
            }
        });
        self.playback_poller = Some(TaskHandle { token, task });
    }

    /// Download FFmpeg/FFprobe into the tool directory when they are missing.
    /// Runs in the background so startup and the GUI are never blocked.
    fn start_tool_installer(&mut self) {
        let shared = Arc::clone(&self.shared);
        tokio::spawn(async move {
            let (streaming, bin_dir) = {
                let config = shared.config.read();
                (config.streaming.clone(), shared.paths.bin_dir.clone())
            };
            match ffmpeg_install::ensure_ffmpeg_tools(&streaming, &bin_dir).await {
                Ok(ffmpeg_install::InstallOutcome::Installed { ffmpeg, ffprobe }) => {
                    tracing::info!(
                        target: "dlna_luna::streaming",
                        "FFmpeg and FFprobe are ready: {} / {}",
                        ffmpeg.display(),
                        ffprobe.display()
                    );
                    shared.bump_ui();
                }
                Ok(ffmpeg_install::InstallOutcome::AlreadyAvailable) => {
                    tracing::debug!(target: "dlna_luna::streaming", "FFmpeg/FFprobe already available");
                }
                Err(err) => {
                    tracing::warn!(target: "dlna_luna::streaming", "FFmpeg/FFprobe setup: {}", err);
                }
            }
        });
    }

    async fn restart_watcher(&mut self) {
        if let Some(handle) = self.watcher.take() {
            handle.stop(Duration::from_secs(2)).await;
        }
        let token = CancellationToken::new();
        let task_token = token.clone();
        let shared = Arc::clone(&self.shared);
        let scan_tx = self.scan_tx.clone();
        let task = tokio::spawn(async move {
            run_watcher(shared, scan_tx, task_token).await;
        });
        self.watcher = Some(TaskHandle { token, task });
    }

    // -- commands ----------------------------------------------------------

    async fn handle_command(&mut self, command: Command) {
        match command {
            Command::ApplyConfig(cfg) => self.apply_config(*cfg).await,
            Command::SetServerEnabled(enabled) => {
                let mut cfg = self.shared.config_snapshot();
                if cfg.server.enabled != enabled {
                    cfg.server.enabled = enabled;
                    if let Err(err) = config::save(&self.shared.paths.config_path, &cfg) {
                        tracing::error!(target: "dlna_luna::config", "Could not save configuration: {}", err);
                    }
                    *self.shared.config.write() = cfg;
                    self.shared.bump_ui();
                    if enabled {
                        tracing::info!(target: TARGET, "Starting media server on user request");
                        self.start_services().await;
                    } else {
                        tracing::info!(target: TARGET, "Stopping media server on user request");
                        self.stop_services().await;
                    }
                }
            }
            Command::RefreshDiscovery => {
                let enabled = self.shared.config.read().discovery.enabled;
                if !enabled {
                    tracing::info!(target: "dlna_luna::ssdp", "Discovery is disabled in settings");
                } else {
                    tracing::info!(target: "dlna_luna::ssdp", "Manual discovery refresh requested");
                    // Restarting the discoverer sends an M-SEARCH burst immediately.
                    self.start_discoverer().await;
                }
            }
            Command::RefreshNetwork => {
                tracing::info!(target: "dlna_luna::network", "Manual network refresh requested");
                let changed = self.refresh_network(true);
                if changed {
                    self.on_network_changed().await;
                }
                let shared = Arc::clone(&self.shared);
                tokio::spawn(async move {
                    run_diagnostics(&shared).await;
                });
            }
            Command::SelectRenderer(udn) => match select_renderer(&self.shared, udn.clone()) {
                Ok(()) => tracing::info!(
                    target: "dlna_luna::control",
                    "Renderer selected: {}",
                    udn.as_deref().unwrap_or("none")
                ),
                Err(err) => {
                    tracing::warn!(target: "dlna_luna::control", "Cannot select renderer: {}", err);
                    report_error(&self.shared, err);
                }
            },
            Command::PlayMedia {
                renderer_udn,
                media_id,
            } => {
                if let Some(client) = self.control_client() {
                    if let Err(err) =
                        play_media(&client, &self.shared, &renderer_udn, media_id).await
                    {
                        tracing::warn!(target: "dlna_luna::control", "Play media failed: {}", err);
                        report_error(&self.shared, err);
                    }
                }
            }
            Command::Transport(action) => {
                if let Some(client) = self.control_client() {
                    if let Err(err) = send_transport(&client, &self.shared, action).await {
                        let label = match action {
                            TransportAction::Play => "Play",
                            TransportAction::Pause => "Pause",
                            TransportAction::Stop => "Stop",
                        };
                        tracing::warn!(target: "dlna_luna::control", "{} failed: {}", label, err);
                        report_error(&self.shared, err);
                    }
                }
            }
            Command::Seek(seconds) => {
                if let Some(client) = self.control_client() {
                    if let Err(err) = seek(&client, &self.shared, seconds).await {
                        tracing::warn!(target: "dlna_luna::control", "Seek failed: {}", err);
                        report_error(&self.shared, err);
                    }
                }
            }
            Command::SetVolume(volume) => {
                if let Some(client) = self.control_client() {
                    if let Err(err) = set_volume(&client, &self.shared, volume.min(100)).await {
                        tracing::warn!(target: "dlna_luna::control", "Set volume failed: {}", err);
                        report_error(&self.shared, err);
                    }
                }
            }
            Command::SetMute(mute) => {
                if let Some(client) = self.control_client() {
                    if let Err(err) = set_mute(&client, &self.shared, mute).await {
                        tracing::warn!(target: "dlna_luna::control", "Set mute failed: {}", err);
                        report_error(&self.shared, err);
                    }
                }
            }
            Command::AddDirectory { path, recursive } => {
                let mut cfg = self.shared.config_snapshot();
                match config::add_media_directory(&mut cfg, &path, recursive) {
                    Ok(()) => {
                        tracing::info!(target: "dlna_luna::library", "Adding media directory {}", path.display());
                        self.apply_config(cfg).await;
                    }
                    Err(err) => {
                        tracing::warn!(target: "dlna_luna::library", "Cannot add directory {}: {}", path.display(), err);
                    }
                }
            }
            Command::RemoveDirectory(path) => {
                let mut cfg = self.shared.config_snapshot();
                let before = cfg.library.directories.len();
                let target = normalize_canonical(Path::new(&path));
                cfg.library.directories.retain(|d| {
                    normalize_canonical(Path::new(&d.path)) != target && d.path != path
                });
                if cfg.library.directories.len() != before {
                    tracing::info!(target: "dlna_luna::library", "Removing media directory {}", path);
                    self.apply_config(cfg).await;
                } else {
                    tracing::warn!(target: "dlna_luna::library", "Directory is not configured: {}", path);
                }
            }
            Command::UpdateDirectory {
                path,
                enabled,
                recursive,
            } => {
                let mut cfg = self.shared.config_snapshot();
                let target = normalize_canonical(Path::new(&path));
                let mut found = false;
                for dir in &mut cfg.library.directories {
                    if dir.path == path || normalize_canonical(Path::new(&dir.path)) == target {
                        found = true;
                        if enabled && !Path::new(&dir.path).is_dir() {
                            tracing::warn!(
                                target: "dlna_luna::library",
                                "Cannot enable missing directory {}",
                                dir.path
                            );
                            return;
                        }
                        dir.enabled = enabled;
                        dir.recursive = recursive;
                    }
                }
                if found {
                    self.apply_config(cfg).await;
                } else {
                    tracing::warn!(target: "dlna_luna::library", "Directory is not configured: {}", path);
                }
            }
            Command::Reindex { directory } => match directory {
                Some(dir) => {
                    let path = PathBuf::from(&dir);
                    if !path.is_dir() {
                        tracing::warn!(target: "dlna_luna::library", "Cannot reindex missing directory {}", dir);
                    } else {
                        tracing::info!(target: "dlna_luna::library", "Reindex requested for {}", dir);
                        let _ = self.scan_tx.send(ScanRequest::ScanDirectory(path));
                    }
                }
                None => {
                    tracing::info!(target: "dlna_luna::library", "Full library reindex requested");
                    let _ = self.scan_tx.send(ScanRequest::ScanAll);
                }
            },
            Command::RunDiagnostics => {
                tracing::info!(target: "dlna_luna::diagnostics", "Running network and server diagnostics");
                let shared = Arc::clone(&self.shared);
                tokio::spawn(async move {
                    run_diagnostics(&shared).await;
                });
            }
            Command::ExportDiagnostics { path } => {
                self.export_diagnostics(path).await;
            }
            Command::SetLogLevel(level) => {
                let level = level.trim().to_ascii_lowercase();
                if !matches!(level.as_str(), "trace" | "debug" | "info" | "warn" | "error") {
                    tracing::warn!(target: "dlna_luna::config", "Ignoring invalid log level '{}'", level);
                } else {
                    let mut cfg = self.shared.config_snapshot();
                    cfg.logging.level = level;
                    self.apply_config(cfg).await;
                }
            }
            Command::Shutdown => {}
        }
    }

    fn control_client(&mut self) -> Option<Arc<ControlPointClient>> {
        if self.control.is_none() {
            match ControlPointClient::new() {
                Ok(client) => self.control = Some(Arc::new(client)),
                Err(err) => {
                    tracing::error!(target: "dlna_luna::control", "Cannot initialize control point: {}", err);
                    report_error(&self.shared, format!("Control point unavailable: {err}"));
                    return None;
                }
            }
        }
        self.control.clone()
    }

    async fn export_diagnostics(&mut self, path: PathBuf) {
        let path_display = path.display().to_string();
        run_diagnostics(&self.shared).await;
        let text = render_diagnostics_report(&self.shared);
        let result = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            std::fs::write(&path, text.as_bytes())
        })
        .await;
        match result {
            Ok(Ok(())) => tracing::info!(target: TARGET, "Diagnostics exported to {}", path_display),
            Ok(Err(err)) => {
                tracing::error!(target: TARGET, "Failed to export diagnostics to {}: {}", path_display, err)
            }
            Err(err) => tracing::error!(target: TARGET, "Diagnostics export task failed: {}", err),
        }
    }

    // -- configuration apply ----------------------------------------------

    async fn apply_config(&mut self, mut new_cfg: AppConfig) {
        new_cfg.normalize();
        if let Err(errors) = new_cfg.validate() {
            for error in &errors {
                tracing::warn!(target: "dlna_luna::config", "Configuration rejected: {}", error);
            }
            return;
        }
        let old = self.shared.config_snapshot();
        if let Err(err) = config::save(&self.shared.paths.config_path, &new_cfg) {
            tracing::error!(
                target: "dlna_luna::config",
                "Could not persist configuration to {}: {}",
                self.shared.paths.config_path.display(),
                err
            );
        }
        *self.shared.config.write() = new_cfg.clone();
        self.shared.bump_ui();
        tracing::info!(target: "dlna_luna::config", "Configuration applied");

        if old.logging.level != new_cfg.logging.level {
            logging::set_level(&new_cfg.logging.level);
            tracing::info!(
                target: "dlna_luna::config",
                "Log level set to {}",
                new_cfg.logging.level
            );
        }
        if old.logging.file_enabled != new_cfg.logging.file_enabled {
            tracing::info!(
                target: "dlna_luna::config",
                "Log file setting changed; restart the application to apply it"
            );
        }

        let network_changed = old.network != new_cfg.network;
        let server_identity_changed = old.server.enabled != new_cfg.server.enabled
            || old.server.friendly_name != new_cfg.server.friendly_name
            || old.server.http_port != new_cfg.server.http_port
            || old.server.uuid != new_cfg.server.uuid
            || old.server.model_name != new_cfg.server.model_name
            || old.server.manufacturer != new_cfg.server.manufacturer;
        let discovery_changed = old.discovery != new_cfg.discovery
            || old.network.ssdp_port != new_cfg.network.ssdp_port
            || old.network.multicast_address != new_cfg.network.multicast_address
            || old.network.multicast_ttl != new_cfg.network.multicast_ttl;

        if network_changed {
            self.refresh_network(false);
        }

        if server_identity_changed || network_changed {
            if new_cfg.server.enabled {
                self.restart_services().await;
            } else {
                self.stop_services().await;
            }
        }

        if discovery_changed || network_changed {
            self.start_discoverer().await;
        }

        self.apply_library_changes(&old, &new_cfg).await;
    }

    async fn apply_library_changes(&mut self, old: &AppConfig, new: &AppConfig) {
        let dirs_changed = old.library.directories != new.library.directories;
        if dirs_changed {
            let new_enabled: HashSet<PathBuf> = new
                .library
                .directories
                .iter()
                .filter(|d| d.enabled)
                .map(|d| normalize_canonical(Path::new(&d.path)))
                .collect();

            // Remove index entries for directories that were removed or disabled.
            for old_dir in &old.library.directories {
                if !old_dir.enabled {
                    continue;
                }
                let normalized = normalize_canonical(Path::new(&old_dir.path));
                if !new_enabled.contains(&normalized) {
                    tracing::info!(
                        target: "dlna_luna::library",
                        "Directory removed or disabled; removing indexed entries for {}",
                        old_dir.path
                    );
                    let _ = self
                        .scan_tx
                        .send(ScanRequest::RemoveDirectory(PathBuf::from(&old_dir.path)));
                }
            }

            // Scan newly added directories and directories whose recursion changed.
            let old_settings: HashMap<PathBuf, (bool, bool)> = old
                .library
                .directories
                .iter()
                .map(|d| {
                    (
                        normalize_canonical(Path::new(&d.path)),
                        (d.enabled, d.recursive),
                    )
                })
                .collect();
            for new_dir in new.library.directories.iter().filter(|d| d.enabled) {
                let normalized = normalize_canonical(Path::new(&new_dir.path));
                let needs_scan = match old_settings.get(&normalized) {
                    Some((true, recursive)) => *recursive != new_dir.recursive,
                    _ => true,
                };
                if needs_scan {
                    tracing::info!(
                        target: "dlna_luna::library",
                        "Directory added or changed; scanning {}",
                        new_dir.path
                    );
                    let _ = self
                        .scan_tx
                        .send(ScanRequest::ScanDirectory(PathBuf::from(&new_dir.path)));
                }
            }

            self.restart_watcher().await;
        } else {
            let scan_settings_changed = old.library.max_file_size_mb != new.library.max_file_size_mb
                || old.library.stability_delay_ms != new.library.stability_delay_ms
                || old.library.recursive != new.library.recursive;
            if scan_settings_changed
                || (!old.library.auto_scan && new.library.auto_scan)
            {
                tracing::info!(target: "dlna_luna::library", "Library settings changed; requesting full rescan");
                let _ = self.scan_tx.send(ScanRequest::ScanAll);
            }
        }
    }

    // -- shutdown ----------------------------------------------------------

    async fn shutdown_all(&mut self) {
        tracing::info!(target: TARGET, "Shutting down background services");
        if let Some(poller) = self.playback_poller.take() {
            poller.stop(Duration::from_millis(600)).await;
        }
        if let Some(discoverer) = self.discoverer.take() {
            discoverer.stop(Duration::from_millis(800)).await;
        }
        self.stop_services().await;
        if let Some(watcher) = self.watcher.take() {
            watcher.stop(Duration::from_secs(2)).await;
        }
        self.shutdown.cancel();
        let tasks = [
            ("device scanner", self.scanner_task.take()),
            ("library worker", self.library_task.take()),
            ("device monitor", self.monitor_task.take()),
        ];
        for (name, task) in tasks {
            if let Some(mut task) = task {
                if tokio::time::timeout(Duration::from_secs(3), &mut task)
                    .await
                    .is_err()
                {
                    tracing::debug!(target: TARGET, "{} did not stop in time; aborting", name);
                    task.abort();
                    let _ = task.await;
                }
            }
        }
        tracing::info!(target: TARGET, "Shutdown complete");
    }
}

// ---------------------------------------------------------------------------
// Diagnostics report
// ---------------------------------------------------------------------------

fn render_diagnostics_report(shared: &SharedState) -> String {
    let mut out = String::new();
    let config = shared.config_snapshot();
    let server = shared.server_snapshot();
    let network: NetworkSnapshot = shared.network.read().clone();
    let devices = shared.devices.read().clone();
    let diagnostics = shared.diagnostics.read().clone();
    let media = shared.media_snapshot();
    let sessions = shared.sessions.read().snapshot();
    let logs: Vec<_> = shared.logs.read().iter().cloned().collect();

    let _ = writeln!(out, "{PRODUCT_NAME} {VERSION} — Diagnostics report");
    let _ = writeln!(
        out,
        "Generated: {}",
        Local::now().format("%Y-%m-%d %H:%M:%S %z")
    );
    let _ = writeln!(out, "Uptime: {} s", shared.uptime_seconds());
    let _ = writeln!(out, "Config file: {}", shared.paths.config_path.display());
    let _ = writeln!(out, "Data directory: {}", shared.paths.data_dir.display());
    let _ = writeln!(out, "Database: {}", shared.paths.database_path.display());
    let _ = writeln!(out);

    let _ = writeln!(out, "== Server ==");
    let _ = writeln!(out, "Running: {}", server.running);
    let _ = writeln!(out, "Friendly name: {}", server.friendly_name);
    let _ = writeln!(out, "Device UUID: {}", server.device_uuid);
    let _ = writeln!(out, "HTTP port: {}", server.http_port);
    let _ = writeln!(out, "Bind address: {}", server.bind_address);
    let _ = writeln!(
        out,
        "Endpoint: {}",
        server.endpoint().unwrap_or_else(|| "none".into())
    );
    let _ = writeln!(out, "SSDP running: {}", server.ssdp_running);
    let _ = writeln!(out, "SSDP port: {}", server.ssdp_port);
    if let Some(err) = &server.error {
        let _ = writeln!(out, "Server error: {err}");
    }
    if let Some(err) = &server.ssdp_error {
        let _ = writeln!(out, "SSDP error: {err}");
    }
    let _ = writeln!(out, "HTTP requests served: {}", shared.http.requests.load(std::sync::atomic::Ordering::Relaxed));
    let _ = writeln!(out, "HTTP bytes sent: {}", shared.http.bytes_out.load(std::sync::atomic::Ordering::Relaxed));
    let _ = writeln!(out, "Library items: {}", media.total_items());
    let _ = writeln!(out, "Active sessions: {}", sessions.len());
    let _ = writeln!(out);

    let _ = writeln!(out, "== Network ==");
    let _ = writeln!(out, "Hostname: {}", network.hostname);
    let _ = writeln!(
        out,
        "Selected interface: {}",
        network.selected_name.as_deref().unwrap_or("none")
    );
    let _ = writeln!(
        out,
        "Selected IPv4: {}",
        network
            .selected_ipv4
            .map(|i| i.to_string())
            .unwrap_or_else(|| "none".into())
    );
    let _ = writeln!(
        out,
        "Selected IPv6: {}",
        network
            .selected_ipv6
            .map(|i| i.to_string())
            .unwrap_or_else(|| "none".into())
    );
    let _ = writeln!(
        out,
        "Default gateway: {}",
        network
            .default_gateway
            .map(|i| i.to_string())
            .unwrap_or_else(|| "none".into())
    );
    if let Some(err) = &network.error {
        let _ = writeln!(out, "Network error: {err}");
    }
    for iface in &network.interfaces {
        let v4: Vec<String> = iface
            .ipv4
            .iter()
            .map(|a| format!("{}/{}", a.address, a.prefix_len))
            .collect();
        let v6: Vec<String> = iface
            .ipv6
            .iter()
            .map(|a| format!("{}/{}", a.address, a.prefix_len))
            .collect();
        let _ = writeln!(
            out,
            "  - {} [{}] ipv4=[{}] ipv6=[{}]{}",
            iface.display_name(),
            if iface.is_up { "up" } else { "down" },
            v4.join(", "),
            v6.join(", "),
            if iface.is_loopback { " loopback" } else { "" }
        );
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "== Diagnostics ==");
    if diagnostics.entries.is_empty() {
        let _ = writeln!(out, "(no diagnostics recorded)");
    } else {
        for entry in &diagnostics.entries {
            let _ = writeln!(
                out,
                "[{}] {}: {}",
                entry.status.label(),
                entry.name,
                entry.detail
            );
        }
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "== Discovered devices ({}) ==", devices.devices.len());
    if devices.devices.is_empty() {
        let _ = writeln!(out, "(none)");
    } else {
        for device in &devices.devices {
            let _ = writeln!(
                out,
                "  - [{}] {} — {} at {} ({}) services: {}",
                if device.online { "online" } else { "offline" },
                device.display_name(),
                device.kind_label(),
                device.address,
                device.location,
                device.service_short_names().join(", ")
            );
        }
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "== Active streaming sessions ({}) ==", sessions.len());
    for session in &sessions {
        let _ = writeln!(
            out,
            "  - #{} {} -> {} ({}/{} bytes{})",
            session.id,
            session.title,
            session.remote_addr,
            session.bytes_sent,
            session.total_bytes,
            if session.transcoded { ", transcoded" } else { "" }
        );
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "== Configuration ==");
    match toml::to_string_pretty(&config) {
        Ok(text) => out.push_str(&text),
        Err(err) => {
            let _ = writeln!(out, "(could not serialize configuration: {err})");
        }
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "== Recent log lines (last {} of {}) ==", logs.len().min(300), logs.len());
    for line in logs.iter().rev().take(300).rev() {
        let _ = writeln!(
            out,
            "{} {:<5} {} {}",
            format_local(line.timestamp_ms),
            line.level.label(),
            line.target,
            line.message
        );
    }
    out
}
