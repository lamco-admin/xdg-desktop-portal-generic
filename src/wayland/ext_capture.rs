//! ext-image-copy-capture frame capture state and session management.
//!
//! This module manages the frame capture loop for `ext-image-copy-capture-v1`,
//! the preferred screen capture protocol. Unlike wlr-screencopy (which is
//! stateless per-frame), this protocol uses sessions with explicit buffer
//! constraint negotiation.
//!
//! # Lifecycle
//!
//! 1. Bind `ext_output_image_capture_source_manager_v1` + `ext_image_copy_capture_manager_v1`
//! 2. Create a source from a `wl_output`
//! 3. Create a session from the source → receive `buffer_size`, `shm_format`, `done`
//! 4. For each frame:
//!    a. `session.create_frame()` → new frame object
//!    b. `frame.attach_buffer(wl_buffer)` — using SHM buffer matching constraints
//!    c. `frame.damage_buffer(0, 0, width, height)` for a buffer that doesn't
//!    hold a finished frame
//!    d. `frame.capture()` — tell compositor to fill the buffer
//!    e. Wait for `ready` or `failed` event
//!    f. On `ready`: read pixels, send to PipeWire, destroy frame, go to 4a
//!    g. On `failed`: handle error, destroy frame
//! 5. `session.destroy()` to stop
//!
//! The `stopped` event on the session means the compositor tore down the
//! session (e.g., output removed). We must recreate the session if needed.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use lamco_frame_orientation::{FrameTransform, OrientationClaim};
use wayland_client::{
    QueueHandle,
    protocol::{
        wl_output::WlOutput,
        wl_pointer::WlPointer,
        wl_shm::{self, WlShm},
    },
};
use wayland_protocols::{
    ext::{
        image_capture_source::v1::client::{
            ext_image_capture_source_v1::ExtImageCaptureSourceV1,
            ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
        },
        image_copy_capture::v1::client::{
            ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1,
            ext_image_copy_capture_manager_v1::{self, ExtImageCopyCaptureManagerV1},
            ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
        },
    },
    wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};

use super::{
    cursor::{CursorCapture, CursorImageKey, CursorSessionKey, FrameCursor},
    dispatch::WaylandState,
    frame_data::{DirectPool, FrameData},
    lent::{Importers, LentBuffers},
    pacing::{self, Schedule},
    screencopy::{BufferFormatInfo, ShmFrameBuffer, content_age},
};
use crate::{
    pipewire::{Lend, PipeWireManager},
    types::{CursorMode, DamageRect},
    wayland::ScreenshotData,
};

/// Counter for generating unique screenshot capture IDs in the ext protocol.
/// Uses a different high range from screencopy to avoid collision.
static EXT_SCREENSHOT_ID_COUNTER: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0xA000_0000);

/// Buffer constraints received from the session's constraint negotiation.
///
/// Collected from `buffer_size` and `shm_format` events before the session
/// `done` event.
#[derive(Debug, Clone, Default)]
pub struct BufferConstraints {
    /// Width in pixels (from `buffer_size` event).
    pub width: u32,
    /// Height in pixels (from `buffer_size` event).
    pub height: u32,
    /// Supported SHM formats (from `shm_format` events).
    pub shm_formats: Vec<u32>,
    /// What the compositor takes as DMA-BUFs (from `dmabuf_device` and
    /// `dmabuf_format` events).
    pub(crate) dmabuf: crate::dmabuf::DmabufConstraints,
    /// Whether constraints are complete (received `done`).
    pub done: bool,
}

impl BufferConstraints {
    /// A constraint arriving after `done` starts a new round: The compositor
    /// sends the whole set again, so what was there goes.
    fn begin_round(&mut self) {
        if self.done {
            *self = Self::default();
        }
    }

    /// Pick the best SHM format from the offered formats.
    ///
    /// Prefers ARGB8888, then XRGB8888, then the first offered format.
    pub fn pick_format(&self) -> Option<BufferFormatInfo> {
        if self.shm_formats.is_empty() || self.width == 0 || self.height == 0 {
            return None;
        }

        // Prefer ARGB8888 (format 0) then XRGB8888 (format 1)
        let format_raw = if self
            .shm_formats
            .contains(&(wl_shm::Format::Argb8888 as u32))
        {
            wl_shm::Format::Argb8888 as u32
        } else if self
            .shm_formats
            .contains(&(wl_shm::Format::Xrgb8888 as u32))
        {
            wl_shm::Format::Xrgb8888 as u32
        } else {
            self.shm_formats[0]
        };

        // Calculate stride: 4 bytes per pixel for ARGB/XRGB formats.
        // For other formats, default to 4 bpp (most common SHM formats are 32-bit).
        let bytes_per_pixel = 4u32;
        let stride = self.width * bytes_per_pixel;

        Some(BufferFormatInfo {
            format: match format_raw {
                x if x == wl_shm::Format::Argb8888 as u32 => wl_shm::Format::Argb8888,
                x if x == wl_shm::Format::Xrgb8888 as u32 => wl_shm::Format::Xrgb8888,
                x if x == wl_shm::Format::Abgr8888 as u32 => wl_shm::Format::Abgr8888,
                x if x == wl_shm::Format::Xbgr8888 as u32 => wl_shm::Format::Xbgr8888,
                _ => wl_shm::Format::Argb8888, // fallback
            },
            format_raw,
            width: self.width,
            height: self.height,
            stride,
        })
    }
}

/// A finished frame, as the ready handler delivers it.
struct Finished {
    data: FrameData,
    width: u32,
    height: u32,
    stride: u32,
    format_raw: u32,
    is_screenshot: bool,
    damage_regions: Vec<DamageRect>,
    claim: OrientationClaim,
    /// The stream buffer to queue, when the frame went into one.
    borrowed: Option<u64>,
    /// Whether the frame went straight into a buffer its consumer reads.
    in_place: bool,
    /// The frame as a GPU buffer, in which case `data` is empty.
    dmabuf: Option<super::frame_data::DmaFrame>,
}

/// State for one active ext-image-copy-capture session.
pub struct ActiveExtCapture {
    /// The wl_output being captured.
    pub output: WlOutput,
    /// Output global name (for logging/matching).
    pub output_global_name: u32,
    /// PipeWire stream node ID to deliver frames to.
    pub node_id: u32,
    /// The capture source object.
    pub source: ExtImageCaptureSourceV1,
    /// The capture session object.
    pub session: ExtImageCopyCaptureSessionV1,
    /// Buffer constraints from session negotiation.
    pub constraints: BufferConstraints,
    /// The allocated SHM buffer (reused across frames).
    pub shm_buffer: Option<ShmFrameBuffer>,
    /// The currently pending frame (waiting for ready/failed).
    pub pending_frame: Option<ExtImageCopyCaptureFrameV1>,
    /// Damage regions accumulated from `damage` events since the current
    /// frame's `capture()` request, applied (and cleared) on `ready`. A
    /// frame can carry multiple `damage` events before `ready`, per spec.
    pub pending_damage: Vec<DamageRect>,
    /// What the current frame's `transform` event says about its rows, kept
    /// until `ready`.
    pending_claim: OrientationClaim,
    /// Whether the session has been stopped by the compositor.
    pub stopped: bool,
    /// Nothing takes the stream's frames, so there's no session until
    /// something does.
    idle: bool,
    /// The stream buffers the compositor writes into.
    lent: LentBuffers,
    /// The buffers lent to the direct channel.
    direct: DirectPool,
    /// The stream buffer the pending frame goes into.
    borrowed: Option<u64>,
    /// The next frame waits for the consumer to give a buffer back.
    awaiting_buffer: bool,
    /// The stream's buffer generation when this session began.
    stream_generation: Option<u64>,
    /// If set, this is a one-shot screenshot capture.
    pub screenshot_reply:
        Option<tokio::sync::oneshot::Sender<std::result::Result<ScreenshotData, String>>>,
    /// When this capture session was created. Used for handshake timeout detection.
    pub created_at: Instant,
    /// Whether the handshake timeout has already been reported for this session.
    pub timeout_reported: bool,
    /// When the current frame capture was initiated (for latency measurement).
    pub capture_started: Option<Instant>,
    /// The pending frame's `presentation_time`, if the compositor has sent it.
    pub pending_presentation_time: Option<Duration>,
    /// When the next frame may be asked for.
    schedule: Schedule,
    /// Captures that have failed since the last frame.
    failures: u32,
    /// Whether the session paints the cursor into frames, kept so a restart
    /// asks for the same.
    paint_cursors: bool,
    /// The output's mode (`wl_output.mode`, in pixels) when this capture last
    /// saw it, so a later `done` can tell a real mode change from a repeat.
    output_mode: Option<(u32, u32)>,
    /// The name of the captured output while it's gone, to find it by when it returns.
    lost_output: Option<String>,
    /// Whether this stream carries the pointer as metadata (`Metadata` mode).
    cursor_metadata: bool,
    /// The pointer's cursor session, while the seat has a pointer.
    cursor: Option<CursorCapture>,
    /// The last content frame's transform, size and format, which a
    /// cursor-only update describes itself with.
    last_content: Option<(FrameTransform, u32, u32, u32)>,
    /// The pointer changed since the last frame or update that carried it.
    cursor_dirty: bool,
    /// The earliest the next cursor-only update goes out.
    next_cursor_due: Instant,
}

