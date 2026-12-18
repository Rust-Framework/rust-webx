//! Revocation event fan-out and notifying session store (W-04).
//!
//! [`RevocationNotifier`] holds the registered [`IRevocationListener`]s and
//! distributes [`RevocationEvent`]s:
//!
//! * listener failures are logged and isolated — one bad listener never rolls
//!   back the revocation or stops the remaining listeners;
//! * with no listeners registered, behaviour is unchanged and no allocation
//!   beyond the empty list occurs;
//! * when an [`IEventPublisher`] is attached, the event is also published over
//!   the existing event transport (no new transport).
//!
//! [`RevocationNotifyingSessionStore`] wraps any [`ISessionStore`] and emits the
//! revocation event after the backing store recorded the revocation.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use webx_core::auth::IClaims;
use webx_core::error::Result;
use webx_core::mediator::{EventMessage, IEventPublisher};
use webx_core::security::{IRevocationListener, ISessionStore, RevocationEvent};

/// Fan-out registry for revocation listeners.
#[derive(Default)]
pub struct RevocationNotifier {
    listeners: Vec<Arc<dyn IRevocationListener>>,
    publisher: Option<Arc<dyn IEventPublisher>>,
}

impl RevocationNotifier {
    /// Create an empty notifier.
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach the existing event transport publisher (additive; optional).
    pub fn with_publisher(mut self, publisher: Arc<dyn IEventPublisher>) -> Self {
        self.publisher = Some(publisher);
        self
    }

    /// Register one listener.
    pub fn add(&mut self, listener: Arc<dyn IRevocationListener>) {
        self.listeners.push(listener);
    }

    /// Number of registered listeners.
    pub fn len(&self) -> usize {
        self.listeners.len()
    }

    /// Whether no listener is registered.
    pub fn is_empty(&self) -> bool {
        self.listeners.is_empty()
    }

    /// Build a revocation event from claims and notify every listener.
    ///
    /// `reason` is a machine-readable label (see
    /// [`webx_core::security::revocation_reason`]).
    pub async fn notify_claims(&self, claims: &dyn IClaims, reason: Option<&str>) -> Result<()> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or_default();
        let event = RevocationEvent::new(
            claims.jti().map(str::to_string),
            claims.claims().get("sid").cloned(),
            Some(claims.subject().to_string()),
            claims.get_tenantid().map(str::to_string),
            reason.map(str::to_string),
            now,
        );
        self.notify(&event).await;
        Ok(())
    }

    /// Notify every registered listener and publish the event when a publisher
    /// is attached. Listener errors are isolated and never propagated.
    pub async fn notify(&self, event: &RevocationEvent) {
        for listener in &self.listeners {
            if let Err(error) = listener.on_revoked(event).await {
                // Isolated: continue to the remaining listeners. Do not expose
                // listener-internal details beyond the error message in logs.
                tracing::warn!(
                    listener = std::any::type_name_of_val(listener.as_ref()),
                    %error,
                    "revocation listener failed; isolation applied"
                );
            }
        }

        if let Some(publisher) = &self.publisher {
            match EventMessage::from_event(event) {
                Ok(message) => {
                    if let Err(error) = publisher.publish(message).await {
                        tracing::warn!(%error, "failed to publish revocation event");
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "failed to encode revocation event");
                }
            }
        }
    }
}

/// An [`ISessionStore`] that publishes a revocation event after the inner store
/// records the revocation.
///
/// Delegates every read through the inner store; events are only emitted on the
/// mutation paths. When the notifier has no listeners and no publisher, this
/// wrapper adds no behavioural change.
pub struct RevocationNotifyingSessionStore {
    inner: Arc<dyn ISessionStore>,
    notifier: Arc<RevocationNotifier>,
}

impl RevocationNotifyingSessionStore {
    /// Wrap `inner` so revocations fan out through `notifier`.
    pub fn new(inner: Arc<dyn ISessionStore>, notifier: Arc<RevocationNotifier>) -> Self {
        Self { inner, notifier }
    }
}

