//! Device description fetcher and discovery hint processor.
//!
//! Hints arrive from the SSDP discoverer/advertiser over an unbounded channel.
//! Known devices only get their timestamp refreshed; new, moved, expired or
//! rebooted devices are fetched by a small pool of workers (bounded
//! concurrency) with strict time, size and destination validation.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use parking_lot::Mutex;
use reqwest::redirect::Policy;
use reqwest::Client;
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::core::state::SharedState;
use crate::discovery::description::{
    location_matches_source, parse_device_description, reverse_lookup, MAX_DESCRIPTION_BYTES,
};
use crate::discovery::device_registry::{TouchResult, UpnpDevice};
use crate::discovery::ssdp::{DiscoveryHint, HintKind};
use crate::network::connectivity::validate_device_url;
use crate::utils::time::now_ms;

/// Number of concurrent description fetchers.
const FETCH_WORKERS: usize = 3;
/// Queue depth for pending fetches.
const FETCH_QUEUE: usize = 64;

/// Build the shared HTTP client used for device descriptions.
pub fn build_discovery_client() -> Result<Client, String> {
    Client::builder()
        .timeout(Duration::from_secs(5))
        .connect_timeout(Duration::from_secs(2))
        .redirect(Policy::none())
        .user_agent(format!(
            "Windows/10.0 UPnP/1.0 {}/{}",
            crate::PRODUCT_NAME,
            crate::VERSION
        ))
        .pool_max_idle_per_host(2)
        .build()
        .map_err(|e| format!("HTTP client: {e}"))
}

/// Fetch and parse a device description with strict limits.
pub async fn fetch_device_description(
    client: &Client,
    url: &Url,
    server_header: &str,
    boot_id: Option<String>,
) -> Result<UpnpDevice, String> {
    validate_device_url(url)?;
    let response = client
        .get(url.clone())
        .header("ACCEPT", "text/xml, application/xml;q=0.9, */*;q=0.1")
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("HTTP status {}", response.status()));
    }
    if let Some(len) = response.content_length() {
        if len as usize > MAX_DESCRIPTION_BYTES {
            return Err(format!(
                "description too large ({len} bytes, limit {MAX_DESCRIPTION_BYTES})"
            ));
        }
    }
    let mut stream = response.bytes_stream();
    let mut body: Vec<u8> = Vec::with_capacity(8192);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("read failed: {e}"))?;
        if body.len() + chunk.len() > MAX_DESCRIPTION_BYTES {
            return Err("description exceeds size limit".into());
        }
        body.extend_from_slice(&chunk);
    }
    let text = String::from_utf8(body).map_err(|_| "description is not valid UTF-8".to_string())?;
    let parsed = parse_device_description(&text, url, server_header, boot_id)?;
    Ok(parsed.device)
}

#[derive(Debug)]
struct FetchJob {
    hint: DiscoveryHint,
    location: Url,
    seen_ms: i64,
    offline_after_ms: i64,
    key: String,
}

/// Process SSDP hints until cancelled.
pub async fn run_scanner(
    shared: Arc<SharedState>,
    own_udn: String,
    mut hints: UnboundedReceiver<DiscoveryHint>,
    cancel: CancellationToken,
) {
    let client = match build_discovery_client() {
        Ok(c) => c,
        Err(err) => {
            tracing::error!(target: "dlna_luna::discovery", "Cannot start device scanner: {}", err);
            return;
        }
    };

    let (job_tx, job_rx) = mpsc::channel::<FetchJob>(FETCH_QUEUE);
    let job_rx = Arc::new(tokio::sync::Mutex::new(job_rx));
    let in_flight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));

    for _ in 0..FETCH_WORKERS {
        let worker_rx = Arc::clone(&job_rx);
        let worker_client = client.clone();
        let worker_shared = Arc::clone(&shared);
        let worker_inflight = Arc::clone(&in_flight);
        let worker_cancel = cancel.child_token();
        tokio::spawn(async move {
            loop {
                let job = {
                    let mut rx = worker_rx.lock().await;
                    tokio::select! {
                        _ = worker_cancel.cancelled() => break,
                        job = rx.recv() => job,
                    }
                };
                let Some(job) = job else { break };
                process_fetch_job(&worker_shared, &worker_client, job, &worker_inflight).await;
            }
        });
    }

    tracing::info!(target: "dlna_luna::discovery", "Device scanner ready ({} fetch workers)", FETCH_WORKERS);

    loop {
        let hint = tokio::select! {
            _ = cancel.cancelled() => break,
            hint = hints.recv() => match hint {
                Some(h) => h,
                None => break,
            }
        };
        handle_hint(&shared, &own_udn, hint, &job_tx, &in_flight);
    }
    tracing::info!(target: "dlna_luna::discovery", "Device scanner stopped");
}

