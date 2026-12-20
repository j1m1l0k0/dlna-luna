//! Windows system tray icon and context menu.
//!
//! The tray mirrors the GUI: every page can be opened and the main runtime
//! commands (server, discovery, playback, library, diagnostics) can be sent
//! straight from the right-click menu. Menu events are delivered by muda on the
//! thread that pumps the Win32 message loop - the thread eframe runs on - so a
//! global handler queues them and asks egui for a repaint; [`Tray::poll`]
//! drains the queue once per frame.
//!
//! The menu contents are derived by [`menu_model`] from a [`TrayState`]
//! snapshot, which keeps the display logic independent from the Win32 glue and
//! unit-testable.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use eframe::egui;
use tray_icon::menu::{
    CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu,
};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::core::state::{ServerStatus, SharedState};
use crate::gui::Page;
use crate::streaming::controller::PlaybackState;
use crate::utils::icon::rgba_icon;

/// Actions a tray menu entry can trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    /// Show or hide the main window.
    ToggleWindow,
    /// Show the window on the given page.
    Navigate(Page),
    /// Start or stop the media server.
    ToggleServer,
    RefreshDiscovery,
    RefreshNetwork,
    Play,
    Pause,
    Stop,
    VolumeUp,
    VolumeDown,
    ToggleMute,
    ReindexAll,
    RunDiagnostics,
    ExportDiagnostics,
    ClearLogs,
    Quit,
}

/// Event queued by the global muda/tray-icon handlers.
#[derive(Debug, Clone)]
enum TrayEvent {
    Menu(MenuId),
    IconLeftClick,
}

/// Snapshot of everything the tray menu displays.
#[derive(Debug, Clone)]
struct TrayState {
    server: ServerStatus,
    server_enabled: bool,
    playback: PlaybackState,
    page: Page,
    window_visible: bool,
}

impl TrayState {
    fn capture(shared: &SharedState, page: Page, window_visible: bool) -> Self {
        Self {
            server: shared.server_snapshot(),
            server_enabled: shared.config.read().server.enabled,
            playback: shared.playback.read().clone(),
            page,
            window_visible,
        }
    }
}

/// Text and enabled state of every dynamic menu entry.
#[derive(Debug, Clone, PartialEq)]
struct MenuModel {
    status: String,
    renderer: String,
    show_hide: &'static str,
    server: &'static str,
    play_enabled: bool,
    pause_enabled: bool,
    stop_enabled: bool,
    volume_up_enabled: bool,
    volume_down_enabled: bool,
    mute_enabled: bool,
    mute_checked: bool,
    page: Page,
}

/// Derive the menu contents from a state snapshot.
///
/// Transport and volume entries use the same gating as the Streaming page:
/// the renderer must be connected, advertise the capability and - when it
/// reports `GetCurrentTransportActions` - accept the action right now.
fn menu_model(state: &TrayState) -> MenuModel {
    let playback = &state.playback;
    let caps = &playback.capabilities;
    let connected = playback.connected;

    let can_play = connected && caps.transport_control && playback.supports_action("Play");
    let can_pause = connected && caps.pause && playback.supports_action("Pause");
    let can_stop = connected && caps.transport_control && playback.supports_action("Stop");
    let volume_ready = connected && caps.volume && playback.volume.is_some();
    let mute_ready = connected && caps.mute;
    let volume = playback.volume.unwrap_or(0);

    let status = if state.server.running {
        match state.server.endpoint() {
            Some(endpoint) => format!("Media server running · {endpoint}"),
            None => "Media server running".to_string(),
        }
    } else if state.server_enabled {
        "Media server stopped".to_string()
    } else {
        "Media server disabled".to_string()
    };

    let renderer = if playback.has_renderer() {
        let suffix = if connected {
            playback.state_label().to_string()
        } else {
            "offline".to_string()
        };
        format!("{} · {}", playback.renderer_name, suffix)
    } else {
        "No renderer selected".to_string()
    };

    MenuModel {
        status,
        renderer,
        show_hide: if state.window_visible {
            "Hide window"
        } else {
            "Show window"
        },
        server: if state.server.running {
            "Stop media server"
        } else {
            "Start media server"
        },
        play_enabled: can_play,
        pause_enabled: can_pause,
        stop_enabled: can_stop,
        volume_up_enabled: volume_ready && volume < 100,
        volume_down_enabled: volume_ready && volume > 0,
        mute_enabled: mute_ready,
        mute_checked: playback.mute.unwrap_or(false),
        page: state.page,
    }
}

