//! `ext-transient-output-v1` Wayland client bindings and state management.
//!
//! Implements the client side of `ext_transient_output_v1` (wayland-protocols MR !546)
//! so the portal can create, reconfigure, and destroy virtual `wl_output` instances
//! on compositors that expose `ext_transient_output_manager_v1` (e.g., wlroots !5490,
//! COSMIC).

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use wayland_client::QueueHandle;

use super::dispatch::WaylandState;

/// Raw Wayland client bindings generated from `protocols/ext-transient-output-v1.xml`.
#[expect(missing_docs, reason = "wayland-scanner generated protocol bindings")]
pub mod protocol {
    use wayland_client;
    pub mod __interfaces {
        use wayland_client::backend as wayland_backend;
        wayland_scanner::generate_interfaces!("protocols/ext-transient-output-v1.xml");
    }

    use self::__interfaces::{
        EXT_TRANSIENT_OUTPUT_MANAGER_V1_INTERFACE, EXT_TRANSIENT_OUTPUT_V1_INTERFACE,
    };
    wayland_scanner::generate_client_code!("protocols/ext-transient-output-v1.xml");
}

pub use protocol::{
    ext_transient_output_manager_v1::ExtTransientOutputManagerV1,
    ext_transient_output_v1::{self, ExtTransientOutputV1},
};

/// Configuration for creating or reconfiguring a transient virtual output.
///
/// Every field is optional and double-buffered until `commit` is sent.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TransientOutputConfig {
    /// Application identifier scoping `sink_tag` (e.g. `"io.lamco.rdp-server"`).
    pub app_id: Option<String>,
    /// Stable, distinct opaque tag identifying the remote sink.
    pub sink_tag: Option<String>,
    /// Human-readable output description (e.g. `"Remote desktop monitor 0"`).
    pub description: Option<String>,
    /// Desired pixel buffer size `(width, height)`. Both must be positive.
    pub buffer_size: Option<(i32, i32)>,
    /// Desired scale numerator over 120 (e.g. `120` = 1.0x, `150` = 1.25x, `180` = 1.5x).
    /// Must be positive.
    pub scale120: Option<u32>,
}

impl TransientOutputConfig {
    /// Validate configuration before sending requests to the compositor.
    ///
    /// Rejects non-positive sizes and zero scale locally so the client never
    /// triggers `invalid_size` or `invalid_scale` protocol errors.
    pub fn validate(&self) -> Result<(), String> {
        if let Some((w, h)) = self.buffer_size
            && (w <= 0 || h <= 0)
        {
            return Err(format!(
                "invalid transient output buffer size: {w}x{h} (width and height must be positive)"
            ));
        }
        if let Some(scale) = self.scale120
            && scale == 0
        {
            return Err("invalid transient output scale120: 0 (must be positive)".to_string());
        }
        Ok(())
    }

    /// Apply all configured fields as pending double-buffered requests on `output`.
    fn apply_to(&self, output: &ExtTransientOutputV1) {
        if let Some(ref app_id) = self.app_id {
            output.set_app_id(app_id.clone());
        }
        if let Some(ref sink_tag) = self.sink_tag {
            output.set_sink_tag(sink_tag.clone());
        }
        if let Some(ref description) = self.description {
            output.set_description(description.clone());
        }
        if let Some((w, h)) = self.buffer_size {
            output.set_buffer_size(w, h);
        }
        if let Some(scale) = self.scale120 {
            output.set_scale120(scale);
        }
    }
}

/// Result of a transient output create or reconfigure commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransientOutputResult {
    /// Initial commit accepted and compositor advertised a new `wl_output` global.
    Created {
        /// Global name of the created `wl_output` to bind via `wl_registry`.
        global_name: u32,
    },
    /// Initial commit denied by compositor policy.
    Denied,
    /// Subsequent reconfiguration commit accepted.
    Reconfigured,
    /// Commit rejected by compositor; previous output state is untouched.
    Nacked,
}

