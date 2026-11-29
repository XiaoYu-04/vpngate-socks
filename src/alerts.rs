//! Bounded in-memory alert history.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

pub(crate) const ALERT_CAPACITY: usize = 200;
const ALERT_MESSAGE_MAX_CHARS: usize = 800;

pub(crate) fn truncate_message(message: impl Into<String>) -> String {
    let message = message.into();
    if message.chars().count() <= ALERT_MESSAGE_MAX_CHARS {
        message
    } else {
        let mut truncated: String = message.chars().take(ALERT_MESSAGE_MAX_CHARS).collect();
        truncated.push('…');
        truncated
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Alert {
    pub id: u64,
    pub at: i64,
    pub severity: &'static str,
    pub code: &'static str,
    pub tunnel: Option<String>,
    pub node: Option<String>,
    pub message: String,
}

pub(crate) struct AlertStore {
    next_id: AtomicU64,
    total: AtomicU64,
    alerts: Mutex<VecDeque<Alert>>,
}

impl AlertStore {
    pub(crate) fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            total: AtomicU64::new(0),
            alerts: Mutex::new(VecDeque::with_capacity(ALERT_CAPACITY)),
        }
    }

    pub(crate) fn push(
        &self,
        severity: &'static str,
        code: &'static str,
        tunnel: Option<&str>,
        node: Option<&str>,
        message: impl Into<String>,
    ) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.total.fetch_add(1, Ordering::Relaxed);
        let alert = Alert {
            id,
            at: now_unix(),
            severity,
            code,
            tunnel: tunnel.map(ToOwned::to_owned),
            node: node.map(ToOwned::to_owned),
            message: truncate_message(message),
        };
        let mut alerts = self.lock();
        while alerts.len() >= ALERT_CAPACITY {
            alerts.pop_front();
        }
        alerts.push_back(alert);
    }

    pub(crate) fn snapshot(&self, limit: usize) -> Vec<Alert> {
        let alerts = self.lock();
        let take = limit.min(alerts.len());
        alerts.iter().skip(alerts.len() - take).cloned().collect()
    }

    pub(crate) fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<Alert>> {
        self.alerts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_the_latest_alerts() {
        let store = AlertStore::new();
        for index in 0..(ALERT_CAPACITY + 5) {
            store.push("warning", "test", Some("t1"), None, index.to_string());
        }
        assert_eq!(store.total(), (ALERT_CAPACITY + 5) as u64);
        let alerts = store.snapshot(10);
        assert_eq!(alerts.len(), 10);
        assert_eq!(
            alerts.last().unwrap().message,
            (ALERT_CAPACITY + 4).to_string()
        );
        assert_eq!(alerts.first().unwrap().id, 196);
    }

    #[test]
    fn limits_snapshot() {
        let store = AlertStore::new();
        store.push("info", "one", None, None, "first");
        store.push("critical", "two", Some("t1"), Some("node"), "second");
        let alerts = store.snapshot(1);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].code, "two");
        assert_eq!(alerts[0].tunnel.as_deref(), Some("t1"));
    }
}