/// Live tray icon. Held by the desktop application for its whole lifetime.
pub struct Tray {
    icon: TrayIcon,
    events: Arc<Mutex<VecDeque<TrayEvent>>>,
    actions: HashMap<MenuId, TrayAction>,
    status: MenuItem,
    renderer: MenuItem,
    show_hide: MenuItem,
    server: MenuItem,
    play: MenuItem,
    pause: MenuItem,
    stop: MenuItem,
    volume_up: MenuItem,
    volume_down: MenuItem,
    mute: CheckMenuItem,
    pages: Vec<(Page, CheckMenuItem)>,
    last_model: Option<MenuModel>,
}

impl Tray {
    /// Create the tray icon, its menu and the global event handlers.
    ///
    /// Must be called on the thread running the Win32 event loop (the eframe
    /// main thread).
    pub fn new(ctx: &egui::Context) -> Result<Self, String> {
        let menu = Menu::new();

        let status = MenuItem::new("DLNA-Luna", false, None);
        let renderer = MenuItem::new("No renderer selected", false, None);
        let show_hide = MenuItem::new("Hide window", true, None);
        let server = MenuItem::new("Start media server", true, None);
        let refresh_discovery = MenuItem::new("Refresh discovery now", true, None);
        let refresh_network = MenuItem::new("Refresh network interfaces", true, None);

        let play = MenuItem::new("Play", false, None);
        let pause = MenuItem::new("Pause", false, None);
        let stop = MenuItem::new("Stop", false, None);
        let volume_up = MenuItem::new("Volume +10%", false, None);
        let volume_down = MenuItem::new("Volume -10%", false, None);
        let mute = CheckMenuItem::new("Mute", false, false, None);
        let playback_menu = Submenu::new("Playback", true);
        playback_menu
            .append_items(&[
                &play,
                &pause,
                &stop,
                &PredefinedMenuItem::separator(),
                &volume_up,
                &volume_down,
                &mute,
            ])
            .map_err(|err| format!("Cannot build the playback menu: {err}"))?;

        let reindex = MenuItem::new("Reindex everything", true, None);
        let diagnostics = MenuItem::new("Run diagnostics", true, None);
        let export = MenuItem::new("Export diagnostics", true, None);
        let clear_logs = MenuItem::new("Clear log buffer", true, None);
        let library_menu = Submenu::new("Library & diagnostics", true);
        library_menu
            .append_items(&[&reindex, &diagnostics, &export, &clear_logs])
            .map_err(|err| format!("Cannot build the library menu: {err}"))?;

        let pages_menu = Submenu::new("Go to page", true);
        let mut pages = Vec::with_capacity(Page::ALL.len());
        for page in Page::ALL {
            let item = CheckMenuItem::new(
                format!("{} {}", page.icon(), page.label()),
                true,
                false,
                None,
            );
            pages_menu
                .append(&item)
                .map_err(|err| format!("Cannot build the pages menu: {err}"))?;
            pages.push((page, item));
        }

        let quit = MenuItem::new("Quit DLNA-Luna", true, None);

        menu.append_items(&[
            &status,
            &renderer,
            &PredefinedMenuItem::separator(),
            &show_hide,
            &PredefinedMenuItem::separator(),
            &server,
            &refresh_discovery,
            &refresh_network,
            &PredefinedMenuItem::separator(),
            &playback_menu,
            &library_menu,
            &pages_menu,
            &PredefinedMenuItem::separator(),
            &quit,
        ])
        .map_err(|err| format!("Cannot build the tray menu: {err}"))?;

        let (rgba, width, height) = rgba_icon(32);
        let icon = Icon::from_rgba(rgba, width, height)
            .map_err(|err| format!("Invalid tray icon: {err}"))?;
        let tray_icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_icon(icon)
            .with_tooltip("DLNA-Luna")
            .with_menu_on_left_click(false)
            .with_menu_on_right_click(true)
            .build()
            .map_err(|err| format!("Cannot create the tray icon: {err}"))?;

        let mut actions = HashMap::new();
        actions.insert(show_hide.id().clone(), TrayAction::ToggleWindow);
        actions.insert(server.id().clone(), TrayAction::ToggleServer);
        actions.insert(refresh_discovery.id().clone(), TrayAction::RefreshDiscovery);
        actions.insert(refresh_network.id().clone(), TrayAction::RefreshNetwork);
        actions.insert(play.id().clone(), TrayAction::Play);
        actions.insert(pause.id().clone(), TrayAction::Pause);
        actions.insert(stop.id().clone(), TrayAction::Stop);
        actions.insert(volume_up.id().clone(), TrayAction::VolumeUp);
        actions.insert(volume_down.id().clone(), TrayAction::VolumeDown);
        actions.insert(mute.id().clone(), TrayAction::ToggleMute);
        actions.insert(reindex.id().clone(), TrayAction::ReindexAll);
        actions.insert(diagnostics.id().clone(), TrayAction::RunDiagnostics);
        actions.insert(export.id().clone(), TrayAction::ExportDiagnostics);
        actions.insert(clear_logs.id().clone(), TrayAction::ClearLogs);
        actions.insert(quit.id().clone(), TrayAction::Quit);
        for (page, item) in &pages {
            actions.insert(item.id().clone(), TrayAction::Navigate(*page));
        }

        let events: Arc<Mutex<VecDeque<TrayEvent>>> = Arc::default();
        let menu_events = Arc::clone(&events);
        let menu_ctx = ctx.clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            menu_events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push_back(TrayEvent::Menu(event.id));
            menu_ctx.request_repaint();
        }));
        let icon_events = Arc::clone(&events);
        let icon_ctx = ctx.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                icon_events
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push_back(TrayEvent::IconLeftClick);
                icon_ctx.request_repaint();
            }
        }));

        Ok(Self {
            icon: tray_icon,
            events,
            actions,
            status,
            renderer,
            show_hide,
            server,
            play,
            pause,
            stop,
            volume_up,
            volume_down,
            mute,
            pages,
            last_model: None,
        })
    }

    /// Take the actions queued since the last frame.
    pub fn poll(&self) -> Vec<TrayAction> {
        let events: Vec<TrayEvent> = self
            .events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .drain(..)
            .collect();
        events
            .into_iter()
            .filter_map(|event| match event {
                TrayEvent::Menu(id) => self.actions.get(&id).copied(),
                TrayEvent::IconLeftClick => Some(TrayAction::ToggleWindow),
            })
            .collect()
    }

    /// Refresh labels, enabled state and check marks from shared state.
    pub fn sync(&mut self, shared: &SharedState, page: Page, window_visible: bool) {
        let model = menu_model(&TrayState::capture(shared, page, window_visible));
        if self.last_model.as_ref() == Some(&model) {
            return;
        }

        self.status.set_text(&model.status);
        self.renderer.set_text(&model.renderer);
        self.show_hide.set_text(model.show_hide);
        self.server.set_text(model.server);
        self.play.set_enabled(model.play_enabled);
        self.pause.set_enabled(model.pause_enabled);
        self.stop.set_enabled(model.stop_enabled);
        self.volume_up.set_enabled(model.volume_up_enabled);
        self.volume_down.set_enabled(model.volume_down_enabled);
        self.mute.set_enabled(model.mute_enabled);
        self.mute.set_checked(model.mute_checked);
        for (page, item) in &self.pages {
            item.set_checked(*page == model.page);
        }
        let _ = self
            .icon
            .set_tooltip(Some(format!("DLNA-Luna\n{}\n{}", model.status, model.renderer)));

        self.last_model = Some(model);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::device_registry::DeviceCapabilities;

    fn sample_state() -> TrayState {
        TrayState {
            server: ServerStatus::default(),
            server_enabled: true,
            playback: PlaybackState::default(),
            page: Page::Dashboard,
            window_visible: true,
        }
    }

    #[test]
    fn server_status_and_labels_follow_the_server_state() {
        let mut state = sample_state();
        let model = menu_model(&state);
        assert_eq!(model.server, "Start media server");
        assert_eq!(model.status, "Media server stopped");
        assert_eq!(model.show_hide, "Hide window");

        state.server.running = true;
        state.server.advertise_ip = Some("192.168.1.20".parse().unwrap());
        let model = menu_model(&state);
        assert_eq!(model.server, "Stop media server");
        assert_eq!(
            model.status,
            "Media server running · http://192.168.1.20:8200/"
        );

        state.server.running = false;
        state.server_enabled = false;
        state.window_visible = false;
        let model = menu_model(&state);
        assert_eq!(model.status, "Media server disabled");
        assert_eq!(model.show_hide, "Show window");
    }

    #[test]
    fn transport_items_mirror_renderer_capabilities() {
        let mut state = sample_state();
        // No renderer: everything disabled.
        let model = menu_model(&state);
        assert!(!model.play_enabled && !model.pause_enabled && !model.stop_enabled);

        state.playback.connected = true;
        state.playback.renderer_name = "Living Room TV".into();
        state.playback.renderer_udn = Some("uuid:tv".into());
        state.playback.capabilities = DeviceCapabilities {
            transport_control: true,
            pause: true,
            ..Default::default()
        };
        let model = menu_model(&state);
        assert!(model.play_enabled && model.pause_enabled && model.stop_enabled);
        assert!(model.renderer.contains("Living Room TV"));

        // A renderer that reports the allowed actions gates the items.
        state.playback.transport_actions = Some(vec!["Stop".into()]);
        state.playback.transport_state = "PLAYING".into();
        let model = menu_model(&state);
        assert!(!model.play_enabled);
        assert!(!model.pause_enabled);
        assert!(model.stop_enabled);
        assert!(model.renderer.ends_with("Playing"));

        // Offline renderer disables everything again.
        state.playback.connected = false;
        state.playback.transport_actions = None;
        let model = menu_model(&state);
        assert!(!model.play_enabled && !model.pause_enabled && !model.stop_enabled);
        assert!(model.renderer.ends_with("offline"));
    }

    #[test]
    fn volume_and_mute_items_require_reported_state() {
        let mut state = sample_state();
        state.playback.connected = true;
        state.playback.capabilities = DeviceCapabilities {
            volume: true,
            mute: true,
            ..Default::default()
        };
        let model = menu_model(&state);
        assert!(!model.volume_up_enabled && !model.volume_down_enabled);
        // Mute follows the GUI: enabled once the renderer is connected and
        // advertises RenderingControl, even before the state is reported.
        assert!(model.mute_enabled && !model.mute_checked);

        state.playback.volume = Some(50);
        state.playback.mute = Some(true);
        let model = menu_model(&state);
        assert!(model.volume_up_enabled && model.volume_down_enabled);
        assert!(model.mute_enabled && model.mute_checked);

        state.playback.volume = Some(100);
        let model = menu_model(&state);
        assert!(!model.volume_up_enabled);
        assert!(model.volume_down_enabled);

        state.playback.volume = Some(0);
        let model = menu_model(&state);
        assert!(model.volume_up_enabled);
        assert!(!model.volume_down_enabled);
    }

    #[test]
    fn page_check_mark_follows_the_active_page() {
        let mut state = sample_state();
        state.page = Page::Streaming;
        assert_eq!(menu_model(&state).page, Page::Streaming);
    }
}
