//! XDG Desktop Portal backend for Wayland compositors.
//!
//! This crate provides a standalone portal backend that connects to any Wayland
//! compositor supporting standard protocols. It does not require compositor-side
//! code changes — it works as a regular Wayland client.
//!
//! # Architecture
//!
//! The crate is structured in layers:
//!
//! - **D-Bus Service Layer** ([`dbus`]): Implements the portal D-Bus interfaces
//! - **Session Management** ([`session`]): Manages portal session lifecycle
//! - **Wayland Client** ([`wayland`]): Connects to the compositor via standard protocols
//! - **Service Backends**: Protocol-specific implementations for each feature domain
//!   - [`services::capture`]: Screen capture via ext-image-copy-capture or wlr-screencopy
//!   - [`services::clipboard`]: Clipboard via ext-data-control or wlr-data-control
//!   - [`services::input`]: Input injection via wlr-virtual-pointer/keyboard or EIS bridge
//!
//! # Protocol Support
//!
//! Each feature domain supports multiple protocol pipelines with automatic fallback:
//!
//! | Feature | Primary | Fallback |
//! |---------|---------|----------|
//! | Capture | ext-image-copy-capture-v1 | wlr-screencopy-unstable-v1 |
//! | Input | wlr-virtual-pointer + zwp-virtual-keyboard | EIS bridge |
//! | Clipboard | ext-data-control-v1 | zwlr-data-control-manager-v1 |
//! | Virtual Outputs | ext-transient-output-v1 | (none) |
//!
//! Protocol selection is automatic based on compositor capabilities. Override via
//! environment variables:
//!
//! - `XDP_GENERIC_CAPTURE_PROTOCOL=ext|wlr` - Force capture protocol
//! - `XDP_GENERIC_CAPTURE_NO_FALLBACK=1` - Disable capture fallback
//! - `XDP_GENERIC_CAPTURE_TIMEOUT_MS=5000` - Ext-capture handshake timeout
//! - `XDP_GENERIC_INPUT_PROTOCOL=eis|wlr` - Force input protocol
//! - `XDP_GENERIC_INPUT_NO_FALLBACK=1` - Disable input fallback
//! - `XDP_GENERIC_CLIPBOARD_PROTOCOL=ext|wlr` - Force clipboard protocol
//! - `XDP_GENERIC_CLIPBOARD_NO_FALLBACK=1` - Disable clipboard fallback
//! - `XDP_GENERIC_SOURCE_PICKER` - Path to external source picker tool
//! - `XDP_GENERIC_AUTO_SELECT` - With no source picker, `first` (the default) lets the
//!   consent dialog offer every source, the first preselected, and `none` cancels the request
//! - `XDP_GENERIC_ACCESS_SERVICE` - Portal backend whose Access dialog asks before a session
//!   starts (default `org.freedesktop.impl.portal.desktop.gtk`)
//! - `XDP_GENERIC_COLOR_PICKER` - Path to external color picker tool
//! - `XDP_GENERIC_COLOR_SCHEME` - Override color-scheme setting (0/1/2)
//! - `XDP_GENERIC_ACCENT_COLOR` - Override accent color (r,g,b floats)
//! - `XDP_GENERIC_CONTRAST` - Override contrast setting (0/1)
//! - `XDP_GENERIC_REDUCED_MOTION` - Override reduced-motion setting (0/1)
//!
//! # Usage
//!
//! ```ignore
//! use xdg_desktop_portal_generic::PortalBackend;
//!
//! let backend = PortalBackend::connect().await?;
//! backend.run().await?;
//! ```
//!
//! # Supported Interfaces
//!
//! - `org.freedesktop.impl.portal.RemoteDesktop` (v2) - Input injection
//! - `org.freedesktop.impl.portal.ScreenCast` (v6) - Screen capture via PipeWire
//! - `org.freedesktop.impl.portal.Clipboard` (v1) - Clipboard sync
//! - `org.freedesktop.impl.portal.Settings` (v2) - Desktop appearance settings
//! - `org.freedesktop.impl.portal.Screenshot` (v2) - Screen capture to file
//! - `org.freedesktop.impl.portal.InputCapture` (v2) - Barrier-triggered input capture
//!   (session lifecycle and zone geometry are real; barrier enforcement is not
//!   implemented yet -- see the module docs on [`dbus::InputCaptureInterface`])

#![warn(missing_docs)]
#![warn(clippy::all)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod dbus;
pub(crate) mod dmabuf;
pub mod error;
pub mod health;
pub mod pipewire;
pub mod services;
pub mod session;
pub mod types;
pub mod wayland;

// Re-export main types
use std::{
    collections::HashMap,
    sync::{Arc, mpsc},
};