/// Deferred `CreateTransientOutput` reply waiting for `wl_output` metadata.
struct PendingReadyCreate {
    global_name: u32,
    created_at: Instant,
    reply: mpsc::Sender<Result<u32, String>>,
}

/// Pending reply channel for an in-flight `commit` on a transient output.
enum PendingReply {
    Create(mpsc::Sender<Result<u32, String>>),
    Reconfigure(mpsc::Sender<Result<(), String>>),
}

/// Internal lifecycle state of one `ext_transient_output_v1` object.
struct TransientOutputEntry {
    handle: ExtTransientOutputV1,
    /// Global name of the `wl_output`, set once `created` arrives.
    global_name: Option<u32>,
    /// Whether `denied` was received (handle is inert and should be destroyed).
    denied: bool,
    /// In-flight commit reply channel (if any).
    pending_reply: Option<PendingReply>,
    /// Records `created(global_name)` until `ack_commit` completes the initial commit.
    pending_created_global: Option<u32>,
}

/// Central Wayland state for `ext-transient-output-v1`.
#[derive(Default)]
pub struct TransientOutputState {
    /// Bound `ext_transient_output_manager_v1` global, if advertised by the compositor.
    pub manager: Option<ExtTransientOutputManagerV1>,
    /// Monotonic local request ID used as user data on each `ExtTransientOutputV1`.
    next_id: u64,
    /// Active and pending transient outputs keyed by local ID.
    entries: HashMap<u64, TransientOutputEntry>,
    /// Lookup from `wl_output` global name to local ID for reconfigure/destroy.
    by_global_name: HashMap<u32, u64>,
    /// When true (the live event loop), delay `CreateTransientOutput` replies until
    /// the newly created `wl_output` global finishes `wl_output::done` (and
    /// `zxdg_output_v1.logical_position` when available).
    pub(crate) defer_create_replies: bool,
    /// Created outputs waiting for `wl_output` metadata before replying to callers.
    pending_ready: Vec<PendingReadyCreate>,
}

impl TransientOutputState {
    /// Returns true if the compositor advertised `ext_transient_output_manager_v1`.
    pub fn is_available(&self) -> bool {
        self.manager.is_some()
    }

    /// Number of currently live (created, not denied/destroyed) transient outputs.
    pub fn active_count(&self) -> usize {
        self.by_global_name.len()
    }

    /// Returns true if `global_name` is a transient output created by this client.
    pub fn is_transient_output(&self, global_name: u32) -> bool {
        self.by_global_name.contains_key(&global_name)
    }

    /// Create a new transient output and send its initial commit sequence.
    pub fn create_output(
        &mut self,
        config: &TransientOutputConfig,
        qh: &QueueHandle<WaylandState>,
        reply: mpsc::Sender<Result<u32, String>>,
    ) {
        if let Err(msg) = config.validate() {
            let _ = reply.send(Err(msg));
            return;
        }
        let Some(ref manager) = self.manager else {
            let _ = reply.send(Err(
                "ext_transient_output_manager_v1 not advertised by compositor".to_string(),
            ));
            return;
        };

        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        let handle = manager.create(qh, id);
        config.apply_to(&handle);
        handle.commit();

        tracing::debug!(id, ?config, "Requested transient output creation");
        self.entries.insert(
            id,
            TransientOutputEntry {
                handle,
                global_name: None,
                denied: false,
                pending_reply: Some(PendingReply::Create(reply)),
                pending_created_global: None,
            },
        );
    }

    /// Reconfigure an existing transient output by its `wl_output` global name.
    pub fn reconfigure_output(
        &mut self,
        global_name: u32,
        config: &TransientOutputConfig,
        reply: mpsc::Sender<Result<(), String>>,
    ) {
        if let Err(msg) = config.validate() {
            let _ = reply.send(Err(msg));
            return;
        }
        let Some(&id) = self.by_global_name.get(&global_name) else {
            let _ = reply.send(Err(format!(
                "unknown transient output global_name {global_name}"
            )));
            return;
        };
        let Some(entry) = self.entries.get_mut(&id) else {
            let _ = reply.send(Err(format!(
                "transient output entry missing for global_name {global_name}"
            )));
            return;
        };
        if entry.denied {
            let _ = reply.send(Err("transient output was denied".to_string()));
            return;
        }
        config.apply_to(&entry.handle);
        entry.handle.commit();
        entry.pending_reply = Some(PendingReply::Reconfigure(reply));
        tracing::debug!(
            id,
            global_name,
            ?config,
            "Sent transient output reconfigure commit"
        );
    }

