//! `RemoteDesktop` D-Bus interface implementation.
//!
//! Implements `org.freedesktop.impl.portal.RemoteDesktop` version 2.
//!
//! # Input Protocol Support
//!
//! This interface supports two input injection protocols:
//!
//! - **EIS (Emulated Input Server)**: Clients receive a socket fd from `ConnectToEIS`
//!   and send input events directly over the socket.
//!
//! - **wlr Virtual Input**: Clients use the `Notify*` D-Bus methods to inject events,
//!   which are sent through wlr virtual pointer/keyboard protocols.
//!
//! The protocol is selected at startup based on compositor capabilities. Use
//! [`InputBackendConfig::from_env`] to configure protocol preferences.

use std::{collections::HashMap, sync::Arc};

use tokio::sync::{Mutex, watch};
use zbus::{Fd, ObjectPath, OwnedVariant, Variant, interface};

use super::{Response, empty_results, get_option_bool, get_option_u32};
use crate::{
    error::PortalError,
    pipewire::PipeWireManager,
    services::{
        capture::CaptureBackend,
        input::{EVDEV_KEY_CNT, InputBackend, InputProtocol},
    },
    session::{PersistMode, SessionManager, SourceOffer},
    types::{
        ButtonState, DeviceTypes, InputEvent, KeyState, KeyboardEvent, PointerEvent, ScrollAxis,
        StreamInfo, TouchEvent,
    },
    wayland::AvailableProtocols,
};

/// The device type a `Notify*` method injects for.
#[derive(Debug, Clone, Copy)]
enum InputDevice {
    Pointer,
    Keyboard,
    Touchscreen,
}

impl InputDevice {
    fn enabled_in(self, devices: DeviceTypes) -> bool {
        match self {
            Self::Pointer => devices.pointer,
            Self::Keyboard => devices.keyboard,
            Self::Touchscreen => devices.touchscreen,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Pointer => "Pointer",
            Self::Keyboard => "Keyboard",
            Self::Touchscreen => "Touchscreen",
        }
    }
}

/// `RemoteDesktop` portal interface implementation.
pub struct RemoteDesktopInterface {
    /// Session manager.
    session_manager: Arc<Mutex<SessionManager>>,
    /// Input backend for protocol-aware input injection.
    input_backend: Arc<Mutex<Box<dyn InputBackend>>>,
    /// Capture backend for combined `RemoteDesktop`+`ScreenCast` sessions.
    /// Used in `Start()` to create capture streams when sources are selected.
    capture_backend: Arc<Mutex<Box<dyn CaptureBackend>>>,
    /// `PipeWire` manager for stream lifecycle.
    /// Used via `capture_backend` for creating/destroying `PipeWire` streams.
    pipewire_manager: Arc<PipeWireManager>,
    /// Available protocols for capability queries.
    available_protocols: AvailableProtocols,
    /// Whose Access dialog asks before a session starts.
    access_service: super::consent::AccessService,
}

impl RemoteDesktopInterface {
    /// Create a new `RemoteDesktop` interface.
    ///
    /// Reads `XDP_GENERIC_ACCESS_SERVICE` from the environment.
    pub fn new(
        session_manager: Arc<Mutex<SessionManager>>,
        input_backend: Arc<Mutex<Box<dyn InputBackend>>>,
        capture_backend: Arc<Mutex<Box<dyn CaptureBackend>>>,
        pipewire_manager: Arc<PipeWireManager>,
        available_protocols: AvailableProtocols,
    ) -> Self {
        Self {
            session_manager,
            input_backend,
            capture_backend,
            pipewire_manager,
            available_protocols,
            access_service: super::consent::AccessService::from_env(),
        }
    }

    /// Replace the Access service read at construction.
    #[cfg(test)]
    pub(crate) fn set_access_service(&mut self, service: super::consent::AccessService) {
        self.access_service = service;
    }

    /// The backends this interface's sessions hold resources in.
    fn session_resources(&self) -> super::SessionResources {
        super::SessionResources::new(
            Arc::clone(&self.input_backend),
            Arc::clone(&self.capture_backend),
            Arc::clone(&self.pipewire_manager),
            None,
        )
    }

    /// Extract `persist_mode` from options.
    fn get_persist_mode(options: &HashMap<String, OwnedVariant>) -> PersistMode {
        get_option_u32(options, "persist_mode").map_or(PersistMode::None, PersistMode::from_dbus)
    }

    /// Extract device types from options.
    fn get_device_types(options: &HashMap<String, OwnedVariant>) -> DeviceTypes {
        get_option_u32(options, "types").map_or_else(DeviceTypes::all, DeviceTypes::from_bits)
    }