pub use error::{PortalError, Result};
// Orientation, in the types the other capture sources and their consumers share
pub use lamco_frame_orientation::{Basis, FrameTransform, OrientationClaim};
// Backend traits and factories
pub use services::capture::{CaptureBackend, CaptureDetector, CapturePreference, CaptureProtocol};
pub use services::{
    clipboard::{ClipboardBackend, ClipboardPreference, ClipboardProtocol},
    input::{
        AvailableProtocols, EisBridgeBackend, EisConfig, EisSession, InputBackend,
        InputBackendConfig, InputProtocol, ProtocolDetector, WlrConfig, WlrInputBackend,
        create_input_backend,
    },
};
pub use session::{PersistMode, RestoreData, Session, SessionManager, SessionState};
use tokio::sync::Mutex;
pub use types::{
    ButtonState, ClipboardData, CursorMode, DeviceTypes, InputCaptureZone, InputEvent, KeyState,
    KeyboardEvent, PointerBarrier, PointerEvent, ScrollAxis, SourceInfo, SourceType, StreamInfo,
    TouchEvent,
};
pub use wayland::{
    TransientOutputConfig, TransientOutputResult, TransientOutputState,
    cursor::{CursorImage, FrameCursor},
    frame_data::{DmaFrame, DmaPlane, FrameData},
    globals::AvailableProtocols as WaylandProtocols,
    screencopy::RawFrame,
};

/// The portal backend service.
///
/// Holds the backend trait objects for each feature domain and wires them
/// to the D-Bus interfaces. Created via [`PortalBackend::new()`] with
/// pre-constructed backends from factory functions.
pub struct PortalBackend {
    /// Session manager.
    session_manager: Arc<Mutex<SessionManager>>,
    /// Input backend (always required for RemoteDesktop).
    input_backend: Arc<Mutex<Box<dyn InputBackend>>>,
    /// Capture backend for ScreenCast.
    capture_backend: Arc<Mutex<Box<dyn CaptureBackend>>>,
    /// Clipboard backend (optional — not all compositors support data control).
    clipboard_backend: Option<Arc<Mutex<Box<dyn ClipboardBackend>>>>,
    /// PipeWire manager for screen capture streams.
    pipewire_manager: Arc<pipewire::PipeWireManager>,
    /// Available Wayland protocols (used for capability reporting).
    available_protocols: wayland::globals::AvailableProtocols,
    /// Capture command sender for one-shot screenshots.
    capture_tx: mpsc::Sender<wayland::CaptureCommand>,
    /// Shared Wayland state for monitoring output changes.
    shared_wayland_state: Option<Arc<std::sync::Mutex<wayland::SharedWaylandState>>>,
    /// InputCapture barrier-surface command sender. `None` in
    /// configurations that don't wire it up (`Enable` negotiates
    /// capabilities but creates no barrier surfaces).
    input_capture_tx: Option<mpsc::Sender<wayland::InputCaptureCommand>>,
    /// InputCapture activation-lifecycle event receiver (barrier lock/
    /// unlock, relative motion), consumed once by `run()`. `None` in
    /// configurations that don't wire it up (locks never report
    /// activation/motion/deactivation).
    input_capture_activation_rx:
        Option<tokio::sync::mpsc::UnboundedReceiver<wayland::InputCaptureActivationEvent>>,
    /// Health event sender (cloned to subsystems).
    health_tx: health::HealthSender,
    /// Health event receiver (consumed by the portal backend's consumer).
    health_rx: Option<health::HealthReceiver>,
}

impl PortalBackend {
    /// Create a new portal backend with boxed backends from factory functions.
    pub fn new(
        input_backend: Box<dyn InputBackend>,
        capture_backend: Box<dyn CaptureBackend>,
        clipboard_backend: Option<Box<dyn ClipboardBackend>>,
        pipewire_manager: Arc<pipewire::PipeWireManager>,
        available_protocols: wayland::globals::AvailableProtocols,
        capture_tx: mpsc::Sender<wayland::CaptureCommand>,
    ) -> Self {
        let (health_tx, health_rx) = health::health_channel();
        Self {
            session_manager: Arc::new(Mutex::new(SessionManager::new())),
            input_backend: Arc::new(Mutex::new(input_backend)),
            capture_backend: Arc::new(Mutex::new(capture_backend)),
            clipboard_backend: clipboard_backend.map(|cb| Arc::new(Mutex::new(cb))),
            pipewire_manager,
            available_protocols,
            capture_tx,
            shared_wayland_state: None,
            input_capture_tx: None,
            input_capture_activation_rx: None,
            health_tx,
            health_rx: Some(health_rx),
        }
    }