impl ActiveExtCapture {
    /// Create a frame for the session, attach a buffer and ask for the
    /// capture: Into the stream buffer lent, or into memory of our own.
    ///
    /// Returns the lent buffer's id when the compositor couldn't be given it,
    /// to be handed back.
    fn send_frame_request(
        &mut self,
        node_id: u32,
        lend: Lend,
        importers: Importers<'_>,
        qh: &QueueHandle<WaylandState>,
    ) -> Option<u64> {
        let frame = self.session.create_frame(qh, node_id);
        let mut unused = None;
        if let Some(buf) = &mut self.shm_buffer {
            let lent = match lend {
                Lend::Buffer {
                    id,
                    generation,
                    memory,
                } => {
                    let borrowed =
                        self.lent
                            .borrow(importers, qh, id, generation, &memory, &buf.format);
                    if borrowed.is_none() {
                        unused = Some(id);
                    }
                    borrowed.map(|borrowed| (id, borrowed))
                }
                _ => None,
            };
            if let Some((id, (buffer, declare))) = lent {
                frame.attach_buffer(&buffer);
                tracing::trace!(
                    node_id,
                    rects = declare.len(),
                    "Declaring what the buffer lacks"
                );
                for rect in declare {
                    frame.damage_buffer(rect.x, rect.y, rect.width, rect.height);
                }
                self.borrowed = Some(id);
            } else {
                frame.attach_buffer(&buf.buffer);
                if let Some((width, height)) = buf.begin_capture() {
                    frame.damage_buffer(0, 0, width, height);
                }
            }
            self.capture_started = Some(Instant::now());
            self.pending_presentation_time = None;
            frame.capture();
            tracing::trace!(node_id, "Sent ext frame capture request");
        }
        self.pending_frame = Some(frame);
        unused
    }

    /// Whether only pacing holds this capture's next frame back. A session
    /// still waiting for its buffer constraints, a new one or one restarted for
    /// a mode change, gets its first frame from `on_session_done` once they're
    /// in; a frame asked for before then would have no buffer to go into.
    fn held_back_by_pacing(&self) -> bool {
        !self.stopped
            && !self.idle
            && self.constraints.done
            && self.pending_frame.is_none()
            && self.screenshot_reply.is_none()
    }
}

/// Whether an output's newly announced mode means its captures must restart:
/// only when a mode was known and it differs. The first announcement is a
/// baseline. Compared with the last announced mode and never with the buffer
/// size, which differs on a rotated output and would restart it every time.
pub(super) fn mode_changed(known: Option<(u32, u32)>, announced: (u32, u32)) -> bool {
    matches!(known, Some(prev) if prev != announced)
}

/// Central ext-image-copy-capture state, stored in WaylandState.
#[derive(Default)]
pub struct ExtCaptureState {
    /// The capture manager global.
    pub manager: Option<ExtImageCopyCaptureManagerV1>,
    /// The output source manager global.
    pub source_manager: Option<ExtOutputImageCaptureSourceManagerV1>,
    /// Active captures, keyed by PipeWire node ID.
    pub captures: HashMap<u32, ActiveExtCapture>,
    /// The seat's pointer, which cursor sessions capture.
    pointer: Option<WlPointer>,
    /// Whether the compositor captures the pointer usably, see
    /// [`super::globals::AvailableProtocols::cursor_capture`].
    pub cursor_capture: bool,
    /// Reference to the PipeWire manager for sending frame data.
    pub pipewire: Option<Arc<PipeWireManager>>,
    /// Direct frame channel for in-process consumers (bypasses PipeWire).
    /// Mirrors `ScreencopyState::frame_tx` — when set, frames are routed
    /// here instead of through PipeWire's buffer pool. Required for the
    /// embedded portal-generic deployment in lamco-rdp-server (PipeWire's
    /// buffer pointers can't be shared across separate connections).
    pub frame_tx: Option<std::sync::mpsc::Sender<super::screencopy::RawFrame>>,
    /// Whether the direct channel's consumer takes GPU buffers.
    pub direct_dmabuf: bool,
    /// The formats and modifiers the consumer imports, when it says: GPU buffers are then
    /// allocated only in those.
    pub direct_importable: Option<Vec<(u32, Vec<u64>)>>,
    /// Reference to the wl_shm global for buffer allocation.
    pub shm: Option<WlShm>,
    /// The `zwp_linux_dmabuf_v1` global, which turns a dma-buf into a
    /// `wl_buffer`.
    pub linux_dmabuf: Option<ZwpLinuxDmabufV1>,
    /// Handshake timeout for constraint events (0 = no timeout).
    pub handshake_timeout: Duration,
    /// Total frames delivered (for periodic logging and health).
    pub frame_count: u64,
    /// Subset of `frame_count` for which a frame was successfully sent on
    /// the direct frame channel. Symmetric with
    /// `ScreencopyState::frames_sent_to_channel`.
    pub frames_sent_to_channel: u64,
    /// Health event sender for capture metrics.
    pub health_tx: Option<crate::health::HealthSender>,
    /// Minimum wall-clock interval between successive frame captures.
    /// Zero (the default) disables pacing entirely. See
    /// `ScreencopyState::min_frame_interval` for the full rationale — the
    /// same unpaced-request waste applies here; ext-image-copy-capture
    /// compositors have simply not been observed to trigger it yet.
    min_frame_interval: Duration,
}

impl ExtCaptureState {
    /// Set the minimum interval between capture requests. Zero disables
    /// pacing (default). Call before the event loop starts processing
    /// frames for this to take effect from the first paced request.
    pub fn set_min_frame_interval(&mut self, interval: Duration) {
        self.min_frame_interval = interval;
    }
    /// Start capturing an output via the ext protocol.
    ///
    /// Creates a source from the output, then a session from the source.
    /// The session will emit buffer constraint events, then `done`, at which
    /// point we allocate a buffer and begin the frame capture loop.
    pub fn start_capture(
        &mut self,
        qh: &QueueHandle<WaylandState>,
        output: WlOutput,
        output_global_name: u32,
        node_id: u32,
        cursor_mode: CursorMode,
    ) {
        let paint_cursors = cursor_mode == CursorMode::Embedded;
        let Some(source_manager) = &self.source_manager else {
            tracing::error!("Cannot start ext capture: source manager not bound");
            return;
        };
        let Some(manager) = &self.manager else {
            tracing::error!("Cannot start ext capture: capture manager not bound");
            return;
        };

        tracing::info!(
            node_id,
            output = output_global_name,
            paint_cursors,
            "Starting ext-image-copy-capture"
        );

        // Create an image capture source from the output.
        // User data is the node_id for routing events.
        tracing::trace!(
            node_id,
            output = output_global_name,
            "ext capture: → source_manager.create_source(output)"
        );
        let source = source_manager.create_source(&output, qh, node_id);

        // Create a capture session from the source.
        let options = if paint_cursors {
            ext_image_copy_capture_manager_v1::Options::PaintCursors
        } else {
            ext_image_copy_capture_manager_v1::Options::empty()
        };
        tracing::trace!(
            node_id,
            paint_cursors,
            ?options,
            "ext capture: → manager.create_session(source, options) — now awaiting buffer_size + shm_format + done events from compositor"
        );
        let session = manager.create_session(&source, options, qh, node_id);

        let capture = ActiveExtCapture {
            output,
            output_global_name,
            node_id,
            source,
            session,
            constraints: BufferConstraints::default(),
            shm_buffer: None,
            pending_frame: None,
            pending_damage: Vec::new(),
            pending_claim: OrientationClaim::Unknown,
            stopped: false,
            idle: false,
            lent: LentBuffers::default(),
            direct: DirectPool::default(),
            borrowed: None,
            awaiting_buffer: false,
            stream_generation: None,
            screenshot_reply: None,
            created_at: Instant::now(),
            timeout_reported: false,
            capture_started: None,
            pending_presentation_time: None,
            schedule: Schedule::new(Instant::now()),
            failures: 0,
            paint_cursors,
            output_mode: None,
            lost_output: None,
            cursor_metadata: cursor_mode == CursorMode::Metadata,
            cursor: None,
            last_content: None,
            cursor_dirty: false,
            next_cursor_due: Instant::now(),
        };

        self.captures.insert(node_id, capture);
        self.attach_cursor(node_id, qh);
    }

