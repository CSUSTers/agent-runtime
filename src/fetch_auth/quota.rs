use super::types::{CommandIdentity, VerifiedClaims, duration_seconds, unix_seconds};
use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotaErrorKind {
    Expired,
    ConcurrencyLimitReached,
    RequestLimitReached,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuotaError {
    kind: QuotaErrorKind,
    limit: u16,
}

impl QuotaError {
    fn new(kind: QuotaErrorKind, limit: u16) -> Self {
        Self { kind, limit }
    }

    pub fn kind(&self) -> QuotaErrorKind {
        self.kind
    }
}

impl fmt::Display for QuotaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let limit = self.limit;
        match self.kind {
            QuotaErrorKind::Expired => formatter.write_str("the token of the command has expired"),
            QuotaErrorKind::ConcurrencyLimitReached => write!(
                formatter,
                "the command already has {limit} fetch requests at the same time"
            ),
            QuotaErrorKind::RequestLimitReached => write!(
                formatter,
                "the command has used all of its {limit} fetch requests"
            ),
        }
    }
}

impl std::error::Error for QuotaError {}

type Entries = HashMap<CommandIdentity, QuotaEntry>;

#[derive(Clone)]
pub struct QuotaRegistry {
    cleanup_window: Duration,
    entries: Arc<Mutex<Entries>>,
}

struct QuotaEntry {
    expires_at_unix: i64,
    concurrency: u16,
    requests: u16,
}

impl QuotaRegistry {
    pub fn new(cleanup_window: Duration) -> Self {
        Self {
            cleanup_window,
            entries: Arc::default(),
        }
    }

    pub fn acquire(&self, claims: &VerifiedClaims) -> Result<QuotaLease, QuotaError> {
        self.acquire_at(claims, SystemTime::now())
    }

    pub fn acquire_at(
        &self,
        claims: &VerifiedClaims,
        now: SystemTime,
    ) -> Result<QuotaLease, QuotaError> {
        let now = unix_seconds(now).map_err(|_| QuotaError::new(QuotaErrorKind::Expired, 0))?;
        if claims.claims.expires_at_unix <= now {
            return Err(QuotaError::new(QuotaErrorKind::Expired, 0));
        }

        let mut entries = self.entries.lock().expect("quota registry mutex poisoned");
        cleanup_entries(&mut entries, now, self.cleanup_window);
        let entry = entries
            .entry(claims.identity.clone())
            .or_insert(QuotaEntry {
                expires_at_unix: claims.claims.expires_at_unix,
                concurrency: 0,
                requests: 0,
            });
        entry.expires_at_unix = entry.expires_at_unix.max(claims.claims.expires_at_unix);

        let limits = &claims.effective_limits;
        if entry.requests >= limits.max_requests {
            return Err(QuotaError::new(
                QuotaErrorKind::RequestLimitReached,
                limits.max_requests,
            ));
        }
        if entry.concurrency >= limits.max_concurrency {
            return Err(QuotaError::new(
                QuotaErrorKind::ConcurrencyLimitReached,
                limits.max_concurrency,
            ));
        }
        entry.concurrency = entry.concurrency.saturating_add(1);
        entry.requests = entry.requests.saturating_add(1);

        Ok(QuotaLease {
            entries: Arc::clone(&self.entries),
            identity: claims.identity.clone(),
            requests_used: entry.requests,
            concurrent_requests: entry.concurrency,
        })
    }
}

impl fmt::Debug for QuotaRegistry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("QuotaRegistry([REDACTED])")
    }
}

pub struct QuotaLease {
    entries: Arc<Mutex<Entries>>,
    identity: CommandIdentity,
    requests_used: u16,
    concurrent_requests: u16,
}

impl QuotaLease {
    pub fn requests_used(&self) -> u16 {
        self.requests_used
    }

    pub fn concurrent_requests(&self) -> u16 {
        self.concurrent_requests
    }
}

impl Drop for QuotaLease {
    fn drop(&mut self) {
        let mut entries = self.entries.lock().expect("quota registry mutex poisoned");
        if let Some(entry) = entries.get_mut(&self.identity) {
            entry.concurrency = entry.concurrency.saturating_sub(1);
        }
    }
}

impl fmt::Debug for QuotaLease {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("QuotaLease([REDACTED])")
    }
}

fn cleanup_entries(entries: &mut Entries, now_unix: i64, cleanup_window: Duration) {
    let cleanup_seconds = duration_seconds(cleanup_window);
    entries.retain(|_, entry| {
        entry.concurrency > 0 || now_unix <= entry.expires_at_unix.saturating_add(cleanup_seconds)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_entry_is_kept_for_the_cleanup_window() {
        let entry = |concurrency| QuotaEntry {
            expires_at_unix: 1_060,
            concurrency,
            requests: 1,
        };
        let mut entries = HashMap::from([
            (CommandIdentity::new("ns", "run", "idle"), entry(0)),
            (CommandIdentity::new("ns", "run", "active"), entry(1)),
        ]);

        cleanup_entries(&mut entries, 1_070, Duration::from_secs(10));
        assert_eq!(entries.len(), 2);
        cleanup_entries(&mut entries, 1_071, Duration::from_secs(10));
        assert_eq!(entries.len(), 1);
        assert!(entries.contains_key(&CommandIdentity::new("ns", "run", "active")));
    }
}