    /// Get a clone of the health event sender for passing to subsystems.
    pub fn health_sender(&self) -> health::HealthSender {
        self.health_tx.clone()
    }

    /// Take the health event receiver (can only be called once).
    ///
    /// The consumer (e.g., lamco-rdp-server) calls this to receive health
    /// events from all portal subsystems.
    pub fn take_health_receiver(&mut self) -> Option<health::HealthReceiver> {
        self.health_rx.take()
    }

    /// Set the shared Wayland state for output hotplug monitoring.
    pub fn set_shared_wayland_state(
        &mut self,
        state: Arc<std::sync::Mutex<wayland::SharedWaylandState>>,
    ) {
        self.shared_wayland_state = Some(state);
    }

    /// Set the InputCapture barrier-surface command channel.
    ///
    /// The sender must come from [`wayland::WaylandConnection::create_input_capture_channel`],
    /// called before `spawn_event_loop*` -- the receiver is wired up at
    /// spawn time.
    pub fn set_input_capture_channel(&mut self, tx: mpsc::Sender<wayland::InputCaptureCommand>) {
        self.input_capture_tx = Some(tx);
    }

    /// Set the InputCapture activation-lifecycle event receiver.
    ///
    /// The sender must come from
    /// [`wayland::WaylandConnection::set_input_capture_activation_sender`],
    /// called before `spawn_event_loop*`.
    pub fn set_input_capture_activation_receiver(
        &mut self,
        rx: tokio::sync::mpsc::UnboundedReceiver<wayland::InputCaptureActivationEvent>,
    ) {
        self.input_capture_activation_rx = Some(rx);
    }

    /// Get a reference to the session manager.
    pub fn session_manager(&self) -> Arc<Mutex<SessionManager>> {
        Arc::clone(&self.session_manager)
    }

    /// Get a reference to the PipeWire manager.
    pub fn pipewire_manager(&self) -> Arc<pipewire::PipeWireManager> {
        Arc::clone(&self.pipewire_manager)
    }