    /// Record the mode the captured output has now, as the baseline a later
    /// change is measured against. Called right after [`Self::start_capture`].
    pub(crate) fn note_output_mode(&mut self, node_id: u32, width: u32, height: u32) {
        if let Some(capture) = self.captures.get_mut(&node_id)
            && width > 0
            && height > 0
        {
            capture.output_mode = Some((width, height));
        }
    }

    /// The output `output_global_name` announced its mode (a `wl_output.done`).
    ///
    /// When the mode really changed, every continuous capture of that output
    /// starts a new session, which the compositor must answer with the
    /// current buffer constraints. Hyprland sends an existing session no new
    /// constraints on a mode change and keeps the pending frame waiting for
    /// damage, so the first frame at the new size came only once something on
    /// screen moved (51 s on a still desktop). A compositor that does send
    /// them loses one frame's worth of latency at most.
    pub(crate) fn on_output_mode(
        &mut self,
        output_global_name: u32,
        width: u32,
        height: u32,
        qh: &QueueHandle<WaylandState>,
    ) {
        if width == 0 || height == 0 {
            return;
        }
        let mut restart = Vec::new();
        for capture in self.captures.values_mut() {
            if capture.output_global_name != output_global_name
                || capture.screenshot_reply.is_some()
                || capture.stopped
            {
                continue;
            }
            if mode_changed(capture.output_mode, (width, height)) {
                restart.push(capture.node_id);
            }
            capture.output_mode = Some((width, height));
        }
        for node_id in restart {
            tracing::info!(
                node_id,
                output = output_global_name,
                width,
                height,
                "Output mode changed: restarting the ext capture session for its new constraints"
            );
            self.restart_session(node_id, qh);
        }
    }

    /// The output `output_global_name` was removed: Its captures have no session
    /// until it returns.
    pub(crate) fn on_output_removed(&mut self, output_global_name: u32, output_name: &str) {
        let lost: Vec<u32> = self
            .captures
            .values()
            .filter(|c| c.output_global_name == output_global_name && c.lost_output.is_none())
            .map(|c| c.node_id)
            .collect();
        for node_id in lost {
            self.on_session_stopped(node_id);
            let Some(capture) = self.captures.get_mut(&node_id) else {
                continue;
            };
            capture.lost_output = Some(output_name.to_owned());
            tracing::warn!(
                node_id,
                output = output_name,
                "Captured output removed: waiting for it to return"
            );
        }
    }

    /// An output named `output_name` is ready: Captures that lost an output of
    /// that name continue on it.
    pub(crate) fn on_output_ready(
        &mut self,
        output: &WlOutput,
        output_global_name: u32,
        output_name: &str,
        mode: (u32, u32),
        qh: &QueueHandle<WaylandState>,
    ) {
        let mut returned = Vec::new();
        for capture in self.captures.values_mut() {
            if capture.lost_output.as_deref() == Some(output_name) {
                capture.lost_output = None;
                capture.stopped = false;
                capture.output = output.clone();
                capture.output_global_name = output_global_name;
                capture.output_mode = Some(mode);
                capture.failures = 0;
                returned.push((capture.node_id, capture.idle));
            }
        }
        for (node_id, idle) in returned {
            tracing::info!(
                node_id,
                output = output_name,
                "Captured output returned: continuing on it"
            );
            if !idle {
                self.begin_session(node_id, qh);
            }
        }
    }

    /// Replace a capture's session (and source) with new ones on the same
    /// output, keeping its node ID and options. An idle capture has none to
    /// replace and gets new ones when it resumes.
    fn restart_session(&mut self, node_id: u32, qh: &QueueHandle<WaylandState>) {
        if self.captures.get(&node_id).is_some_and(|c| !c.idle) {
            self.end_session(node_id);
            self.begin_session(node_id, qh);
        }
    }

    /// Destroy a capture's frame, cursor session, session and source.
    fn end_session(&mut self, node_id: u32) {
        self.abandon_frame(node_id);
        let Some(capture) = self.captures.get_mut(&node_id) else {
            return;
        };
        capture.pending_damage.clear();
        capture.pending_claim = OrientationClaim::Unknown;
        capture.cursor = None;
        capture.cursor_dirty = false;
        capture.session.destroy();
        capture.source.destroy();
        capture.constraints = BufferConstraints::default();
        capture.shm_buffer = None;
        capture.capture_started = None;
        capture.pending_presentation_time = None;
        capture.last_content = None;
    }

    /// Give a capture a new source and session. The new session's constraint
    /// events start the frame loop through [`Self::on_session_done`].
    fn begin_session(&mut self, node_id: u32, qh: &QueueHandle<WaylandState>) {
        let (Some(source_manager), Some(manager)) =
            (self.source_manager.clone(), self.manager.clone())
        else {
            return;
        };
        let Some(capture) = self.captures.get_mut(&node_id) else {
            return;
        };
        let options = if capture.paint_cursors {
            ext_image_copy_capture_manager_v1::Options::PaintCursors
        } else {
            ext_image_copy_capture_manager_v1::Options::empty()
        };
        let source = source_manager.create_source(&capture.output, qh, node_id);
        capture.session = manager.create_session(&source, options, qh, node_id);
        capture.source = source;
        capture.created_at = Instant::now();
        capture.timeout_reported = false;
        capture.schedule = Schedule::new(Instant::now());
        capture.awaiting_buffer = false;
        capture.stream_generation = self
            .pipewire
            .as_ref()
            .and_then(|pipewire| pipewire.buffer_generation(node_id));
        self.attach_cursor(node_id, qh);
    }

    /// End the sessions of captures whose frames nothing takes, and begin them
    /// again for those that are wanted once more. A capture delivers one frame
    /// first, so its stream knows the size and pixel order to offer.
    ///
    /// A resumed capture starts a new session, whose first frame is the whole
    /// screen as it is: An old session would wait for something to change.
    pub(super) fn sync_activity(&mut self, qh: &QueueHandle<WaylandState>) {
        let mut suspend = Vec::new();
        let mut resume = Vec::new();
        for (&node_id, capture) in &self.captures {
            if capture.stopped || capture.screenshot_reply.is_some() {
                continue;
            }
            let wanted =
                pacing::frames_wanted(self.pipewire.as_deref(), self.frame_tx.is_some(), node_id);
            if capture.idle && wanted {
                resume.push(node_id);
            } else if !capture.idle && !wanted && capture.last_content.is_some() {
                suspend.push(node_id);
            }
        }
        let mut renewed = Vec::new();
        if let Some(pipewire) = &self.pipewire {
            for (&node_id, capture) in &mut self.captures {
                if capture.idle || capture.stopped || capture.screenshot_reply.is_some() {
                    continue;
                }
                let generation = pipewire.buffer_generation(node_id);
                if capture.stream_generation.is_some() && generation != capture.stream_generation {
                    renewed.push(node_id);
                }
                capture.stream_generation = generation;
            }
        }
        for node_id in renewed {
            // Nothing else writes into new buffers until the screen changes.
            tracing::debug!(node_id, "New stream buffers: restarting the ext session");
            self.restart_session(node_id, qh);
        }
        for node_id in suspend {
            tracing::debug!(node_id, "Nothing takes the stream: ending the ext session");
            self.end_session(node_id);
            if let Some(capture) = self.captures.get_mut(&node_id) {
                capture.idle = true;
            }
            if let Some(pipewire) = &self.pipewire {
                pipewire.discard_frame(node_id);
            }
        }
        for node_id in resume {
            tracing::debug!(
                node_id,
                "The stream is taken again: starting an ext session"
            );
            if let Some(capture) = self.captures.get_mut(&node_id) {
                capture.idle = false;
            }
            self.begin_session(node_id, qh);
        }
    }

