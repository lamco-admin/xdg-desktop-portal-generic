//! EIS (Emulated Input Server) input backend.
//!
//! This backend uses the `reis` crate's high-level `request` module to implement
//! a full EIS server. Clients connect via a Unix socket pair and send input events
//! using the libei protocol. The server handles handshake, device setup, and event
//! conversion.
//!
//! # How It Works
//!
//! 1. Portal creates a Unix socket pair via [`EisSession::new`]
//! 2. Client end is returned to caller (passed via D-Bus `ConnectToEIS`)
//! 3. Client performs EIS handshake (version, interfaces, context type)
//! 4. Server completes handshake, creates seat + device with requested capabilities
//! 5. Client sends input events; server converts them via `EisRequestConverter`
//! 6. Caller retrieves high-level `EisRequest` events from [`EisSession::process`]
//!
//! # Status
//!
//! **0.2.0:** Full EIS server using reis 0.6 high-level API. Proper handshake with
//! interface negotiation, automatic frame batching, touch tracking, and serial
//! management. Used by [`super::eis_bridge::EisBridgeBackend`] for forwarding
//! events to wlr virtual input protocols.

use std::{
    os::unix::{
        io::{AsFd, AsRawFd, FromRawFd, OwnedFd},
        net::UnixStream,
    },
    sync::Arc,
};

use enumflags2::BitFlags;
use reis::{
    PendingRequestResult, eis,
    handshake::{EisHandshakeResp, EisHandshaker},
    request::{Device, DeviceCapability, EisRequest, EisRequestConverter, Seat},
};

use crate::{
    error::{PortalError, Result},
    types::{DeviceTypes, PointerRegion},
};

/// Per-session EIS state.
///
/// Each session gets its own Unix socket pair, handshake state machine,
/// and request converter. The session progresses through phases:
/// `AwaitingHandshake` -> `Active` -> dropped.
pub struct EisSession {
    /// The raw EIS context wrapping the server-side socket.
    context: eis::Context,
    /// Session phase.
    phase: SessionPhase,
    /// Monotonic sequence counter for `start_emulating` calls
    /// (`ActiveReceiver` phase only; a session may activate/deactivate/
    /// reactivate across multiple barrier crossings during its lifetime).
    next_sequence: u32,
    /// Shared Wayland state, read once (lazily, at handshake completion --
    /// the keymap may not have arrived yet at session-creation time) to
    /// forward the cached compositor keymap into a receiver-context
    /// keyboard device.
    shared_wayland_state: Option<Arc<std::sync::Mutex<crate::wayland::SharedWaylandState>>>,
    /// Regions to advertise on a `PointerAbsolute`-capable device, one per known
    /// output, read once at session-creation time
    /// (`WlrInputBackend::pointer_regions`, which never returns empty: a single
    /// fallback region covers the no-outputs-known-yet case, since it is a libei
    /// implementation bug to advertise the absolute-pointer capability on a
    /// virtual device without advertising at least one region).
    pointer_regions: Vec<PointerRegion>,
    /// Leftover, not-yet-a-full-click fraction of `ei_scroll.scroll_discrete`'s
    /// wire value (which the libei protocol defines as "fractions or multiples
    /// of 120", one full wheel click == 120) for each axis, carried across
    /// requests so a high-resolution scroll device sending sub-120 deltas per
    /// event still eventually produces whole clicks instead of losing all of
    /// its input. See [`Self::accumulate_scroll_discrete`].
    scroll_discrete_remainder: (i32, i32),
}

enum SessionPhase {
    /// Handshake in progress. Client hasn't sent Finish yet.
    AwaitingHandshake {
        handshaker: EisHandshaker,
        capabilities: BitFlags<DeviceCapability>,
    },
    /// Handshake complete, client is the Sender: it emulates input by
    /// sending requests, which `converter` turns into `EisRequest`s this
    /// session forwards to the compositor (the existing `RemoteDesktop`
    /// data flow).
    ActiveSender {
        converter: EisRequestConverter,
        #[expect(dead_code, reason = "seat must stay alive while session is active")]
        seat: Seat,
        #[expect(
            dead_code,
            reason = "device must stay alive for EIS protocol lifecycle"
        )]
        device: Device,
    },
    /// Handshake complete, client is the Receiver: this session is the one
    /// producing events via `device`/`start_emulating`/`send_pointer_motion`
    /// (the `InputCapture` data flow). `converter` is still needed --
    /// it answers `ei_connection.sync` and `ei_seat.bind`, which the
    /// client sends regardless of context direction.
    ActiveReceiver {
        converter: EisRequestConverter,
        #[expect(dead_code, reason = "seat must stay alive while session is active")]
        seat: Seat,
        device: Device,
    },
}

