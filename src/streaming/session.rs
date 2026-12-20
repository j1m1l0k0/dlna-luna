//! Active streaming session tracking.
//!
//! Every media transfer holds a [`SessionGuard`] for its whole lifetime. The
//! guard registers the session on creation and removes it on drop (normal
//! completion, client disconnect or server shutdown), so the active-session
//! list and totals can never leak.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::RwLock;

use crate::utils::time::now_ms;

/// One active transfer.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub id: u64,
    pub media_id: i64,
    pub title: String,
    pub remote_addr: String,
    pub user_agent: String,
    pub started_ms: i64,
    pub bytes_sent: u64,
    /// Full file size for direct streams, 0 for transcodes (unknown length).
    pub total_bytes: u64,
    pub transcoded: bool,
    pub range_start: u64,
    pub range_end: u64,
}

impl SessionInfo {
    /// Fraction transferred in `0.0..=1.0`, or `None` when unknown.
    pub fn progress(&self) -> Option<f32> {
        if self.total_bytes == 0 {
            return None;
        }
        Some((self.bytes_sent as f32 / self.total_bytes as f32).clamp(0.0, 1.0))
    }

    pub fn elapsed_ms(&self) -> i64 {
        (now_ms() - self.started_ms).max(0)
    }
}

/// All active and historical transfer statistics.
#[derive(Debug, Default)]
pub struct SessionRegistry {
    pub active: HashMap<u64, SessionInfo>,
    pub next_id: u64,
    pub total_sessions: u64,
    pub total_bytes: u64,
}

impl SessionRegistry {
    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    /// Snapshot of active sessions ordered by start time.
    pub fn snapshot(&self) -> Vec<SessionInfo> {
        let mut list: Vec<SessionInfo> = self.active.values().cloned().collect();
        list.sort_by_key(|s| s.started_ms);
        list
    }

    fn finish(&mut self, id: u64, bytes_sent: u64) {
        if let Some(mut info) = self.active.remove(&id) {
            info.bytes_sent = bytes_sent;
            self.total_bytes = self.total_bytes.saturating_add(bytes_sent);
        }
    }

    fn update_progress(&mut self, id: u64, bytes_sent: u64) {
        if let Some(info) = self.active.get_mut(&id) {
            info.bytes_sent = bytes_sent;
        }
    }
}

/// Parameters for starting a session.
#[derive(Debug, Clone)]
pub struct SessionRequest {
    pub media_id: i64,
    pub title: String,
    pub remote_addr: String,
    pub user_agent: String,
    pub total_bytes: u64,
    pub transcoded: bool,
    pub range_start: u64,
    pub range_end: u64,
}

/// RAII handle for one active streaming session.
pub struct SessionGuard {
    registry: Arc<RwLock<SessionRegistry>>,
    id: u64,
    bytes_sent: Arc<AtomicU64>,
    finished: bool,
}

impl SessionGuard {
    /// Register a new session. Returns `None` when `max_sessions` is reached.
    pub fn start(
        registry: &Arc<RwLock<SessionRegistry>>,
        max_sessions: usize,
        request: SessionRequest,
    ) -> Option<Self> {
        let max_sessions = max_sessions.max(1);
        let mut reg = registry.write();
        if reg.active.len() >= max_sessions {
            return None;
        }
        reg.next_id = reg.next_id.wrapping_add(1).max(1);
        let id = reg.next_id;
        reg.total_sessions = reg.total_sessions.saturating_add(1);
        reg.active.insert(
            id,
            SessionInfo {
                id,
                media_id: request.media_id,
                title: request.title,
                remote_addr: request.remote_addr,
                user_agent: request.user_agent,
                started_ms: now_ms(),
                bytes_sent: 0,
                total_bytes: request.total_bytes,
                transcoded: request.transcoded,
                range_start: request.range_start,
                range_end: request.range_end,
            },
        );
        drop(reg);
        Some(Self {
            registry: Arc::clone(registry),
            id,
            bytes_sent: Arc::new(AtomicU64::new(0)),
            finished: false,
        })
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// Shared counter updated by the response stream as bytes are produced.
    pub fn bytes_sent_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.bytes_sent)
    }

    /// Record progress in the registry (called periodically by the stream).
    pub fn report_progress(&self, bytes: u64) {
        self.registry.write().update_progress(self.id, bytes);
    }

    /// Explicitly finish the session (also happens automatically on drop).
    pub fn finish(mut self) {
        self.finish_inner();
    }

    fn finish_inner(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        let bytes = self.bytes_sent.load(Ordering::Relaxed);
        self.registry.write().finish(self.id, bytes);
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.finish_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(media_id: i64) -> SessionRequest {
        SessionRequest {
            media_id,
            title: "Test".into(),
            remote_addr: "192.168.1.50:1234".into(),
            user_agent: "Test/1.0".into(),
            total_bytes: 1000,
            transcoded: false,
            range_start: 0,
            range_end: 999,
        }
    }

    #[test]
    fn guard_registers_and_cleans_up_on_drop() {
        let registry = Arc::new(RwLock::new(SessionRegistry::default()));
        let guard = SessionGuard::start(&registry, 2, request(1)).unwrap();
        assert_eq!(registry.read().active_count(), 1);
        guard.bytes_sent_counter().store(400, Ordering::Relaxed);
        guard.report_progress(400);
        assert_eq!(registry.read().active.values().next().unwrap().bytes_sent, 400);
        let id = guard.id();
        drop(guard);
        assert_eq!(registry.read().active_count(), 0);
        assert_eq!(registry.read().total_bytes, 400);
        assert_eq!(registry.read().total_sessions, 1);
        assert_ne!(id, 0);
    }

    #[test]
    fn enforces_max_sessions() {
        let registry = Arc::new(RwLock::new(SessionRegistry::default()));
        let g1 = SessionGuard::start(&registry, 2, request(1)).unwrap();
        let g2 = SessionGuard::start(&registry, 2, request(2)).unwrap();
        assert!(SessionGuard::start(&registry, 2, request(3)).is_none());
        drop(g1);
        let g3 = SessionGuard::start(&registry, 2, request(3)).unwrap();
        assert_eq!(registry.read().active_count(), 2);
        g2.finish();
        g3.finish();
        assert_eq!(registry.read().active_count(), 0);
        assert_eq!(registry.read().total_sessions, 3);
    }
}