    /// The seat gained or lost its pointer: Start or end the cursor sessions.
    pub(super) fn set_pointer(
        &mut self,
        pointer: Option<WlPointer>,
        qh: &QueueHandle<WaylandState>,
    ) {
        self.pointer = pointer;
        let streams: Vec<u32> = self.captures.keys().copied().collect();
        for node_id in streams {
            if self.pointer.is_some() {
                self.attach_cursor(node_id, qh);
            } else if let Some(capture) = self.captures.get_mut(&node_id)
                && capture.cursor.take().is_some()
            {
                capture.cursor_dirty = true;
            }
        }
    }

    /// Start a stream's cursor session, if it wants one and a pointer exists.
    fn attach_cursor(&mut self, node_id: u32, qh: &QueueHandle<WaylandState>) {
        let (true, Some(manager), Some(pointer)) =
            (self.cursor_capture, &self.manager, &self.pointer)
        else {
            return;
        };
        let Some(capture) = self.captures.get_mut(&node_id) else {
            return;
        };
        if !capture.cursor_metadata || capture.cursor.is_some() || capture.stopped || capture.idle {
            return;
        }
        let session = manager.create_pointer_cursor_session(
            &capture.source,
            pointer,
            qh,
            CursorSessionKey(node_id),
        );
        let images = session.get_capture_session(qh, CursorImageKey(node_id));
        capture.cursor = Some(CursorCapture::new(session, images));
        tracing::debug!(node_id, "Capturing the pointer as metadata");
    }

    /// A stream's cursor session, for its events.
    pub(super) fn cursor_mut(&mut self, node_id: u32) -> Option<&mut CursorCapture> {
        self.captures.get_mut(&node_id)?.cursor.as_mut()
    }

    /// After a cursor event: Ask for the next image and, when the pointer
    /// changed, send an update.
    pub(super) fn after_cursor_event(
        &mut self,
        node_id: u32,
        changed: bool,
        qh: &QueueHandle<WaylandState>,
    ) {
        self.request_cursor_image(node_id, qh);
        let Some(capture) = self.captures.get_mut(&node_id) else {
            return;
        };
        if changed {
            capture.cursor_dirty = true;
            self.send_cursor_update(node_id);
        }
    }

    /// Ask for the pointer's next image, no more often than cursor updates go out.
    fn request_cursor_image(&mut self, node_id: u32, qh: &QueueHandle<WaylandState>) {
        let interval = self.cursor_interval(node_id);
        let (Some(shm), Some(capture)) = (&self.shm, self.captures.get_mut(&node_id)) else {
            return;
        };
        if let Some(cursor) = capture.cursor.as_mut() {
            cursor.request_image(node_id, shm, qh, interval);
        }
    }

    /// Send a cursor-only update if the pointer changed, one is due and the
    /// stream has had a frame to describe it with.
    fn send_cursor_update(&mut self, node_id: u32) {
        let interval = self.cursor_interval(node_id);
        let Some(capture) = self.captures.get_mut(&node_id) else {
            return;
        };
        let now = Instant::now();
        if !capture.cursor_dirty || now < capture.next_cursor_due {
            return;
        }
        let Some((transform, width, height, format_raw)) = capture.last_content else {
            return;
        };
        let cursor = match &capture.cursor {
            Some(cursor) => cursor.snapshot(transform, width, height),
            None if capture.cursor_metadata => FrameCursor::outside(),
            None => return,
        };
        capture.cursor_dirty = false;
        capture.next_cursor_due = now + interval;
        let claim = OrientationClaim::Declared(transform);
        if let Some(tx) = &self.frame_tx {
            let frame = super::screencopy::RawFrame {
                node_id,
                width,
                height,
                format_raw,
                claim,
                cursor: Some(cursor),
                ..Default::default()
            };
            if tx.send(frame).is_err() {
                tracing::warn!(node_id, "ext capture: direct frame channel closed");
            }
        } else if let Some(pw) = &self.pipewire {
            pw.queue_cursor(node_id, width, height, format_raw, transform, cursor);
        }
    }

    /// How often cursor-only updates go out: The capture pacing, and at most
    /// 60 a second.
    fn cursor_interval(&self, node_id: u32) -> Duration {
        self.frame_interval(node_id)
            .max(Duration::from_micros(16_667))
    }

    /// Start a one-shot screenshot capture via the ext protocol.
    pub fn start_screenshot(
        &mut self,
        qh: &QueueHandle<WaylandState>,
        output: WlOutput,
        output_global_name: u32,
        reply: tokio::sync::oneshot::Sender<std::result::Result<ScreenshotData, String>>,
    ) {
        let Some(source_manager) = &self.source_manager else {
            let _ = reply.send(Err("ext source manager not bound".to_string()));
            return;
        };
        let Some(manager) = &self.manager else {
            let _ = reply.send(Err("ext capture manager not bound".to_string()));
            return;
        };

        let screenshot_id =
            EXT_SCREENSHOT_ID_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        tracing::info!(
            screenshot_id,
            output = output_global_name,
            "Starting ext one-shot screenshot capture"
        );

        let source = source_manager.create_source(&output, qh, screenshot_id);
        let options = ext_image_copy_capture_manager_v1::Options::PaintCursors;
        let session = manager.create_session(&source, options, qh, screenshot_id);

        let capture = ActiveExtCapture {
            output,
            output_global_name,
            node_id: screenshot_id,
            source,
            session,
            constraints: BufferConstraints::default(),
            shm_buffer: None,
            pending_frame: None,
            pending_damage: Vec::new(),
            pending_claim: OrientationClaim::Unknown,
            stopped: false,
            idle: false,
            lent: LentBuffers::default(),
            direct: DirectPool::default(),
            borrowed: None,
            awaiting_buffer: false,
            stream_generation: None,
            screenshot_reply: Some(reply),
            created_at: Instant::now(),
            timeout_reported: false,
            capture_started: None,
            pending_presentation_time: None,
            schedule: Schedule::new(Instant::now()),
            failures: 0,
            paint_cursors: true,
            output_mode: None,
            lost_output: None,
            cursor_metadata: false,
            cursor: None,
            last_content: None,
            cursor_dirty: false,
            next_cursor_due: Instant::now(),
        };

        self.captures.insert(screenshot_id, capture);
    }

    /// Stop capturing an output.
    pub fn stop_capture(&mut self, node_id: u32) {
        self.abandon_frame(node_id);
        if let Some(mut capture) = self.captures.remove(&node_id) {
            // Destroy pending frame if any
            if let Some(frame) = capture.pending_frame.take() {
                frame.destroy();
            }
            // An idle or stopped capture has none left to destroy
            if !capture.idle && !capture.stopped {
                capture.session.destroy();
                capture.source.destroy();
            }
            // SHM buffer is dropped automatically
            tracing::info!(node_id, "Stopped ext capture");
        }
    }

    /// Handle the `buffer_size` event from a session.
    pub fn on_session_buffer_size(&mut self, node_id: u32, width: u32, height: u32) {
        if let Some(capture) = self.captures.get_mut(&node_id) {
            tracing::debug!(node_id, width, height, "ext capture session buffer_size");
            capture.constraints.begin_round();
            capture.constraints.width = width;
            capture.constraints.height = height;
        }
    }

    /// Handle the `shm_format` event from a session.
    pub fn on_session_shm_format(&mut self, node_id: u32, format: u32) {
        if let Some(capture) = self.captures.get_mut(&node_id) {
            tracing::debug!(node_id, format, "ext capture session shm_format");
            capture.constraints.begin_round();
            capture.constraints.shm_formats.push(format);
        }
    }