impl EisSession {
    /// Create a new EIS session, returning the session and the client-side socket fd.
    ///
    /// The caller should pass the returned `OwnedFd` to the client via D-Bus
    /// (the `ConnectToEIS` method).
    pub fn new(
        device_types: DeviceTypes,
        shared_wayland_state: Option<Arc<std::sync::Mutex<crate::wayland::SharedWaylandState>>>,
        pointer_regions: Vec<PointerRegion>,
    ) -> Result<(Self, OwnedFd)> {
        let (server_socket, client_socket) = UnixStream::pair().map_err(|e| {
            PortalError::EisCreationFailed(format!("Failed to create socket pair: {e}"))
        })?;

        let eis_context = eis::Context::new(server_socket).map_err(|e| {
            PortalError::EisCreationFailed(format!("Failed to create EIS context: {e}"))
        })?;

        // Convert client socket to OwnedFd without double-close
        #[expect(unsafe_code, reason = "OwnedFd::from_raw_fd requires unsafe FFI")]
        let client_fd = unsafe { OwnedFd::from_raw_fd(client_socket.as_raw_fd()) };
        std::mem::forget(client_socket);

        let capabilities = device_types_to_capabilities(device_types);

        // Start the server-side handshake. This sends handshake_version(1)
        // to the client immediately.
        let handshaker = EisHandshaker::new(&eis_context, 1);

        let session = Self {
            context: eis_context,
            phase: SessionPhase::AwaitingHandshake {
                handshaker,
                capabilities,
            },
            next_sequence: 0,
            shared_wayland_state,
            pointer_regions,
            scroll_discrete_remainder: (0, 0),
        };

        Ok((session, client_fd))
    }

    /// Fold one `ei_scroll.scroll_discrete` request's raw wire value (in
    /// "fractions or multiples of 120", per the libei protocol) into whole
    /// click counts, carrying any leftover fraction to the next call.
    ///
    /// A single full wheel click arrives as `120`; a high-resolution device
    /// may send smaller deltas (e.g. `40`) that only add up to a full click
    /// after several events. Simply dividing each event by 120 independently
    /// would silently discard every such device's input, since `40 / 120 ==
    /// 0` forever. Returns `(clicks_x, clicks_y)` -- the number of whole
    /// clicks to emit now, zero on either axis if no full click has
    /// accumulated yet.
    pub(crate) fn accumulate_scroll_discrete(&mut self, dx: i32, dy: i32) -> (i32, i32) {
        let (rem_x, rem_y) = &mut self.scroll_discrete_remainder;
        *rem_x += dx;
        *rem_y += dy;
        let clicks_x = *rem_x / 120;
        let clicks_y = *rem_y / 120;
        *rem_x -= clicks_x * 120;
        *rem_y -= clicks_y * 120;
        (clicks_x, clicks_y)
    }

    /// Process pending data on the EIS socket.
    ///
    /// Returns a list of high-level `EisRequest` events ready for consumption.
    /// The caller is responsible for converting these to `InputEvent` and
    /// forwarding them (e.g., to a wlr backend).
    ///
    /// During the handshake phase, this drives the handshake state machine.
    /// Once the handshake completes, a seat and device are created automatically.
    pub fn process(&mut self) -> Result<Vec<EisRequest>> {
        // Read any pending data from the socket
        match self.context.read() {
            Ok(0) => return Ok(vec![]),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(vec![]),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                tracing::debug!("EIS client disconnected (EOF)");
                return Ok(vec![EisRequest::Disconnect]);
            }
            Err(e) => {
                return Err(PortalError::EisCreationFailed(format!(
                    "EIS socket read error: {e}"
                )));
            }
        }