    /// Destroy a transient output by its `wl_output` global name.
    pub fn destroy_output(&mut self, global_name: u32) -> bool {
        let Some(id) = self.by_global_name.remove(&global_name) else {
            return false;
        };
        if let Some(entry) = self.entries.remove(&id) {
            entry.handle.destroy();
            tracing::debug!(id, global_name, "Destroyed transient output");
            return true;
        }
        false
    }

    /// Complete any deferred `CreateTransientOutput` replies whose `wl_output`
    /// global has finished its initial `wl_output::done` (and `zxdg_output_v1`
    /// logical position when available), or whose fallback timeout has elapsed.
    pub(crate) fn flush_ready_creates(
        &mut self,
        outputs: &[(
            wayland_client::protocol::wl_output::WlOutput,
            Arc<Mutex<crate::wayland::dispatch::OutputInfo>>,
        )],
        has_xdg_output: bool,
    ) {
        if self.pending_ready.is_empty() {
            return;
        }
        let mut still_pending = Vec::new();
        for pending in self.pending_ready.drain(..) {
            let ready = outputs.iter().any(|(_, info)| {
                info.lock().is_ok_and(|info| {
                    info.global_name == pending.global_name
                        && info.done
                        && info.width > 0
                        && info.height > 0
                        && (!has_xdg_output || info.xdg_position_received)
                })
            });
            if ready || pending.created_at.elapsed() >= Duration::from_millis(500) {
                let _ = pending.reply.send(Ok(pending.global_name));
            } else {
                still_pending.push(pending);
            }
        }
        self.pending_ready = still_pending;
    }

    /// Clean up tracking if the compositor removed the underlying `wl_output` global.
    pub fn on_global_removed(&mut self, global_name: u32) {
        if let Some(id) = self.by_global_name.remove(&global_name)
            && let Some(entry) = self.entries.remove(&id)
        {
            entry.handle.destroy();
            tracing::debug!(
                id,
                global_name,
                "Cleaned up inert transient output after wl_output global_remove"
            );
        }
    }

