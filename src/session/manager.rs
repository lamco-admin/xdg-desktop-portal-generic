//! Session manager for handling session lifecycle.

use std::{
    collections::HashMap,
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, SystemTime},
};

use tokio::sync::watch;
use zbus::ObjectPath;

use super::state::{PersistMode, Session};
use crate::{
    error::{PortalError, Result},
    types::{CursorMode, SourceInfo},
};

/// Default maximum sessions per application.
const DEFAULT_MAX_SESSIONS_PER_APP: usize = 10;

/// How long a restore grant issued for `persist_mode` 1 (transient) lasts.
///
/// The frontend keeps transient restore data only while the application
/// runs, so this only bounds a grant nobody comes back for.
pub const TRANSIENT_RESTORE_GRANT_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a restore grant issued for `persist_mode` 2 (persistent) lasts.
///
/// Grants live in memory only, so a persistent grant also ends when the
/// backend exits. The user is then asked again, which is the safe way to
/// fail.
pub const PERSISTENT_RESTORE_GRANT_LIFETIME: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Most restore grants held at once; issuing past it drops the grant that
/// would expire soonest.
const MAX_RESTORE_GRANTS: usize = 256;

/// A source selection the user made, which an application may restore once
/// by presenting the grant's token.
#[derive(Debug, Clone)]
struct RestoreGrant {
    app_id: String,
    output_names: Vec<String>,
    expires_at: SystemTime,
}

/// The sources `Start` asks the user to authorize for a session, and how they
/// are to be captured.
#[derive(Debug, Clone)]
pub(crate) struct SourceOffer {
    /// Sources the consent dialog offers.
    pub(crate) sources: Vec<SourceInfo>,
    /// Whether more than one source may be chosen.
    pub(crate) multiple: bool,
    /// Whether every offered source starts out chosen. Otherwise only the
    /// first one does.
    pub(crate) preselect_all: bool,
    /// The cursor mode requested with the sources.
    pub(crate) cursor_mode: CursorMode,
}

impl SourceOffer {
    /// Offer exactly `sources`, as chosen by a picker or a restore grant.
    pub(crate) fn chosen(
        sources: Vec<SourceInfo>,
        multiple: bool,
        cursor_mode: CursorMode,
    ) -> Self {
        Self {
            sources,
            multiple,
            preselect_all: true,
            cursor_mode,
        }
    }
}

/// What a session's authorization needs beyond the public [`Session`].
struct Authorization {
    offer: Option<SourceOffer>,
    /// Never sent on. Dropped with the session, which ends any consent
    /// dialog still waiting for it.
    lifetime: watch::Sender<()>,
}

/// Counter for generating unique session IDs.
static SESSION_COUNTER: AtomicU32 = AtomicU32::new(0);

/// Configuration for the session manager.
#[derive(Debug, Clone)]
pub struct SessionManagerConfig {
    /// Maximum sessions per application.
    pub max_sessions_per_app: usize,
}

impl Default for SessionManagerConfig {
    fn default() -> Self {
        Self {
            max_sessions_per_app: DEFAULT_MAX_SESSIONS_PER_APP,
        }
    }
}

/// Manages portal sessions.
///
/// The SessionManager is responsible for:
/// - Creating and destroying sessions
/// - Validating session ownership
/// - Enforcing session limits
/// - Coordinating resource cleanup
pub struct SessionManager {
    /// Active sessions keyed by session handle path string.
    sessions: HashMap<String, Session>,
    /// Count of sessions per app for limit enforcement.
    app_session_count: HashMap<String, usize>,
    /// Handle of the session whose `SetSelection` is current, if any. Only
    /// that session is asked for the selection's data.
    selection_owner: Option<String>,
    /// Restore grants this backend issued, keyed by token.
    restore_grants: HashMap<String, RestoreGrant>,
    /// Authorization state of each session in `sessions`, by handle.
    authorizations: HashMap<String, Authorization>,
    /// Configuration.
    config: SessionManagerConfig,
}

impl SessionManager {
    /// Create a new session manager with default configuration.
    pub fn new() -> Self {
        Self::with_config(SessionManagerConfig::default())
    }