fn handle_hint(
    shared: &Arc<SharedState>,
    own_udn: &str,
    hint: DiscoveryHint,
    job_tx: &mpsc::Sender<FetchJob>,
    in_flight: &Arc<Mutex<HashSet<String>>>,
) {
    // Re-read the configured UUID so a runtime UUID change never causes the
    // scanner to register our own server as a remote device.
    let current_own = format!("uuid:{}", shared.config.read().server.uuid);
    if hint.udn.eq_ignore_ascii_case(own_udn) || hint.udn.eq_ignore_ascii_case(&current_own) {
        return;
    }
    let now = now_ms();

    if hint.kind == HintKind::NotifyByebye {
        let removed = shared.devices.write().remove(&hint.udn);
        if let Some(dev) = removed {
            tracing::info!(
                target: "dlna_luna::discovery",
                "Device left the network: {} ({})",
                dev.display_name(),
                dev.address
            );
            shared.bump_ui();
        }
        return;
    }

    let Some(location) = hint.location.clone() else {
        return;
    };
    if !location_matches_source(&location, hint.source.ip()) {
        tracing::debug!(
            target: "dlna_luna::discovery",
            "Ignoring SSDP sighting for {}: LOCATION host does not match source {}",
            hint.udn,
            hint.source.ip()
        );
        return;
    }

    let (offline_after_ms, max_devices) = {
        let cfg = shared.config.read();
        (
            (cfg.discovery.offline_after_seconds as i64) * 1000,
            cfg.discovery.max_devices,
        )
    };
    let cache_ms = (hint.cache_max_age_secs as i64) * 1000;
    let location_str = location.to_string();

    let needs_fetch = {
        let mut registry = shared.devices.write();
        let result = registry.touch(
            &hint.udn,
            Some(&location_str),
            now,
            cache_ms,
            offline_after_ms,
            hint.boot_id.as_deref(),
        );
        // Bound the registry by removing the least recently seen offline device.
        if registry.len() > max_devices {
            if let Some(pos) = registry
                .devices
                .iter()
                .enumerate()
                .filter(|(_, d)| !d.online)
                .min_by_key(|(_, d)| d.last_seen_ms)
                .map(|(i, _)| i)
            {
                registry.devices.remove(pos);
            }
        }
        result == TouchResult::NeedsFetch
    };
    if !needs_fetch {
        shared.bump_ui();
        return;
    }

    let key = format!("{}|{}", hint.udn.to_ascii_lowercase(), location_str);
    {
        let mut set = in_flight.lock();
        if set.contains(&key) {
            return;
        }
        set.insert(key.clone());
    }

    let job = FetchJob {
        hint,
        location,
        seen_ms: now,
        offline_after_ms,
        key,
    };
    if let Err(err) = job_tx.try_send(job) {
        // Queue full: release the in-flight marker so the next burst retries.
        if let mpsc::error::TrySendError::Full(job) = err {
            in_flight.lock().remove(&job.key);
        }
        tracing::debug!(target: "dlna_luna::discovery", "Description fetch queue full; deferring discovery");
    }
}

async fn process_fetch_job(
    shared: &Arc<SharedState>,
    client: &Client,
    job: FetchJob,
    in_flight: &Arc<Mutex<HashSet<String>>>,
) {
    let result = fetch_device_description(
        client,
        &job.location,
        &job.hint.server,
        job.hint.boot_id.clone(),
    )
    .await;

    match result {
        Ok(mut device) => {
            // Reverse DNS is best-effort and time-boxed inside the helper.
            if let Some(ip) = device.ip() {
                device.hostname = reverse_lookup(ip).await;
            }
            let now = now_ms();
            device.last_seen_ms = now.max(job.seen_ms);
            device.expires_at_ms = now
                + (job.hint.cache_max_age_secs as i64 * 1000)
                    .min(job.offline_after_ms)
                    .max(5_000);
            device.online = true;
            device.boot_id = job.hint.boot_id.clone().or(device.boot_id);

            let (is_new, name, kind, address, location_changed) = {
                let mut registry = shared.devices.write();
                let existing = registry.find_by_udn(&device.udn);
                let is_new = existing.is_none();
                let location_changed = existing
                    .map(|e| e.location != device.location)
                    .unwrap_or(false);
                let name = device.display_name();
                let kind = device.kind_label();
                let address = device.address.clone();
                registry.upsert(device);
                (is_new, name, kind, address, location_changed)
            };
            shared.bump_ui();

            if is_new {
                tracing::info!(
                    target: "dlna_luna::discovery",
                    "Discovered {}: {} at {}",
                    kind, name, address
                );
            } else if location_changed {
                tracing::info!(
                    target: "dlna_luna::discovery",
                    "Device description changed: {} at {}",
                    name, address
                );
            } else {
                tracing::debug!(target: "dlna_luna::discovery", "Updated {} at {}", name, address);
            }
        }
        Err(err) => {
            tracing::warn!(
                target: "dlna_luna::discovery",
                "Could not read device description from {}: {}",
                job.location,
                err
            );
        }
    }

    in_flight.lock().remove(&job.key);
}