    /// Handle the `dmabuf_device` event from a session: The device the
    /// compositor wants DMA-BUFs allocated on.
    pub fn on_session_dmabuf_device(&mut self, node_id: u32, device: &[u8]) {
        if let Some(capture) = self.captures.get_mut(&node_id) {
            capture.constraints.begin_round();
            capture.constraints.dmabuf.set_device(device);
            tracing::debug!(
                node_id,
                device = ?capture.constraints.dmabuf.device,
                "ext capture session dmabuf_device"
            );
        }
    }

    /// Handle a `dmabuf_format` event from a session: A DRM format and the
    /// modifiers the compositor takes for it.
    pub fn on_session_dmabuf_format(&mut self, node_id: u32, format: u32, modifiers: &[u8]) {
        if let Some(capture) = self.captures.get_mut(&node_id) {
            capture.constraints.begin_round();
            capture.constraints.dmabuf.add_format(format, modifiers);
            tracing::debug!(
                node_id,
                format = format!("{format:#010x}"),
                modifiers = modifiers.len() / 8,
                "ext capture session dmabuf_format"
            );
        }
    }

    /// Handle the `done` event from a session.
    ///
    /// All buffer constraints have been sent. Allocate a SHM buffer
    /// matching the constraints and request the first frame.
    pub fn on_session_done(&mut self, node_id: u32, qh: &QueueHandle<WaylandState>) {
        if let Some(capture) = self.captures.get_mut(&node_id) {
            capture.constraints.done = true;
            tracing::debug!(
                node_id,
                width = capture.constraints.width,
                height = capture.constraints.height,
                formats = ?capture.constraints.shm_formats,
                dmabuf_formats = capture.constraints.dmabuf.formats.len(),
                "ext capture session constraints done"
            );
        }
        self.offer_dmabuf(node_id);

        // Allocate buffer and request first frame
        self.allocate_and_capture(node_id, qh);
    }

    /// Tell the stream what the session takes as DMA-BUFs, or that it takes
    /// none, so its consumer can be offered them beside shared memory.
    fn offer_dmabuf(&self, node_id: u32) {
        let Some(pipewire) = &self.pipewire else {
            return;
        };
        pipewire.offer_dmabuf(node_id, self.dmabuf_offer(node_id));
    }

    /// What the session takes as DMA-BUFs, when a stream's consumer can be
    /// given them: Not for screenshots or for the direct channel, which read
    /// the pixels themselves, where a dma-buf costs more than it saves.
    fn dmabuf_offer(&self, node_id: u32) -> Option<crate::pipewire::DmabufOffer> {
        if self.frame_tx.is_some() {
            return None;
        }
        self.compositor_dmabufs(node_id)
    }

    /// What the compositor takes as DMA-BUFs for a capture's frames, whoever
    /// reads them.
    fn compositor_dmabufs(&self, node_id: u32) -> Option<crate::pipewire::DmabufOffer> {
        if self.linux_dmabuf.is_none() || !crate::dmabuf::enabled() {
            return None;
        }
        let capture = self.captures.get(&node_id)?;
        if capture.screenshot_reply.is_some() {
            return None;
        }
        let constraints = &capture.constraints;
        let device = constraints.dmabuf.device?;
        (!constraints.dmabuf.is_empty() && constraints.width > 0 && constraints.height > 0).then(
            || crate::pipewire::DmabufOffer {
                width: constraints.width,
                height: constraints.height,
                device,
                formats: constraints.dmabuf.formats.clone(),
            },
        )
    }

    /// Handle the `stopped` event from a session.
    ///
    /// The compositor tore down the session (e.g., output removed). A stream's
    /// capture is kept without one: If its output was removed, it continues when
    /// the output returns.
    pub fn on_session_stopped(&mut self, node_id: u32) {
        let Some(capture) = self.captures.get_mut(&node_id) else {
            return;
        };
        // For screenshots, send error
        if let Some(reply) = capture.screenshot_reply.take() {
            tracing::warn!(node_id, "Screenshot session stopped by compositor");
            let _ = reply.send(Err("Capture session stopped by compositor".to_string()));
            self.stop_capture(node_id);
            return;
        }
        if capture.stopped {
            return;
        }
        capture.stopped = true;
        if !capture.idle {
            tracing::warn!(node_id, "ext capture session stopped");
            self.end_session(node_id);
        }
    }

    /// Allocate SHM buffer from constraints and request a frame capture.
    fn allocate_and_capture(&mut self, node_id: u32, qh: &QueueHandle<WaylandState>) {
        let Some(shm) = &self.shm else {
            tracing::error!("Cannot allocate ext capture buffer: wl_shm not bound");
            return;
        };
        let shm = shm.clone();

        let Some(capture) = self.captures.get_mut(&node_id) else {
            return;
        };

        if capture.stopped {
            return;
        }

        // New constraints can arrive while a frame is still pending: an output that changes its
        // mode sends them before it fails the frame it was drawing (Hyprland 0.56). That frame
        // was made for the old size, and a session takes one frame at a time: creating the next
        // beside it is the duplicate_frame protocol error, which ends the whole Wayland
        // connection and with it every capture. So it goes first, before its buffer does.
        if capture.pending_frame.is_some() {
            tracing::debug!(
                node_id,
                "Dropping the frame pending under the old constraints"
            );
        }
        self.abandon_frame(node_id);
        let Some(capture) = self.captures.get_mut(&node_id) else {
            return;
        };

        let Some(format) = capture.constraints.pick_format() else {
            tracing::error!(node_id, "No suitable SHM format in ext capture constraints");
            if let Some(reply) = capture.screenshot_reply.take() {
                let _ = reply.send(Err("No suitable SHM format".to_string()));
            }
            return;
        };

        // Reuse existing SHM buffer if format matches
        let needs_new_buffer = match &capture.shm_buffer {
            Some(buf) => {
                buf.format.format_raw != format.format_raw
                    || buf.format.width != format.width
                    || buf.format.height != format.height
                    || buf.format.stride != format.stride
            }
            None => true,
        };

        if needs_new_buffer {
            match ShmFrameBuffer::new(&shm, qh, &format) {
                Ok(buf) => {
                    tracing::debug!(
                        node_id,
                        width = format.width,
                        height = format.height,
                        stride = format.stride,
                        format = format.format_raw,
                        "Allocated new SHM buffer for ext capture"
                    );
                    capture.shm_buffer = Some(buf);
                }
                Err(e) => {
                    tracing::error!(node_id, error = %e, "Failed to allocate SHM buffer for ext capture");
                    if let Some(reply) = capture.screenshot_reply.take() {
                        let _ = reply.send(Err(format!("SHM allocation failed: {e}")));
                    }
                    return;
                }
            }
        }

        self.request_frame(node_id, qh);
    }

    /// Handle a `damage` event from a capture frame.
    ///
    /// A frame can carry more than one of these before its `ready` -- each
    /// one is a separate changed rectangle, accumulated until `ready`
    /// applies (and clears) them. Per spec, a session's first frame always
    /// carries full damage; this is the compositor telling us so, not
    /// something we need to special-case here.
    pub fn on_frame_damage(&mut self, node_id: u32, x: i32, y: i32, width: i32, height: i32) {
        if let Some(capture) = self.captures.get_mut(&node_id) {
            capture.pending_damage.push(DamageRect {
                x,
                y,
                width,
                height,
            });
        }
    }

    /// Take what the finished frame holds: Its pixels, unless it went into a
    /// stream buffer, and what the compositor said about it.
    fn finish_frame(&mut self, node_id: u32) -> Option<Finished> {
        let capture = self.captures.get_mut(&node_id)?;

        // Destroy the completed frame
        if let Some(frame) = capture.pending_frame.take() {
            frame.destroy();
        }
        let borrowed = capture.borrowed.take();

        let Some(buf) = &mut capture.shm_buffer else {
            tracing::error!(node_id, "ext frame ready but no SHM buffer");
            if let Some(reply) = capture.screenshot_reply.take() {
                let _ = reply.send(Err("No SHM buffer available".to_string()));
            }
            return None;
        };

        // A lent buffer goes to the consumer as the compositor wrote it: The
        // direct channel's is the frame itself, the stream's is queued.
        let in_place = borrowed.is_some();
        let lent = borrowed;
        let (data, borrowed, dmabuf) = match borrowed {
            Some(id) if self.frame_tx.is_some() => {
                let (data, dmabuf) = capture.direct.frame(id);
                (data, None, dmabuf)
            }
            Some(id) => (FrameData::default(), Some(id), None),
            None => (
                {
                    buf.capture_finished();
                    buf.read_pixels().into()
                },
                None,
                None,
            ),
        };
        let damage_regions = std::mem::take(&mut capture.pending_damage);
        capture.lent.captured(lent, &damage_regions);
        Some(Finished {
            data,
            width: buf.format.width,
            height: buf.format.height,
            stride: buf.format.stride,
            format_raw: buf.format.format_raw,
            is_screenshot: capture.screenshot_reply.is_some(),
            damage_regions,
            claim: std::mem::replace(&mut capture.pending_claim, OrientationClaim::Unknown),
            borrowed,
            in_place,
            dmabuf,
        })
    }

