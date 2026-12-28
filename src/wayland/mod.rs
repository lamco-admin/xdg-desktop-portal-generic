//! Wayland client connection and protocol management.
//!
//! This module provides the core Wayland client connection used by all
//! backend services. Instead of requiring compositors to implement a custom
//! Rust trait, the portal connects as a standard Wayland client and
//! discovers available protocols through the registry.
//!
//! # Architecture
//!
//! A single [`WaylandConnection`] is shared across all backends. It:
//! - Connects to the compositor via `$WAYLAND_DISPLAY`
//! - Enumerates globals and detects available protocols
//! - Provides access to bound protocol objects
//! - Integrates with tokio via `AsyncFd` for event dispatch

pub mod cursor;
pub mod dispatch;
pub mod ext_capture;
pub mod frame_data;
pub mod globals;
pub mod input_capture;
mod lent;
mod pacing;
pub mod screencopy;
pub mod transient_output;

use std::{
    io::Read,
    os::unix::{
        io::{AsFd, AsRawFd},
        net::UnixStream,
    },
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};

pub use dispatch::{OutputInfo, WaylandState};
pub use globals::AvailableProtocols;
pub use input_capture::{CachedKeymap, InputCaptureActivationEvent, InputCaptureBarrierState};
pub use transient_output::{
    ExtTransientOutputManagerV1, ExtTransientOutputV1, TransientOutputConfig,
    TransientOutputResult, TransientOutputState,
};
use wayland_client::{
    Connection, EventQueue, QueueHandle,
    globals::{GlobalList, registry_queue_init},
    protocol::{wl_compositor::WlCompositor, wl_output::WlOutput, wl_seat::WlSeat, wl_shm::WlShm},
};
use wayland_protocols::{
    ext::{
        image_capture_source::v1::client::ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
        image_copy_capture::v1::client::ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
    },
    wp::{
        linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        pointer_constraints::zv1::client::zwp_pointer_constraints_v1::ZwpPointerConstraintsV1,
        relative_pointer::zv1::client::zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
        text_input::zv3::client::zwp_text_input_manager_v3::ZwpTextInputManagerV3,
    },
    xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_wlr::{
    layer_shell::v1::client::zwlr_layer_shell_v1::ZwlrLayerShellV1,
    screencopy::v1::client::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
    virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
};

use crate::{error::PortalError, pipewire::PipeWireManager, types::CursorMode};

/// Raw pixel data from a single-frame screenshot capture.
pub struct ScreenshotData {
    /// Raw pixel data (format depends on compositor, typically BGRx/ARGB).
    pub data: Vec<u8>,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Row stride in bytes.
    pub stride: u32,
    /// Pixel format as wl_shm format enum value.
    pub format_raw: u32,
}

impl std::fmt::Debug for ScreenshotData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreenshotData")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("stride", &self.stride)
            .field("format_raw", &self.format_raw)
            .field("data_len", &self.data.len())
            .finish()
    }
}

/// Commands sent from capture backends to the Wayland event loop thread
/// for managing screencopy frame capture.
#[non_exhaustive]
pub enum CaptureCommand {
    /// Start capturing frames from an output into a PipeWire stream.
    StartCapture {
        /// wl_output global name identifying the output.
        output_global_name: u32,
        /// PipeWire node ID of the stream to deliver frames to.
        node_id: u32,
        /// Width of the capture.
        width: u32,
        /// Height of the capture.
        height: u32,
        /// Cursor mode for the capture.
        cursor_mode: CursorMode,
    },
    /// Stop capturing frames for a PipeWire stream.
    StopCapture {
        /// PipeWire node ID of the stream to stop.
        node_id: u32,
    },
    /// Create a transient virtual output via `ext_transient_output_manager_v1`.
    CreateTransientOutput {
        /// Initial double-buffered output configuration.
        config: TransientOutputConfig,
        /// Channel receiving `Ok(wl_output_global_name)` or an error message.
        reply: mpsc::Sender<std::result::Result<u32, String>>,
    },
    /// Reconfigure an existing transient virtual output.
    ReconfigureTransientOutput {
        /// `wl_output` global name returned by `CreateTransientOutput`.
        global_name: u32,
        /// New double-buffered output configuration.
        config: TransientOutputConfig,
        /// Channel receiving `Ok(())` on `ack_commit` or an error on `nack_commit`.
        reply: mpsc::Sender<std::result::Result<(), String>>,
    },
    /// Destroy an existing transient virtual output.
    DestroyTransientOutput {
        /// `wl_output` global name to destroy.
        global_name: u32,
    },
    /// Query the latest compositor `SourceInfo` for a bound `wl_output` global.
    QueryOutputInfo {
        /// `wl_output` global name to look up.
        global_name: u32,
        /// Channel receiving `Some(SourceInfo)` if bound, or `None`.
        reply: mpsc::Sender<Option<crate::types::SourceInfo>>,
    },
    /// Capture a single screenshot frame (one-shot, no PipeWire stream).
    CaptureScreenshot {
        /// wl_output global name identifying the output.
        output_global_name: u32,
        /// Reply channel for the captured frame data.
        reply: tokio::sync::oneshot::Sender<std::result::Result<ScreenshotData, String>>,
    },
    /// Turn GPU buffers on the direct frame channel on or off while capture
    /// runs, as [`WaylandConnection::enable_direct_dmabuf`] does before it
    /// starts. The frame being copied keeps the kind of buffer it has; the next
    /// one uses the new setting.
    SetDirectDmabuf {
        /// Whether frames may go into GPU buffers.
        enabled: bool,
    },
    /// Say which formats and modifiers the direct channel's consumer imports, as
    /// [`WaylandConnection::set_direct_dmabuf_importable`] does.
    SetDirectDmabufImportable {
        /// Each DRM fourcc with the modifiers imported; `None` for no restriction.
        importable: Option<Vec<(u32, Vec<u64>)>>,
    },
}

