//! Registry of discovered UPnP/DLNA devices.

use serde::{Deserialize, Serialize};

use crate::utils::time::now_ms;

/// One service advertised by a device.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceService {
    pub service_type: String,
    pub service_id: String,
    pub control_url: Option<String>,
    pub event_sub_url: Option<String>,
    pub scpd_url: Option<String>,
}

impl DeviceService {
    pub fn short_type(&self) -> String {
        // urn:schemas-upnp-org:service:AVTransport:1 -> AVTransport
        self.service_type
            .split(':')
            .nth(3)
            .unwrap_or(&self.service_type)
            .to_string()
    }

    pub fn is_type(&self, short: &str) -> bool {
        self.service_type
            .to_ascii_lowercase()
            .contains(&format!(":service:{}:", short.to_ascii_lowercase()))
    }
}

/// Feature flags derived from the advertised services. The GUI uses these to
/// show only controls the receiver can actually handle.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceCapabilities {
    pub av_transport: bool,
    pub rendering_control: bool,
    pub connection_manager: bool,
    pub content_directory: bool,
    pub media_receiver_registrar: bool,
    /// Play/Pause/Stop/Seek via AVTransport.
    pub transport_control: bool,
    pub seek: bool,
    pub pause: bool,
    /// Volume/Mute via RenderingControl.
    pub volume: bool,
    pub mute: bool,
}

/// A discovered device with its last known status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpnpDevice {
    /// Device UDN, e.g. `uuid:xxxx`.
    pub udn: String,
    pub device_type: String,
    pub friendly_name: String,
    pub manufacturer: String,
    pub manufacturer_url: Option<String>,
    pub model_name: String,
    pub model_number: String,
    pub model_description: String,
    pub serial_number: Option<String>,
    /// Validated device description URL.
    pub location: String,
    /// IP address of the device (from LOCATION / SSDP source).
    pub address: String,
    pub port: u16,
    pub hostname: Option<String>,
    pub server: String,
    pub services: Vec<DeviceService>,
    pub capabilities: DeviceCapabilities,
    pub last_seen_ms: i64,
    pub first_seen_ms: i64,
    pub expires_at_ms: i64,
    pub online: bool,
    pub boot_id: Option<String>,
    pub icon_url: Option<String>,
}

impl UpnpDevice {
    pub fn ip(&self) -> Option<std::net::IpAddr> {
        self.address.parse().ok()
    }

    pub fn is_renderer(&self) -> bool {
        self.capabilities.av_transport
            || self
                .device_type
                .to_ascii_lowercase()
                .contains("mediarenderer")
    }

    pub fn is_server(&self) -> bool {
        self.capabilities.content_directory
            || self
                .device_type
                .to_ascii_lowercase()
                .contains("mediaserver")
    }

    pub fn kind_label(&self) -> &'static str {
        if self.is_renderer() {
            "MediaRenderer"
        } else if self.is_server() {
            "MediaServer"
        } else {
            "UPnP Device"
        }
    }

    /// Find a service by short name (e.g. `AVTransport`).
    pub fn service(&self, short_name: &str) -> Option<&DeviceService> {
        self.services.iter().find(|s| s.is_type(short_name))
    }

    pub fn service_short_names(&self) -> Vec<String> {
        self.services.iter().map(|s| s.short_type()).collect()
    }

    pub fn is_online_at(&self, now: i64) -> bool {
        self.online && now <= self.expires_at_ms
    }

    pub fn display_name(&self) -> String {
        if self.friendly_name.trim().is_empty() {
            self.model_name.clone()
        } else {
            self.friendly_name.clone()
        }
    }
}

/// Outcome of an SSDP sighting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchResult {
    /// Known device, still fresh; only the timestamp was refreshed.
    Updated,
    /// Description must be fetched (new device, moved, expired or rebooted).
    NeedsFetch,
}

/// Thread-safe-by-exterior registry of discovered devices.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeviceRegistry {
    pub devices: Vec<UpnpDevice>,
    pub revision: u64,
}

impl DeviceRegistry {
    pub fn len(&self) -> usize {
        self.devices.len()
    }

    pub fn is_empty(&self) -> bool {
        self.devices.is_empty()
    }

    pub fn find_by_udn(&self, udn: &str) -> Option<&UpnpDevice> {
        self.devices
            .iter()
            .find(|d| d.udn.eq_ignore_ascii_case(udn))
    }

    pub fn find_by_udn_mut(&mut self, udn: &str) -> Option<&mut UpnpDevice> {
        self.devices
            .iter_mut()
            .find(|d| d.udn.eq_ignore_ascii_case(udn))
    }

    pub fn online_count(&self) -> usize {
        let now = now_ms();
        self.devices.iter().filter(|d| d.is_online_at(now)).count()
    }

    pub fn renderer_count(&self) -> usize {
        let now = now_ms();
        self.devices
            .iter()
            .filter(|d| d.is_renderer() && d.is_online_at(now))
            .count()
    }

    pub fn online_renderers(&self) -> Vec<UpnpDevice> {
        let now = now_ms();
        let mut list: Vec<UpnpDevice> = self
            .devices
            .iter()
            .filter(|d| d.is_renderer() && d.is_online_at(now))
            .cloned()
            .collect();
        list.sort_by_key(|d| d.display_name().to_ascii_lowercase());
        list
    }