    /// Handle the `ready` event from a capture frame.
    ///
    /// The compositor has finished writing pixel data.
    pub fn on_frame_ready(&mut self, node_id: u32, qh: &QueueHandle<WaylandState>) {
        self.frame_count += 1;
        if let Some(capture) = self.captures.get_mut(&node_id) {
            let failed = std::mem::take(&mut capture.failures);
            if failed > 0 {
                tracing::info!(node_id, failed, "ext capture delivers frames again");
            }
        }

        // Measure capture latency
        let capture_latency = self
            .captures
            .get(&node_id)
            .and_then(|c| c.capture_started)
            .map(|start| start.elapsed());

        let presentation_time = self.take_presentation_time(node_id);

        let Some(Finished {
            data,
            width,
            height,
            stride,
            format_raw,
            is_screenshot,
            damage_regions,
            claim,
            borrowed,
            in_place,
            dmabuf,
        }) = self.finish_frame(node_id)
        else {
            return;
        };

        if is_screenshot {
            // One-shot screenshot: send data and clean up
            if let Some(mut capture) = self.captures.remove(&node_id) {
                if let Some(reply) = capture.screenshot_reply.take() {
                    let _ = reply.send(Ok(ScreenshotData {
                        data: data.into_vec(),
                        width,
                        height,
                        stride,
                        format_raw,
                    }));
                }
                // Clean up session + source
                capture.session.destroy();
                capture.source.destroy();
                tracing::info!(node_id, width, height, "ext screenshot capture complete");
            }
        } else {
            // Continuous capture: deliver the frame, then request the next.
            // Prefer the direct channel (in-process consumer like lamco-rdp-server
            // which bypasses PipeWire because the buffer data pointers can't be
            // shared across separate Wayland/PipeWire connections). Fall back to
            // PipeWire's buffer pool when no direct channel is wired — mirrors
            // ScreencopyState's delivery branch.
            // An empty list here already means "full frame" by RawFrame's own
            // convention -- only report the real count to health when it's
            // non-empty, else the actual number of damaged regions (1, the
            // whole frame) for a compliant compositor that simply didn't send
            // a damage event this time (defensive, shouldn't happen for ready
            // frames since even the first frame is guaranteed full damage).
            let damage_region_count =
                u32::try_from(damage_regions.len().max(1)).unwrap_or(u32::MAX);

            let cursor = self.content_cursor(node_id, claim, width, height, format_raw);

            let captured = super::screencopy::RawFrame {
                node_id,
                data,
                width,
                height,
                stride,
                format_raw,
                damage_regions,
                claim,
                presentation_time,
                cursor,
                dmabuf,
            };
            match (borrowed, &self.pipewire) {
                (Some(id), Some(pipewire)) => pipewire.queue_lent(id, captured),
                _ => self.deliver(captured),
            }

            self.report_frame(
                node_id,
                capture_latency,
                presentation_time,
                (width * height * 4) as usize,
                damage_region_count,
                in_place,
            );

            self.request_next_frame(node_id, qh);
        }
    }

    /// Hand a captured frame to the direct channel, or to PipeWire without one.
    fn deliver(&mut self, frame: super::screencopy::RawFrame) {
        let (node_id, width, height) = (frame.node_id, frame.width, frame.height);
        if let Some(tx) = &self.frame_tx {
            if tx.send(frame).is_err() {
                tracing::warn!(node_id, "ext capture: direct frame channel closed");
            } else {
                self.frames_sent_to_channel += 1;
                tracing::trace!(node_id, width, height, "Sent ext frame via direct channel");
            }
        } else if let Some(pw) = &self.pipewire {
            pw.queue_frame(frame);
            tracing::trace!(node_id, width, height, "Queued ext frame to PipeWire");
        }
    }

    /// The pointer for a content frame, which also becomes what later
    /// cursor-only updates describe themselves with.
    fn content_cursor(
        &mut self,
        node_id: u32,
        claim: OrientationClaim,
        width: u32,
        height: u32,
        format_raw: u32,
    ) -> Option<FrameCursor> {
        let interval = self.cursor_interval(node_id);
        let capture = self.captures.get_mut(&node_id)?;
        let transform = claim.transform().unwrap_or_default();
        capture.last_content = Some((transform, width, height, format_raw));
        if !capture.cursor_metadata {
            return None;
        }
        capture.cursor_dirty = false;
        capture.next_cursor_due = Instant::now() + interval;
        Some(match &capture.cursor {
            Some(cursor) => cursor.snapshot(transform, width, height),
            None => FrameCursor::outside(),
        })
    }

    /// The delivered frame's `presentation_time`, if the compositor sent one.
    fn take_presentation_time(&mut self, node_id: u32) -> Option<Duration> {
        self.captures
            .get_mut(&node_id)
            .and_then(|c| c.pending_presentation_time.take())
    }

    /// Emit the health event for a delivered frame.
    fn report_frame(
        &self,
        node_id: u32,
        capture_latency: Option<Duration>,
        presentation_time: Option<Duration>,
        frame_size_bytes: usize,
        damage_region_count: u32,
        in_place: bool,
    ) {
        let content_age = content_age(presentation_time);
        if let Some(health_tx) = &self.health_tx {
            tracing::trace!(node_id, ?content_age, "ext frame delivered");
            let _ = health_tx.try_send(crate::health::PortalHealthEvent::FrameCaptured {
                node_id,
                capture_latency: capture_latency.unwrap_or(Duration::ZERO),
                content_age,
                frame_size_bytes,
                frame_number: self.frame_count,
                damage_region_count,
                in_place,
            });
        }
    }

    /// Handle a `presentation_time` event from a capture frame, sent before `ready`.
    pub fn on_frame_presentation_time(&mut self, node_id: u32, presentation_time: Duration) {
        if let Some(capture) = self.captures.get_mut(&node_id) {
            capture.pending_presentation_time = Some(presentation_time);
        }
    }

    /// Handle a `transform` event from a capture frame ("the transform that
    /// the compositor has applied to the buffer contents"), sent before
    /// `ready`. The frame declares it as it was sent.
    pub fn on_frame_transform(&mut self, node_id: u32, transform: FrameTransform) {
        if let Some(capture) = self.captures.get_mut(&node_id) {
            capture.pending_claim = OrientationClaim::Declared(transform);
        }
    }