impl std::fmt::Debug for CaptureCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StartCapture {
                output_global_name,
                node_id,
                width,
                height,
                ..
            } => f
                .debug_struct("StartCapture")
                .field("output_global_name", output_global_name)
                .field("node_id", node_id)
                .field("width", width)
                .field("height", height)
                .finish(),
            Self::StopCapture { node_id } => f
                .debug_struct("StopCapture")
                .field("node_id", node_id)
                .finish(),
            CaptureCommand::CreateTransientOutput { config, .. } => f
                .debug_struct("CreateTransientOutput")
                .field("config", config)
                .finish(),
            CaptureCommand::ReconfigureTransientOutput {
                global_name,
                config,
                ..
            } => f
                .debug_struct("ReconfigureTransientOutput")
                .field("global_name", global_name)
                .field("config", config)
                .finish(),
            CaptureCommand::DestroyTransientOutput { global_name } => f
                .debug_struct("DestroyTransientOutput")
                .field("global_name", global_name)
                .finish(),
            CaptureCommand::QueryOutputInfo { global_name, .. } => f
                .debug_struct("QueryOutputInfo")
                .field("global_name", global_name)
                .finish(),
            Self::SetDirectDmabuf { enabled } => f
                .debug_struct("SetDirectDmabuf")
                .field("enabled", enabled)
                .finish(),
            Self::SetDirectDmabufImportable { importable } => f
                .debug_struct("SetDirectDmabufImportable")
                .field("importable", importable)
                .finish(),
            Self::CaptureScreenshot {
                output_global_name, ..
            } => f
                .debug_struct("CaptureScreenshot")
                .field("output_global_name", output_global_name)
                .finish(),
        }
    }
}

/// Commands sent from the InputCapture D-Bus interface to the Wayland event
/// loop thread for managing barrier surface lifecycle.
///
/// Mirrors [`CaptureCommand`]'s role: the `EventQueue<WaylandState>` is
/// `!Send` and lives on its own thread, so async D-Bus handler code can't
/// touch Wayland objects directly.
#[non_exhaustive]
#[derive(Debug)]
pub enum InputCaptureCommand {
    /// Create layer-shell barrier surfaces for a session's accepted barriers.
    CreateBarrierSurfaces {
        /// Session handle (as a string, matching how other command enums
        /// identify sessions).
        session_id: String,
        /// Accepted barriers to create surfaces for.
        barriers: Vec<crate::types::PointerBarrier>,
        /// Whether entering a barrier should also grab exclusive keyboard
        /// focus (the session negotiated `KEYBOARD` capability).
        grab_keyboard: bool,
    },
    /// Destroy all barrier surfaces for a session (Disable/close).
    DestroySession {
        /// Session handle.
        session_id: String,
    },
    /// Release only the currently-active lock for a session, leaving its
    /// barrier surfaces mapped so they can re-trigger later (`Release`).
    ReleaseActiveLock {
        /// Session handle.
        session_id: String,
    },
}

/// Result type for Wayland operations.
pub type Result<T> = std::result::Result<T, PortalError>;

/// Shared Wayland client connection.
///
/// This is the main entry point for all Wayland protocol interactions.
/// A single connection is created at startup and shared across all backend
/// services via `Arc`.
///
/// The `WaylandState` is wrapped in `Arc<Mutex<>>` so the event loop thread
/// can update it while backends read from it. The `EventQueue` stays on the
/// thread that created it (it is `!Send`).
pub struct WaylandConnection {
    /// The underlying Wayland connection.
    connection: Connection,
    /// The global list from initial registry scan.
    globals: GlobalList,
    /// Event queue for dispatching protocol events.
    event_queue: EventQueue<WaylandState>,
    /// Queue handle for creating protocol objects.
    queue_handle: QueueHandle<WaylandState>,
    /// Shared Wayland state with all bound globals.
    state: WaylandState,
    /// Detected available protocols.
    available_protocols: AvailableProtocols,
    /// Shared state for cross-thread access (backends read this).
    shared_state: Arc<Mutex<SharedWaylandState>>,
    /// When true, force wlr-screencopy even if ext-image-copy-capture is bound.
    /// Set by the service layer when the compositor profile recommends wlr.
    force_wlr_screencopy: bool,
    /// Health event sender, passed to capture backends for metrics reporting.
    health_tx: Option<crate::health::HealthSender>,
    /// Receiver for InputCapture barrier-surface commands from the D-Bus
    /// interface. `None` unless [`Self::create_input_capture_channel`] was
    /// called before [`Self::spawn_event_loop`]/[`Self::run_event_loop`].
    input_capture_rx: Option<mpsc::Receiver<InputCaptureCommand>>,
}

/// Shared state that is safe to read from other threads.
///
/// Updated by the event loop thread after each dispatch cycle.
/// Backends read this to get current output info, etc.
#[derive(Debug, Default)]
pub struct SharedWaylandState {
    /// Current output sources (updated after each dispatch).
    pub sources: Vec<crate::types::SourceInfo>,
    /// Current InputCapture zones (updated after each dispatch).
    pub zones: Vec<crate::types::InputCaptureZone>,
    /// Zone-set identifier, bumped (wraparound-safe) whenever `zones`
    /// changes. Per spec, applications must be able to handle this ID
    /// wrapping around.
    pub zone_set: u32,
    /// Compositor keymap, moved here once from
    /// `InputCaptureBarrierState::pending_keymap` the first time it's
    /// available. Read by `EisSession::transition_to_active` when setting
    /// up a receiver-context device with keyboard capability.
    pub keyboard_keymap: Option<CachedKeymap>,
    /// Live cursor position for whichever InputCapture session currently
    /// holds the single active pointer lock (session_id, x, y), refreshed
    /// every dispatch cycle. `None` the instant nothing is locked. Read by
    /// `Release()`/`Disable()`'s D-Bus handlers, which run synchronously
    /// and have no other access to Wayland-thread state.
    pub active_capture_cursor: Option<(String, f64, f64)>,
}