    /// Authorize a `Notify*` call and return the id the input backend knows
    /// the session by.
    ///
    /// Refuses a caller other than the peer that created the session, a
    /// session that hasn't been started (input before `Start` would skip the
    /// consent the frontend asks for there), a device type the session
    /// didn't select, and a `stream` that isn't one of the session's own.
    async fn authorize_input(
        &self,
        session_handle: &ObjectPath<'_>,
        header: &zbus::message::Header<'_>,
        device: InputDevice,
        stream: Option<u32>,
    ) -> zbus::fdo::Result<String> {
        let sender = super::caller(header)?;
        let manager = self.session_manager.lock().await;
        let session = manager.session_for_caller(session_handle, &sender)?;

        if !session.is_started() {
            return Err(PortalError::InvalidState {
                expected: "Started".to_string(),
                actual: session.state.to_string(),
            }
            .into());
        }
        if !device.enabled_in(session.device_types) {
            return Err(
                PortalError::PermissionDenied(format!("{} not enabled", device.name())).into(),
            );
        }
        if let Some(stream) = stream
            && !session.streams.iter().any(|s| s.node_id == stream)
        {
            return Err(PortalError::InvalidArgument(format!(
                "Stream {stream} does not belong to session {session_handle}"
            ))
            .into());
        }

        Ok(session_handle.to_string())
    }

    /// Tells the input backend what a started session shares, and makes its devices.
    async fn prepare_input(&self, session_id: &str, streams: &[StreamInfo], devices: DeviceTypes) {
        let mut backend = self.input_backend.lock().await;

        // Stream-to-output mappings, for multi-monitor absolute positioning.
        if !streams.is_empty() {
            let mappings: Vec<crate::types::StreamOutputMapping> = streams
                .iter()
                .map(|s| crate::types::StreamOutputMapping {
                    stream_node_id: s.node_id,
                    x: s.position.0,
                    y: s.position.1,
                    width: s.size.0,
                    height: s.size.1,
                    mapping_id: s.mapping_id.clone(),
                    scale: s.scale,
                })
                .collect();
            backend.set_stream_mappings(mappings);
        }

        // After the mappings, so a client's EIS regions and `Notify*` positions agree.
        if devices.to_bits() != 0
            && let Err(e) = backend.open_notify_context(session_id, devices)
        {
            tracing::warn!(session_id, "No input devices for Notify*: {e}");
        }
    }

    /// A session stream's logical position and size.
    async fn stream_geometry(
        &self,
        session_handle: &ObjectPath<'_>,
        stream: u32,
    ) -> zbus::fdo::Result<((i32, i32), (u32, u32))> {
        let manager = self.session_manager.lock().await;
        manager
            .get_session(session_handle)
            .and_then(|session| session.streams.iter().find(|s| s.node_id == stream))
            .map(|s| (s.position, s.size))
            .ok_or_else(|| PortalError::SessionNotFound(session_handle.to_string()).into())
    }