    /// Handle the `failed` event from a capture frame.
    pub fn on_frame_failed(&mut self, node_id: u32, reason: u32, _qh: &QueueHandle<WaylandState>) {
        self.abandon_frame(node_id);
        if let Some(capture) = self.captures.get_mut(&node_id) {
            // The failed frame's buffer was never read; any damage regions
            // that arrived for it are moot. The retry's own capture() will
            // get a fresh damage sequence relative to the last frame we
            // actually read.
            capture.pending_damage.clear();
            // Nor does what it said about its rows carry over to the retry.
            capture.pending_claim = OrientationClaim::Unknown;

            // For screenshots, send error and remove
            if capture.screenshot_reply.is_some() {
                if let Some(mut capture) = self.captures.remove(&node_id) {
                    if let Some(reply) = capture.screenshot_reply.take() {
                        let _ =
                            reply.send(Err(format!("ext frame capture failed (reason: {reason})")));
                    }
                    capture.session.destroy();
                    capture.source.destroy();
                }
                tracing::warn!(node_id, reason, "ext screenshot capture failed");
                return;
            }

            // A change of constraints isn't retried here, and says so below.
            if reason != 1 {
                capture.failures = capture.failures.saturating_add(1);
                capture
                    .schedule
                    .hold(Instant::now() + pacing::retry_delay(capture.failures));
                if capture.failures == 1 {
                    tracing::warn!(node_id, reason, "ext frame capture failed, retrying");
                } else {
                    tracing::debug!(
                        node_id,
                        reason,
                        failures = capture.failures,
                        "ext frame capture failed"
                    );
                }
            }

            // Emit health event for failed frame
            if let Some(health_tx) = &self.health_tx {
                let reason_str = match reason {
                    0 => "unknown",
                    1 => "buffer_constraints",
                    2 => "stopped",
                    _ => "unrecognized",
                };
                let _ = health_tx.try_send(crate::health::PortalHealthEvent::FrameFailed {
                    node_id,
                    reason: format!("ext capture failed: {reason_str}"),
                });
            }
        }

        // Retry for continuous captures (unless stopped or buffer_constraints failure)
        // reason 1 = buffer_constraints means we need new constraints
        if reason == 1 {
            tracing::warn!(
                node_id,
                "ext frame failed: buffer constraints changed, need re-negotiation"
            );
            // The session should send new constraint events; wait for them
            if let Some(capture) = self.captures.get_mut(&node_id) {
                capture.constraints = BufferConstraints::default();
                capture.shm_buffer = None;
            }
        }
    }

    /// Check for handshake timeouts on sessions waiting for constraint events.
    ///
    /// Called periodically from the Wayland event loop. Returns node IDs of
    /// sessions whose handshake has timed out (no `done` event within the
    /// configured timeout). The caller should stop these sessions and report
    /// the failure.
    pub fn check_handshake_timeouts(&mut self, timeout: Duration) -> Vec<u32> {
        if timeout.is_zero() {
            return vec![];
        }

        let mut timed_out = vec![];

        for capture in self.captures.values_mut() {
            // Only check sessions still waiting for constraints
            if capture.constraints.done
                || capture.idle
                || capture.stopped
                || capture.timeout_reported
            {
                continue;
            }

            let elapsed = capture.created_at.elapsed();
            if elapsed >= timeout {
                tracing::warn!(
                    node_id = capture.node_id,
                    output = capture.output_global_name,
                    elapsed_ms = elapsed.as_millis() as u64,
                    timeout_ms = timeout.as_millis() as u64,
                    "ext-capture handshake timed out: compositor did not send constraint events"
                );
                capture.timeout_reported = true;
                timed_out.push(capture.node_id);

                // For screenshots, send error immediately
                if let Some(reply) = capture.screenshot_reply.take() {
                    let _ = reply.send(Err(format!(
                        "ext-capture handshake timed out after {}ms",
                        elapsed.as_millis()
                    )));
                }
            }
        }

        timed_out
    }

    /// The shortest time between two of this stream's capture requests.
    fn frame_interval(&self, node_id: u32) -> Duration {
        pacing::frame_interval(
            self.min_frame_interval,
            self.pipewire.as_deref(),
            self.frame_tx.is_some(),
            node_id,
        )
    }

    /// Request the next frame in the capture loop, subject to pacing.
    ///
    /// A request that comes before its time is deferred, and
    /// `pump_paced_requests` issues it once due.
    fn request_next_frame(&mut self, node_id: u32, qh: &QueueHandle<WaylandState>) {
        let Some(capture) = self.captures.get_mut(&node_id) else {
            return;
        };
        if capture.stopped || !capture.schedule.try_at(Instant::now()) {
            return;
        }
        self.issue_next_frame_request(node_id, qh);
    }

    /// Unconditionally issue the next frame's `create_frame` + `capture()`.
    /// Called from `request_next_frame` when pacing allows it immediately,
    /// or from `pump_paced_requests` once a deferred capture's pacing
    /// interval has elapsed.
    fn issue_next_frame_request(&mut self, node_id: u32, qh: &QueueHandle<WaylandState>) {
        if self.captures.get(&node_id).is_none_or(|c| c.stopped) {
            return;
        }
        // One frame at a time (see `allocate_and_capture`): nothing may still be
        // pending here, and if something is, it must not be left for the
        // compositor to find.
        self.abandon_frame(node_id);
        self.request_frame(node_id, qh);
    }

    /// Ask the compositor for a frame, into a stream buffer when it can write
    /// one, and note when the next may go. With no buffer free, the request
    /// waits for one.
    fn request_frame(&mut self, node_id: u32, qh: &QueueHandle<WaylandState>) {
        let interval = self.frame_interval(node_id);
        let lend = self.lend(node_id);
        let (shm, dmabuf) = (self.shm.clone(), self.linux_dmabuf.clone());
        let Some(capture) = self.captures.get_mut(&node_id) else {
            return;
        };
        capture.awaiting_buffer = matches!(lend, Lend::Wait);
        if capture.awaiting_buffer {
            return;
        }
        let importers = Importers {
            shm: shm.as_ref(),
            dmabuf: dmabuf.as_ref(),
        };
        let unused = capture.send_frame_request(node_id, lend, importers, qh);
        capture.schedule.issued(Instant::now(), interval);
        let Some(id) = unused else {
            return;
        };
        if self.frame_tx.is_some() {
            if let Some(capture) = self.captures.get_mut(&node_id) {
                capture.direct.give_back(id);
            }
        } else if let Some(pipewire) = &self.pipewire {
            pipewire.give_back(node_id, id);
        }
    }

    /// Where the next frame goes: A buffer its consumer reads, of the direct
    /// channel's pool or of the `PipeWire` stream. Screenshots take memory of
    /// capture's own.
    fn lend(&mut self, node_id: u32) -> Lend {
        let dma_offer = self.direct_dma_offer(node_id);
        let Some(capture) = self.captures.get_mut(&node_id) else {
            return Lend::Copy;
        };
        let Some(format) = capture
            .shm_buffer
            .as_ref()
            .filter(|_| capture.screenshot_reply.is_none())
            .map(|buf| buf.format)
        else {
            return Lend::Copy;
        };
        if self.frame_tx.is_some() {
            let lent = &mut capture.lent;
            if let Some(offer) = dma_offer {
                let want = super::frame_data::DirectDma {
                    device: offer.device,
                    width: offer.width,
                    height: offer.height,
                    fourcc: offer.fourcc,
                    modifiers: &offer.modifiers,
                };
                if let Some(lend) = capture.direct.lend_dma(&want, |id| lent.spoiled(id)) {
                    return lend;
                }
            }
            return capture.direct.lend(&format, |id| lent.spoiled(id));
        }
        self.pipewire.as_ref().map_or(Lend::Copy, |pipewire| {
            pipewire.lend(
                node_id,
                format.width,
                format.height,
                format.stride,
                format.format_raw,
            )
        })
    }

    /// The GPU buffer this capture's next frame can go into, when the direct
    /// channel's consumer takes them.
    fn direct_dma_offer(&self, node_id: u32) -> Option<super::frame_data::DirectDmaOffer> {
        if !self.direct_dmabuf || self.frame_tx.is_none() {
            return None;
        }
        let capture = self.captures.get(&node_id)?;
        if capture.screenshot_reply.is_some() {
            return None;
        }
        super::frame_data::DirectDmaOffer::of(
            &self.compositor_dmabufs(node_id)?,
            self.direct_importable.as_deref(),
        )
    }

    /// Drop the pending frame and hand back the buffer it was to fill.
    fn abandon_frame(&mut self, node_id: u32) {
        let Some(capture) = self.captures.get_mut(&node_id) else {
            return;
        };
        if let Some(frame) = capture.pending_frame.take() {
            frame.destroy();
        }
        if let Some(id) = capture.borrowed.take() {
            capture.lent.spoiled(id);
            if self.frame_tx.is_some() {
                capture.direct.give_back(id);
            } else if let Some(pipewire) = &self.pipewire {
                pipewire.give_back(node_id, id);
            }
        }
    }