    /// Register or refresh a device from a parsed description.
    pub fn upsert(&mut self, mut device: UpnpDevice) -> bool {
        device.online = true;
        self.revision += 1;
        if let Some(existing) = self.find_by_udn_mut(&device.udn) {
            device.first_seen_ms = existing.first_seen_ms;
            let changed = existing.location != device.location
                || existing.friendly_name != device.friendly_name
                || existing.services.len() != device.services.len()
                || existing.model_name != device.model_name;
            *existing = device;
            changed
        } else {
            // Keep the registry bounded: drop the oldest offline entry if full.
            if self.devices.len() >= 4096 {
                if let Some(pos) = self
                    .devices
                    .iter()
                    .enumerate()
                    .filter(|(_, d)| !d.online)
                    .min_by_key(|(_, d)| d.last_seen_ms)
                    .map(|(i, _)| i)
                {
                    self.devices.remove(pos);
                }
            }
            self.devices.push(device);
            true
        }
    }

    /// Update the sighting timestamp for an SSDP message. Returns whether a
    /// description fetch is required.
    pub fn touch(
        &mut self,
        udn: &str,
        location: Option<&str>,
        now: i64,
        cache_max_age_ms: i64,
        offline_after_ms: i64,
        boot_id: Option<&str>,
    ) -> TouchResult {
        let Some(device) = self.find_by_udn_mut(udn) else {
            return TouchResult::NeedsFetch;
        };

        let location_matches = match location {
            Some(loc) => device.location == loc,
            None => true,
        };
        let boot_changed = match (boot_id, device.boot_id.as_deref()) {
            (Some(new), Some(old)) => !new.is_empty() && new != old,
            _ => false,
        };
        let expired = now > device.expires_at_ms.saturating_add(5_000);
        if !location_matches || boot_changed || expired {
            device.last_seen_ms = now;
            return TouchResult::NeedsFetch;
        }

        device.last_seen_ms = now;
        device.online = true;
        device.expires_at_ms = now + cache_max_age_ms.min(offline_after_ms).max(5_000);
        self.revision += 1;
        TouchResult::Updated
    }

    pub fn set_hostname(&mut self, udn: &str, hostname: Option<String>) -> bool {
        let Some(device) = self.find_by_udn_mut(udn) else {
            return false;
        };
        if device.hostname != hostname {
            device.hostname = hostname;
            self.revision += 1;
            true
        } else {
            false
        }
    }

    pub fn remove(&mut self, udn: &str) -> Option<UpnpDevice> {
        let pos = self
            .devices
            .iter()
            .position(|d| d.udn.eq_ignore_ascii_case(udn))?;
        self.revision += 1;
        Some(self.devices.remove(pos))
    }

    /// Update online/offline flags. Returns UDNs whose status transitioned.
    pub fn update_online(&mut self, now: i64) -> Vec<(String, bool)> {
        let mut transitions = Vec::new();
        for device in &mut self.devices {
            let should_be_online = now <= device.expires_at_ms;
            if device.online != should_be_online {
                device.online = should_be_online;
                self.revision += 1;
                transitions.push((device.udn.clone(), should_be_online));
            }
        }
        transitions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(udn: &str, now: i64) -> UpnpDevice {
        UpnpDevice {
            udn: udn.into(),
            device_type: "urn:schemas-upnp-org:device:MediaRenderer:1".into(),
            friendly_name: "TV".into(),
            manufacturer: "Acme".into(),
            manufacturer_url: None,
            model_name: "SmartTV".into(),
            model_number: "1".into(),
            model_description: String::new(),
            serial_number: None,
            location: "http://192.168.1.20:1400/desc.xml".into(),
            address: "192.168.1.20".into(),
            port: 1400,
            hostname: None,
            server: "Test".into(),
            services: vec![],
            capabilities: DeviceCapabilities {
                av_transport: true,
                transport_control: true,
                ..Default::default()
            },
            last_seen_ms: now,
            first_seen_ms: now,
            expires_at_ms: now + 60_000,
            online: true,
            boot_id: None,
            icon_url: None,
        }
    }

    #[test]
    fn touch_requests_fetch_for_new_and_moved_devices() {
        let mut reg = DeviceRegistry::default();
        assert_eq!(
            reg.touch("uuid:a", Some("http://192.168.1.20:1400/desc.xml"), 1000, 60_000, 60_000, None),
            TouchResult::NeedsFetch
        );
        reg.upsert(sample("uuid:a", 1000));
        assert_eq!(
            reg.touch("uuid:a", Some("http://192.168.1.20:1400/desc.xml"), 2000, 60_000, 60_000, None),
            TouchResult::Updated
        );
        assert_eq!(
            reg.touch("uuid:a", Some("http://192.168.1.21:1400/desc.xml"), 3000, 60_000, 60_000, None),
            TouchResult::NeedsFetch
        );
        assert_eq!(
            reg.touch("uuid:a", Some("http://192.168.1.20:1400/desc.xml"), 100_000, 60_000, 60_000, None),
            TouchResult::NeedsFetch
        );
    }

    #[test]
    fn online_transitions() {
        let mut reg = DeviceRegistry::default();
        reg.upsert(sample("uuid:a", 1000));
        let transitions = reg.update_online(62_000);
        assert_eq!(transitions, vec![("uuid:a".to_string(), false)]);
        assert_eq!(reg.online_count(), 0);
    }
}