    /// Build stream results for D-Bus response (combined `RemoteDesktop`+`ScreenCast`).
    ///
    /// Same format as `ScreenCast.Start` response: `streams` key with
    /// `a(ua{sv})` -- array of (`node_id`, properties) tuples.
    #[expect(
        clippy::expect_used,
        reason = "Variant-to-OwnedVariant conversion is infallible for tuple/array types"
    )]
    fn build_stream_results(streams: &[StreamInfo]) -> HashMap<String, OwnedVariant> {
        let stream_data: Vec<(u32, HashMap<String, OwnedVariant>)> = streams
            .iter()
            .map(|s| {
                let mut props: HashMap<String, OwnedVariant> = HashMap::new();
                props.insert(
                    "position".to_string(),
                    OwnedVariant::try_from(Variant::from((s.position.0, s.position.1)))
                        .expect("tuple Variant converts to OwnedVariant"),
                );
                props.insert(
                    "size".to_string(),
                    OwnedVariant::try_from(Variant::from((s.size.0 as i32, s.size.1 as i32)))
                        .expect("tuple Variant converts to OwnedVariant"),
                );
                props.insert(
                    "source_type".to_string(),
                    OwnedVariant::from(s.source_type.to_bits()),
                );
                if let Some(ref mapping_id) = s.mapping_id
                    && let Ok(val) = OwnedVariant::try_from(Variant::from(mapping_id.as_str()))
                {
                    props.insert("mapping_id".to_string(), val);
                }
                (s.node_id, props)
            })
            .collect();

        let mut results = HashMap::new();
        results.insert(
            "streams".to_string(),
            OwnedVariant::try_from(Variant::from(stream_data))
                .expect("stream data Variant converts to OwnedVariant"),
        );
        results
    }

    /// Refuse a second Start, or one on a session that can't start, before
    /// creating anything: a refused Start must not leave a capture running.
    fn check_can_start(session: &crate::session::Session) -> zbus::fdo::Result<()> {
        if session.can_start() {
            return Ok(());
        }
        Err(PortalError::InvalidState {
            expected: "Init with devices or sources selected".to_string(),
            actual: session.state.to_string(),
        }
        .into())
    }

    /// What `Start` must ask the user to allow, for a session that can start.
    fn pending_consent(
        manager: &SessionManager,
        session_handle: &ObjectPath<'_>,
        app_id: &str,
        sender: &str,
    ) -> zbus::fdo::Result<(Option<SourceOffer>, DeviceTypes, watch::Receiver<()>)> {
        manager.validate_session(session_handle, app_id, sender)?;
        let session = manager
            .get_session(session_handle)
            .ok_or_else(|| PortalError::SessionNotFound(session_handle.to_string()))?;
        Self::check_can_start(session)?;
        let offer = if session.sources_selected {
            Some(manager.source_offer(session_handle).ok_or_else(|| {
                zbus::fdo::Error::Failed("Selected sources have no offer".to_string())
            })?)
        } else {
            None
        };
        let lifetime = manager.session_lifetime(session_handle)?;
        Ok((offer, session.device_types, lifetime))
    }

    /// `Start` results: the granted devices, streams and clipboard state.
    fn start_results(
        device_bits: u32,
        streams: &[StreamInfo],
        clipboard_enabled: bool,
    ) -> HashMap<String, OwnedVariant> {
        let mut results = if streams.is_empty() {
            HashMap::new()
        } else {
            Self::build_stream_results(streams)
        };
        results.insert("devices".to_string(), OwnedVariant::from(device_bits));
        if clipboard_enabled {
            results.insert("clipboard_enabled".to_string(), OwnedVariant::from(true));
        }
        results
    }
}