        match &mut self.phase {
            SessionPhase::AwaitingHandshake { .. } => self.process_handshake(),
            SessionPhase::ActiveSender { converter, .. }
            | SessionPhase::ActiveReceiver { converter, .. } => {
                Ok(Self::process_active(&self.context, converter))
            }
        }
    }

    /// Drive the handshake state machine.
    fn process_handshake(&mut self) -> Result<Vec<EisRequest>> {
        // We need to temporarily take ownership to transition phases
        let SessionPhase::AwaitingHandshake {
            handshaker,
            capabilities,
        } = &mut self.phase
        else {
            unreachable!("called process_handshake in non-handshake phase");
        };

        while let Some(result) = self.context.pending_request() {
            let request = match result {
                PendingRequestResult::Request(r) => r,
                PendingRequestResult::ParseError(e) => {
                    tracing::warn!("EIS handshake parse error: {e:?}");
                    continue;
                }
                PendingRequestResult::InvalidObject(id) => {
                    tracing::warn!("EIS handshake invalid object: {id}");
                    continue;
                }
            };

            match handshaker.handle_request(request) {
                Ok(Some(resp)) => {
                    // Handshake complete -- transition to active phase
                    let caps = *capabilities;
                    self.transition_to_active(resp, caps);
                    return Ok(vec![]);
                }
                Ok(None) => {
                    // Handshake still in progress
                }
                Err(e) => {
                    tracing::warn!("EIS handshake error: {e}");
                    return Err(PortalError::EisCreationFailed(format!(
                        "Handshake failed: {e}"
                    )));
                }
            }
        }

        let _ = self.context.flush();
        Ok(vec![])
    }

    /// Transition from handshake to active phase.
    ///
    /// Creates the request converter, adds a seat with the requested capabilities,
    /// adds a device on that seat, and resumes it to signal readiness.
    fn transition_to_active(
        &mut self,
        resp: EisHandshakeResp,
        capabilities: BitFlags<DeviceCapability>,
    ) {
        tracing::info!(
            client_name = ?resp.name,
            context_type = ?resp.context_type,
            interfaces = ?resp.negotiated_interfaces.keys().collect::<Vec<_>>(),
            "EIS handshake complete"
        );

        // Sender: client emulates input by sending to us (RemoteDesktop's
        // existing data flow). Receiver: we emulate by sending to the
        // client (InputCapture's data flow, Phase 2b). `resp` is consumed
        // below, so capture the direction first.
        let is_receiver = resp.context_type == eis::handshake::ContextType::Receiver;

        let converter = EisRequestConverter::new(&self.context, resp, 1);
        let connection = converter.handle().clone();

        // Only what the client negotiated: reis's `add_seat` leaves the rest out of
        // the seat, but `add_device` still makes their objects, and libei
        // disconnects on an interface it doesn't know (`ei_text` before 1.6).
        let mut capabilities = capabilities;
        if !connection.has_interface("ei_text") {
            capabilities.remove(DeviceCapability::Text);
        }

        // Add a seat with the requested capabilities
        let seat = connection.add_seat(Some("portal-input"), capabilities);

        // Add a device on the seat with all requested capabilities. If
        // this is a receiver-context device with keyboard capability, try
        // to forward the cached compositor keymap -- required before
        // ei_device.done, so it must happen here, not later. Missing a
        // keymap degrades gracefully (the client just gets raw keycodes
        // with no defined interpretation), it never fails the handshake.
        let shared_wayland_state = self.shared_wayland_state.clone();
        // It is a libei implementation bug to advertise the absolute-pointer
        // capability on a virtual device without advertising at least one region
        // (`self.pointer_regions` is never empty, see `WlrInputBackend::pointer_regions`).
        // Regions (and their optional `region_mapping_id`, which must precede the
        // `region` event it tags) must be sent before `ei_device.done`, so like the
        // keyboard keymap below, this has to happen in this construction closure.
        let pointer_regions = self.pointer_regions.clone();
        let device = seat.add_device(
            Some("portal-device"),
            eis::device::DeviceType::Virtual,
            capabilities,
            move |device| {
                if capabilities.contains(DeviceCapability::PointerAbsolute) {
                    for region in &pointer_regions {
                        if let Some(ref mapping_id) = region.mapping_id {
                            device.device().region_mapping_id(mapping_id);
                        }
                        device.device().region(
                            region.offset_x,
                            region.offset_y,
                            region.width,
                            region.height,
                            region.scale,
                        );
                    }
                }

                if !capabilities.contains(DeviceCapability::Keyboard) {
                    return;
                }
                let Some(keyboard) = device.interface::<eis::Keyboard>() else {
                    return;
                };
                let Some(shared) = shared_wayland_state.as_ref().and_then(|s| s.lock().ok()) else {
                    tracing::warn!(
                        "No shared Wayland state configured; InputCapture keyboard capture will \
                         run without a keymap"
                    );
                    return;
                };
                let Some(keymap) = &shared.keyboard_keymap else {
                    tracing::warn!(
                        "No compositor keymap cached yet; InputCapture keyboard capture will \
                         run without a keymap"
                    );
                    return;
                };
                keyboard.keymap(
                    eis::keyboard::KeymapType::Xkb,
                    keymap.size,
                    keymap.fd.as_fd(),
                );
            },
        );

        // A v3+ `ei_device` withholds `resumed` until the client acknowledges
        // `ei_device.done` with its own `ready()` request -- sending resumed
        // unconditionally here let a client be told it may emulate/receive
        // before it confirmed it was actually set up. v1/v2 devices have no
        // `ready()` request at all and must be resumed immediately, same as
        // before. The client's `ready()` (when it arrives) is handled in
        // `eis_bridge.rs`'s `process_events`, which calls `resumed()` on the
        // matching `Device` from the `EisRequest::Ready` event.
        let device_version = device.device().version();
        if device_version < 3 {
            device.resumed();
        } else {
            tracing::debug!(
                device_version,
                "EIS device awaiting client ready() before resuming"
            );
        }

        // Flush the seat/device[/resumed] events to the client
        let _ = self.context.flush();

        tracing::debug!(
            is_receiver,
            resumed_immediately = device_version < 3,
            "EIS session active"
        );

        self.phase = if is_receiver {
            SessionPhase::ActiveReceiver {
                converter,
                seat,
                device,
            }
        } else {
            SessionPhase::ActiveSender {
                converter,
                seat,
                device,
            }
        };
    }

    /// Process events in the active phase.
    fn process_active(
        context: &eis::Context,
        converter: &mut EisRequestConverter,
    ) -> Vec<EisRequest> {
        let mut events = Vec::new();

        while let Some(result) = context.pending_request() {
            let request = match result {
                PendingRequestResult::Request(r) => r,
                PendingRequestResult::ParseError(e) => {
                    tracing::warn!("EIS parse error: {e:?}");
                    continue;
                }
                PendingRequestResult::InvalidObject(id) => {
                    tracing::warn!("EIS invalid object: {id}");
                    continue;
                }
            };

            if let Err(e) = converter.handle_request(request) {
                tracing::warn!("EIS request handling error: {e}");
                continue;
            }

            // Drain any converted high-level requests
            while let Some(eis_request) = converter.next_request() {
                events.push(eis_request);
            }
        }

        let _ = context.flush();
        events
    }

    /// Flush any buffered server-to-client EIS events to the socket.
    pub fn flush(&self) {
        let _ = self.context.flush();
    }

    /// Check if the handshake is complete and the session is active
    /// (either direction).
    pub fn is_active(&self) -> bool {
        matches!(
            self.phase,
            SessionPhase::ActiveSender { .. } | SessionPhase::ActiveReceiver { .. }
        )
    }

    /// Check if this session is active in the Receiver direction
    /// (InputCapture: this session emulates input, the client receives).
    pub fn is_receiver(&self) -> bool {
        matches!(self.phase, SessionPhase::ActiveReceiver { .. })
    }

    /// Notify the client that this device is about to start sending
    /// captured input events.
    ///
    /// # Errors
    ///
    /// Returns `PortalError::InvalidState` if the session isn't an active
    /// Receiver-context session.
    pub fn start_emulating(&mut self) -> Result<()> {
        let SessionPhase::ActiveReceiver { device, .. } = &self.phase else {
            return Err(PortalError::InvalidState {
                expected: "receiver-context EIS session, active".to_string(),
                actual: "session not in an active receiver phase".to_string(),
            });
        };
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.wrapping_add(1);
        device.start_emulating(sequence);
        let _ = self.context.flush();
        Ok(())
    }

    /// Notify the client that this device is no longer sending captured
    /// input events.
    ///
    /// # Errors
    ///
    /// Returns `PortalError::InvalidState` if the session isn't an active
    /// Receiver-context session.
    pub fn stop_emulating(&mut self) -> Result<()> {
        let SessionPhase::ActiveReceiver { device, .. } = &self.phase else {
            return Err(PortalError::InvalidState {
                expected: "receiver-context EIS session, active".to_string(),
                actual: "session not in an active receiver phase".to_string(),
            });
        };
        device.stop_emulating();
        let _ = self.context.flush();
        Ok(())
    }

    /// Send one relative pointer motion sample to the client, grouped into
    /// its own logical hardware event (`frame`).
    ///
    /// # Errors
    ///
    /// Returns `PortalError::InvalidState` if the session isn't an active
    /// Receiver-context session, or if the device has no pointer interface
    /// (the client didn't request pointer capability).
    pub fn send_pointer_motion(&mut self, dx: f64, dy: f64, time_usec: u64) -> Result<()> {
        let SessionPhase::ActiveReceiver { device, .. } = &self.phase else {
            return Err(PortalError::InvalidState {
                expected: "receiver-context EIS session, active".to_string(),
                actual: "session not in an active receiver phase".to_string(),
            });
        };
        let Some(pointer) = device.interface::<eis::Pointer>() else {
            return Err(PortalError::InvalidState {
                expected: "device with pointer capability bound".to_string(),
                actual: "device has no ei_pointer interface".to_string(),
            });
        };
        #[expect(
            clippy::cast_possible_truncation,
            reason = "EIS motion_relative wire format is f32; sub-pixel precision loss is \
                      acceptable for relative pointer motion"
        )]
        pointer.motion_relative(dx as f32, dy as f32);
        device.frame(time_usec);
        let _ = self.context.flush();
        Ok(())
    }

    /// Send one key press/release to the client.
    ///
    /// # Errors
    ///
    /// Returns `PortalError::InvalidState` if the session isn't an active
    /// Receiver-context session, or the device has no keyboard interface
    /// (the client didn't request keyboard capability).
    pub fn send_key(&mut self, keycode: u32, pressed: bool, time_usec: u64) -> Result<()> {
        let SessionPhase::ActiveReceiver { device, .. } = &self.phase else {
            return Err(PortalError::InvalidState {
                expected: "receiver-context EIS session, active".to_string(),
                actual: "session not in an active receiver phase".to_string(),
            });
        };
        let Some(keyboard) = device.interface::<eis::Keyboard>() else {
            return Err(PortalError::InvalidState {
                expected: "device with keyboard capability bound".to_string(),
                actual: "device has no ei_keyboard interface".to_string(),
            });
        };
        let state = if pressed {
            eis::keyboard::KeyState::Press
        } else {
            eis::keyboard::KeyState::Released
        };
        keyboard.key(keycode, state);
        // Unlike modifiers, ei_keyboard.key events are grouped into a
        // logical hardware event like pointer/button samples.
        device.frame(time_usec);
        let _ = self.context.flush();
        Ok(())
    }

    /// Send a modifier/group state change to the client.
    ///
    /// # Errors
    ///
    /// Returns `PortalError::InvalidState` if the session isn't an active
    /// Receiver-context session, or the device has no keyboard interface.
    pub fn send_modifiers(
        &mut self,
        depressed: u32,
        latched: u32,
        locked: u32,
        group: u32,
    ) -> Result<()> {
        let SessionPhase::ActiveReceiver {
            device, converter, ..
        } = &self.phase
        else {
            return Err(PortalError::InvalidState {
                expected: "receiver-context EIS session, active".to_string(),
                actual: "session not in an active receiver phase".to_string(),
            });
        };
        let Some(keyboard) = device.interface::<eis::Keyboard>() else {
            return Err(PortalError::InvalidState {
                expected: "device with keyboard capability bound".to_string(),
                actual: "device has no ei_keyboard interface".to_string(),
            });
        };
        // wl_keyboard's field order is (depressed, latched, locked, group);
        // ei_keyboard.modifiers's is (depressed, locked, latched, group) --
        // latched/locked are swapped between the two protocols. Named
        // explicitly here, not passed through positionally, so a future
        // refactor can't silently reintroduce the swap.
        converter.handle().with_next_serial(|serial| {
            keyboard.modifiers(serial, depressed, locked, latched, group);
        });
        // No device.frame() here -- ei_keyboard.modifiers explicitly does
        // not require one and should be processed immediately.
        let _ = self.context.flush();
        Ok(())
    }

    /// Send composed text (a real input method's already-committed output)
    /// to the client as one or more `ei_text.utf8` requests.
    ///
    /// `zwp_text_input_v3.commit_string` allows up to 4000 bytes, but
    /// `ei_text.utf8` is protocol-capped at 254 bytes (255 with the
    /// terminator) -- `text` is chunked on UTF-8 character boundaries
    /// (never splitting a multi-byte codepoint) into as many `.utf8()`
    /// requests as needed, all within a single `ei_device.frame()`.
    ///
    /// # Errors
    ///
    /// Returns `PortalError::InvalidState` if the session isn't an active
    /// Receiver-context session, or the device has no keyboard interface
    /// (`ei_text` rides on keyboard capability -- see
    /// `device_types_to_capabilities`).
    pub fn send_text_utf8(&mut self, text: &str) -> Result<()> {
        let SessionPhase::ActiveReceiver { device, .. } = &self.phase else {
            return Err(PortalError::InvalidState {
                expected: "receiver-context EIS session, active".to_string(),
                actual: "session not in an active receiver phase".to_string(),
            });
        };
        let Some(ei_text) = device.interface::<eis::Text>() else {
            return Err(PortalError::InvalidState {
                expected: "device with keyboard capability bound".to_string(),
                actual: "device has no ei_text interface".to_string(),
            });
        };
        for chunk in chunk_utf8(text, EI_TEXT_MAX_BYTES) {
            ei_text.utf8(chunk);
        }
        // One frame covering every chunk of this single commit -- matches
        // send_key's "one hardware event, one frame" batching. There's no
        // hardware timestamp for composed text (it's synthesized by an
        // input method, not tied to a physical key event), so this reads
        // the clock directly rather than threading a caller-supplied one
        // through, same as `current_time_usec` in `dbus/remote_desktop.rs`.
        device.frame(current_time_usec());
        let _ = self.context.flush();
        Ok(())
    }
}

