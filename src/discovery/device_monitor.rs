//! Background device availability monitor.

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::core::state::SharedState;
use crate::utils::time::now_ms;

/// Periodically mark devices offline when their SSDP lease expires.
pub async fn run_device_monitor(shared: Arc<SharedState>, cancel: CancellationToken) {
    let mut ticker = tokio::time::interval(Duration::from_secs(2));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = ticker.tick() => {
                let now = now_ms();
                let max_devices = shared.config.read().discovery.max_devices.max(1);
                let transitions = {
                    let mut registry = shared.devices.write();
                    let transitions = registry.update_online(now);
                    while registry.len() > max_devices {
                        let victim = registry
                            .devices
                            .iter()
                            .enumerate()
                            .filter(|(_, d)| !d.online)
                            .min_by_key(|(_, d)| d.last_seen_ms)
                            .map(|(i, _)| i);
                        match victim {
                            Some(i) => {
                                registry.devices.remove(i);
                                registry.revision += 1;
                            }
                            None => break,
                        }
                    }
                    transitions
                };
                if !transitions.is_empty() {
                    for (udn, online) in &transitions {
                        let name = shared
                            .devices
                            .read()
                            .find_by_udn(udn)
                            .map(|d| format!("{} ({})", d.display_name(), d.address))
                            .unwrap_or_else(|| udn.clone());
                        if *online {
                            tracing::info!(target: "dlna_luna::discovery", "Device back online: {}", name);
                        } else {
                            tracing::info!(target: "dlna_luna::discovery", "Device offline: {}", name);
                        }
                    }
                    shared.bump_ui();
                }
            }
        }
    }
    tracing::debug!(target: "dlna_luna::discovery", "Device monitor stopped");
}