#[async_trait::async_trait]
impl ISessionStore for RevocationNotifyingSessionStore {
    async fn revoke(&self, jti: &str) -> Result<()> {
        self.inner.revoke(jti).await?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or_default();
        self.notifier
            .notify(&RevocationEvent::new(
                Some(jti.to_string()),
                None,
                None,
                None,
                Some(webx_core::security::revocation_reason::LOGOUT.to_string()),
                now,
            ))
            .await;
        Ok(())
    }

    async fn revoke_until(&self, jti: &str, expires_at_unix_secs: u64) -> Result<()> {
        self.inner.revoke_until(jti, expires_at_unix_secs).await?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or_default();
        self.notifier
            .notify(&RevocationEvent::new(
                Some(jti.to_string()),
                None,
                None,
                None,
                Some(webx_core::security::revocation_reason::LOGOUT.to_string()),
                now,
            ))
            .await;
        Ok(())
    }

    async fn is_revoked(&self, jti: &str) -> Result<bool> {
        self.inner.is_revoked(jti).await
    }

    async fn revoke_all_for_subject(&self, subject: &str) -> Result<()> {
        self.inner.revoke_all_for_subject(subject).await?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or_default();
        self.notifier
            .notify(&RevocationEvent::new(
                None,
                None,
                Some(subject.to_string()),
                None,
                Some(webx_core::security::revocation_reason::SUBJECT.to_string()),
                now,
            ))
            .await;
        Ok(())
    }

    fn supports_refresh_family_revocation(&self) -> bool {
        self.inner.supports_refresh_family_revocation()
    }

    async fn revoke_by_refresh_family(&self, refresh_family_id: &str) -> Result<u64> {
        let revoked = self
            .inner
            .revoke_by_refresh_family(refresh_family_id)
            .await?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or_default();
        self.notifier
            .notify(&RevocationEvent::new(
                None,
                None,
                None,
                None,
                Some(webx_core::security::revocation_reason::REFRESH_FAMILY.to_string()),
                now,
            ))
            .await;
        Ok(revoked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use webx_core::security::InMemorySessionStore;

    /// A listener that records every event it saw.
    struct RecordingListener {
        events: std::sync::Mutex<Vec<RevocationEvent>>,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl IRevocationListener for RecordingListener {
        async fn on_revoked(&self, event: &RevocationEvent) -> Result<()> {
            if self.fail {
                return Err(webx_core::error::Error::internal("boom".to_string()));
            }
            self.events.lock().unwrap().push(event.clone());
            Ok(())
        }
    }

    #[tokio::test]
    async fn no_listener_keeps_behaviour_unchanged() {
        let inner = Arc::new(InMemorySessionStore::new());
        let notifier = Arc::new(RevocationNotifier::new());
        let store = RevocationNotifyingSessionStore::new(inner.clone(), notifier);

        store.revoke("jti-1").await.unwrap();
        assert!(store.is_revoked("jti-1").await.unwrap());
    }

    #[tokio::test]
    async fn registered_listener_receives_event() {
        let inner = Arc::new(InMemorySessionStore::new());
        let listener = Arc::new(RecordingListener {
            events: std::sync::Mutex::new(Vec::new()),
            fail: false,
        });
        let mut notifier = RevocationNotifier::new();
        notifier.add(listener.clone());
        let notifier = Arc::new(notifier);
        let store = RevocationNotifyingSessionStore::new(inner, notifier);

        store.revoke("jti-1").await.unwrap();
        let events = listener.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].jti.as_deref(), Some("jti-1"));
        assert_eq!(
            events[0].reason.as_deref(),
            Some(webx_core::security::revocation_reason::LOGOUT)
        );
    }

    #[tokio::test]
    async fn failing_listener_does_not_break_others() {
        let inner = Arc::new(InMemorySessionStore::new());
        let failing = Arc::new(RecordingListener {
            events: std::sync::Mutex::new(Vec::new()),
            fail: true,
        });
        let good = Arc::new(RecordingListener {
            events: std::sync::Mutex::new(Vec::new()),
            fail: false,
        });
        let mut notifier = RevocationNotifier::new();
        notifier.add(failing);
        notifier.add(good.clone());
        let notifier = Arc::new(notifier);
        let store = RevocationNotifyingSessionStore::new(inner, notifier);

        // Must not propagate the listener error.
        store.revoke("jti-1").await.unwrap();
        assert_eq!(good.events.lock().unwrap().len(), 1);
    }
}