    /// Issue deferred frame requests whose pacing interval has elapsed.
    ///
    /// Pacing works by declining to issue a request immediately, so nothing
    /// else generates a Wayland event to re-enter `on_frame_ready` and try
    /// again. The event loop calls this periodically so paced captures
    /// still make progress.
    pub fn pump_paced_requests(&mut self, qh: &QueueHandle<WaylandState>) {
        let dirty: Vec<u32> = self
            .captures
            .iter()
            .filter(|(_, c)| c.cursor_dirty)
            .map(|(&id, _)| id)
            .collect();
        for node_id in dirty {
            self.send_cursor_update(node_id);
        }
        let now = Instant::now();
        let images: Vec<u32> = self
            .captures
            .iter()
            .filter(|(_, c)| {
                c.cursor
                    .as_ref()
                    .is_some_and(|cursor| cursor.image_overdue(now))
            })
            .map(|(&id, _)| id)
            .collect();
        for node_id in images {
            self.request_cursor_image(node_id, qh);
        }
        let due: Vec<u32> = self
            .captures
            .iter()
            .filter(|(_, c)| {
                c.held_back_by_pacing() && (c.awaiting_buffer || c.schedule.is_overdue(now))
            })
            .map(|(&id, _)| id)
            .collect();
        for node_id in due {
            self.issue_next_frame_request(node_id, qh);
        }
    }

    /// Earliest instant at which a currently-deferred capture becomes due,
    /// if any. Used by the event loop to size its poll timeout so paced
    /// captures aren't held back by a coarser fixed timeout.
    pub fn next_pump_wakeup(&self) -> Option<Instant> {
        let cursor = self
            .captures
            .values()
            .filter(|c| c.cursor_dirty && c.last_content.is_some())
            .map(|c| c.next_cursor_due)
            .min();
        let frame = self
            .captures
            .values()
            .filter(|c| c.held_back_by_pacing())
            .filter_map(|c| c.schedule.wakeup())
            .min();
        let image = self
            .captures
            .values()
            .filter_map(|c| c.cursor.as_ref()?.image_wakeup())
            .min();
        cursor.into_iter().chain(frame).chain(image).min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A capture whose session has just started, or restarted, on a
    /// connection that nothing answers: no constraints yet, its next request
    /// due now.
    fn awaiting_constraints(connection: &wayland_client::Connection) -> ActiveExtCapture {
        use wayland_client::Proxy;

        let backend = || connection.backend().downgrade();
        ActiveExtCapture {
            output: WlOutput::inert(backend()),
            output_global_name: 42,
            node_id: 9,
            source: ExtImageCaptureSourceV1::inert(backend()),
            session: ExtImageCopyCaptureSessionV1::inert(backend()),
            constraints: BufferConstraints::default(),
            shm_buffer: None,
            pending_frame: None,
            pending_damage: Vec::new(),
            pending_claim: OrientationClaim::Unknown,
            stopped: false,
            idle: false,
            lent: LentBuffers::default(),
            direct: DirectPool::default(),
            borrowed: None,
            awaiting_buffer: false,
            stream_generation: None,
            screenshot_reply: None,
            created_at: Instant::now(),
            timeout_reported: false,
            capture_started: None,
            pending_presentation_time: None,
            schedule: Schedule::new(Instant::now()),
            failures: 0,
            paint_cursors: false,
            output_mode: None,
            lost_output: None,
            cursor_metadata: false,
            cursor: None,
            last_content: None,
            cursor_dirty: false,
            next_cursor_due: Instant::now(),
        }
    }

    #[test]
    fn pacing_asks_for_no_frame_before_the_session_has_its_constraints() {
        let (socket, _far_end) = std::os::unix::net::UnixStream::pair().expect("socket pair");
        let connection = wayland_client::Connection::from_socket(socket).expect("connection");
        let queue = connection.new_event_queue::<WaylandState>();
        let mut state = ExtCaptureState::default();
        state.set_min_frame_interval(Duration::from_millis(1));
        let mut capture = awaiting_constraints(&connection);
        capture.schedule = Schedule::new(Instant::now() + Duration::from_millis(1));
        assert!(!capture.schedule.try_at(Instant::now()));
        state.captures.insert(9, capture);
        std::thread::sleep(Duration::from_millis(2));

        state.pump_paced_requests(&queue.handle());
        assert!(
            state.captures[&9].pending_frame.is_none(),
            "a frame before the constraints would sit beside the one on_session_done makes"
        );
        assert_eq!(state.next_pump_wakeup(), None, "nothing to wake up for");

        state
            .captures
            .get_mut(&9)
            .expect("capture")
            .constraints
            .done = true;
        state.pump_paced_requests(&queue.handle());
        assert!(state.captures[&9].pending_frame.is_some());
    }

    #[test]
    fn a_mode_change_restarts_only_after_a_baseline() {
        assert!(!mode_changed(None, (1920, 1080)));
        assert!(!mode_changed(Some((1920, 1080)), (1920, 1080)));
        assert!(mode_changed(Some((1280, 800)), (1920, 1080)));
    }

    #[test]
    fn test_buffer_constraints_default() {
        let c = BufferConstraints::default();
        assert_eq!(c.width, 0);
        assert_eq!(c.height, 0);
        assert_eq!(c.shm_formats, Vec::<u32>::new());
        assert!(!c.done);
    }

    #[test]
    fn test_buffer_constraints_pick_format_empty() {
        let c = BufferConstraints::default();
        assert!(c.pick_format().is_none());
    }

    #[test]
    fn test_buffer_constraints_pick_format_prefers_argb() {
        let c = BufferConstraints {
            width: 1920,
            height: 1080,
            shm_formats: vec![
                wl_shm::Format::Xrgb8888 as u32,
                wl_shm::Format::Argb8888 as u32,
            ],
            dmabuf: crate::dmabuf::DmabufConstraints::default(),
            done: true,
        };
        let f = c.pick_format().unwrap();
        assert_eq!(f.format_raw, wl_shm::Format::Argb8888 as u32);
        assert_eq!(f.width, 1920);
        assert_eq!(f.height, 1080);
        assert_eq!(f.stride, 1920 * 4);
    }

    #[test]
    fn test_buffer_constraints_pick_format_xrgb_fallback() {
        let c = BufferConstraints {
            width: 1920,
            height: 1080,
            shm_formats: vec![wl_shm::Format::Xrgb8888 as u32],
            dmabuf: crate::dmabuf::DmabufConstraints::default(),
            done: true,
        };
        let f = c.pick_format().unwrap();
        assert_eq!(f.format_raw, wl_shm::Format::Xrgb8888 as u32);
    }

    #[test]
    fn test_buffer_constraints_pick_format_first_fallback() {
        let c = BufferConstraints {
            width: 800,
            height: 600,
            shm_formats: vec![wl_shm::Format::Abgr8888 as u32],
            dmabuf: crate::dmabuf::DmabufConstraints::default(),
            done: true,
        };
        let f = c.pick_format().unwrap();
        assert_eq!(f.format_raw, wl_shm::Format::Abgr8888 as u32);
        assert_eq!(f.stride, 800 * 4);
    }

    #[test]
    fn test_buffer_constraints_zero_size() {
        let c = BufferConstraints {
            width: 0,
            height: 1080,
            shm_formats: vec![wl_shm::Format::Argb8888 as u32],
            dmabuf: crate::dmabuf::DmabufConstraints::default(),
            done: true,
        };
        assert!(c.pick_format().is_none());
    }

    #[test]
    fn test_ext_capture_state_default() {
        let state = ExtCaptureState::default();
        assert!(state.manager.is_none());
        assert!(state.source_manager.is_none());
        assert!(state.captures.is_empty());
        assert!(state.pipewire.is_none());
        assert!(state.shm.is_none());
    }

    #[test]
    fn test_stop_capture_nonexistent() {
        let mut state = ExtCaptureState::default();
        // Should not panic
        state.stop_capture(42);
        assert!(state.captures.is_empty());
    }

    #[test]
    fn test_session_buffer_size() {
        let mut state = ExtCaptureState::default();
        // No capture exists, should not panic
        state.on_session_buffer_size(42, 1920, 1080);
    }

    #[test]
    fn test_session_shm_format() {
        let mut state = ExtCaptureState::default();
        // No capture exists, should not panic
        state.on_session_shm_format(42, wl_shm::Format::Argb8888 as u32);
    }

    #[test]
    fn test_ext_screenshot_id_counter() {
        let id1 = EXT_SCREENSHOT_ID_COUNTER.load(std::sync::atomic::Ordering::Relaxed);
        assert!(id1 >= 0xA000_0000);
    }
}