#[interface(
    name = "org.freedesktop.impl.portal.RemoteDesktop",
    introspection_docs = false
)]
impl RemoteDesktopInterface {
    /// Create a new `RemoteDesktop` session.
    ///
    /// # Errors
    ///
    /// Returns `zbus::fdo::Error` if the session could not be created or if the sender
    /// is missing from the D-Bus header.
    #[zbus(name = "CreateSession")]
    async fn create_session(
        &self,
        handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        app_id: &str,
        options: HashMap<String, OwnedVariant>,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<(u32, HashMap<String, OwnedVariant>)> {
        let sender = header
            .sender()
            .ok_or_else(|| zbus::fdo::Error::Failed("Missing sender".to_string()))?
            .to_string();

        tracing::debug!(
            handle = %handle,
            session_handle = %session_handle,
            app_id = %app_id,
            sender = %sender,
            "CreateSession called"
        );

        // Register Request object at handle path for cancellation support
        let request_iface =
            super::RequestInterface::new(Arc::clone(&self.session_manager), sender.clone());
        let request = super::RequestGuard::register(server, &handle, request_iface).await?;

        let persist_mode = Self::get_persist_mode(&options);

        let mut manager = self.session_manager.lock().await;

        let result = match manager.create_session(
            session_handle.to_owned(),
            sender,
            app_id.to_string(),
            persist_mode,
        ) {
            Ok(_session) => {
                // Register a Session D-Bus object at the session handle path
                let session_iface = super::SessionInterface::new(
                    Arc::clone(&self.session_manager),
                    session_handle.to_owned(),
                    self.session_resources(),
                );
                if let Err(e) = server.at(&session_handle, session_iface).await {
                    tracing::warn!(
                        session_handle = %session_handle,
                        error = %e,
                        "Failed to register Session D-Bus object"
                    );
                }

                let mut results = HashMap::new();
                results.insert(
                    "session_handle".to_string(),
                    OwnedVariant::from(session_handle.to_owned()),
                );
                Ok((Response::Success.to_u32(), results))
            }
            Err(e) => {
                tracing::error!(error = %e, "CreateSession failed");
                Ok((Response::Other.to_u32(), empty_results()))
            }
        };

        // Remove Request object after method completes
        request.finish().await;
        result
    }

    /// Select input devices for the session.
    ///
    /// # Errors
    ///
    /// Returns `zbus::fdo::Error` if the session is not found or the sender is invalid.
    #[zbus(name = "SelectDevices")]
    async fn select_devices(
        &self,
        handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        app_id: &str,
        options: HashMap<String, OwnedVariant>,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<(u32, HashMap<String, OwnedVariant>)> {
        let sender = header
            .sender()
            .ok_or_else(|| zbus::fdo::Error::Failed("Missing sender".to_string()))?
            .to_string();

        tracing::debug!(
            handle = %handle,
            session_handle = %session_handle,
            app_id = %app_id,
            "SelectDevices called"
        );

        // Register Request object at handle path for cancellation support
        let request_iface = super::RequestInterface::for_session(
            Arc::clone(&self.session_manager),
            session_handle.to_string(),
            sender.clone(),
            self.session_resources(),
        );
        let request = super::RequestGuard::register(server, &handle, request_iface).await?;

        let device_types = Self::get_device_types(&options);

        let mut manager = self.session_manager.lock().await;
        manager.validate_session(&session_handle, app_id, &sender)?;

        let session = manager
            .get_session_mut(&session_handle)
            .ok_or_else(|| PortalError::SessionNotFound(session_handle.to_string()))?;

        session.select_devices(device_types)?;

        // Remove Request object after method completes
        request.finish().await;

        Ok((Response::Success.to_u32(), empty_results()))
    }

    /// Start the `RemoteDesktop` session.
    ///
    /// # Errors
    ///
    /// Returns `zbus::fdo::Error` if the session cannot be started, sources cannot be
    /// captured, or the sender is invalid.
    #[zbus(name = "Start")]
    #[expect(
        clippy::too_many_arguments,
        reason = "D-Bus method signature; consent, capture and rollback form one transaction"
    )]
    async fn start(
        &self,
        handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        app_id: &str,
        parent_window: &str,
        options: HashMap<String, OwnedVariant>,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> zbus::fdo::Result<(u32, HashMap<String, OwnedVariant>)> {
        let _ = &options;
        let sender = header
            .sender()
            .ok_or_else(|| zbus::fdo::Error::Failed("Missing sender".to_string()))?
            .to_string();

        tracing::debug!(
            handle = %handle,
            session_handle = %session_handle,
            app_id = %app_id,
            "Start called"
        );

        // Register Request object at handle path for cancellation support
        let request_iface = super::RequestInterface::for_session(
            Arc::clone(&self.session_manager),
            session_handle.to_string(),
            sender.clone(),
            self.session_resources(),
        );
        let request = super::RequestGuard::register(server, &handle, request_iface).await?;

        // Ask the user before creating anything, without holding the session
        // manager: closing the session while the dialog is open dismisses it.
        let (offer, devices, lifetime) = {
            let manager = self.session_manager.lock().await;
            Self::pending_consent(&manager, &session_handle, app_id, &sender)?
        };
        let consent = super::consent::request_access(
            connection,
            &self.access_service,
            &handle,
            app_id,
            parent_window,
            offer.as_ref(),
            devices,
            lifetime,
        );
        let Some(granted) = consent.await? else {
            tracing::info!(session_id = %session_handle, "Remote desktop access was not allowed");
            request.finish().await;
            return Ok((Response::Cancelled.to_u32(), empty_results()));
        };

        let mut manager = self.session_manager.lock().await;
        manager.validate_session(&session_handle, app_id, &sender)?;
        let session = manager
            .get_session_mut(&session_handle)
            .ok_or_else(|| PortalError::SessionNotFound(session_handle.to_string()))?;
        // Another Start may have run, or other devices been selected, while
        // the dialog was open.
        Self::check_can_start(session)?;
        if session.device_types != devices {
            return Err(zbus::fdo::Error::Failed(
                "Devices changed while access was being asked for".to_string(),
            ));
        }
        if session.sources_selected {
            session.sources = granted;
        }

        let device_types = session.device_types;
        let device_bits = device_types.to_bits();
        let sources_selected = session.sources_selected;
        let clipboard_enabled = session.clipboard_enabled;
        let sources = session.sources.clone();
        let persist_mode = session.persist_mode;

        // If sources were selected (combined RemoteDesktop+ScreenCast session),
        // create capture streams before starting the session.
        let cursor_mode = offer.map(|offer| offer.cursor_mode).unwrap_or_default();
        let mut streams = if sources_selected && !sources.is_empty() {
            let mut backend = self.capture_backend.lock().await;
            backend
                .create_capture_session(&sources, cursor_mode)
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
        } else {
            vec![]
        };
        super::use_logical_sizes(&mut streams, self.input_backend.lock().await.as_mut());

        if let Err(e) = session.start(streams.clone()) {
            self.session_resources()
                .release_streams(streams.iter().map(|s| s.node_id).collect())
                .await;
            return Err(e.into());
        }

        self.prepare_input(session_handle.as_str(), &streams, device_types)
            .await;

        let mut results = Self::start_results(device_bits, &streams, clipboard_enabled);

        // If persist_mode is set, record the source selection as a restore
        // grant and hand back its token as restore_data.
        if !sources.is_empty() {
            let output_names: Vec<String> = sources.iter().map(|s| s.name.clone()).collect();
            if let Some(token) = manager.issue_restore_grant(app_id, output_names, persist_mode)
                && let Some(rd) = super::screencast::restore_data_value(&token)
            {
                results.insert("restore_data".to_string(), rd);
                results.insert(
                    "persist_mode".to_string(),
                    OwnedVariant::from(persist_mode.to_dbus()),
                );
            }
        }
        drop(manager);

        tracing::info!(
            session_id = %session_handle,
            devices = device_bits,
            stream_count = streams.len(),
            clipboard = clipboard_enabled,
            "RemoteDesktop session started"
        );

        // Remove Request object after method completes
        request.finish().await;

        Ok((Response::Success.to_u32(), results))
    }

    /// Connect to EIS for input injection.
    ///
    /// # Errors
    ///
    /// Returns `zbus::fdo::Error` if the session is not in a valid state for EIS
    /// connection, or if EIS context creation fails.
    #[zbus(name = "ConnectToEIS")]
    async fn connect_to_eis(
        &self,
        session_handle: ObjectPath<'_>,
        app_id: &str,
        options: HashMap<String, OwnedVariant>,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<Fd<'static>> {
        let _ = &options;
        let sender = header
            .sender()
            .ok_or_else(|| zbus::fdo::Error::Failed("Missing sender".to_string()))?
            .to_string();

        tracing::debug!(
            session_handle = %session_handle,
            app_id = %app_id,
            "ConnectToEIS called"
        );

        let mut manager = self.session_manager.lock().await;
        manager.validate_session(&session_handle, app_id, &sender)?;

        let session = manager
            .get_session_mut(&session_handle)
            .ok_or_else(|| PortalError::SessionNotFound(session_handle.to_string()))?;

        if !session.can_connect_to_eis() {
            return Err(PortalError::InvalidState {
                expected: "Started with devices selected, not yet connected".to_string(),
                actual: format!(
                    "state={}, devices_selected={}, uses_eis={}",
                    session.state, session.devices_selected, session.uses_eis
                ),
            }
            .into());
        }

        let device_types = session.device_types;
        let session_id = session_handle.to_string();

        let mut backend = self.input_backend.lock().await;
        if backend.protocol_type() != InputProtocol::Eis {
            return Err(zbus::fdo::Error::NotSupported(
                "EIS not available. Use NotifyPointerMotion, NotifyKeyboardKeycode, etc. for input injection.".to_string()
            ));
        }
        let fd = backend
            .create_context(&session_id, device_types)
            .map_err(|e| PortalError::EisCreationFailed(e.to_string()))?
            .ok_or_else(|| {
                PortalError::EisCreationFailed("EIS backend returned no fd".to_string())
            })?;
        drop(backend);

        static CONTEXT_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let context_id = CONTEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let session = manager
            .get_session_mut(&session_handle)
            .ok_or_else(|| PortalError::SessionNotFound(session_handle.to_string()))?;
        session.connect_to_eis(context_id)?;

        tracing::info!(
            session_id = %session_handle,
            context_id = context_id,
            protocol = "EIS",
            "Input connection established"
        );

        Ok(Fd::from(fd))
    }

    // === Input notification methods ===

    /// Notify of pointer motion.
    ///
    /// # Errors
    ///
    /// Returns `zbus::fdo::Error` if the session is not found or pointer is not enabled.
    #[zbus(name = "NotifyPointerMotion")]
    async fn notify_pointer_motion(
        &self,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedVariant>,
        dx: f64,
        dy: f64,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let _ = &options;
        tracing::trace!(
            session_handle = %session_handle,
            dx = dx,
            dy = dy,
            "NotifyPointerMotion"
        );

        let session_id = self
            .authorize_input(&session_handle, &header, InputDevice::Pointer, None)
            .await?;

        let mut backend = self.input_backend.lock().await;
        backend.inject_event(
            &session_id,
            InputEvent::Pointer(PointerEvent::Motion {
                dx,
                dy,
                time_usec: current_time_usec(),
            }),
        )?;

        Ok(())
    }

    /// Notify of absolute pointer motion.
    ///
    /// `x` and `y` are in the stream's logical coordinate space: from the
    /// stream's top left corner, in the units of its `size` property.
    ///
    /// # Errors
    ///
    /// Returns `zbus::fdo::Error` if the session is not found or pointer is not enabled.
    #[zbus(name = "NotifyPointerMotionAbsolute")]
    async fn notify_pointer_motion_absolute(
        &self,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedVariant>,
        stream: u32,
        x: f64,
        y: f64,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let _ = &options;
        tracing::trace!(
            session_handle = %session_handle,
            stream = stream,
            x = x,
            y = y,
            "NotifyPointerMotionAbsolute"
        );

        let session_id = self
            .authorize_input(&session_handle, &header, InputDevice::Pointer, Some(stream))
            .await?;
        let (position, size) = self.stream_geometry(&session_handle, stream).await?;

        let mut backend = self.input_backend.lock().await;
        // The output may have been rescaled or rotated since `Start`.
        let (width, height) = backend.output_logical_size(position).unwrap_or(size);
        backend.inject_event(
            &session_id,
            InputEvent::Pointer(PointerEvent::MotionAbsolute {
                x: x / f64::from(width.max(1)),
                y: y / f64::from(height.max(1)),
                // An extent of 0 says x and y are fractions of the stream.
                x_extent: 0,
                y_extent: 0,
                stream,
                time_usec: current_time_usec(),
            }),
        )?;

        Ok(())
    }

    /// Notify of pointer button press/release.
    ///
    /// # Errors
    ///
    /// Returns `zbus::fdo::Error` if the session is not found or pointer is not enabled.
    #[zbus(name = "NotifyPointerButton")]
    async fn notify_pointer_button(
        &self,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedVariant>,
        button: i32,
        state: u32,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let _ = &options;
        tracing::trace!(
            session_handle = %session_handle,
            button = button,
            state = state,
            "NotifyPointerButton"
        );

        let session_id = self
            .authorize_input(&session_handle, &header, InputDevice::Pointer, None)
            .await?;
        let button = evdev_code(button, "button")?;

        let mut backend = self.input_backend.lock().await;
        backend.inject_event(
            &session_id,
            InputEvent::Pointer(PointerEvent::Button {
                button,
                state: ButtonState::from_dbus(state),
                time_usec: current_time_usec(),
            }),
        )?;

        Ok(())
    }

    /// Notify of pointer scroll.
    ///
    /// # Errors
    ///
    /// Returns `zbus::fdo::Error` if the session is not found or pointer is not enabled.
    #[zbus(name = "NotifyPointerAxis")]
    async fn notify_pointer_axis(
        &self,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedVariant>,
        dx: f64,
        dy: f64,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let finish = get_option_bool(&options, "finish").unwrap_or(false);

        tracing::trace!(
            session_handle = %session_handle,
            dx = dx,
            dy = dy,
            finish = finish,
            "NotifyPointerAxis"
        );

        let session_id = self
            .authorize_input(&session_handle, &header, InputDevice::Pointer, None)
            .await?;

        let mut backend = self.input_backend.lock().await;
        backend.inject_event(
            &session_id,
            InputEvent::Pointer(PointerEvent::Scroll {
                dx,
                dy,
                time_usec: current_time_usec(),
            }),
        )?;

        // If finish is set, send axis_stop events to indicate the scroll gesture ended
        if finish {
            backend.inject_event(
                &session_id,
                InputEvent::Pointer(PointerEvent::ScrollStop {
                    time_usec: current_time_usec(),
                }),
            )?;
        }

        Ok(())
    }

    /// Notify of discrete pointer scroll (wheel clicks).
    ///
    /// # Errors
    ///
    /// Returns `zbus::fdo::Error` if the session is not found or pointer is not enabled.
    #[zbus(name = "NotifyPointerAxisDiscrete")]
    async fn notify_pointer_axis_discrete(
        &self,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedVariant>,
        axis: u32,
        steps: i32,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let _ = &options;
        tracing::trace!(
            session_handle = %session_handle,
            axis = axis,
            steps = steps,
            "NotifyPointerAxisDiscrete"
        );

        let session_id = self
            .authorize_input(&session_handle, &header, InputDevice::Pointer, None)
            .await?;

        let mut backend = self.input_backend.lock().await;
        backend.inject_event(
            &session_id,
            InputEvent::Pointer(PointerEvent::ScrollDiscrete {
                axis: ScrollAxis::from_dbus(axis),
                steps,
                time_usec: current_time_usec(),
            }),
        )?;

        Ok(())
    }

    /// Notify of keyboard key by keycode.
    ///
    /// # Errors
    ///
    /// Returns `zbus::fdo::Error` if the session is not found or keyboard is not enabled.
    #[zbus(name = "NotifyKeyboardKeycode")]
    async fn notify_keyboard_keycode(
        &self,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedVariant>,
        keycode: i32,
        state: u32,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let _ = &options;
        tracing::trace!(
            session_handle = %session_handle,
            keycode = keycode,
            state = state,
            "NotifyKeyboardKeycode"
        );

        let session_id = self
            .authorize_input(&session_handle, &header, InputDevice::Keyboard, None)
            .await?;
        let keycode = evdev_code(keycode, "keycode")?;

        let mut backend = self.input_backend.lock().await;
        backend.inject_event(
            &session_id,
            InputEvent::Keyboard(KeyboardEvent {
                keycode,
                state: KeyState::from_dbus(state),
                time_usec: current_time_usec(),
            }),
        )?;

        Ok(())
    }

    /// Notify of keyboard key by keysym.
    ///
    /// # Errors
    ///
    /// Returns `zbus::fdo::Error` if the session is not found, keyboard is not enabled,
    /// or the keysym cannot be mapped to a keycode.
    #[expect(
        clippy::cast_sign_loss,
        reason = "D-Bus sends keysym as i32 but XKB keysyms are u32"
    )]
    #[zbus(name = "NotifyKeyboardKeysym")]
    async fn notify_keyboard_keysym(
        &self,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedVariant>,
        keysym: i32,
        state: u32,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let _ = &options;
        tracing::trace!(
            session_handle = %session_handle,
            keysym = keysym,
            state = state,
            "NotifyKeyboardKeysym"
        );

        let session_id = self
            .authorize_input(&session_handle, &header, InputDevice::Keyboard, None)
            .await?;

        let mut backend = self.input_backend.lock().await;

        // Convert keysym to keycode via the backend's XKB keymap
        let keycode = backend.keysym_to_keycode(keysym as u32).ok_or_else(|| {
            PortalError::Config(format!(
                "No keycode found for keysym 0x{keysym:04x} in current keymap"
            ))
        })?;

        backend.inject_event(
            &session_id,
            InputEvent::Keyboard(KeyboardEvent {
                keycode,
                state: KeyState::from_dbus(state),
                time_usec: current_time_usec(),
            }),
        )?;

        Ok(())
    }

    /// Notify of touch down event.
    ///
    /// # Errors
    ///
    /// Returns `zbus::fdo::Error` if the session is not found or touchscreen is not enabled.
    #[expect(
        clippy::cast_possible_wrap,
        reason = "D-Bus sends slot as u32 but touch id is i32; slot values are small"
    )]
    #[expect(
        clippy::too_many_arguments,
        reason = "D-Bus method signature requires all parameters"
    )]
    #[zbus(name = "NotifyTouchDown")]
    async fn notify_touch_down(
        &self,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedVariant>,
        stream: u32,
        slot: u32,
        x: f64,
        y: f64,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let _ = &options;
        tracing::trace!(
            session_handle = %session_handle,
            stream = stream,
            slot = slot,
            x = x,
            y = y,
            "NotifyTouchDown"
        );

        let session_id = self
            .authorize_input(
                &session_handle,
                &header,
                InputDevice::Touchscreen,
                Some(stream),
            )
            .await?;

        let mut backend = self.input_backend.lock().await;
        backend.inject_event(
            &session_id,
            InputEvent::Touch(TouchEvent::Down {
                id: slot as i32,
                x,
                y,
                stream,
                time_usec: current_time_usec(),
            }),
        )?;

        Ok(())
    }

    /// Notify of touch motion event.
    ///
    /// # Errors
    ///
    /// Returns `zbus::fdo::Error` if the session is not found or touchscreen is not enabled.
    #[expect(
        clippy::cast_possible_wrap,
        reason = "D-Bus sends slot as u32 but touch id is i32; slot values are small"
    )]
    #[expect(
        clippy::too_many_arguments,
        reason = "D-Bus method signature requires all parameters"
    )]
    #[zbus(name = "NotifyTouchMotion")]
    async fn notify_touch_motion(
        &self,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedVariant>,
        stream: u32,
        slot: u32,
        x: f64,
        y: f64,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let _ = &options;
        tracing::trace!(
            session_handle = %session_handle,
            stream = stream,
            slot = slot,
            x = x,
            y = y,
            "NotifyTouchMotion"
        );

        let session_id = self
            .authorize_input(
                &session_handle,
                &header,
                InputDevice::Touchscreen,
                Some(stream),
            )
            .await?;

        let mut backend = self.input_backend.lock().await;
        backend.inject_event(
            &session_id,
            InputEvent::Touch(TouchEvent::Motion {
                id: slot as i32,
                x,
                y,
                stream,
                time_usec: current_time_usec(),
            }),
        )?;

        Ok(())
    }

    /// Notify of touch up event.
    ///
    /// # Errors
    ///
    /// Returns `zbus::fdo::Error` if the session is not found or touchscreen is not enabled.
    #[expect(
        clippy::cast_possible_wrap,
        reason = "D-Bus sends slot as u32 but touch id is i32; slot values are small"
    )]
    #[zbus(name = "NotifyTouchUp")]
    async fn notify_touch_up(
        &self,
        session_handle: ObjectPath<'_>,
        options: HashMap<String, OwnedVariant>,
        slot: u32,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let _ = &options;
        tracing::trace!(
            session_handle = %session_handle,
            slot = slot,
            "NotifyTouchUp"
        );

        let session_id = self
            .authorize_input(&session_handle, &header, InputDevice::Touchscreen, None)
            .await?;

        let mut backend = self.input_backend.lock().await;
        backend.inject_event(
            &session_id,
            InputEvent::Touch(TouchEvent::Up {
                id: slot as i32,
                time_usec: current_time_usec(),
            }),
        )?;

        Ok(())
    }

    // === Properties ===

    /// Available device types.
    ///
    /// Derived from available Wayland protocols:
    /// - Pointer available if wlr-virtual-pointer is bound
    /// - Keyboard available if zwp-virtual-keyboard is bound
    /// - Touchscreen: NOT advertised -- wlr-virtual-pointer does not support
    ///   real multi-touch input. Clients should not send touch events.
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "zbus requires async for property methods"
    )]
    #[zbus(property, name = "AvailableDeviceTypes")]
    async fn available_device_types(&self) -> u32 {
        let devices = DeviceTypes {
            pointer: self.available_protocols.wlr_virtual_pointer,
            keyboard: self.available_protocols.zwp_virtual_keyboard,
            touchscreen: false,
        };
        devices.to_bits()
    }

    /// Interface version.
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "zbus requires async for property methods"
    )]
    #[zbus(property, name = "version")]
    async fn version(&self) -> u32 {
        2
    }
}