    /// Handle an `ext_transient_output_v1` event dispatched by `wayland-client`.
    pub fn handle_event(&mut self, id: u64, event: &ext_transient_output_v1::Event) {
        match *event {
            ext_transient_output_v1::Event::Created { global_name } => {
                tracing::info!(id, global_name, "Transient output created");
                if let Some(entry) = self.entries.get_mut(&id) {
                    entry.global_name = Some(global_name);
                    entry.pending_created_global = Some(global_name);
                    self.by_global_name.insert(global_name, id);
                }
            }
            ext_transient_output_v1::Event::Denied => {
                tracing::warn!(id, "Transient output creation denied by compositor");
                if let Some(mut entry) = self.entries.remove(&id) {
                    entry.denied = true;
                    if let Some(PendingReply::Create(tx)) = entry.pending_reply.take() {
                        let _ = tx.send(Err("transient output creation denied".to_string()));
                    }
                    entry.handle.destroy();
                }
            }
            ext_transient_output_v1::Event::AckCommit => {
                tracing::debug!(id, "Transient output commit accepted (ack_commit)");
                if let Some(entry) = self.entries.get_mut(&id) {
                    match entry.pending_reply.take() {
                        Some(PendingReply::Create(tx)) => {
                            if let Some(global_name) =
                                entry.pending_created_global.take().or(entry.global_name)
                            {
                                if self.defer_create_replies {
                                    self.pending_ready.push(PendingReadyCreate {
                                        global_name,
                                        created_at: Instant::now(),
                                        reply: tx,
                                    });
                                } else {
                                    let _ = tx.send(Ok(global_name));
                                }
                            } else {
                                let _ = tx.send(Err(
                                    "ack_commit received without created event".to_string()
                                ));
                            }
                        }
                        Some(PendingReply::Reconfigure(tx)) => {
                            let _ = tx.send(Ok(()));
                        }
                        None => {}
                    }
                }
            }
            ext_transient_output_v1::Event::NackCommit => {
                tracing::warn!(id, "Transient output commit rejected (nack_commit)");
                if let Some(entry) = self.entries.get_mut(&id) {
                    match entry.pending_reply.take() {
                        Some(PendingReply::Create(tx)) => {
                            let _ =
                                tx.send(Err("initial commit rejected (nack_commit)".to_string()));
                        }
                        Some(PendingReply::Reconfigure(tx)) => {
                            let _ = tx.send(Err(
                                "reconfigure commit rejected (nack_commit); previous state intact"
                                    .to_string(),
                            ));
                        }
                        None => {}
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_validation() {
        assert!(TransientOutputConfig::default().validate().is_ok());

        let valid = TransientOutputConfig {
            app_id: Some("io.lamco.rdp-server".to_string()),
            sink_tag: Some("client-0".to_string()),
            description: Some("Remote monitor 0".to_string()),
            buffer_size: Some((1920, 1080)),
            scale120: Some(150),
        };
        assert!(valid.validate().is_ok());

        let zero_w = TransientOutputConfig {
            buffer_size: Some((0, 1080)),
            ..Default::default()
        };
        assert!(zero_w.validate().is_err());

        let neg_h = TransientOutputConfig {
            buffer_size: Some((1920, -1)),
            ..Default::default()
        };
        assert!(neg_h.validate().is_err());

        let zero_scale = TransientOutputConfig {
            scale120: Some(0),
            ..Default::default()
        };
        assert!(zero_scale.validate().is_err());
    }

    #[test]
    fn test_state_default_unavailable() {
        let state = TransientOutputState::default();
        assert!(!state.is_available());
        assert_eq!(state.active_count(), 0);
        assert!(!state.is_transient_output(42));
    }
}

#[cfg(test)]
mod wire_tests {
    use std::{
        os::unix::net::UnixStream,
        sync::{Arc, Mutex, mpsc},
        time::Duration,
    };

    use wayland_client::{Connection, globals::registry_queue_init};
    use wayland_server::{
        Client, DataInit, Dispatch as ServerDispatch, Display, DisplayHandle, GlobalDispatch, New,
    };

    use super::*;
    use crate::wayland::dispatch::WaylandState;

    mod server_proto {
        use wayland_server;
        pub(super) mod __interfaces {
            use wayland_server::backend as wayland_backend;
            wayland_scanner::generate_interfaces!("protocols/ext-transient-output-v1.xml");
        }

        use self::__interfaces::{
            EXT_TRANSIENT_OUTPUT_MANAGER_V1_INTERFACE, EXT_TRANSIENT_OUTPUT_V1_INTERFACE,
        };
        wayland_scanner::generate_server_code!("protocols/ext-transient-output-v1.xml");
    }

    use server_proto::{
        ext_transient_output_manager_v1::{self as srv_mgr, ExtTransientOutputManagerV1 as SrvMgr},
        ext_transient_output_v1::{self as srv_out, ExtTransientOutputV1 as SrvOut},
    };

    #[derive(Default)]
    struct MockOutput {
        app_id: Option<String>,
        sink_tag: Option<String>,
        description: Option<String>,
        size: Option<(i32, i32)>,
        scale120: Option<u32>,
        committed_once: bool,
        destroyed: bool,
    }

    #[derive(Default)]
    struct MockServerState {
        outputs: Vec<Arc<Mutex<MockOutput>>>,
        next_global: u32,
    }

    struct ClientData;
    impl wayland_server::backend::ClientData for ClientData {}

    impl GlobalDispatch<SrvMgr, ()> for MockServerState {
        fn bind(
            _state: &mut Self,
            _handle: &DisplayHandle,
            _client: &Client,
            resource: New<SrvMgr>,
            _global_data: &(),
            data_init: &mut DataInit<'_, Self>,
        ) {
            data_init.init(resource, ());
        }
    }

    impl ServerDispatch<SrvMgr, ()> for MockServerState {
        fn request(
            state: &mut Self,
            _client: &Client,
            _resource: &SrvMgr,
            request: srv_mgr::Request,
            _data: &(),
            _dhandle: &DisplayHandle,
            data_init: &mut DataInit<'_, Self>,
        ) {
            if let srv_mgr::Request::Create { transient_output } = request {
                let entry = Arc::new(Mutex::new(MockOutput::default()));
                state.outputs.push(Arc::clone(&entry));
                data_init.init(transient_output, entry);
            }
        }
    }

    impl ServerDispatch<SrvOut, Arc<Mutex<MockOutput>>> for MockServerState {
        fn request(
            state: &mut Self,
            _client: &Client,
            resource: &SrvOut,
            request: srv_out::Request,
            data: &Arc<Mutex<MockOutput>>,
            _dhandle: &DisplayHandle,
            _data_init: &mut DataInit<'_, Self>,
        ) {
            let Ok(mut out) = data.lock() else {
                return;
            };
            match request {
                srv_out::Request::SetAppId { app_id } => out.app_id = Some(app_id),
                srv_out::Request::SetSinkTag { sink_tag } => out.sink_tag = Some(sink_tag),
                srv_out::Request::SetDescription { description } => {
                    out.description = Some(description);
                }
                srv_out::Request::SetBufferSize { width, height } => {
                    out.size = Some((width, height));
                }
                srv_out::Request::SetScale120 { scale120 } => out.scale120 = Some(scale120),
                srv_out::Request::Commit => {
                    if !out.committed_once {
                        out.committed_once = true;
                        if out.app_id.as_deref() == Some("blocked") {
                            resource.denied();
                            return;
                        }
                        state.next_global += 1;
                        resource.created(state.next_global);
                        resource.ack_commit();
                    } else if out.size == Some((99999, 99999)) {
                        resource.nack_commit();
                    } else {
                        resource.ack_commit();
                    }
                }
                srv_out::Request::Destroy => {
                    out.destroyed = true;
                }
            }
        }
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "end-to-end wire protocol lifecycle test"
    )]
    fn test_wire_lifecycle_create_reconfigure_nack_deny_destroy() {
        let (client_sock, server_sock) =
            UnixStream::pair().unwrap_or_else(|e| panic!("socketpair failed: {e}"));

        let mut display: Display<MockServerState> =
            Display::new().unwrap_or_else(|e| panic!("display init failed: {e}"));
        let mut dh = display.handle();
        dh.create_global::<MockServerState, SrvMgr, ()>(1, ());
        dh.insert_client(server_sock, Arc::new(ClientData))
            .unwrap_or_else(|e| panic!("insert_client failed: {e}"));

        let server_state = Arc::new(Mutex::new(MockServerState {
            outputs: Vec::new(),
            next_global: 76,
        }));

        // Run the mock compositor on a background thread
        let srv_state_bg = Arc::clone(&server_state);
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let server_thread = std::thread::spawn(move || {
            let mut local_state = MockServerState {
                outputs: Vec::new(),
                next_global: 76,
            };
            while stop_rx.try_recv().is_err() {
                let _ = display.dispatch_clients(&mut local_state);
                let _ = display.flush_clients();
                std::thread::sleep(Duration::from_millis(2));
            }
            if let Ok(mut guard) = srv_state_bg.lock() {
                *guard = local_state;
            }
        });

        let conn = Connection::from_socket(client_sock)
            .unwrap_or_else(|e| panic!("client connect failed: {e}"));
        let (globals, mut queue) =
            registry_queue_init::<WaylandState>(&conn).unwrap_or_else(|e| panic!("init: {e}"));
        let qh = queue.handle();
        let mut state = WaylandState::default();

        let mgr = globals
            .bind::<ExtTransientOutputManagerV1, _, _>(&qh, 1..=1, ())
            .unwrap_or_else(|e| panic!("bind manager failed: {e}"));
        state.transient_output.manager = Some(mgr);
        assert!(state.transient_output.is_available());

        // 1. Create output with full config -> Created(77) + AckCommit
        let (tx, rx) = mpsc::channel();
        state.transient_output.create_output(
            &TransientOutputConfig {
                app_id: Some("io.lamco.rdp-server".to_string()),
                sink_tag: Some("client-0".to_string()),
                description: Some("Remote 1080p".to_string()),
                buffer_size: Some((1920, 1080)),
                scale120: Some(150),
            },
            &qh,
            tx,
        );
        queue
            .roundtrip(&mut state)
            .unwrap_or_else(|e| panic!("roundtrip create: {e}"));
        let created = rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_else(|e| panic!("recv create: {e}"));
        assert_eq!(created, Ok(77));
        assert_eq!(state.transient_output.active_count(), 1);
        assert!(state.transient_output.is_transient_output(77));

        // 2. Reconfigure -> AckCommit
        let (tx, rx) = mpsc::channel();
        state.transient_output.reconfigure_output(
            77,
            &TransientOutputConfig {
                buffer_size: Some((2560, 1440)),
                scale120: Some(180),
                ..Default::default()
            },
            tx,
        );
        queue
            .roundtrip(&mut state)
            .unwrap_or_else(|e| panic!("roundtrip reconfig: {e}"));
        let reconf = rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_else(|e| panic!("recv reconfig: {e}"));
        assert_eq!(reconf, Ok(()));

        // 3. Rejected reconfigure -> NackCommit, output remains live
        let (tx, rx) = mpsc::channel();
        state.transient_output.reconfigure_output(
            77,
            &TransientOutputConfig {
                buffer_size: Some((99999, 99999)),
                ..Default::default()
            },
            tx,
        );
        queue
            .roundtrip(&mut state)
            .unwrap_or_else(|e| panic!("roundtrip nack: {e}"));
        let nacked = rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_else(|e| panic!("recv nack: {e}"));
        assert!(nacked.is_err());
        assert!(state.transient_output.is_transient_output(77));

        // 4. Denied creation -> Denied event cleans up handle
        let (tx, rx) = mpsc::channel();
        state.transient_output.create_output(
            &TransientOutputConfig {
                app_id: Some("blocked".to_string()),
                ..Default::default()
            },
            &qh,
            tx,
        );
        queue
            .roundtrip(&mut state)
            .unwrap_or_else(|e| panic!("roundtrip deny: {e}"));
        let denied = rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_else(|e| panic!("recv deny: {e}"));
        assert!(denied.is_err());
        assert_eq!(state.transient_output.active_count(), 1);

        // 5. Destroy output 77
        assert!(state.transient_output.destroy_output(77));
        queue
            .roundtrip(&mut state)
            .unwrap_or_else(|e| panic!("roundtrip destroy: {e}"));
        assert_eq!(state.transient_output.active_count(), 0);
        assert!(!state.transient_output.is_transient_output(77));

        let _ = stop_tx.send(());
        let _ = server_thread.join();

        let guard = server_state
            .lock()
            .unwrap_or_else(|e| panic!("lock failed: {e}"));
        assert_eq!(guard.outputs.len(), 2);
        let first = guard.outputs[0]
            .lock()
            .unwrap_or_else(|e| panic!("lock output 0: {e}"));
        assert_eq!(first.app_id.as_deref(), Some("io.lamco.rdp-server"));
        assert_eq!(first.sink_tag.as_deref(), Some("client-0"));
        assert_eq!(first.description.as_deref(), Some("Remote 1080p"));
        assert_eq!(first.scale120, Some(180));
        assert!(first.destroyed);
    }
}