    /// Run the D-Bus service.
    ///
    /// Registers the portal interfaces, sets up client disconnect monitoring,
    /// clipboard signal bridging, and runs until the service is stopped.
    #[expect(
        clippy::too_many_lines,
        reason = "linear interface-registration + task-spawning sequence; splitting it up would \
                  scatter one coherent startup sequence across several arbitrarily-named helpers"
    )]
    pub async fn run(&mut self) -> anyhow::Result<()> {
        use dbus::{
            ClipboardInterface, ClipboardSignal, InputCaptureInterface, RemoteDesktopInterface,
            ScreenCastInterface, ScreenshotInterface, SettingsInterface,
        };

        // Create clipboard interface with shared pending_writes
        let clipboard_iface = ClipboardInterface::new(
            Arc::clone(&self.session_manager),
            self.clipboard_backend.clone(),
        );
        let pending_writes = clipboard_iface.pending_writes();

        let connection = zbus::connection::Builder::session()
            .name("org.freedesktop.impl.portal.desktop.generic")
            .serve_at(
                "/org/freedesktop/portal/desktop",
                RemoteDesktopInterface::new(
                    Arc::clone(&self.session_manager),
                    Arc::clone(&self.input_backend),
                    Arc::clone(&self.capture_backend),
                    Arc::clone(&self.pipewire_manager),
                    self.available_protocols.clone(),
                ),
            )
            .serve_at(
                "/org/freedesktop/portal/desktop",
                ScreenCastInterface::new(
                    Arc::clone(&self.session_manager),
                    Arc::clone(&self.capture_backend),
                    Arc::clone(&self.pipewire_manager),
                    Arc::clone(&self.input_backend),
                ),
            )
            .serve_at("/org/freedesktop/portal/desktop", clipboard_iface)
            .serve_at(
                "/org/freedesktop/portal/desktop",
                ScreenshotInterface::new(
                    Arc::clone(&self.capture_backend),
                    self.capture_tx.clone(),
                ),
            )
            .serve_at("/org/freedesktop/portal/desktop", SettingsInterface::new())
            .serve_at(
                "/org/freedesktop/portal/desktop",
                InputCaptureInterface::new(
                    Arc::clone(&self.session_manager),
                    Arc::clone(&self.input_backend),
                    Arc::clone(&self.capture_backend),
                    Arc::clone(&self.pipewire_manager),
                    self.available_protocols.clone(),
                    self.shared_wayland_state.clone(),
                    self.input_capture_tx.clone(),
                ),
            )
            .build()
            .await?;

        tracing::info!(
            "Portal backend started on {}",
            connection.unique_name().map_or("unknown", |n| n.as_str())
        );

        // Set up clipboard signal bridge: Wayland on_selection_changed → D-Bus SelectionOwnerChanged
        if let Some(ref clipboard_backend) = self.clipboard_backend {
            let (signal_tx, signal_rx) = tokio::sync::mpsc::unbounded_channel::<ClipboardSignal>();
            let session_manager = Arc::clone(&self.session_manager);
            let dbus_conn = connection.clone();

            // Register the on_selection_changed callback to send signals via channel
            {
                let mut backend = clipboard_backend.lock().await;
                backend.on_selection_changed(Box::new(move |mime_types| {
                    let _ = signal_tx.send(ClipboardSignal::SelectionOwnerChanged { mime_types });
                }));
            }

            // Spawn task to receive clipboard signals and emit D-Bus signals
            let pending_writes_clone = pending_writes;
            tokio::spawn(async move {
                Self::clipboard_signal_bridge(
                    dbus_conn,
                    session_manager,
                    signal_rx,
                    pending_writes_clone,
                )
                .await;
            });
        }

        // Nothing else reads an EIS client's socket, its handshake included.
        tokio::spawn(Self::serve_eis_clients(Arc::clone(&self.input_backend)));

        // Every path that ends a session releases its resources here.
        let resources = dbus::SessionResources::new(
            Arc::clone(&self.input_backend),
            Arc::clone(&self.capture_backend),
            Arc::clone(&self.pipewire_manager),
            self.input_capture_tx.clone(),
        );

        // Spawn client disconnect monitor
        let session_manager = Arc::clone(&self.session_manager);
        let disconnect_resources = resources.clone();
        let dbus_conn = connection.clone();
        tokio::spawn(async move {
            Self::monitor_client_disconnects(dbus_conn, session_manager, disconnect_resources)
                .await;
        });

        // Spawn InputCapture activation bridge: Wayland barrier lock/unlock/
        // motion → D-Bus Activated/Deactivated signals + EIS delivery
        if let Some(activation_rx) = self.input_capture_activation_rx.take() {
            let session_manager = Arc::clone(&self.session_manager);
            let input_backend = Arc::clone(&self.input_backend);
            let dbus_conn = connection.clone();
            tokio::spawn(async move {
                Self::input_capture_activation_bridge(
                    dbus_conn,
                    session_manager,
                    input_backend,
                    activation_rx,
                )
                .await;
            });
        }

        // Spawn periodic session cleanup task
        let session_manager = Arc::clone(&self.session_manager);
        let dbus_conn = connection.clone();
        tokio::spawn(async move {
            Self::periodic_session_cleanup(dbus_conn, session_manager, resources).await;
        });

        // Spawn settings monitoring task (re-reads env vars periodically,
        // emits SettingChanged signals when values change)
        let settings_conn = connection.clone();
        tokio::spawn(async move {
            Self::monitor_settings_changes(settings_conn).await;
        });

        // Spawn output hotplug monitor (propagates wl_output changes to capture
        // backends and emits InputCapture.ZonesChanged on zone-set changes)
        if let Some(shared_wayland) = &self.shared_wayland_state {
            let shared_wayland = Arc::clone(shared_wayland);
            let capture_backend = Arc::clone(&self.capture_backend);
            let session_manager = Arc::clone(&self.session_manager);
            let dbus_conn = connection.clone();
            tokio::spawn(async move {
                Self::monitor_output_changes(
                    shared_wayland,
                    capture_backend,
                    session_manager,
                    dbus_conn,
                )
                .await;
            });
        }

        // Wait forever (or until connection is dropped)
        std::future::pending::<()>().await;

        Ok(())
    }

    /// Monitor D-Bus client disconnects and clean up their sessions.
    async fn monitor_client_disconnects(
        connection: zbus::Connection,
        session_manager: Arc<Mutex<SessionManager>>,
        resources: dbus::SessionResources,
    ) {
        use futures::StreamExt;

        let dbus_proxy = match zbus::fdo::DBusProxy::new(&connection).await {
            Ok(proxy) => proxy,
            Err(e) => {
                tracing::error!(
                    "Failed to create D-Bus proxy for disconnect monitoring: {}",
                    e
                );
                return;
            }
        };

        let mut name_owner_changed = match dbus_proxy.receive_name_owner_changed().await {
            Ok(stream) => stream,
            Err(e) => {
                tracing::error!("Failed to subscribe to NameOwnerChanged: {}", e);
                return;
            }
        };

        tracing::info!("Client disconnect monitor started");

        while let Some(signal) = name_owner_changed.next().await {
            if let Ok(args) = signal.args() {
                // A client disconnected when new_owner is empty
                if args.new_owner.as_ref().map(zbus::names::UniqueName::as_str) == Some("") {
                    let disconnected_name = args.name.as_str();
                    tracing::debug!(
                        name = %disconnected_name,
                        "D-Bus client disconnected"
                    );

                    let mut manager = session_manager.lock().await;
                    let closed_sessions = manager.close_sender_sessions(disconnected_name);
                    drop(manager);

                    // Release the sessions' resources and remove their D-Bus
                    // objects. `Session.Close()` removes its own object, but an
                    // ungraceful disconnect never calls it, and a stale object
                    // would stay addressable by path after its owner is gone.
                    // The owner is gone, so there is nobody to send `Closed` to.
                    for session in &closed_sessions {
                        dbus::end_session(connection.object_server(), &resources, session, false)
                            .await;
                    }
                }
            }
        }
    }

    /// Bridge clipboard signals from Wayland to D-Bus.
    ///
    /// Receives `ClipboardSignal` messages from the Wayland event loop
    /// (via the `on_selection_changed` callback) and emits corresponding
    /// D-Bus signals on all clipboard-enabled sessions.
    async fn clipboard_signal_bridge(
        connection: zbus::Connection,
        session_manager: Arc<Mutex<SessionManager>>,
        mut signal_rx: tokio::sync::mpsc::UnboundedReceiver<dbus::ClipboardSignal>,
        pending_writes: dbus::PendingWrites,
    ) {
        use dbus::ClipboardSignal;
        use zbus::{OwnedVariant, Variant};

        tracing::info!("Clipboard signal bridge started");

        while let Some(signal) = signal_rx.recv().await {
            match signal {
                ClipboardSignal::SelectionOwnerChanged { mime_types } => {
                    let manager = session_manager.lock().await;
                    let handles = manager.clipboard_session_handles();
                    drop(manager);

                    if handles.is_empty() {
                        continue;
                    }

                    // Build the options map with mime_types and session_is_owner=false
                    // (the compositor owns the selection, not our portal client)
                    let mut options: HashMap<String, OwnedVariant> = HashMap::new();

                    // Convert mime_types to OwnedVariant (array of strings)
                    let mime_array: Vec<Variant<'_>> = mime_types
                        .iter()
                        .map(|s| Variant::from(s.as_str()))
                        .collect();
                    if let Ok(val) = OwnedVariant::try_from(Variant::Array(mime_array.into())) {
                        options.insert("mime_types".to_string(), val);
                    }

                    options.insert("session_is_owner".to_string(), OwnedVariant::from(false));

                    // Emit signal on each clipboard-enabled session
                    let iface_ref = connection
                        .object_server()
                        .interface::<_, dbus::ClipboardInterface>("/org/freedesktop/portal/desktop")
                        .await;

                    if let Ok(iface) = iface_ref {
                        let ctx = iface.signal_emitter();
                        for handle in &handles {
                            if let Err(e) = dbus::ClipboardInterface::emit_selection_owner_changed(
                                ctx,
                                handle.clone(),
                                options.clone(),
                            )
                            .await
                            {
                                tracing::warn!(
                                    session = %handle,
                                    error = %e,
                                    "Failed to emit SelectionOwnerChanged signal"
                                );
                            }
                        }
                    }

                    tracing::debug!(
                        session_count = handles.len(),
                        mime_types = ?mime_types,
                        "Emitted SelectionOwnerChanged to clipboard sessions"
                    );
                }
                ClipboardSignal::SelectionTransfer { mime_type, serial } => {
                    // Ask only the session that set the selection; any other
                    // session could answer with data of its own.
                    let manager = session_manager.lock().await;
                    let owner = dbus::issue_selection_transfer(
                        &manager,
                        &pending_writes,
                        &mime_type,
                        serial,
                    );
                    drop(manager);

                    let Some(owner) = owner else {
                        tracing::warn!(
                            serial,
                            mime_type = %mime_type,
                            "Selection transfer requested but no session owns the selection"
                        );
                        continue;
                    };

                    let iface_ref = connection
                        .object_server()
                        .interface::<_, dbus::ClipboardInterface>("/org/freedesktop/portal/desktop")
                        .await;

                    if let Ok(iface) = iface_ref
                        && let Err(e) = dbus::ClipboardInterface::emit_selection_transfer(
                            iface.signal_emitter(),
                            owner.clone(),
                            &mime_type,
                            serial,
                        )
                        .await
                    {
                        tracing::warn!(
                            session = %owner,
                            error = %e,
                            "Failed to emit SelectionTransfer signal"
                        );
                    }

                    tracing::debug!(
                        serial = serial,
                        mime_type = %mime_type,
                        session = %owner,
                        "Emitted SelectionTransfer to the selection owner"
                    );
                }
            }
        }

        tracing::warn!("Clipboard signal bridge stopped");
    }

    /// Monitor Wayland output changes and propagate to capture backends.
    ///
    /// Periodically checks the shared Wayland state for output changes,
    /// updates the capture backend's source list when outputs are added or
    /// removed, and emits `InputCapture.ZonesChanged` to every InputCapture
    /// session when the zone set changes.
    async fn monitor_output_changes(
        shared_wayland: Arc<std::sync::Mutex<wayland::SharedWaylandState>>,
        capture_backend: Arc<Mutex<Box<dyn CaptureBackend>>>,
        session_manager: Arc<Mutex<SessionManager>>,
        connection: zbus::Connection,
    ) {
        use std::time::Duration;
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        let mut last_source_count = 0u32;
        let mut last_zone_set: Option<u32> = None;

        loop {
            interval.tick().await;

            let (current_sources, current_zone_set) = {
                let Ok(state) = shared_wayland.lock() else {
                    continue;
                };
                (state.sources.clone(), state.zone_set)
            };

            let count = current_sources.len() as u32;
            if count != last_source_count {
                tracing::info!(
                    old_count = last_source_count,
                    new_count = count,
                    "Output count changed, updating capture backend sources"
                );
                let mut backend = capture_backend.lock().await;
                backend.update_sources(current_sources);
                last_source_count = count;
            }

            if last_zone_set != Some(current_zone_set) {
                last_zone_set = Some(current_zone_set);

                let manager = session_manager.lock().await;
                let handles = manager.input_capture_session_handles();
                drop(manager);

                if !handles.is_empty() {
                    let iface_ref = connection
                        .object_server()
                        .interface::<_, dbus::InputCaptureInterface>(
                            "/org/freedesktop/portal/desktop",
                        )
                        .await;

                    if let Ok(iface) = iface_ref {
                        let ctx = iface.signal_emitter();
                        for handle in &handles {
                            if let Err(e) = dbus::emit_zones_changed(ctx, handle.clone()).await {
                                tracing::warn!(
                                    session = %handle,
                                    error = %e,
                                    "Failed to emit ZonesChanged signal"
                                );
                            }
                        }
                        tracing::debug!(
                            zone_set = current_zone_set,
                            session_count = handles.len(),
                            "Emitted ZonesChanged"
                        );
                    }
                }
            }
        }
    }

    /// Reads and forwards what EIS clients have sent. Polled, since the backend
    /// trait exposes no descriptor to wait on: often while a client is connected,
    /// seldom otherwise.
    async fn serve_eis_clients(input_backend: Arc<Mutex<Box<dyn InputBackend>>>) {
        const CONNECTED: std::time::Duration = std::time::Duration::from_millis(4);
        const IDLE: std::time::Duration = std::time::Duration::from_millis(50);
        loop {
            let wait = {
                let mut backend = input_backend.lock().await;
                if backend.context_count() == 0 {
                    IDLE
                } else {
                    if let Err(e) = backend.process_events() {
                        tracing::warn!("Failed to process input events: {e}");
                    }
                    CONNECTED
                }
            };
            tokio::time::sleep(wait).await;
        }
    }

    /// Bridge InputCapture activation-lifecycle events from Wayland to D-Bus/EIS.
    ///
    /// Receives `InputCaptureActivationEvent` messages from the Wayland
    /// event loop (via barrier lock/unlock and relative-motion `Dispatch`
    /// handlers) and drives the corresponding `Activated`/`Deactivated`
    /// D-Bus signals plus EIS receiver-context delivery to the connected
    /// client, structured like [`Self::clipboard_signal_bridge`].
    async fn input_capture_activation_bridge(
        connection: zbus::Connection,
        session_manager: Arc<Mutex<SessionManager>>,
        input_backend: Arc<Mutex<Box<dyn InputBackend>>>,
        mut activation_rx: tokio::sync::mpsc::UnboundedReceiver<
            wayland::InputCaptureActivationEvent,
        >,
    ) {
        tracing::info!("InputCapture activation bridge started");

        while let Some(event) = activation_rx.recv().await {
            Self::dispatch_input_capture_activation_event(
                &connection,
                &session_manager,
                &input_backend,
                event,
            )
            .await;
        }
    }

    /// Handle one activation-lifecycle event from the Wayland thread's
    /// barrier lock/relative-motion/text-input handling. Split out of
    /// [`Self::input_capture_activation_bridge`]'s loop so each stays under
    /// the line-count lint on its own.
    async fn dispatch_input_capture_activation_event(
        connection: &zbus::Connection,
        session_manager: &Arc<Mutex<SessionManager>>,
        input_backend: &Arc<Mutex<Box<dyn InputBackend>>>,
        event: wayland::InputCaptureActivationEvent,
    ) {
        use wayland::InputCaptureActivationEvent;

        match event {
            InputCaptureActivationEvent::Activated {
                session_id,
                barrier_id,
                cursor_position,
            } => {
                Self::handle_input_capture_activated(
                    connection,
                    session_manager,
                    input_backend,
                    session_id,
                    barrier_id,
                    cursor_position,
                )
                .await;
            }
            InputCaptureActivationEvent::Motion {
                session_id,
                dx,
                dy,
                time_usec,
            } => {
                let mut backend = input_backend.lock().await;
                let result =
                    backend.forward_captured_pointer_motion(&session_id, dx, dy, time_usec);
                Self::log_forward_error(&session_id, "pointer motion", result);
            }
            InputCaptureActivationEvent::Key {
                session_id,
                keycode,
                pressed,
                time_usec,
            } => {
                let mut backend = input_backend.lock().await;
                let result = backend.forward_captured_key(&session_id, keycode, pressed, time_usec);
                Self::log_forward_error(&session_id, "key event", result);
            }
            InputCaptureActivationEvent::Modifiers {
                session_id,
                depressed,
                latched,
                locked,
                group,
            } => {
                let mut backend = input_backend.lock().await;
                let result = backend.forward_captured_modifiers(
                    &session_id,
                    depressed,
                    latched,
                    locked,
                    group,
                );
                Self::log_forward_error(&session_id, "modifiers", result);
            }
            InputCaptureActivationEvent::Deactivated {
                session_id,
                barrier_id,
                cursor_position,
            } => {
                Self::handle_input_capture_deactivated(
                    connection,
                    session_manager,
                    input_backend,
                    session_id,
                    barrier_id,
                    cursor_position,
                )
                .await;
            }
            InputCaptureActivationEvent::Text { session_id, text } => {
                let mut backend = input_backend.lock().await;
                let result = backend.forward_captured_text(&session_id, &text);
                Self::log_forward_error(&session_id, "composed text", result);
            }
        }
    }

    /// Log a warning if forwarding a captured InputCapture event failed.
    /// Shared by every simple forward-and-log arm in
    /// [`Self::dispatch_input_capture_activation_event`] to keep that
    /// function's line count down.
    fn log_forward_error(session_id: &str, what: &str, result: Result<()>) {
        if let Err(e) = result {
            tracing::warn!(
                session_id = %session_id,
                error = %e,
                what,
                "Failed to forward captured input event"
            );
        }
    }

    /// Handle an `Activated` event: begin the session's activation, tell
    /// the EIS backend to start emulating, and emit the D-Bus signal.
    ///
    /// A barrier firing on a session with no live EIS receiver (the app
    /// never called `ConnectToEIS`, or the backend can't do capture) is a
    /// soft failure -- rolls the activation back and never claims capture
    /// started.
    async fn handle_input_capture_activated(
        connection: &zbus::Connection,
        session_manager: &Arc<Mutex<SessionManager>>,
        input_backend: &Arc<Mutex<Box<dyn InputBackend>>>,
        session_id: String,
        barrier_id: u32,
        cursor_position: Option<(f64, f64)>,
    ) {
        let Ok(handle) = zbus::ObjectPath::try_from(session_id.as_str()) else {
            tracing::warn!(
                session_id = %session_id,
                "InputCapture activation for an invalid session handle"
            );
            return;
        };

        let mut manager = session_manager.lock().await;
        let Some(session) = manager.get_session_mut(&handle) else {
            drop(manager);
            tracing::warn!(
                session_id = %session_id,
                "InputCapture activation for an unknown session"
            );
            return;
        };
        let activation_id = session.begin_input_capture_activation();
        drop(manager);

        let mut backend = input_backend.lock().await;
        let start_result = backend.start_input_capture(&session_id);
        drop(backend);

        if let Err(e) = start_result {
            tracing::warn!(
                session_id = %session_id,
                barrier_id,
                error = %e,
                "Failed to start EIS input capture -- rolling back activation"
            );
            let mut manager = session_manager.lock().await;
            if let Some(session) = manager.get_session_mut(&handle) {
                let _ = session.end_input_capture_activation();
            }
            return;
        }

        let iface_ref = connection
            .object_server()
            .interface::<_, dbus::InputCaptureInterface>("/org/freedesktop/portal/desktop")
            .await;
        if let Ok(iface) = iface_ref {
            let ctx = iface.signal_emitter();
            if let Err(e) = dbus::InputCaptureInterface::emit_activated(
                ctx,
                handle,
                dbus::activated_options(activation_id, barrier_id, cursor_position),
            )
            .await
            {
                tracing::warn!(session_id = %session_id, error = %e, "Failed to emit Activated signal");
            }
        }
        tracing::info!(
            session_id = %session_id,
            barrier_id,
            activation_id,
            "InputCapture activated"
        );
    }

    /// Handle a `Deactivated` event: end the session's activation (if one
    /// is still open -- `None` means `Disable()`/`Release()` already ended
    /// it synchronously, so this skips emitting a duplicate signal), tell
    /// the EIS backend to stop emulating, and emit the D-Bus signal.
    async fn handle_input_capture_deactivated(
        connection: &zbus::Connection,
        session_manager: &Arc<Mutex<SessionManager>>,
        input_backend: &Arc<Mutex<Box<dyn InputBackend>>>,
        session_id: String,
        barrier_id: u32,
        cursor_position: Option<(f64, f64)>,
    ) {
        let Ok(handle) = zbus::ObjectPath::try_from(session_id.as_str()) else {
            tracing::warn!(
                session_id = %session_id,
                "InputCapture deactivation for an invalid session handle"
            );
            return;
        };

        let mut manager = session_manager.lock().await;
        let Some(session) = manager.get_session_mut(&handle) else {
            drop(manager);
            return;
        };
        let activation_id = session.end_input_capture_activation();
        drop(manager);

        let Some(activation_id) = activation_id else {
            return;
        };

        let mut backend = input_backend.lock().await;
        if let Err(e) = backend.stop_input_capture(&session_id) {
            tracing::warn!(session_id = %session_id, error = %e, "Failed to stop EIS input capture");
        }
        drop(backend);

        let iface_ref = connection
            .object_server()
            .interface::<_, dbus::InputCaptureInterface>("/org/freedesktop/portal/desktop")
            .await;
        if let Ok(iface) = iface_ref {
            let ctx = iface.signal_emitter();
            if let Err(e) = dbus::InputCaptureInterface::emit_deactivated(
                ctx,
                handle,
                dbus::deactivated_options(activation_id, cursor_position),
            )
            .await
            {
                tracing::warn!(session_id = %session_id, error = %e, "Failed to emit Deactivated signal");
            }
        }
        tracing::info!(
            session_id = %session_id,
            barrier_id,
            activation_id,
            "InputCapture deactivated"
        );
    }

    /// Monitor settings for runtime changes and emit SettingChanged signals.
    ///
    /// Re-reads environment variables every 10 seconds and emits D-Bus
    /// signals for any settings that have changed. This allows external
    /// tools to update appearance settings by modifying env vars and
    /// signaling the portal process.
    async fn monitor_settings_changes(connection: zbus::Connection) {
        use std::time::Duration;
        let mut interval = tokio::time::interval(Duration::from_secs(10));

        // Skip the first immediate tick (settings were just initialized)
        interval.tick().await;

        loop {
            interval.tick().await;

            let iface_ref = connection
                .object_server()
                .interface::<_, dbus::SettingsInterface>("/org/freedesktop/portal/desktop")
                .await;

            let Ok(iface) = iface_ref else {
                continue;
            };

            // Refresh settings and collect changes
            let changes = {
                let mut iface_mut = iface.get_mut().await;
                iface_mut.refresh_from_env()
            };

            // Emit signals for each changed setting
            if !changes.is_empty() {
                let ctx = iface.signal_emitter();
                for (namespace, key, value) in &changes {
                    tracing::info!(
                        namespace = %namespace,
                        key = %key,
                        "Setting changed, emitting SettingChanged signal"
                    );
                    if let Err(e) =
                        dbus::SettingsInterface::setting_changed(ctx, namespace, key, value.clone())
                            .await
                    {
                        tracing::warn!(
                            error = %e,
                            "Failed to emit SettingChanged signal"
                        );
                    }
                }
            }
        }
    }

    /// Periodically end sessions that were created but never started.
    ///
    /// Each one gets the same teardown as `Session.Close`. Started sessions
    /// are never expired: they end on `Session.Close` or when their owner
    /// leaves the bus.
    async fn periodic_session_cleanup(
        connection: zbus::Connection,
        session_manager: Arc<Mutex<SessionManager>>,
        resources: dbus::SessionResources,
    ) {
        use std::time::Duration;
        let mut interval = tokio::time::interval(Duration::from_secs(60));

        loop {
            interval.tick().await;

            let count = dbus::expire_stale_sessions(
                connection.object_server(),
                &session_manager,
                &resources,
                Duration::from_secs(300),
            )
            .await;

            if count > 0 {
                tracing::info!(count, "Cleaned up stale sessions");
            }
        }
    }
}