/// `ei_text.utf8`'s wire cap: 255 bytes including the NUL terminator, so
/// 254 usable bytes per request.
const EI_TEXT_MAX_BYTES: usize = 254;

/// Current `CLOCK_MONOTONIC` time in microseconds, matching the clock
/// `ei_device.frame` timestamps are specified against.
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

/// Split `text` into chunks of at most `max_bytes` UTF-8 bytes each,
/// never splitting a multi-byte codepoint. Empty input yields no chunks.
fn chunk_utf8(text: &str, max_bytes: usize) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        if rest.len() <= max_bytes {
            chunks.push(rest);
            break;
        }
        // Find the largest char-boundary split point at or before max_bytes.
        let mut split = max_bytes;
        while split > 0 && !rest.is_char_boundary(split) {
            split -= 1;
        }
        if split == 0 {
            // max_bytes is smaller than the first remaining codepoint's own
            // width -- still make progress by taking that one codepoint
            // whole (it will exceed max_bytes on its own; this only
            // happens if max_bytes is set below 4, which EI_TEXT_MAX_BYTES
            // never is).
            split = rest.chars().next().map_or(1, char::len_utf8);
        }
        let (chunk, remainder) = rest.split_at(split);
        chunks.push(chunk);
        rest = remainder;
    }
    chunks
}