    /// Create a new session manager with custom configuration.
    pub fn with_config(config: SessionManagerConfig) -> Self {
        Self {
            sessions: HashMap::new(),
            app_session_count: HashMap::new(),
            selection_owner: None,
            restore_grants: HashMap::new(),
            authorizations: HashMap::new(),
            config,
        }
    }

    /// Generate a new unique session handle.
    pub fn generate_session_handle() -> ObjectPath<'static> {
        let id = SESSION_COUNTER.fetch_add(1, Ordering::SeqCst);
        let uuid = uuid::Uuid::new_v4();
        // D-Bus object paths can only contain alphanumeric and underscores
        // Replace hyphens in UUID with underscores
        let uuid_str = uuid.to_string().replace('-', "_");
        let path = format!("/org/freedesktop/portal/generic/session/s{id}_{uuid_str}");
        // Path is constructed from a known-valid prefix + sanitized UUID.
        #[expect(
            clippy::expect_used,
            reason = "path format is validated by construction"
        )]
        ObjectPath::try_from(path).expect("generated valid object path")
    }

    /// Create a new session.
    ///
    /// # Arguments
    ///
    /// * `session_handle` - The D-Bus object path for this session
    /// * `sender` - The D-Bus sender that created the session
    /// * `app_id` - The application ID
    /// * `persist_mode` - Session persistence mode
    ///
    /// # Returns
    ///
    /// A mutable reference to the created session.
    pub fn create_session(
        &mut self,
        session_handle: ObjectPath<'static>,
        sender: String,
        app_id: String,
        persist_mode: PersistMode,
    ) -> Result<&mut Session> {
        let handle_str = session_handle.to_string();

        // Check session limit
        self.enforce_session_limit(&app_id)?;

        // Check for duplicate session handle (shouldn't happen but be safe)
        if self.sessions.contains_key(&handle_str) {
            return Err(PortalError::InvalidSession(format!(
                "Session already exists: {session_handle}"
            )));
        }

        // Create the session
        let mut session = Session::new(session_handle, sender, app_id.clone());
        session.persist_mode = persist_mode;

        tracing::info!(
            session_id = %handle_str,
            app_id = %app_id,
            persist_mode = ?persist_mode,
            "Session created"
        );

        // Update counts
        *self.app_session_count.entry(app_id).or_insert(0) += 1;

        // Insert and return
        self.authorizations.insert(
            handle_str.clone(),
            Authorization {
                offer: None,
                lifetime: watch::channel(()).0,
            },
        );
        self.sessions.insert(handle_str.clone(), session);
        // Entry was just inserted on the line above.
        #[expect(clippy::expect_used, reason = "key was just inserted")]
        Ok(self.sessions.get_mut(&handle_str).expect("just inserted"))
    }

    /// Get a session by handle.
    pub fn get_session(&self, session_handle: &ObjectPath<'_>) -> Option<&Session> {
        self.sessions.get(session_handle.as_str())
    }

    /// Get a mutable session by handle.
    pub fn get_session_mut(&mut self, session_handle: &ObjectPath<'_>) -> Option<&mut Session> {
        self.sessions.get_mut(session_handle.as_str())
    }

    /// Validate that a session exists and belongs to the given app/sender.
    ///
    /// # Arguments
    ///
    /// * `session_handle` - The session to validate
    /// * `app_id` - Expected application ID
    /// * `sender` - Expected D-Bus sender
    ///
    /// # Returns
    ///
    /// Ok(()) if valid, Err with appropriate error otherwise.
    pub fn validate_session(
        &self,
        session_handle: &ObjectPath<'_>,
        app_id: &str,
        sender: &str,
    ) -> Result<()> {
        let session = self
            .sessions
            .get(session_handle.as_str())
            .ok_or_else(|| PortalError::SessionNotFound(session_handle.to_string()))?;

        // Check app ID matches
        if session.app_id != app_id {
            tracing::warn!(
                session_id = %session_handle,
                expected_app = %session.app_id,
                actual_app = %app_id,
                "App ID mismatch"
            );
            return Err(PortalError::PermissionDenied(format!(
                "App {} tried to access session owned by {}",
                app_id, session.app_id
            )));
        }

        check_sender(session, sender)
    }

    /// Look up a session on behalf of the D-Bus peer `sender`.
    ///
    /// Methods that carry no `app_id` (`Notify*`, `OpenPipeWireRemote`,
    /// `Session.Close`, the clipboard methods) use this in place of
    /// [`Self::validate_session`]. Session handles can be discovered by
    /// introspecting the backend's object tree, so knowing one proves
    /// nothing: only the peer that created the session may act on it.
    ///
    /// # Errors
    ///
    /// [`PortalError::SessionNotFound`] if there is no such session, and
    /// [`PortalError::PermissionDenied`] if `sender` did not create it.
    pub fn session_for_caller(
        &self,
        session_handle: &ObjectPath<'_>,
        sender: &str,
    ) -> Result<&Session> {
        let session = self
            .sessions
            .get(session_handle.as_str())
            .ok_or_else(|| PortalError::SessionNotFound(session_handle.to_string()))?;
        check_sender(session, sender)?;
        Ok(session)
    }

    /// Mutable form of [`Self::session_for_caller`].
    ///
    /// # Errors
    ///
    /// As for [`Self::session_for_caller`].
    pub fn session_for_caller_mut(
        &mut self,
        session_handle: &ObjectPath<'_>,
        sender: &str,
    ) -> Result<&mut Session> {
        let session = self
            .sessions
            .get_mut(session_handle.as_str())
            .ok_or_else(|| PortalError::SessionNotFound(session_handle.to_string()))?;
        check_sender(session, sender)?;
        Ok(session)
    }

    /// Record the sources `Start` will ask the user to authorize.
    ///
    /// # Errors
    ///
    /// [`PortalError::SessionNotFound`] if there is no such session.
    pub(crate) fn set_source_offer(
        &mut self,
        session_handle: &ObjectPath<'_>,
        offer: SourceOffer,
    ) -> Result<()> {
        let authorization = self
            .authorizations
            .get_mut(session_handle.as_str())
            .ok_or_else(|| PortalError::SessionNotFound(session_handle.to_string()))?;
        authorization.offer = Some(offer);
        Ok(())
    }

    /// The sources recorded by [`Self::set_source_offer`], if any.
    pub(crate) fn source_offer(&self, session_handle: &ObjectPath<'_>) -> Option<SourceOffer> {
        self.authorizations
            .get(session_handle.as_str())?
            .offer
            .clone()
    }

    /// A receiver whose sender is dropped when the session is removed, for
    /// ending work that waits on the user.
    ///
    /// # Errors
    ///
    /// [`PortalError::SessionNotFound`] if there is no such session.
    pub(crate) fn session_lifetime(
        &self,
        session_handle: &ObjectPath<'_>,
    ) -> Result<watch::Receiver<()>> {
        self.authorizations
            .get(session_handle.as_str())
            .map(|authorization| authorization.lifetime.subscribe())
            .ok_or_else(|| PortalError::SessionNotFound(session_handle.to_string()))
    }

    /// Take a session out of the manager, keeping the per-app counts and
    /// the selection owner consistent, and mark it closed.
    fn remove_session(&mut self, handle: &str) -> Option<Session> {
        let mut session = self.sessions.remove(handle)?;
        self.authorizations.remove(handle);
        if let Some(count) = self.app_session_count.get_mut(&session.app_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.app_session_count.remove(&session.app_id);
            }
        }
        if self.selection_owner.as_deref() == Some(handle) {
            self.selection_owner = None;
        }
        session.close();
        Some(session)
    }

    /// Close and remove a session.
    ///
    /// This marks the session as closed and removes it from the manager.
    /// Returns the closed session for resource cleanup.
    pub fn close_session(&mut self, session_handle: &ObjectPath<'_>) -> Option<Session> {
        let session = self.remove_session(session_handle.as_str())?;
        tracing::info!(
            session_id = %session_handle,
            app_id = %session.app_id,
            "Session removed from manager"
        );
        Some(session)
    }

    /// Close all sessions for an application.
    ///
    /// Returns a list of closed sessions for resource cleanup.
    pub fn close_app_sessions(&mut self, app_id: &str) -> Vec<Session> {
        let handles_to_close: Vec<_> = self
            .sessions
            .iter()
            .filter(|(_, s)| s.app_id == app_id)
            .map(|(h, _)| h.clone())
            .collect();

        let closed: Vec<Session> = handles_to_close
            .iter()
            .filter_map(|handle| self.remove_session(handle))
            .collect();

        if !closed.is_empty() {
            tracing::info!(
                app_id = %app_id,
                count = closed.len(),
                "Closed all sessions for app"
            );
        }

        closed
    }

    /// Close all sessions for a D-Bus sender (when client disconnects).
    ///
    /// Returns a list of closed sessions for resource cleanup.
    pub fn close_sender_sessions(&mut self, sender: &str) -> Vec<Session> {
        let handles_to_close: Vec<_> = self
            .sessions
            .iter()
            .filter(|(_, s)| s.sender == sender)
            .map(|(h, _)| h.clone())
            .collect();

        let closed: Vec<Session> = handles_to_close
            .iter()
            .filter_map(|handle| self.remove_session(handle))
            .collect();

        if !closed.is_empty() {
            tracing::info!(
                sender = %sender,
                count = closed.len(),
                "Closed all sessions for sender"
            );
        }

        closed
    }

    /// Enforce session limit for an application.
    fn enforce_session_limit(&self, app_id: &str) -> Result<()> {
        let count = self.app_session_count.get(app_id).copied().unwrap_or(0);
        if count >= self.config.max_sessions_per_app {
            tracing::warn!(
                app_id = %app_id,
                current = count,
                max = self.config.max_sessions_per_app,
                "Session limit exceeded"
            );
            return Err(PortalError::SessionLimitExceeded(
                app_id.to_string(),
                self.config.max_sessions_per_app,
            ));
        }
        Ok(())
    }

    /// Get the number of active sessions.
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// Get the number of sessions for an application.
    pub fn app_session_count(&self, app_id: &str) -> usize {
        self.app_session_count.get(app_id).copied().unwrap_or(0)
    }

    /// Iterate over all sessions.
    pub fn sessions(&self) -> impl Iterator<Item = &Session> {
        self.sessions.values()
    }

    /// Get session handles for all clipboard-enabled sessions.
    pub fn clipboard_session_handles(&self) -> Vec<ObjectPath<'static>> {
        self.sessions
            .values()
            .filter(|s| s.clipboard_enabled && s.state != super::state::SessionState::Closed)
            .map(|s| s.id.clone())
            .collect()
    }

    /// Record that `session_handle` set the clipboard selection.
    ///
    /// From now on transfers of the selection's data are asked of that
    /// session alone, until another session sets the selection or this one
    /// ends.
    pub fn set_selection_owner(&mut self, session_handle: &ObjectPath<'_>) {
        self.selection_owner = Some(session_handle.to_string());
    }

    /// The session whose `SetSelection` is current, if it is still open and
    /// still has the clipboard enabled.
    pub fn selection_owner(&self) -> Option<ObjectPath<'static>> {
        let session = self.sessions.get(self.selection_owner.as_deref()?)?;
        (session.clipboard_enabled && session.state != super::state::SessionState::Closed)
            .then(|| session.id.clone())
    }

    /// Record a source selection `app_id` may restore later, and return the
    /// token to hand back as its restore data.
    ///
    /// Returns `None` for [`PersistMode::None`]. The selection is held here,
    /// in memory; the token alone means nothing outside this process.
    pub fn issue_restore_grant(
        &mut self,
        app_id: &str,
        output_names: Vec<String>,
        persist_mode: PersistMode,
    ) -> Option<String> {
        let lifetime = match persist_mode {
            PersistMode::None => return None,
            PersistMode::Transient => TRANSIENT_RESTORE_GRANT_LIFETIME,
            PersistMode::Persistent => PERSISTENT_RESTORE_GRANT_LIFETIME,
        };
        let now = SystemTime::now();
        self.restore_grants
            .retain(|_, grant| grant.expires_at > now);
        if self.restore_grants.len() >= MAX_RESTORE_GRANTS
            && let Some(soonest) = self
                .restore_grants
                .iter()
                .min_by_key(|(_, grant)| grant.expires_at)
                .map(|(token, _)| token.clone())
        {
            self.restore_grants.remove(&soonest);
        }

        let token = uuid::Uuid::new_v4().simple().to_string();
        self.restore_grants.insert(
            token.clone(),
            RestoreGrant {
                app_id: app_id.to_string(),
                output_names,
                expires_at: now + lifetime,
            },
        );
        Some(token)
    }

    /// Redeem a restore grant for `app_id`, returning the output names the
    /// user selected when it was issued.
    ///
    /// A grant is used up by redeeming it: the `Start` that follows issues a
    /// fresh one if the session persists again. A token issued to another
    /// application, unknown, or expired restores nothing.
    pub fn redeem_restore_grant(&mut self, app_id: &str, token: &str) -> Option<Vec<String>> {
        self.redeem_restore_grant_at(app_id, token, SystemTime::now())
    }

    fn redeem_restore_grant_at(
        &mut self,
        app_id: &str,
        token: &str,
        now: SystemTime,
    ) -> Option<Vec<String>> {
        let grant = self.restore_grants.get(token)?;
        if grant.app_id != app_id {
            tracing::warn!(
                expected_app = %grant.app_id,
                actual_app = %app_id,
                "Restore grant presented by another app"
            );
            return None;
        }
        let grant = self.restore_grants.remove(token)?;
        (grant.expires_at > now).then_some(grant.output_names)
    }

    /// Get session handles for all non-closed InputCapture sessions.
    ///
    /// Used to fan out `ZonesChanged` when monitor geometry changes.
    pub fn input_capture_session_handles(&self) -> Vec<ObjectPath<'static>> {
        self.sessions
            .values()
            .filter(|s| s.is_input_capture_session && s.state != super::state::SessionState::Closed)
            .map(|s| s.id.clone())
            .collect()
    }

    /// Clean up sessions that were created but never started.
    ///
    /// Sessions in `Init` state for longer than `max_idle` are considered stale
    /// and removed. Started sessions are never removed here, however long they
    /// have been running: a screen cast that nobody touches is still in use.
    /// They end on `Session.Close` or when their owner leaves the bus.
    ///
    /// Returns the removed sessions. The caller must release their resources
    /// and remove their D-Bus objects, as `Session.Close` does; see
    /// `dbus::session::expire_stale_sessions`.
    pub fn cleanup_stale_sessions(&mut self, max_idle: std::time::Duration) -> Vec<Session> {
        use std::time::SystemTime;

        let now = SystemTime::now();
        let mut stale_handles = Vec::new();

        for (handle, session) in &self.sessions {
            let elapsed = now.duration_since(session.created_at).unwrap_or_default();

            match session.state {
                super::state::SessionState::Init => {
                    // Un-started sessions that are older than max_idle
                    if elapsed > max_idle {
                        tracing::debug!(
                            session_id = %handle,
                            elapsed_secs = elapsed.as_secs(),
                            "Stale Init session detected"
                        );
                        stale_handles.push(handle.clone());
                    }
                }
                super::state::SessionState::Started => {}
                super::state::SessionState::Closed => {
                    // Closed sessions shouldn't be in the map, but clean up just in case
                    stale_handles.push(handle.clone());
                }
            }
        }

        stale_handles
            .iter()
            .filter_map(|handle| self.remove_session(handle))
            .collect()
    }
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Refuse a D-Bus peer other than the one that created `session`.
fn check_sender(session: &Session, sender: &str) -> Result<()> {
    if session.sender == sender {
        return Ok(());
    }
    tracing::warn!(
        session_id = %session.id,
        expected_sender = %session.sender,
        actual_sender = %sender,
        "Sender mismatch"
    );
    Err(PortalError::PermissionDenied(format!(
        "Sender {} tried to access session owned by {}",
        sender, session.sender
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_session_creation() {
        let mut manager = SessionManager::new();
        let handle = SessionManager::generate_session_handle();

        let session = manager
            .create_session(
                handle.clone(),
                ":1.123".to_string(),
                "com.example.app".to_string(),
                PersistMode::None,
            )
            .unwrap();

        assert_eq!(session.id, handle);
        assert_eq!(session.sender, ":1.123");
        assert_eq!(session.app_id, "com.example.app");

        assert_eq!(manager.session_count(), 1);
        assert_eq!(manager.app_session_count("com.example.app"), 1);
    }

    #[test]
    fn test_session_validation() {
        let mut manager = SessionManager::new();
        let handle = SessionManager::generate_session_handle();

        manager
            .create_session(
                handle.clone(),
                ":1.123".to_string(),
                "com.example.app".to_string(),
                PersistMode::None,
            )
            .unwrap();

        // Valid
        assert!(
            manager
                .validate_session(&handle, "com.example.app", ":1.123")
                .is_ok()
        );

        // Wrong app
        assert!(
            manager
                .validate_session(&handle, "com.other.app", ":1.123")
                .is_err()
        );

        // Wrong sender
        assert!(
            manager
                .validate_session(&handle, "com.example.app", ":1.456")
                .is_err()
        );

        // Non-existent session
        let fake_handle = SessionManager::generate_session_handle();
        assert!(
            manager
                .validate_session(&fake_handle, "com.example.app", ":1.123")
                .is_err()
        );
    }

    #[test]
    fn test_session_for_caller_refuses_other_senders() {
        let mut manager = SessionManager::new();
        let handle = SessionManager::generate_session_handle();
        manager
            .create_session(
                handle.clone(),
                ":1.123".to_string(),
                "com.example.app".to_string(),
                PersistMode::None,
            )
            .unwrap();

        assert!(manager.session_for_caller(&handle, ":1.123").is_ok());
        assert!(manager.session_for_caller_mut(&handle, ":1.123").is_ok());

        assert!(matches!(
            manager.session_for_caller(&handle, ":1.456"),
            Err(PortalError::PermissionDenied(_))
        ));
        assert!(matches!(
            manager.session_for_caller_mut(&handle, ":1.456"),
            Err(PortalError::PermissionDenied(_))
        ));

        let unknown = SessionManager::generate_session_handle();
        assert!(matches!(
            manager.session_for_caller(&unknown, ":1.123"),
            Err(PortalError::SessionNotFound(_))
        ));
    }

    #[test]
    fn test_restore_grant_round_trip() {
        let mut manager = SessionManager::new();
        let outputs = vec!["HDMI-A-1".to_string()];

        assert_eq!(
            manager.issue_restore_grant("app", outputs.clone(), PersistMode::None),
            None
        );

        let token = manager
            .issue_restore_grant("app", outputs.clone(), PersistMode::Persistent)
            .unwrap();
        // Another app can't use it, and trying doesn't use it up.
        assert_eq!(manager.redeem_restore_grant("other.app", &token), None);
        assert_eq!(manager.redeem_restore_grant("app", "forged"), None);
        assert_eq!(manager.redeem_restore_grant("app", &token), Some(outputs));
        // Single use.
        assert_eq!(manager.redeem_restore_grant("app", &token), None);
    }

    #[test]
    fn test_restore_grant_expires() {
        let mut manager = SessionManager::new();
        let token = manager
            .issue_restore_grant("app", vec!["eDP-1".to_string()], PersistMode::Transient)
            .unwrap();
        let later = SystemTime::now() + TRANSIENT_RESTORE_GRANT_LIFETIME + Duration::from_secs(1);
        assert_eq!(manager.redeem_restore_grant_at("app", &token, later), None);
    }

    #[test]
    fn test_restore_grants_are_bounded() {
        let mut manager = SessionManager::new();
        for _ in 0..MAX_RESTORE_GRANTS + 10 {
            manager.issue_restore_grant("app", Vec::new(), PersistMode::Transient);
        }
        assert_eq!(manager.restore_grants.len(), MAX_RESTORE_GRANTS);
    }

    #[test]
    fn test_session_limit() {
        let config = SessionManagerConfig {
            max_sessions_per_app: 2,
        };
        let mut manager = SessionManager::with_config(config);

        // Create 2 sessions (at limit)
        for _ in 0..2 {
            let handle = SessionManager::generate_session_handle();
            manager
                .create_session(
                    handle,
                    ":1.123".to_string(),
                    "com.example.app".to_string(),
                    PersistMode::None,
                )
                .unwrap();
        }

        // Third should fail
        let handle = SessionManager::generate_session_handle();
        let result = manager.create_session(
            handle,
            ":1.123".to_string(),
            "com.example.app".to_string(),
            PersistMode::None,
        );
        assert!(matches!(
            result,
            Err(PortalError::SessionLimitExceeded(_, _))
        ));

        // Different app should work
        let handle = SessionManager::generate_session_handle();
        assert!(
            manager
                .create_session(
                    handle,
                    ":1.123".to_string(),
                    "com.other.app".to_string(),
                    PersistMode::None,
                )
                .is_ok()
        );
    }

    #[test]
    fn test_close_session() {
        let mut manager = SessionManager::new();
        let handle = SessionManager::generate_session_handle();

        manager
            .create_session(
                handle.clone(),
                ":1.123".to_string(),
                "com.example.app".to_string(),
                PersistMode::None,
            )
            .unwrap();

        assert_eq!(manager.session_count(), 1);

        let closed = manager.close_session(&handle);
        assert!(closed.is_some());
        assert_eq!(manager.session_count(), 0);
        assert_eq!(manager.app_session_count("com.example.app"), 0);
    }

    #[test]
    fn test_close_app_sessions() {
        let mut manager = SessionManager::new();

        // Create sessions for different apps
        for _ in 0..3 {
            let handle = SessionManager::generate_session_handle();
            manager
                .create_session(
                    handle,
                    ":1.123".to_string(),
                    "com.example.app".to_string(),
                    PersistMode::None,
                )
                .unwrap();
        }
        for _ in 0..2 {
            let handle = SessionManager::generate_session_handle();
            manager
                .create_session(
                    handle,
                    ":1.456".to_string(),
                    "com.other.app".to_string(),
                    PersistMode::None,
                )
                .unwrap();
        }

        assert_eq!(manager.session_count(), 5);

        // Close all for one app
        let closed = manager.close_app_sessions("com.example.app");
        assert_eq!(closed.len(), 3);
        assert_eq!(manager.session_count(), 2);
        assert_eq!(manager.app_session_count("com.example.app"), 0);
        assert_eq!(manager.app_session_count("com.other.app"), 2);
    }

    #[test]
    fn test_close_sender_sessions() {
        let mut manager = SessionManager::new();

        // Create sessions for different senders
        for _ in 0..3 {
            let handle = SessionManager::generate_session_handle();
            manager
                .create_session(
                    handle,
                    ":1.123".to_string(),
                    "com.example.app".to_string(),
                    PersistMode::None,
                )
                .unwrap();
        }
        let handle = SessionManager::generate_session_handle();
        manager
            .create_session(
                handle,
                ":1.456".to_string(),
                "com.example.app".to_string(),
                PersistMode::None,
            )
            .unwrap();

        assert_eq!(manager.session_count(), 4);

        // Close all for one sender
        let closed = manager.close_sender_sessions(":1.123");
        assert_eq!(closed.len(), 3);
        assert_eq!(manager.session_count(), 1);
    }

    #[test]
    fn test_session_handle_uniqueness() {
        let handles: Vec<_> = (0..100)
            .map(|_| SessionManager::generate_session_handle())
            .collect();

        // All handles should be unique
        let unique: std::collections::HashSet<_> = handles
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        assert_eq!(unique.len(), handles.len());
    }

    #[test]
    fn test_stale_init_session_cleanup() {
        use std::time::{Duration, SystemTime};

        let mut manager = SessionManager::new();
        let handle = SessionManager::generate_session_handle();

        let session = manager
            .create_session(
                handle.clone(),
                ":1.123".to_string(),
                "com.example.app".to_string(),
                PersistMode::None,
            )
            .unwrap();

        // Backdate the creation time to make it stale
        session.created_at = SystemTime::now() - Duration::from_secs(600);

        assert_eq!(manager.session_count(), 1);

        // Cleanup with a 5-minute max idle — the 10-minute-old session should be removed
        let stale = manager.cleanup_stale_sessions(Duration::from_secs(300));
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].id, handle);
        assert_eq!(stale[0].state, crate::session::state::SessionState::Closed);
        assert_eq!(manager.session_count(), 0);
        assert_eq!(manager.app_session_count("com.example.app"), 0);
    }

    #[test]
    fn test_started_session_survives_cleanup() {
        use std::time::{Duration, SystemTime};

        let mut manager = SessionManager::new();
        let handle = SessionManager::generate_session_handle();

        let session = manager
            .create_session(
                handle.clone(),
                ":1.123".to_string(),
                "com.example.app".to_string(),
                PersistMode::None,
            )
            .unwrap();
        session
            .select_devices(crate::types::DeviceTypes::all())
            .unwrap();
        session.start(vec![]).unwrap();

        // A day old with no recorded activity: long past any idle limit.
        let day_ago = SystemTime::now() - Duration::from_secs(86_400);
        session.created_at = day_ago;
        session.started_at = Some(day_ago);
        session.last_activity = day_ago;

        let stale = manager.cleanup_stale_sessions(Duration::from_secs(300));
        assert!(stale.is_empty());
        assert!(manager.get_session(&handle).is_some());
    }

    #[test]
    fn test_fresh_session_not_cleaned() {
        use std::time::Duration;

        let mut manager = SessionManager::new();
        let handle = SessionManager::generate_session_handle();

        manager
            .create_session(
                handle.clone(),
                ":1.123".to_string(),
                "com.example.app".to_string(),
                PersistMode::None,
            )
            .unwrap();

        assert_eq!(manager.session_count(), 1);

        // Cleanup with a 5-minute max idle — the fresh session should NOT be removed
        let stale = manager.cleanup_stale_sessions(Duration::from_secs(300));
        assert_eq!(stale.len(), 0);
        assert_eq!(manager.session_count(), 1);
    }

    #[test]
    fn test_clipboard_session_handles() {
        let mut manager = SessionManager::new();

        // Create two sessions, enable clipboard on one
        let h1 = SessionManager::generate_session_handle();
        let h2 = SessionManager::generate_session_handle();

        manager
            .create_session(
                h1.clone(),
                ":1.1".to_string(),
                "app1".to_string(),
                PersistMode::None,
            )
            .unwrap();
        let session2 = manager
            .create_session(
                h2.clone(),
                ":1.2".to_string(),
                "app2".to_string(),
                PersistMode::None,
            )
            .unwrap();
        session2.request_clipboard().unwrap();

        let handles = manager.clipboard_session_handles();
        assert_eq!(handles.len(), 1);
        assert_eq!(handles[0], h2);
    }

    #[test]
    fn test_selection_owner_follows_set_selection_and_close() {
        let mut manager = SessionManager::new();
        let h1 = SessionManager::generate_session_handle();
        let h2 = SessionManager::generate_session_handle();
        for (handle, sender) in [(&h1, ":1.1"), (&h2, ":1.2")] {
            manager
                .create_session(
                    handle.clone(),
                    sender.to_string(),
                    "app".to_string(),
                    PersistMode::None,
                )
                .unwrap()
                .request_clipboard()
                .unwrap();
        }

        assert_eq!(manager.selection_owner(), None);
        manager.set_selection_owner(&h1);
        assert_eq!(manager.selection_owner(), Some(h1.clone()));
        manager.set_selection_owner(&h2);
        assert_eq!(manager.selection_owner(), Some(h2.clone()));

        // The owner ending clears it; it doesn't fall back to another session.
        manager.close_session(&h2);
        assert_eq!(manager.selection_owner(), None);

        manager.set_selection_owner(&h1);
        manager.close_sender_sessions(":1.1");
        assert_eq!(manager.selection_owner(), None);
    }

    #[test]
    fn test_input_capture_session_handles() {
        let mut manager = SessionManager::new();

        let h1 = SessionManager::generate_session_handle();
        let h2 = SessionManager::generate_session_handle();

        manager
            .create_session(
                h1.clone(),
                ":1.1".to_string(),
                "app1".to_string(),
                PersistMode::None,
            )
            .unwrap();
        let session2 = manager
            .create_session(
                h2.clone(),
                ":1.2".to_string(),
                "app2".to_string(),
                PersistMode::None,
            )
            .unwrap();
        session2.is_input_capture_session = true;

        let handles = manager.input_capture_session_handles();
        assert_eq!(handles.len(), 1);
        assert_eq!(handles[0], h2);
    }

    #[test]
    fn test_closed_session_cleaned_from_map() {
        use std::time::Duration;

        let mut manager = SessionManager::new();
        let handle = SessionManager::generate_session_handle();

        let session = manager
            .create_session(
                handle.clone(),
                ":1.123".to_string(),
                "com.example.app".to_string(),
                PersistMode::None,
            )
            .unwrap();

        // Manually set state to Closed (simulating a race where close() didn't remove it)
        session.state = crate::session::state::SessionState::Closed;

        assert_eq!(manager.session_count(), 1);

        // Cleanup should remove closed sessions regardless of age
        let stale = manager.cleanup_stale_sessions(Duration::from_secs(300));
        assert_eq!(stale.len(), 1);
        assert_eq!(manager.session_count(), 0);
    }
}