/// Convert a keycode or button code from a `Notify*` call to an evdev code.
///
/// Refuses negative codes and codes at or past `KEY_CNT`, the same bound the
/// EIS path applies to its codes.
fn evdev_code(code: i32, kind: &str) -> zbus::fdo::Result<u32> {
    u32::try_from(code)
        .ok()
        .filter(|&code| code < EVDEV_KEY_CNT)
        .ok_or_else(|| {
            tracing::warn!(kind, code, "D-Bus input code out of evdev range, refused");
            PortalError::InvalidArgument(format!("{kind} {code} is outside the evdev range")).into()
        })
}

/// Get current monotonic time in microseconds.
///
/// Uses `CLOCK_MONOTONIC` per the xdg-desktop-portal spec for input event
/// timestamps. Wall-clock time (`UNIX_EPOCH`) is incorrect because it can
/// jump backwards on NTP adjustments.
#[expect(
    clippy::cast_sign_loss,
    reason = "CLOCK_MONOTONIC tv_sec and tv_nsec are always non-negative"
)]
fn current_time_usec() -> u64 {
    use nix::time::{ClockId, clock_gettime};
    match clock_gettime(ClockId::CLOCK_MONOTONIC) {
        Ok(ts) => ts.tv_sec() as u64 * 1_000_000 + ts.tv_nsec() as u64 / 1_000,
        Err(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SourceType;

    #[test]
    fn test_evdev_code_range() {
        assert_eq!(evdev_code(0, "keycode").unwrap(), 0);
        assert_eq!(evdev_code(30, "keycode").unwrap(), 30);
        assert_eq!(evdev_code(0x110, "button").unwrap(), 0x110);
        assert_eq!(evdev_code(767, "keycode").unwrap(), 767);
        assert!(evdev_code(768, "keycode").is_err());
        assert!(evdev_code(-1, "button").is_err());
        assert!(evdev_code(i32::MAX, "keycode").is_err());
    }

    #[test]
    fn stream_dimensions_decode_as_signed_coordinates() {
        let stream = StreamInfo {
            node_id: 7,
            serial: None,
            source_id: 1,
            position: (-1920, 0),
            size: (1920, 1080),
            source_type: SourceType::Monitor,
            mapping_id: None,
            scale: 1,
            properties: HashMap::new(),
        };
        let mut results = RemoteDesktopInterface::build_stream_results(&[stream]);
        let streams: Vec<(u32, HashMap<String, OwnedVariant>)> =
            results.remove("streams").unwrap().try_into().unwrap();
        let mut properties = streams.into_iter().next().unwrap().1;

        // Combined sessions must expose the same `(ii)` geometry as ScreenCast.
        let size: (i32, i32) = properties.remove("size").unwrap().try_into().unwrap();
        let position: (i32, i32) = properties.remove("position").unwrap().try_into().unwrap();
        assert_eq!(size, (1920, 1080));
        assert_eq!(position, (-1920, 0));
    }
}