/// Convert our `DeviceTypes` to reis `DeviceCapability` bitflags.
fn device_types_to_capabilities(devices: DeviceTypes) -> BitFlags<DeviceCapability> {
    let mut caps = BitFlags::empty();
    if devices.pointer {
        caps |= DeviceCapability::Pointer;
        caps |= DeviceCapability::PointerAbsolute;
        caps |= DeviceCapability::Button;
        caps |= DeviceCapability::Scroll;
    }
    if devices.keyboard {
        caps |= DeviceCapability::Keyboard;
        // ei_text rides on keyboard capability -- there's no separate
        // DeviceTypes/D-Bus toggle for it, and the protocol only makes sense
        // alongside a keyboard device. See EI-TEXT-SCOPING-2026-09-07.md in
        // lamco-admin: EisBridgeBackend now resolves EisRequest::TextKeysym
        // via a dynamically-extended wlr keymap (WlrInputBackend's
        // DynamicKeysymPool). TextUtf8 has no realization path yet and is
        // logged-and-dropped, but advertising Text is still correct: an
        // ei_text.utf8-only sender is better served by a real (if partial)
        // capability than by us silently pretending ei_text doesn't exist.
        caps |= DeviceCapability::Text;
    }
    if devices.touchscreen {
        caps |= DeviceCapability::Touch;
    }
    caps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_device_types_to_capabilities() {
        let all = DeviceTypes::all();
        let caps = device_types_to_capabilities(all);
        assert!(caps.contains(DeviceCapability::Pointer));
        assert!(caps.contains(DeviceCapability::PointerAbsolute));
        assert!(caps.contains(DeviceCapability::Keyboard));
        assert!(caps.contains(DeviceCapability::Touch));
        assert!(caps.contains(DeviceCapability::Button));
        assert!(caps.contains(DeviceCapability::Scroll));
        assert!(caps.contains(DeviceCapability::Text));
    }

    #[test]
    fn test_device_types_keyboard_only() {
        let kb = DeviceTypes {
            keyboard: true,
            pointer: false,
            touchscreen: false,
        };
        let caps = device_types_to_capabilities(kb);
        assert!(caps.contains(DeviceCapability::Keyboard));
        // ei_text rides on keyboard capability -- see the fn's own comment.
        assert!(caps.contains(DeviceCapability::Text));
        assert!(!caps.contains(DeviceCapability::Pointer));
        assert!(!caps.contains(DeviceCapability::Touch));
    }

    #[test]
    fn test_device_types_no_keyboard_no_text() {
        let pointer_only = DeviceTypes {
            keyboard: false,
            pointer: true,
            touchscreen: false,
        };
        let caps = device_types_to_capabilities(pointer_only);
        assert!(!caps.contains(DeviceCapability::Keyboard));
        assert!(!caps.contains(DeviceCapability::Text));
    }

    #[test]
    fn test_eis_session_creation() {
        let (session, fd) = EisSession::new(DeviceTypes::all(), None, Vec::new()).unwrap();
        assert!(!session.is_active());
        // fd should be valid
        assert!(fd.as_raw_fd() >= 0);
    }

    #[test]
    fn test_eis_session_new_is_not_receiver() {
        let (session, _fd) = EisSession::new(DeviceTypes::all(), None, Vec::new()).unwrap();
        assert!(!session.is_receiver());
    }

    #[test]
    fn test_accumulate_scroll_discrete_single_click_is_immediate() {
        let (mut session, _fd) = EisSession::new(DeviceTypes::all(), None, Vec::new()).unwrap();
        // One full wheel click on each axis, per the libei wire convention
        // (120 == one click).
        assert_eq!(session.accumulate_scroll_discrete(120, -120), (1, -1));
    }

    #[test]
    fn test_accumulate_scroll_discrete_sub_click_deltas_carry_and_eventually_fire() {
        let (mut session, _fd) = EisSession::new(DeviceTypes::all(), None, Vec::new()).unwrap();
        // A high-resolution device sending 40 (a third of a click) per event
        // must not silently lose all of its scroll input by truncating to
        // zero clicks on every call.
        assert_eq!(session.accumulate_scroll_discrete(40, 0), (0, 0));
        assert_eq!(session.accumulate_scroll_discrete(40, 0), (0, 0));
        assert_eq!(
            session.accumulate_scroll_discrete(40, 0),
            (1, 0),
            "three deltas of 40 must add up to exactly one click"
        );
    }

    #[test]
    fn test_accumulate_scroll_discrete_remainder_is_not_lost_across_many_clicks() {
        let (mut session, _fd) = EisSession::new(DeviceTypes::all(), None, Vec::new()).unwrap();
        // 50 + 50 + 50 = 150 = one click (120) plus a 30 remainder carried
        // forward, not three separate truncated-to-zero non-events.
        assert_eq!(session.accumulate_scroll_discrete(50, 0), (0, 0));
        assert_eq!(session.accumulate_scroll_discrete(50, 0), (0, 0));
        assert_eq!(session.accumulate_scroll_discrete(50, 0), (1, 0));
        // The 30 leftover is still live: one more 90 completes a second click.
        assert_eq!(session.accumulate_scroll_discrete(90, 0), (1, 0));
    }

    #[test]
    fn test_accumulate_scroll_discrete_negative_direction_reversal() {
        let (mut session, _fd) = EisSession::new(DeviceTypes::all(), None, Vec::new()).unwrap();
        // Scrolling one way then reversing before a full click accumulates
        // must not fire a spurious click in the original direction.
        assert_eq!(session.accumulate_scroll_discrete(80, 0), (0, 0));
        assert_eq!(session.accumulate_scroll_discrete(-80, 0), (0, 0));
        assert_eq!(session.accumulate_scroll_discrete(0, 0), (0, 0));
    }

    #[test]
    fn test_receiver_methods_error_before_handshake_completes() {
        let (mut session, _fd) = EisSession::new(DeviceTypes::all(), None, Vec::new()).unwrap();

        assert!(session.start_emulating().is_err());
        assert!(session.stop_emulating().is_err());
        assert!(session.send_pointer_motion(1.0, 2.0, 0).is_err());
        assert!(session.send_key(30, true, 0).is_err());
        assert!(session.send_modifiers(0, 0, 0, 0).is_err());
        assert!(session.send_text_utf8("hello").is_err());
    }

    #[test]
    fn test_chunk_utf8_empty_yields_no_chunks() {
        assert_eq!(chunk_utf8("", 254), Vec::<&str>::new());
    }

    #[test]
    fn test_chunk_utf8_short_text_single_chunk() {
        let chunks = chunk_utf8("hello", 254);
        assert_eq!(chunks, vec!["hello"]);
    }

    #[test]
    fn test_chunk_utf8_splits_on_byte_limit() {
        let text = "a".repeat(300);
        let chunks = chunk_utf8(&text, 254);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 254);
        assert_eq!(chunks[1].len(), 46);
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn test_chunk_utf8_never_splits_a_multibyte_codepoint() {
        // Each 'é' is 2 bytes -- a naive byte-offset split at an odd
        // max_bytes would land inside one, corrupting the UTF-8 stream.
        let text = "é".repeat(200);
        assert_eq!(text.len(), 400);
        for max_bytes in [3, 4, 5, 253, 254, 255] {
            let chunks = chunk_utf8(&text, max_bytes);
            for chunk in &chunks {
                assert!(
                    std::str::from_utf8(chunk.as_bytes()).is_ok(),
                    "chunk boundary split a codepoint at max_bytes={max_bytes}"
                );
                assert!(chunk.len() <= max_bytes);
            }
            assert_eq!(chunks.concat(), text);
        }
    }

    #[test]
    fn test_chunk_utf8_makes_progress_when_max_bytes_below_codepoint_width() {
        // Pathological input (never reached via EI_TEXT_MAX_BYTES=254, but
        // must not infinite-loop): a single codepoint wider than the cap
        // is still emitted whole rather than corrupted or stalling.
        let text = "é";
        let chunks = chunk_utf8(text, 1);
        assert_eq!(chunks, vec!["é"]);
    }

    #[test]
    fn test_chunk_utf8_exact_multiple_of_max_bytes() {
        let text = "a".repeat(254 * 2);
        let chunks = chunk_utf8(&text, 254);
        assert_eq!(chunks.len(), 2);
        assert!(chunks.iter().all(|c| c.len() == 254));
    }
}