impl WaylandConnection {
    /// Connect to the Wayland compositor.
    ///
    /// Connects via `$WAYLAND_DISPLAY`, performs an initial registry roundtrip
    /// to discover globals, and detects available protocols.
    pub fn connect() -> Result<Self> {
        tracing::info!("Connecting to Wayland compositor...");

        // Connect to Wayland
        let connection = Connection::connect_to_env().map_err(|e| {
            PortalError::Config(format!(
                "Failed to connect to Wayland compositor: {e}. Is WAYLAND_DISPLAY set?"
            ))
        })?;

        // Initialize registry
        let (globals, mut event_queue) =
            registry_queue_init::<WaylandState>(&connection).map_err(|e| {
                PortalError::Config(format!("Failed to initialize Wayland registry: {e}"))
            })?;

        let queue_handle = event_queue.handle();
        let mut state = WaylandState::default();

        // Detect and bind available protocols
        let available_protocols =
            Self::detect_and_bind_globals(&globals, &queue_handle, &mut state);

        // Do an initial roundtrip to receive output info etc.
        event_queue
            .roundtrip(&mut state)
            .map_err(|e| PortalError::Config(format!("Wayland roundtrip failed: {e}")))?;

        state.initialized = true;
        available_protocols.log_summary();

        // Build initial shared state
        let shared_state = Arc::new(Mutex::new(SharedWaylandState {
            sources: state.get_sources(),
            zones: state.get_input_capture_zones(),
            zone_set: 0,
            keyboard_keymap: None,
            active_capture_cursor: None,
        }));

        tracing::info!("Wayland connection established");

        Ok(Self {
            connection,
            globals,
            event_queue,
            queue_handle,
            state,
            available_protocols,
            shared_state,
            force_wlr_screencopy: false,
            health_tx: None,
            input_capture_rx: None,
        })
    }

    /// Set the health event sender for capture metrics reporting.
    ///
    /// Must be called before `spawn_event_loop*`. The sender is cloned to
    /// each capture backend (screencopy, ext-capture) when the event loop starts.
    pub fn set_health_sender(&mut self, tx: crate::health::HealthSender) {
        self.health_tx = Some(tx);
    }

    /// Create the InputCapture command channel and return the sender half.
    ///
    /// Must be called before `spawn_event_loop*`/`run_event_loop` --
    /// mirrors [`Self::set_health_sender`]'s pre-spawn-only convention.
    /// Deliberately does *not* add a 7th element to `spawn_event_loop`'s
    /// return tuple: that tuple is destructured positionally by an external
    /// consumer (`lamco-rdp-server-dev`'s `portal_generic.rs`), so any new
    /// channel must be configured this way instead.
    pub fn create_input_capture_channel(&mut self) -> mpsc::Sender<InputCaptureCommand> {
        let (tx, rx) = mpsc::channel();
        self.input_capture_rx = Some(rx);
        tx
    }

    /// Set the sender for InputCapture activation-lifecycle events (barrier
    /// lock/unlock, relative motion) headed out of the Wayland thread to
    /// the async D-Bus/EIS bridge task.
    ///
    /// Must be called before `spawn_event_loop*` -- same pre-spawn-only
    /// constraint as [`Self::create_input_capture_channel`], for the same
    /// reason (no 7th slot on `spawn_event_loop*`'s return tuple).
    pub fn set_input_capture_activation_sender(
        &mut self,
        tx: tokio::sync::mpsc::UnboundedSender<InputCaptureActivationEvent>,
    ) {
        self.state.input_capture.activation_tx = Some(tx);
    }

    /// Detect available protocols from globals and bind them.
    #[expect(
        clippy::too_many_lines,
        reason = "sequential global binding with per-protocol error handling is inherently verbose"
    )]
    fn detect_and_bind_globals(
        globals: &GlobalList,
        qh: &QueueHandle<WaylandState>,
        state: &mut WaylandState,
    ) -> AvailableProtocols {
        let mut protocols = AvailableProtocols::default();

        // === Input protocols ===

        // Virtual pointer manager
        match globals.bind::<ZwlrVirtualPointerManagerV1, _, _>(qh, 1..=2, ()) {
            Ok(manager) => {
                tracing::debug!("Bound zwlr_virtual_pointer_manager_v1");
                state.pointer_manager = Some(manager);
                protocols.wlr_virtual_pointer = true;
            }
            Err(e) => {
                tracing::debug!("zwlr_virtual_pointer_manager_v1 not available: {}", e);
            }
        }

        // Virtual keyboard manager
        match globals.bind::<ZwpVirtualKeyboardManagerV1, _, _>(qh, 1..=1, ()) {
            Ok(manager) => {
                tracing::debug!("Bound zwp_virtual_keyboard_manager_v1");
                state.keyboard_manager = Some(manager);
                protocols.zwp_virtual_keyboard = true;
            }
            Err(e) => {
                tracing::debug!("zwp_virtual_keyboard_manager_v1 not available: {}", e);
            }
        }

        // === Virtual outputs (ext-transient-output-v1) ===
        match globals.bind::<ExtTransientOutputManagerV1, _, _>(qh, 1..=1, ()) {
            Ok(manager) => {
                tracing::debug!("Bound ext_transient_output_manager_v1");
                state.transient_output.manager = Some(manager);
                protocols.ext_transient_output = true;
            }
            Err(e) => {
                tracing::debug!("ext_transient_output_manager_v1 not available: {}", e);
            }
        }

        // === Seat ===
        match globals.bind::<WlSeat, _, _>(qh, 1..=9, ()) {
            Ok(seat) => {
                tracing::debug!("Bound wl_seat");
                state.seat = Some(seat);
                protocols.seat = true;
            }
            Err(e) => {
                tracing::debug!("wl_seat not available: {}", e);
            }
        }

        // === SHM (required for screencopy/ext-capture/barrier-surface SHM buffers) ===
        match globals.bind::<WlShm, _, _>(qh, 1..=1, ()) {
            Ok(shm) => {
                tracing::debug!("Bound wl_shm");
                state.screencopy.shm = Some(shm.clone());
                state.ext_capture.shm = Some(shm.clone());
                state.input_capture.shm = Some(shm);
            }
            Err(e) => {
                tracing::debug!("wl_shm not available: {}", e);
            }
        }

        // === DMA-BUF (buffers a GPU compositor writes without a copy) ===
        match globals.bind::<ZwpLinuxDmabufV1, _, _>(qh, 2..=4, ()) {
            Ok(dmabuf) => {
                tracing::debug!(
                    version = wayland_client::Proxy::version(&dmabuf),
                    "Bound zwp_linux_dmabuf_v1"
                );
                // The device and the modifiers `wlr-screencopy` doesn't name.
                if wayland_client::Proxy::version(&dmabuf) >= 4 {
                    state.screencopy.dmabuf_feedback = Some(dmabuf.get_default_feedback(qh, ()));
                }
                state.screencopy.linux_dmabuf = Some(dmabuf.clone());
                state.ext_capture.linux_dmabuf = Some(dmabuf);
            }
            Err(e) => {
                tracing::debug!("zwp_linux_dmabuf_v1 not available: {}", e);
            }
        }

        // === InputCapture barrier surfaces ===

        match globals.bind::<WlCompositor, _, _>(qh, 1..=6, ()) {
            Ok(compositor) => {
                tracing::debug!("Bound wl_compositor");
                state.compositor = Some(compositor.clone());
                state.input_capture.compositor = Some(compositor);
                protocols.wl_compositor = true;
            }
            Err(e) => {
                tracing::debug!("wl_compositor not available: {}", e);
            }
        }

        match globals.bind::<ZwlrLayerShellV1, _, _>(qh, 1..=5, ()) {
            Ok(manager) => {
                tracing::debug!("Bound zwlr_layer_shell_v1");
                state.input_capture.layer_shell = Some(manager);
                protocols.wlr_layer_shell = true;
            }
            Err(e) => {
                tracing::debug!("zwlr_layer_shell_v1 not available: {}", e);
            }
        }

        match globals.bind::<ZwpPointerConstraintsV1, _, _>(qh, 1..=1, ()) {
            Ok(manager) => {
                tracing::debug!("Bound zwp_pointer_constraints_v1");
                state.input_capture.pointer_constraints = Some(manager);
                protocols.wp_pointer_constraints = true;
            }
            Err(e) => {
                tracing::debug!("zwp_pointer_constraints_v1 not available: {}", e);
            }
        }

        match globals.bind::<ZwpRelativePointerManagerV1, _, _>(qh, 1..=1, ()) {
            Ok(manager) => {
                tracing::debug!("Bound zwp_relative_pointer_manager_v1");
                state.input_capture.relative_pointer_manager = Some(manager);
                protocols.wp_relative_pointer = true;
            }
            Err(e) => {
                tracing::debug!("zwp_relative_pointer_manager_v1 not available: {}", e);
            }
        }

        // Optional: composed-text delivery for InputCapture (see
        // InputCaptureBarrierState::text_input_manager's doc comment).
        // Missing this is not fatal to InputCapture -- only skips forwarding
        // ei_text events when a real input method composes text during a
        // capture session; raw keystrokes still flow regardless.
        match globals.bind::<ZwpTextInputManagerV3, _, _>(qh, 1..=1, ()) {
            Ok(manager) => {
                tracing::debug!("Bound zwp_text_input_manager_v3");
                state.input_capture.text_input_manager = Some(manager);
                protocols.wp_text_input = true;
            }
            Err(e) => {
                tracing::debug!("zwp_text_input_manager_v3 not available: {}", e);
            }
        }

        // === Screencopy manager ===
        match globals.bind::<ZwlrScreencopyManagerV1, _, _>(qh, 1..=3, ()) {
            Ok(manager) => {
                // Track the bound version for v1/v2 vs v3 feature differences.
                // v3 adds buffer_done + linux_dmabuf events.
                let version = wayland_client::Proxy::version(&manager);
                tracing::debug!(version, "Bound zwlr_screencopy_manager_v1");
                state.screencopy.manager_version = version;
                state.screencopy.manager = Some(manager);
                protocols.wlr_screencopy = true;
            }
            Err(e) => {
                tracing::debug!("zwlr_screencopy_manager_v1 not available: {}", e);
            }
        }

        // === ext-image-copy-capture (preferred capture protocol) ===
        match globals.bind::<ExtOutputImageCaptureSourceManagerV1, _, _>(qh, 1..=1, ()) {
            Ok(manager) => {
                tracing::debug!("Bound ext_output_image_capture_source_manager_v1");
                state.ext_capture.source_manager = Some(manager);
            }
            Err(e) => {
                tracing::debug!(
                    "ext_output_image_capture_source_manager_v1 not available: {}",
                    e
                );
            }
        }

        match globals.bind::<ExtImageCopyCaptureManagerV1, _, _>(qh, 1..=1, ()) {
            Ok(manager) => {
                tracing::debug!("Bound ext_image_copy_capture_manager_v1");
                state.ext_capture.manager = Some(manager);
                protocols.ext_image_copy_capture = true;
            }
            Err(e) => {
                tracing::debug!("ext_image_copy_capture_manager_v1 not available: {}", e);
            }
        }

        // === xdg_output (real multi-monitor logical position) ===
        match globals.bind::<ZxdgOutputManagerV1, _, _>(qh, 1..=3, ()) {
            Ok(manager) => {
                tracing::debug!("Bound zxdg_output_manager_v1");
                state.xdg_output_manager = Some(manager);
            }
            Err(e) => {
                tracing::debug!("zxdg_output_manager_v1 not available: {}", e);
            }
        }

        // === Outputs and protocol detection ===
        // Scan all globals to detect protocols and bind outputs
        let contents = globals.contents();
        // (name, version) per wl_output global, not just name -- each output can
        // in principle advertise a different version, and binding needs both.
        let mut outputs_to_bind: Vec<(u32, u32)> = Vec::new();

        let mut hyprland = false;
        contents.with_list(|global_list| {
            for global in global_list {
                match global.interface.as_str() {
                    "wl_output" => {
                        outputs_to_bind.push((global.name, global.version));
                    }
                    name if name.starts_with("hyprland_") => hyprland = true,
                    "ext_image_copy_capture_manager_v1" => {
                        protocols.ext_image_copy_capture = true;
                        tracing::debug!("Found ext_image_copy_capture_manager_v1");
                    }
                    // Screencopy is bound above and its flag set there; this arm
                    // only fires when binding failed (detection only).
                    "zwlr_screencopy_manager_v1" if !protocols.wlr_screencopy => {
                        tracing::debug!("Found zwlr_screencopy_manager_v1 (not bound)");
                    }
                    // Clipboard is handled by `lamco-data-control` on its own
                    // connection, so the globals are detected here but not bound.
                    "ext_data_control_manager_v1" => {
                        protocols.ext_data_control = true;
                        tracing::debug!("Found ext_data_control_manager_v1");
                    }
                    "zwlr_data_control_manager_v1" => {
                        protocols.wlr_data_control = true;
                        tracing::debug!("Found zwlr_data_control_manager_v1");
                    }
                    _ => {}
                }
            }
        });

        protocols.output_count = outputs_to_bind.len() as u32;
        protocols.cursor_capture = protocols.ext_image_copy_capture && !hyprland;
        state.ext_capture.cursor_capture = protocols.cursor_capture;

        // Bind each wl_output global individually by its registry name.
        //
        // GlobalList::bind() (used everywhere else in this function) always binds
        // the FIRST global matching an interface -- it's designed for singletons
        // (wl_compositor, wl_seat, wl_shm), not for binding N distinct globals of
        // the same interface. Looping it here, as this code used to, silently
        // rebound the *same* first-found output on every iteration: N proxies and
        // N distinct `OutputInfo.global_name` values, but every wl_output event
        // (name/mode/geometry) all N proxies received described that one real
        // output. That's issue #70 -- multi-monitor setups got every output's
        // SourceInfo populated with the first output's name, mode and position.
        //
        // WlRegistry::bind(name, version, qh, udata) binds a *specific* global by
        // its numeric registry name -- the hotplug path below (Event::Global on
        // WlRegistry) already uses exactly this, correctly. Do the same here.
        let registry = globals.registry();
        for (name, version) in &outputs_to_bind {
            let info = Arc::new(Mutex::new(OutputInfo {
                global_name: *name,
                ..Default::default()
            }));

            let bind_version = (*version).min(4);
            let output: WlOutput = registry.bind(*name, bind_version, qh, info.clone());
            if let Some(ref xdg_output_manager) = state.xdg_output_manager {
                xdg_output_manager.get_xdg_output(&output, qh, info.clone());
            }
            state.outputs.push((output, info));
        }

        protocols
    }

    /// Get detected available protocols.
    pub fn available_protocols(&self) -> &AvailableProtocols {
        &self.available_protocols
    }

    /// Get a reference to the Wayland state.
    pub fn state(&self) -> &WaylandState {
        &self.state
    }

    /// Get a mutable reference to the Wayland state.
    pub fn state_mut(&mut self) -> &mut WaylandState {
        &mut self.state
    }

    /// Force wlr-screencopy even when ext-image-copy-capture is available.
    ///
    /// Use when the compositor advertises ext-capture but it doesn't work
    /// properly (e.g., missing SHM formats in constraints).
    pub fn set_force_wlr_screencopy(&mut self, force: bool) {
        self.force_wlr_screencopy = force;
    }

    /// Let the direct frame channel carry GPU buffers.
    ///
    /// With it on, a frame goes into a GPU buffer that the consumer imports, and
    /// arrives as [`RawFrame::dmabuf`](crate::RawFrame::dmabuf) with no pixels in
    /// `data`, whenever the compositor takes DMA-BUFs in a format an importer
    /// takes as it is. Every other frame is memory, as before, so the consumer
    /// handles both. Off by default: A consumer that reads `data` needs nothing
    /// changed.
    pub fn enable_direct_dmabuf(&mut self, enabled: bool) {
        self.state.screencopy.direct_dmabuf = enabled;
        self.state.ext_capture.direct_dmabuf = enabled;
    }

    /// Say which formats and modifiers the direct channel's consumer imports, so that GPU
    /// buffers are allocated only in those. Without it the driver picks any layout the
    /// compositor takes, which can be one the consumer would have to map through the CPU.
    pub fn set_direct_dmabuf_importable(&mut self, importable: Option<Vec<(u32, Vec<u64>)>>) {
        self.state
            .screencopy
            .direct_importable
            .clone_from(&importable);
        self.state.ext_capture.direct_importable = importable;
    }

    /// Set the ext-capture handshake timeout.
    ///
    /// If a capture session doesn't receive constraint events (`buffer_size`,
    /// `shm_format`, `done`) within this duration, the session is considered
    /// failed. Zero means no timeout (not recommended).
    pub fn set_ext_capture_handshake_timeout(&mut self, timeout: std::time::Duration) {
        self.state.ext_capture.handshake_timeout = timeout;
    }

    /// Set the minimum interval between capture requests on both capture
    /// paths (wlr-screencopy and ext-image-copy-capture). Zero (the
    /// default) disables pacing. Applies to whichever protocol is actually
    /// selected at capture-start time — set on both up front since that
    /// selection happens later, per-output, inside the event loop.
    pub fn set_min_frame_interval(&mut self, interval: std::time::Duration) {
        self.state.screencopy.set_min_frame_interval(interval);
        self.state.ext_capture.set_min_frame_interval(interval);
    }

    /// Whether wlr-screencopy frames after a capture's first wait for the
    /// output to change (`copy_with_damage`). On by default; see
    /// [`screencopy::ScreencopyState::set_copy_with_damage`] for when to turn
    /// it off. ext-image-copy-capture always works this way.
    pub fn set_screencopy_damage(&mut self, enabled: bool) {
        self.state.screencopy.set_copy_with_damage(enabled);
    }

    /// Get the queue handle for creating protocol objects.
    pub fn queue_handle(&self) -> &QueueHandle<WaylandState> {
        &self.queue_handle
    }

    /// Get the global list.
    pub fn globals(&self) -> &GlobalList {
        &self.globals
    }

    /// Get the raw Wayland connection.
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    /// Get the Wayland connection fd for async polling.
    pub fn fd(&self) -> std::os::unix::io::RawFd {
        self.connection.as_fd().as_raw_fd()
    }

    /// Flush pending Wayland requests.
    pub fn flush(&self) -> Result<()> {
        self.connection
            .flush()
            .map_err(|e| PortalError::Config(format!("Wayland flush error: {e}")))?;
        Ok(())
    }

    /// Dispatch pending Wayland events.
    pub fn dispatch_pending(&mut self) -> Result<usize> {
        let dispatched = self
            .event_queue
            .dispatch_pending(&mut self.state)
            .map_err(|e| PortalError::Config(format!("Wayland dispatch error: {e}")))?;

        // Update shared state after dispatch
        self.update_shared_state();

        Ok(dispatched)
    }

    /// Perform a blocking roundtrip.
    pub fn roundtrip(&mut self) -> Result<usize> {
        let dispatched = self
            .event_queue
            .roundtrip(&mut self.state)
            .map_err(|e| PortalError::Config(format!("Wayland roundtrip error: {e}")))?;

        // Update shared state after roundtrip
        self.update_shared_state();

        Ok(dispatched)
    }

    /// Get the shared state handle for cross-thread access.
    pub fn shared_state(&self) -> Arc<Mutex<SharedWaylandState>> {
        Arc::clone(&self.shared_state)
    }

    /// Update the shared state from the local state.
    fn update_shared_state(&mut self) {
        if let Ok(mut shared) = self.shared_state.lock() {
            shared.sources = self.state.get_sources();

            let new_zones = self.state.get_input_capture_zones();
            if new_zones != shared.zones {
                // Spec requires zone_set IDs to be safely wrappable, not
                // just monotonically increasing.
                shared.zone_set = shared.zone_set.wrapping_add(1);
                shared.zones = new_zones;
            }

            if shared.keyboard_keymap.is_none()
                && let Some(keymap) = self.state.input_capture.pending_keymap.take()
            {
                shared.keyboard_keymap = Some(keymap);
            }

            // Single-active-lock invariant: a locked wl_pointer stops
            // emitting motion, so at most one barrier surface across the
            // whole process can have a live relative_pointer at once.
            shared.active_capture_cursor = self
                .state
                .input_capture
                .surfaces
                .values()
                .find(|s| s.relative_pointer.is_some())
                .and_then(|s| {
                    s.last_cursor_position
                        .map(|(x, y)| (s.session_id.clone(), x, y))
                });
        }
    }

    /// Compute the next `poll()` timeout in milliseconds.
    ///
    /// Capped at 100ms (the original fixed timeout). Shortened to the time
    /// remaining until the earliest paced capture request is due, so
    /// `set_min_frame_interval` pacing isn't coarsened by the poll cap when
    /// nothing else is waking the loop (a deferred request produces no
    /// Wayland socket traffic of its own to poll on).
    fn next_pump_wakeup_ms(&self) -> i32 {
        let now = std::time::Instant::now();
        [
            self.state.screencopy.next_pump_wakeup(),
            self.state.ext_capture.next_pump_wakeup(),
        ]
        .into_iter()
        .flatten()
        .map(|due| due.saturating_duration_since(now).as_millis() as i32)
        .min()
        .map_or(100, |ms| ms.clamp(1, 100))
    }

    /// A socket that gets a byte whenever a stream starts or stops, when
    /// frames go to `PipeWire` streams.
    fn watch_stream_changes(&self) -> Option<UnixStream> {
        let capture = &self.state.ext_capture;
        let pipewire = capture.pipewire.as_ref()?;
        if capture.frame_tx.is_some() {
            return None;
        }
        let (read, write) = UnixStream::pair().ok()?;
        read.set_nonblocking(true).ok()?;
        write.set_nonblocking(true).ok()?;
        pipewire.wake_on_stream_changes(write);
        Some(read)
    }

    /// Spawn a Wayland event loop on the current thread.
    ///
    /// This consumes the WaylandConnection and runs it in a blocking loop,
    /// dispatching events as they arrive. The shared state is updated after
    /// each dispatch cycle, and capture commands are processed.
    ///
    /// # Arguments
    ///
    /// * `stop` - Atomic flag to signal the loop to stop.
    /// * `capture_rx` - Receiver for capture commands from backends.
    ///
    /// Call this from a dedicated `std::thread::spawn` — NOT from tokio,
    /// because `EventQueue` is `!Send` and must stay on the creating thread.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "ownership transfer required for thread safety — these are moved into the spawned thread"
    )]
    pub fn run_event_loop(
        mut self,
        stop: Arc<AtomicBool>,
        capture_rx: mpsc::Receiver<CaptureCommand>,
    ) {
        tracing::info!("Starting Wayland event loop");
        let ended = self.serve_events(&stop, &capture_rx);
        tracing::info!("Wayland event loop stopped");
        // A consumer that only sees frames stop can't tell a still screen from a compositor that
        // is gone, and would keep its client on the last picture. This thread is no async task,
        // so the send may wait for room: The event must not be the one that is dropped.
        if let Err(reason) = ended
            && let Some(health_tx) = &self.health_tx
        {
            let _ = health_tx
                .blocking_send(crate::health::PortalHealthEvent::CompositorDisconnected { reason });
        }
    }

    /// The event loop itself, until `stop` is set. The error says how the
    /// connection to the compositor ended.
    fn serve_events(
        &mut self,
        stop: &AtomicBool,
        capture_rx: &mpsc::Receiver<CaptureCommand>,
    ) -> std::result::Result<(), String> {
        self.state.transient_output.defer_create_replies = true;

        let fd = self.connection.as_fd().as_raw_fd();
        let stream_changes = self.watch_stream_changes();

        while !stop.load(Ordering::Relaxed) {
            // Poll the Wayland fd, capped at 100ms but shortened when a
            // paced capture (see `set_min_frame_interval`) is due to fire
            // sooner — otherwise the fixed 100ms cap would coarsen pacing
            // for any interval tighter than that (e.g. 30fps ≈ 33ms).
            let poll_timeout_ms = self.next_pump_wakeup_ms();
            // The compositor's socket, and the stream changes when there are
            // streams to follow; poll() skips a negative descriptor.
            let mut pollfds = [
                libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: stream_changes.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];

            // SAFETY: pollfds is a valid local array of the length passed, and the
            // timeout is a small non-negative millisecond value computed above.
            #[expect(
                unsafe_code,
                reason = "poll() is a standard POSIX syscall with a valid local pollfd array"
            )]
            let poll_result = unsafe { libc::poll(pollfds.as_mut_ptr(), 2, poll_timeout_ms) };

            if poll_result < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                tracing::error!("Wayland event loop poll error: {}", err);
                return Err(format!("poll failed: {err}"));
            }

            // Process capture commands from backends
            self.process_capture_commands(capture_rx);

            // Process InputCapture barrier-surface commands, if configured
            self.process_input_capture_commands();

            // Check for ext-capture handshake timeouts
            let timeout = self.state.ext_capture.handshake_timeout;
            let timed_out = self.state.ext_capture.check_handshake_timeouts(timeout);
            for node_id in timed_out {
                self.state.ext_capture.stop_capture(node_id);
            }

            // Issue any deferred (paced) capture requests that are now due.
            // No-op when pacing is disabled (min_frame_interval == 0).
            self.state
                .screencopy
                .pump_paced_requests(&self.queue_handle);
            self.state
                .ext_capture
                .pump_paced_requests(&self.queue_handle);

            // Read new events from the Wayland socket into the internal buffer,
            // then dispatch them to handlers. prepare_read() + read_events()
            // is required — dispatch_pending() alone only processes events
            // already in the buffer from previous reads.
            if pollfds[1].revents & libc::POLLIN != 0
                && let Some(mut changes) = stream_changes.as_ref()
            {
                let mut bytes = [0; 64];
                while matches!(changes.read(&mut bytes), Ok(n) if n > 0) {}
            }

            if pollfds[0].revents & libc::POLLIN != 0
                && let Some(guard) = self.event_queue.prepare_read()
            {
                match guard.read() {
                    Ok(_) => {}
                    // WouldBlock can occur if another thread consumed the
                    // pending data between poll() and read(). This is benign
                    // — wayland-client's own blocking_read() handles it the
                    // same way (returns Ok(0) and lets the caller retry).
                    Err(wayland_client::backend::WaylandError::Io(ref e))
                        if e.kind() == std::io::ErrorKind::WouldBlock =>
                    {
                        tracing::trace!("Wayland read returned WouldBlock, retrying");
                    }
                    Err(e) => {
                        tracing::error!("Wayland read_events error: {}", e);
                        return Err(format!("reading from the compositor failed: {e}"));
                    }
                }
            }

            match self.event_queue.dispatch_pending(&mut self.state) {
                Ok(_) => {
                    self.update_shared_state();
                    self.state.transient_output.flush_ready_creates(
                        &self.state.outputs,
                        self.state.xdg_output_manager.is_some(),
                    );
                }
                Err(e) => {
                    tracing::error!("Wayland dispatch error: {}", e);
                    return Err(format!("dispatching the compositor's events failed: {e}"));
                }
            }

            self.state.screencopy.sync_activity(&self.queue_handle);
            self.state.ext_capture.sync_activity(&self.queue_handle);

            // Flush outgoing requests
            match self.connection.flush() {
                Ok(()) => {}
                Err(wayland_client::backend::WaylandError::Io(ref e))
                    if e.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    tracing::trace!("Wayland flush returned WouldBlock, will retry next cycle");
                }
                Err(e) => {
                    tracing::error!("Wayland flush error: {}", e);
                    return Err(format!("writing to the compositor failed: {e}"));
                }
            }
        }

        Ok(())
    }

    /// Check if the ext-image-copy-capture protocol is available.
    fn has_ext_capture(&self) -> bool {
        self.state.ext_capture.manager.is_some() && self.state.ext_capture.source_manager.is_some()
    }

    /// Find a WlOutput matching the given global name.
    fn find_output(&self, output_global_name: u32) -> Option<WlOutput> {
        self.state.outputs.iter().find_map(|(output, info)| {
            let info = info.lock().ok()?;
            if info.global_name == output_global_name {
                Some(output.clone())
            } else {
                None
            }
        })
    }

    /// The current mode of the output with the given global name, once its
    /// first `done` has arrived.
    fn output_mode(&self, output_global_name: u32) -> Option<(u32, u32)> {
        self.state.outputs.iter().find_map(|(_, info)| {
            let info = info.lock().ok()?;
            (info.global_name == output_global_name && info.done)
                .then_some((info.width, info.height))
        })
    }

    /// Process pending capture commands from backends.
    ///
    /// Routes to ext-image-copy-capture when available, falling back to
    /// wlr-screencopy.
    #[expect(
        clippy::too_many_lines,
        reason = "command dispatch across capture, screenshot, and transient output"
    )]
    fn process_capture_commands(&mut self, capture_rx: &mpsc::Receiver<CaptureCommand>) {
        let use_ext = self.has_ext_capture() && !self.force_wlr_screencopy;

        while let Ok(cmd) = capture_rx.try_recv() {
            match cmd {
                CaptureCommand::StartCapture {
                    output_global_name,
                    node_id,
                    width: _,
                    height: _,
                    cursor_mode,
                } => {
                    let output = self.find_output(output_global_name);
                    let mode = self.output_mode(output_global_name);
                    match output {
                        Some(output) => {
                            if use_ext {
                                self.state.ext_capture.start_capture(
                                    &self.queue_handle,
                                    output,
                                    output_global_name,
                                    node_id,
                                    cursor_mode,
                                );
                                if let Some((w, h)) = mode {
                                    self.state.ext_capture.note_output_mode(node_id, w, h);
                                }
                            } else {
                                if cursor_mode == CursorMode::Metadata {
                                    tracing::warn!(
                                        node_id,
                                        "wlr-screencopy has no cursor capture: This stream carries no pointer"
                                    );
                                }
                                self.state.screencopy.start_capture(
                                    &self.queue_handle,
                                    output,
                                    output_global_name,
                                    node_id,
                                    cursor_mode,
                                );
                                if let Some((w, h)) = mode {
                                    self.state.screencopy.note_output_mode(node_id, w, h);
                                }
                            }
                        }
                        None => {
                            tracing::error!(
                                output_global_name,
                                "Cannot start capture: output not found"
                            );
                        }
                    }
                }
                CaptureCommand::SetDirectDmabuf { enabled } => {
                    self.enable_direct_dmabuf(enabled);
                }
                CaptureCommand::SetDirectDmabufImportable { importable } => {
                    self.set_direct_dmabuf_importable(importable);
                }
                CaptureCommand::StopCapture { node_id } => {
                    if use_ext {
                        self.state.ext_capture.stop_capture(node_id);
                    } else {
                        self.state.screencopy.stop_capture(node_id);
                    }
                }
                CaptureCommand::CreateTransientOutput { config, reply } => {
                    self.state
                        .transient_output
                        .create_output(&config, &self.queue_handle, reply);
                }
                CaptureCommand::ReconfigureTransientOutput {
                    global_name,
                    config,
                    reply,
                } => {
                    self.state
                        .transient_output
                        .reconfigure_output(global_name, &config, reply);
                }
                CaptureCommand::DestroyTransientOutput { global_name } => {
                    self.state.transient_output.destroy_output(global_name);
                }
                CaptureCommand::QueryOutputInfo { global_name, reply } => {
                    let info = self.state.outputs.iter().find_map(|(_, info)| {
                        let guard = info.lock().ok()?;
                        if guard.global_name != global_name {
                            return None;
                        }
                        Some(crate::types::SourceInfo {
                            id: guard.global_name,
                            name: guard
                                .name
                                .clone()
                                .unwrap_or_else(|| format!("output-{global_name}")),
                            description: guard.description.clone().unwrap_or_default(),
                            width: guard.width,
                            height: guard.height,
                            refresh_rate: guard.refresh,
                            x: guard.x,
                            y: guard.y,
                            scale: guard.scale,
                            source_type: crate::types::SourceType::Monitor,
                        })
                    });
                    let _ = reply.send(info);
                }
                CaptureCommand::CaptureScreenshot {
                    output_global_name,
                    reply,
                } => {
                    let output = self.find_output(output_global_name);
                    match output {
                        Some(output) => {
                            if use_ext {
                                self.state.ext_capture.start_screenshot(
                                    &self.queue_handle,
                                    output,
                                    output_global_name,
                                    reply,
                                );
                            } else {
                                self.state.screencopy.start_screenshot(
                                    &self.queue_handle,
                                    output,
                                    output_global_name,
                                    reply,
                                );
                            }
                        }
                        None => {
                            let _ =
                                reply.send(Err(format!("Output not found: {output_global_name}")));
                        }
                    }
                }
            }
        }
    }

    /// Process pending InputCapture barrier-surface commands.
    ///
    /// No-op if [`Self::create_input_capture_channel`] was never called
    /// (`input_capture_rx` is `None`). Drains the channel into an owned
    /// `Vec` first (rather than holding a borrow of `self.input_capture_rx`
    /// across the loop body) so the loop body is free to mutate
    /// `self.state` without fighting the borrow checker over disjoint
    /// field access.
    fn process_input_capture_commands(&mut self) {
        let Some(rx) = &self.input_capture_rx else {
            return;
        };
        let commands: Vec<InputCaptureCommand> = rx.try_iter().collect();

        for cmd in commands {
            match cmd {
                InputCaptureCommand::CreateBarrierSurfaces {
                    session_id,
                    barriers,
                    grab_keyboard,
                } => {
                    let zones = self.state.get_input_capture_zones_with_output();
                    let outputs = self.state.outputs.clone();
                    let find_output = move |global_name: u32| -> Option<WlOutput> {
                        outputs.iter().find_map(|(output, info)| {
                            let info = info.lock().ok()?;
                            (info.global_name == global_name).then(|| output.clone())
                        })
                    };
                    self.state.input_capture.create_barrier_surfaces(
                        &self.queue_handle,
                        &session_id,
                        &barriers,
                        &zones,
                        find_output,
                        grab_keyboard,
                    );
                }
                InputCaptureCommand::DestroySession { session_id } => {
                    self.state.input_capture.destroy_session(&session_id);
                }
                InputCaptureCommand::ReleaseActiveLock { session_id } => {
                    self.state.input_capture.release_active_locks(&session_id);
                }
            }
        }
    }

    /// Spawn the Wayland event loop on a dedicated OS thread.
    ///
    /// Returns a stop flag, the shared Wayland state, a capture command sender,
    /// and the thread join handle. The connection is consumed and moved to the new thread.
    ///
    /// The `pipewire` manager is given to the event loop so it can send
    /// captured frames directly to PipeWire streams without an extra hop.
    pub fn spawn_event_loop(
        self,
        pipewire: Arc<PipeWireManager>,
    ) -> (
        Arc<AtomicBool>,
        Arc<Mutex<SharedWaylandState>>,
        mpsc::Sender<CaptureCommand>,
        thread::JoinHandle<()>,
    ) {
        self.spawn_event_loop_with_frame_channel(pipewire, None)
    }

    /// Spawn the event loop with an optional direct frame channel.
    ///
    /// When `frame_tx` is provided, screencopy frames are sent through this
    /// channel instead of PipeWire. This bypasses PipeWire buffer sharing
    /// which doesn't work across separate PipeWire connections.
    /// Return type for `spawn_event_loop_with_frame_channel`.
    pub fn spawn_event_loop_with_frame_channel(
        mut self,
        pipewire: Arc<PipeWireManager>,
        frame_tx: Option<std::sync::mpsc::Sender<crate::wayland::screencopy::RawFrame>>,
    ) -> (
        Arc<AtomicBool>,
        Arc<Mutex<SharedWaylandState>>,
        mpsc::Sender<CaptureCommand>,
        thread::JoinHandle<()>,
    ) {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let shared = self.shared_state();
        let (capture_tx, capture_rx) = mpsc::channel();

        // Give the PipeWire manager to the capture states so the event loop
        // can send frame data directly to PipeWire.
        self.state.screencopy.pipewire = Some(Arc::clone(&pipewire));
        self.state.ext_capture.pipewire = Some(pipewire);

        // Wire direct frame channel if provided. Both screencopy and
        // ext_capture take a sender so the active path delivers in-process
        // regardless of which protocol the compositor selected for us.
        self.state.screencopy.frame_tx.clone_from(&frame_tx);
        self.state.ext_capture.frame_tx = frame_tx;

        // Wire health sender if set
        if let Some(ref health_tx) = self.health_tx {
            self.state.screencopy.health_tx = Some(health_tx.clone());
            self.state.ext_capture.health_tx = Some(health_tx.clone());
        }

        tracing::debug!(
            timeout_ms = self.state.ext_capture.handshake_timeout.as_millis() as u64,
            "ext-capture handshake timeout configured"
        );

        #[expect(clippy::expect_used, reason = "thread spawn failure is unrecoverable")]
        let handle = thread::Builder::new()
            .name("wayland-event-loop".to_string())
            .spawn(move || {
                self.run_event_loop(stop_clone, capture_rx);
            })
            .expect("Failed to spawn Wayland event loop thread");

        (stop, shared, capture_tx, handle)
    }
}
