//! wlr-screencopy frame capture state and SHM buffer management.
//!
//! This module manages the frame capture loop for `zwlr_screencopy_manager_v1`.
//! Each active capture corresponds to one wl_output being captured into one
//! PipeWire stream. The lifecycle:
//!
//! 1. `StartCapture` command → request frame from compositor
//! 2. Frame `buffer` event → allocate SHM buffer matching the format
//! 3. `frame.copy(buffer)` → compositor writes pixels into SHM
//! 4. Frame `ready` event → read SHM, send to PipeWire, request next frame
//! 5. `StopCapture` command → stop requesting frames, clean up

use std::{
    collections::HashMap,
    os::unix::io::{AsFd, OwnedFd},
    sync::Arc,
    time::{Duration, Instant},
};

use lamco_frame_orientation::{FrameTransform, OrientationClaim};
use wayland_client::{
    QueueHandle, WEnum,
    protocol::{
        wl_buffer::WlBuffer,
        wl_output::{self, WlOutput},
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
    },
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1, zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

use super::{
    dispatch::WaylandState,
    frame_data::{DirectPool, FrameData},
    lent::LentBuffers,
};
use crate::{
    pipewire::{Lend, Memory, PipeWireManager},
    types::{CursorMode, DamageRect},
    wayland::{
        ScreenshotData,
        pacing::{self, Schedule},
    },
};

/// Information about a buffer format offered by the compositor for a frame.
#[derive(Debug, Clone, Copy)]
pub struct BufferFormatInfo {
    /// wl_shm format enum.
    pub format: wl_shm::Format,
    /// wl_shm format as raw u32 (for PipeWire SPA format mapping).
    pub format_raw: u32,
    /// Buffer width in pixels.
    pub width: u32,
    /// Buffer height in pixels.
    pub height: u32,
    /// Row stride in bytes.
    pub stride: u32,
}

/// A shared-memory frame buffer for receiving screencopy data.
///
/// Wraps a memfd-backed `wl_buffer` that the compositor writes pixel data into.
/// The buffer is mmap'd for direct read access after the frame `ready` event.
pub struct ShmFrameBuffer {
    /// The Wayland buffer object.
    pub buffer: WlBuffer,
    /// The SHM pool (kept alive to prevent the buffer from being invalidated).
    pool: WlShmPool,
    /// The mmap'd pointer for reading pixel data.
    mmap_ptr: *mut libc::c_void,
    /// Size of the mmap'd region in bytes.
    mmap_size: usize,
    /// The buffer format.
    pub format: BufferFormatInfo,
    /// Whether the buffer holds a whole frame that the compositor finished,
    /// which an ext-image-copy-capture request for it can rely on.
    current: bool,
}

// SAFETY: The ShmFrameBuffer is only used on the Wayland event loop thread.
// The mmap pointer is valid for the lifetime of the memfd (which we keep alive
// via the wl_shm_pool's fd). We never share the pointer across threads.
#[expect(
    unsafe_code,
    reason = "ShmFrameBuffer contains a raw mmap pointer but is only used on the Wayland event loop thread"
)]
unsafe impl Send for ShmFrameBuffer {}

impl ShmFrameBuffer {
    /// The damage to declare before capturing into this buffer, `None` for
    /// none. ext-image-copy-capture-v1 asks for the damage accumulated since
    /// the buffer was last captured, and the whole buffer on a first capture:
    /// Nothing else writes to this buffer, so a finished frame has none, and
    /// the compositor adds what changed on screen itself.
    pub(super) fn begin_capture(&mut self) -> Option<(i32, i32)> {
        let whole = !std::mem::replace(&mut self.current, false);
        whole.then(|| {
            (
                i32::try_from(self.format.width).unwrap_or(i32::MAX),
                i32::try_from(self.format.height).unwrap_or(i32::MAX),
            )
        })
    }

    /// The compositor finished a frame into this buffer.
    pub(super) fn capture_finished(&mut self) {
        self.current = true;
    }

    /// Allocate a new SHM frame buffer.
    ///
    /// Creates a memfd, sizes it, mmaps it, and wraps it in wl_shm_pool + wl_buffer.
    pub fn new(
        shm: &WlShm,
        qh: &QueueHandle<WaylandState>,
        format: &BufferFormatInfo,
    ) -> Result<Self, String> {
        let size = (format.stride * format.height) as usize;
        if size == 0 {
            return Err("Buffer size is zero".to_string());
        }

        // Create anonymous memfd for the SHM pool
        let fd = Self::create_memfd(size)?;

        // mmap the memfd for reading pixel data after compositor writes
        // SAFETY: fd is a valid file descriptor we just created, size > 0, and offset 0
        // is within the file bounds. MAP_SHARED is required for wl_shm interop.
        #[expect(
            unsafe_code,
            reason = "mmap requires unsafe FFI call with validated fd and size"
        )]
        let mmap_ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                std::os::unix::io::AsRawFd::as_raw_fd(&fd),
                0,
            )
        };

        if mmap_ptr == libc::MAP_FAILED {
            return Err(format!("mmap failed: {}", std::io::Error::last_os_error()));
        }

        // Create wl_shm_pool from the memfd
        let pool = shm.create_pool(fd.as_fd(), size as i32, qh, ());

        // Create wl_buffer from the pool
        let buffer = pool.create_buffer(
            0, // offset
            format.width as i32,
            format.height as i32,
            format.stride as i32,
            format.format,
            qh,
            (),
        );

        Ok(Self {
            buffer,
            pool,
            mmap_ptr,
            mmap_size: size,
            format: *format,
            current: false,
        })
    }

    /// Create an anonymous memfd and set its size.
    fn create_memfd(size: usize) -> Result<OwnedFd, String> {
        use nix::sys::memfd::{MFdFlags, memfd_create};

        let fd = memfd_create(
            c"xdp-screencopy",
            MFdFlags::MFD_CLOEXEC | MFdFlags::MFD_ALLOW_SEALING,
        )
        .map_err(|e| format!("memfd_create failed: {e}"))?;

        // Set the size
        nix::unistd::ftruncate(&fd, size as i64).map_err(|e| format!("ftruncate failed: {e}"))?;

        Ok(fd)
    }

    /// Read pixel data from the mmap'd buffer.
    ///
    /// Called after the frame `ready` event. Returns a copy of the pixel data.
    pub fn read_pixels(&self) -> Vec<u8> {
        // SAFETY: mmap_ptr is valid and points to mmap_size bytes of readable memory.
        // The compositor has finished writing (we only call this after `ready`).
        #[expect(
            unsafe_code,
            reason = "reading from validated mmap pointer after compositor ready event"
        )]
        let pixels =
            unsafe { std::slice::from_raw_parts(self.mmap_ptr as *const u8, self.mmap_size) };
        pixels.to_vec()
    }
}

impl Drop for ShmFrameBuffer {
    fn drop(&mut self) {
        if self.mmap_ptr != libc::MAP_FAILED && !self.mmap_ptr.is_null() {
            // SAFETY: mmap_ptr was returned by a successful mmap() call with mmap_size.
            #[expect(
                unsafe_code,
                reason = "munmap requires unsafe FFI call to free mmap allocation"
            )]
            unsafe {
                libc::munmap(self.mmap_ptr, self.mmap_size);
            }
        }
        self.buffer.destroy();
        // Left alone, the compositor keeps the pool's memory mapped.
        self.pool.destroy();
    }
}

/// Counter for generating unique screenshot capture IDs.
/// Uses high range to avoid collision with PipeWire node IDs.
static SCREENSHOT_ID_COUNTER: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0x8000_0000);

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

/// State for one active screen capture (output → PipeWire stream).
pub struct ActiveCapture {
    /// The wl_output being captured.
    pub output: WlOutput,
    /// Output global name (for logging/matching).
    pub output_global_name: u32,
    /// PipeWire stream node ID to deliver frames to.
    pub node_id: u32,
    /// Whether to overlay the cursor in captured frames.
    pub cursor_overlay: bool,
    /// The allocated SHM buffer (reused across frames).
    pub shm_buffer: Option<ShmFrameBuffer>,
    /// The currently pending frame (waiting for ready/failed).
    pub pending_frame: Option<ZwlrScreencopyFrameV1>,
    /// When the current frame capture was initiated (for latency measurement).
    pub capture_started: Option<std::time::Instant>,
    /// Buffer format info from the most recent frame `buffer` event.
    pub pending_format: Option<BufferFormatInfo>,
    /// Whether we've received `buffer_done` (v3) for the current frame.
    pub buffer_done_received: bool,
    /// The DRM formats the current frame can be copied into as DMA-BUFs, with
    /// the size of each (from its `linux_dmabuf` events).
    dmabuf_formats: Vec<(u32, u32, u32)>,
    /// Whether `frame.copy()` has already been sent for the current frame.
    ///
    /// `zwlr_screencopy_frame_v1` is one-shot: `copy()` may be called exactly
    /// once per frame object. On v1/v2 (no `buffer_done` event) the
    /// `on_frame_buffer` handler invokes `allocate_and_copy` for every
    /// `buffer` event, and the protocol permits multiple `buffer` events per
    /// frame for SHM format enumeration. This flag prevents the second event
    /// from issuing a redundant `copy()` on an already-copied frame object,
    /// which would be a protocol violation. Reset in `request_next_frame`.
    pub copy_sent: bool,
    /// If set, this is a one-shot screenshot capture. The reply channel
    /// receives the pixel data when the frame is ready, and the capture
    /// is removed (no next-frame loop).
    pub screenshot_reply:
        Option<tokio::sync::oneshot::Sender<std::result::Result<ScreenshotData, String>>>,
    /// When the next frame may be asked for.
    schedule: Schedule,
    /// Nothing takes the stream's frames, so none is asked for.
    idle: bool,
    /// The stream buffers the compositor copies into.
    lent: LentBuffers,
    /// The buffers lent to the direct channel.
    direct: DirectPool,
    /// The stream buffer the pending frame is copied into.
    borrowed: Option<u64>,
    /// The pending frame waits for the consumer to give a buffer back.
    awaiting_buffer: bool,
    /// The stream's buffer generation the capture last saw.
    stream_generation: Option<u64>,
    /// The pending frame's format differs from the last one's.
    format_changed: bool,
    /// Captures that have failed since the last frame.
    failures: u32,
    /// Frames delivered for this capture. The first is always a plain
    /// `copy()`, so it arrives at once and whole; later ones may use
    /// `copy_with_damage()` (see [`ScreencopyState::set_copy_with_damage`]).
    frames_delivered: u64,
    /// Whether the current frame was asked for with `copy_with_damage()`, and
    /// so carries `damage` events.
    damage_requested: bool,
    /// `damage` events received for the current frame.
    pending_damage: Vec<DamageRect>,
    /// What the current frame's `flags` event and its output's transform say
    /// about its rows, kept until `ready`.
    pending_claim: OrientationClaim,
    /// The output's mode (`wl_output.mode`, in pixels) when this capture last
    /// saw it, so a later `done` can tell a real mode change from a repeat.
    output_mode: Option<(u32, u32)>,
    /// The name of the captured output while it's gone, to find it by when it returns.
    lost_output: Option<String>,
}

impl ActiveCapture {
    /// The current frame's damage, leaving none behind. Empty is the whole
    /// frame: a plain copy, or more boxes than are worth tracking.
    fn take_damage(&mut self) -> Vec<DamageRect> {
        frame_damage(self.damage_requested, &mut self.pending_damage)
    }
}

/// A frame's damage, leaving `pending` empty: the boxes when the copy asked for
/// damage and there aren't too many of them, otherwise none (the whole frame).
fn frame_damage(requested: bool, pending: &mut Vec<DamageRect>) -> Vec<DamageRect> {
    if requested && pending.len() <= MAX_DAMAGE_RECTS {
        std::mem::take(pending)
    } else {
        pending.clear();
        Vec::new()
    }
}

/// Whether a frame is asked for with `copy_with_damage()`, which the compositor
/// answers only once the output has changed.
///
/// A capture's first frame and a screenshot are wanted now, damage or not. So
/// is the first frame after the buffer changed size or format: the output was
/// resized, and a compositor needn't count its own mode change as damage. niri
/// doesn't, and held the first frame at the new size until something else on
/// the screen moved (5.5 s on a still desktop, where sway answered in 50 ms).
fn wants_damage(
    damage_available: bool,
    frames_delivered: u64,
    is_screenshot: bool,
    buffer_changed: bool,
) -> bool {
    damage_available && frames_delivered > 0 && !is_screenshot && !buffer_changed
}

/// Whether a wlr-screencopy `flags` event has `y_invert` set. A flag this
/// build doesn't know still leaves the `y_invert` bit readable.
pub(crate) fn y_inverted(flags: WEnum<zwlr_screencopy_frame_v1::Flags>) -> bool {
    let y_invert = zwlr_screencopy_frame_v1::Flags::YInvert;
    match flags {
        WEnum::Value(known) => known.contains(y_invert),
        WEnum::Unknown(bits) => bits & y_invert.bits() != 0,
    }
}

/// A `wl_output.transform` value as a [`FrameTransform`], whose variants carry
/// the same numbers. `None` for a value outside the eight, which states nothing.
pub(crate) fn frame_transform(transform: WEnum<wl_output::Transform>) -> Option<FrameTransform> {
    FrameTransform::from_wl_code(u32::from(transform))
}

/// What a wlr-screencopy frame says about its rows.
///
/// The buffer holds the output's picture with the output's `wl_output`
/// transform applied, as the compositor scans it out, and `y_invert` says its
/// rows were then stored bottom-up: the output's transform followed by a
/// vertical flip. Sway measured this way at all four rotations, and
/// xdg-desktop-portal-wlr declares the same transform for the same buffers.
/// While the output's transform isn't known, neither is the layout.
fn screencopy_claim(
    output_transform: Option<FrameTransform>,
    y_inverted: bool,
) -> OrientationClaim {
    match output_transform {
        Some(output_transform) => {
            OrientationClaim::Declared(output_transform.with_vertical_flip(y_inverted))
        }
        None => OrientationClaim::Unknown,
    }
}

/// Raw frame data sent through the direct frame channel.
///
/// Non-exhaustive, so that a field can be added without a major release. Code
/// outside this crate can't build one with a struct literal; it can start from
/// `RawFrame::default()` and set the fields it needs.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RawFrame {
    /// The real per-output identifier (PipeWire node ID convention, matching
    /// `StreamInfo::node_id`) this frame was captured from. A single shared
    /// direct-frame channel multiplexes every monitor's captures together
    /// (`ScreencopyState`/`ExtCaptureState` each hold one `frame_tx`), so
    /// consumers need this to route or composite frames per monitor instead
    /// of losing which output they came from.
    pub node_id: u32,
    /// Pixel data, in whatever channel order `format_raw` describes -- not
    /// necessarily BGRx. See [`crate::types::wl_shm_format_needs_rb_swap`].
    pub data: FrameData,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Row stride in bytes.
    pub stride: u32,
    /// `wl_shm` format (raw u32) -- NOT an SPA format, despite the field's
    /// resemblance to one. This is the value from the `zwlr_screencopy_frame_v1`
    /// `buffer` event's `wl_shm::Format`, cast to `u32`. A consumer that treats
    /// it as an already-SPA value, or ignores it and assumes BGRx, gets the
    /// wrong channel order on any compositor that doesn't deliver xrgb8888
    /// (e.g. wlroots + virtio-gpu delivers xbgr8888).
    pub format_raw: u32,
    /// Regions changed since the previous frame. Empty means "treat the whole
    /// frame as damaged" (see [`DamageRect`]): on this (wlr-screencopy) path
    /// that's a capture's first frame, any frame asked for with plain `copy`
    /// (protocol version 1, or `copy_with_damage` turned off), and a frame
    /// whose damage came as more rectangles than are worth tracking.
    /// Populated on the `ext-image-copy-capture` path too, see `ext_capture.rs`.
    ///
    /// Each rectangle is in the buffer's coordinates, as the compositor sent
    /// it: the picture as `claim` declares it, before any transform `claim`
    /// names. See [`DamageRect`] for what that assumes on this path.
    pub damage_regions: Vec<DamageRect>,
    /// What the compositor said about `data`'s rows, in the types
    /// lamco-pipewire's frames use: `Declared` with the transform that was
    /// applied to the upright picture to give `data`, whose inverse makes it
    /// upright again, or `Unknown` when it said nothing.
    ///
    /// A wlr-screencopy frame declares its output's `wl_output` transform,
    /// followed by a vertical flip when its `flags` event has `y_invert`. An
    /// ext-image-copy-capture frame declares the `FrameTransform` with the
    /// number its `transform` event sent. Nothing is applied to `data` or to
    /// `damage_regions`.
    pub claim: OrientationClaim,
    /// The time the compositor gave for this frame: `presentation_time` from
    /// `ext-image-copy-capture`, or the one in `wlr-screencopy`'s `ready`.
    /// wlroots gives the output's commit time on `CLOCK_MONOTONIC` in both.
    /// `wlr-screencopy` lets a compositor use a clock with any offset.
    pub presentation_time: Option<std::time::Duration>,
    /// The pointer, in the `Metadata` cursor mode. A frame with a cursor and
    /// neither `data` nor `dmabuf` is a cursor-only update: The picture hasn't
    /// changed.
    pub cursor: Option<super::cursor::FrameCursor>,
    /// The picture as a GPU buffer, for a consumer that asked for them (see
    /// `WaylandConnection::enable_direct_dmabuf`). `data` is empty then, and
    /// `stride` and `format_raw` describe the memory frame that would have been
    /// sent instead.
    pub dmabuf: Option<super::frame_data::DmaFrame>,
}

/// The time from a frame's presentation time to now, or `None` if it isn't a
/// time on `CLOCK_MONOTONIC`: in the future, or implausibly old.
pub(super) fn content_age(
    presentation_time: Option<std::time::Duration>,
) -> Option<std::time::Duration> {
    let now = nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC)
        .ok()
        .map(std::time::Duration::from)?;
    now.checked_sub(presentation_time?)
        .filter(|age| *age < std::time::Duration::from_secs(10))
}

impl Default for RawFrame {
    // Written out because `OrientationClaim` has no default: A frame nothing
    // was said about is `Unknown`, which isn't a claim of upright.
    fn default() -> Self {
        Self {
            node_id: 0,
            data: FrameData::default(),
            width: 0,
            height: 0,
            stride: 0,
            format_raw: 0,
            damage_regions: Vec::new(),
            claim: OrientationClaim::Unknown,
            presentation_time: None,
            cursor: None,
            dmabuf: None,
        }
    }
}

/// Screencopy protocol state for wlr-screencopy-unstable-v1.
#[derive(Default)]
pub struct ScreencopyState {
    /// The screencopy manager global.
    pub manager: Option<ZwlrScreencopyManagerV1>,
    /// Protocol version of the bound manager (1, 2, or 3).
    /// v3 adds `buffer_done` and `linux_dmabuf` events.
    pub manager_version: u32,
    /// Total `ready` events received from the compositor (includes ready events
    /// that early-return without emitting, e.g., missing capture entry or shm buffer).
    frame_count: u64,
    /// Subset of `frame_count` for which a frame was successfully sent on the
    /// direct frame channel. Compared against `frame_count` this surfaces any
    /// portal-generic-internal loss; compared against the downstream consumer's
    /// drop counter it confirms or refutes "frames lost before reaching consumer."
    /// Tracks the wlr-screencopy direct-channel path only; PipeWire path has
    /// its own queue metrics, and the screenshot reply path is one-shot.
    frames_sent_to_channel: u64,
    /// Active captures, keyed by PipeWire node ID.
    pub captures: HashMap<u32, ActiveCapture>,
    /// Reference to the PipeWire manager for sending frame data.
    pub pipewire: Option<Arc<PipeWireManager>>,
    /// Direct frame channel for in-process consumers (bypasses PipeWire).
    pub frame_tx: Option<std::sync::mpsc::Sender<RawFrame>>,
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
    /// The compositor's default DMA-BUF feedback object, kept so it goes on
    /// reporting.
    pub(super) dmabuf_feedback: Option<ZwpLinuxDmabufFeedbackV1>,
    /// What the compositor says about the device and modifiers of DMA-BUFs,
    /// which a frame's `linux_dmabuf` event doesn't.
    pub(super) feedback: crate::dmabuf::Feedback,
    /// Health event sender for capture metrics.
    pub health_tx: Option<crate::health::HealthSender>,
    /// Minimum wall-clock interval between successive `capture_output`
    /// requests for a given output. Zero (the default) disables pacing
    /// entirely, preserving the original flat-out request loop.
    ///
    /// `capture_output` has no compositor-side rate limiting: the
    /// compositor is free to fulfill requests as fast as they're sent.
    /// Some compositors throttle fulfillment to their own repaint cycle;
    /// others (observed: wayfire) do not, so an unpaced loop here burns a
    /// full render + SHM copy for every frame the downstream consumer has
    /// no room for, only to have it dropped moments later by a bounded
    /// channel. Pacing the request itself avoids that wasted work instead
    /// of discarding it after the fact.
    min_frame_interval: Duration,
    /// Plain `copy()` for every frame, never `copy_with_damage()`. Off by
    /// default, see [`ScreencopyState::set_copy_with_damage`].
    plain_copy_only: bool,
    /// Each output's transform as its latest `wl_output.geometry` stated it,
    /// keyed by global name. A wlr-screencopy frame's rows are laid out by it,
    /// and the frame's own events don't repeat it. Absent while unknown.
    output_transforms: HashMap<u32, FrameTransform>,
}

/// More damage rectangles than this for one frame are reported as the whole
/// frame: past that, tracking them costs the consumer more than it saves.
const MAX_DAMAGE_RECTS: usize = 64;

impl ScreencopyState {
    /// Set the minimum interval between capture requests. Zero disables
    /// pacing (default). Call before the event loop starts processing
    /// frames for this to take effect from the first paced request.
    pub fn set_min_frame_interval(&mut self, interval: Duration) {
        self.min_frame_interval = interval;
    }

    /// Whether frames after a capture's first are asked for with
    /// `copy_with_damage()` (protocol version 2 and later). On (the default),
    /// the compositor answers only once the output has changed, so a still
    /// desktop costs neither side anything, and each frame says what changed.
    /// With plain `copy()` the compositor renders and copies a frame for every
    /// request, changed or not: on a still sway desktop that was 30 frames a
    /// second, most of them dropped downstream.
    ///
    /// wlroots switches to a software cursor while a client asks for the
    /// cursor in its frames, so cursor motion damages the output and still
    /// produces frames. A compositor that draws a hardware cursor into the
    /// copy without damaging the output would leave the cursor still in
    /// captured frames under `copy_with_damage()`; turn it off for that one.
    pub fn set_copy_with_damage(&mut self, enabled: bool) {
        self.plain_copy_only = !enabled;
    }
    /// Start capturing an output.
    ///
    /// Sends the initial `capture_output` request to the compositor.
    pub fn start_capture(
        &mut self,
        qh: &QueueHandle<WaylandState>,
        output: WlOutput,
        output_global_name: u32,
        node_id: u32,
        cursor_mode: CursorMode,
    ) {
        let Some(manager) = &self.manager else {
            tracing::error!("Cannot start capture: screencopy manager not bound");
            return;
        };

        let cursor_overlay = match cursor_mode {
            CursorMode::Embedded => 1,
            _ => 0,
        };

        tracing::info!(
            node_id,
            output = output_global_name,
            cursor_overlay,
            "Starting screencopy capture"
        );

        // Request the first frame from the compositor.
        // The frame will be created with node_id as user data so we can
        // route events back to the right ActiveCapture.
        let frame = manager.capture_output(cursor_overlay, &output, qh, node_id);

        let capture = ActiveCapture {
            output,
            output_global_name,
            node_id,
            cursor_overlay: cursor_overlay != 0,
            shm_buffer: None,
            pending_frame: Some(frame),
            pending_format: None,
            buffer_done_received: false,
            dmabuf_formats: Vec::new(),
            copy_sent: false,
            screenshot_reply: None,
            capture_started: None,
            schedule: {
                let now = Instant::now();
                let mut schedule = Schedule::new(now);
                schedule.issued(now, self.min_frame_interval);
                schedule
            },
            failures: 0,
            idle: false,
            lent: LentBuffers::default(),
            direct: DirectPool::default(),
            borrowed: None,
            awaiting_buffer: false,
            stream_generation: None,
            format_changed: false,
            frames_delivered: 0,
            damage_requested: false,
            pending_damage: Vec::new(),
            pending_claim: OrientationClaim::Unknown,
            output_mode: None,
            lost_output: None,
        };

        self.captures.insert(node_id, capture);
        // Before version 3 there are no `linux_dmabuf` events to wait for.
        if self.manager_version < 3 {
            self.offer_dmabuf(node_id);
        }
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
    /// When the mode really changed, the frame pending on each continuous
    /// capture of that output is dropped and a new one requested at once. A
    /// frame asked for before the change may be held for damage that a mode
    /// change doesn't produce; the new frame's buffer has the new size, so it
    /// is taken as a plain copy (see [`wants_damage`]) and arrives at once.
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
        let mut renew = Vec::new();
        for capture in self.captures.values_mut() {
            if capture.output_global_name != output_global_name
                || capture.screenshot_reply.is_some()
            {
                continue;
            }
            if super::ext_capture::mode_changed(capture.output_mode, (width, height)) {
                renew.push(capture.node_id);
            }
            capture.output_mode = Some((width, height));
        }
        for node_id in renew {
            let Some(capture) = self.captures.get_mut(&node_id) else {
                continue;
            };
            if capture.pending_frame.is_none() {
                // No frame outstanding: the next request is already the new size's.
                continue;
            }
            capture.pending_damage.clear();
            capture.pending_claim = OrientationClaim::Unknown;
            tracing::info!(
                node_id,
                output = output_global_name,
                width,
                height,
                "Output mode changed: asking for a new screencopy frame at once"
            );
            self.abandon_frame(node_id);
            self.issue_next_frame_request(node_id, qh);
        }
    }

    /// The output `output_global_name` was removed: Its captures ask for nothing
    /// until it returns. A request for a released `wl_output` is never answered,
    /// so one more would leave the capture waiting for good.
    pub(crate) fn on_output_removed(&mut self, output_global_name: u32, output_name: &str) {
        let lost: Vec<u32> = self
            .captures
            .values()
            .filter(|c| c.output_global_name == output_global_name && c.lost_output.is_none())
            .map(|c| c.node_id)
            .collect();
        for node_id in lost {
            self.abandon_frame(node_id);
            let Some(capture) = self.captures.get_mut(&node_id) else {
                continue;
            };
            if let Some(reply) = capture.screenshot_reply.take() {
                let _ = reply.send(Err("The output was removed".to_string()));
                self.captures.remove(&node_id);
                continue;
            }
            capture.pending_damage.clear();
            capture.pending_claim = OrientationClaim::Unknown;
            capture.schedule = Schedule::new(Instant::now());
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
                capture.output = output.clone();
                capture.output_global_name = output_global_name;
                capture.output_mode = Some(mode);
                capture.failures = 0;
                capture.frames_delivered = 0;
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
                self.issue_next_frame_request(node_id, qh);
            }
        }
    }

    /// Start a one-shot screenshot capture of an output.
    ///
    /// Captures a single frame and sends the pixel data through the reply
    /// channel. The capture is removed after the frame is received.
    pub fn start_screenshot(
        &mut self,
        qh: &QueueHandle<WaylandState>,
        output: WlOutput,
        output_global_name: u32,
        reply: tokio::sync::oneshot::Sender<std::result::Result<ScreenshotData, String>>,
    ) {
        let Some(manager) = &self.manager else {
            let _ = reply.send(Err("Screencopy manager not bound".to_string()));
            return;
        };

        let screenshot_id =
            SCREENSHOT_ID_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        tracing::info!(
            screenshot_id,
            output = output_global_name,
            "Starting one-shot screenshot capture"
        );

        let frame = manager.capture_output(1, &output, qh, screenshot_id);

        let capture = ActiveCapture {
            output,
            output_global_name,
            node_id: screenshot_id,
            cursor_overlay: true,
            shm_buffer: None,
            pending_frame: Some(frame),
            pending_format: None,
            buffer_done_received: false,
            dmabuf_formats: Vec::new(),
            copy_sent: false,
            screenshot_reply: Some(reply),
            capture_started: None,
            schedule: Schedule::new(Instant::now()),
            failures: 0,
            idle: false,
            lent: LentBuffers::default(),
            direct: DirectPool::default(),
            borrowed: None,
            awaiting_buffer: false,
            stream_generation: None,
            format_changed: false,
            frames_delivered: 0,
            damage_requested: false,
            pending_damage: Vec::new(),
            pending_claim: OrientationClaim::Unknown,
            output_mode: None,
            lost_output: None,
        };

        self.captures.insert(screenshot_id, capture);
    }

    /// Stop capturing an output.
    pub fn stop_capture(&mut self, node_id: u32) {
        self.abandon_frame(node_id);
        if let Some(mut capture) = self.captures.remove(&node_id) {
            // Destroy the pending frame if any
            if let Some(frame) = capture.pending_frame.take() {
                frame.destroy();
            }
            // SHM buffer is dropped automatically
            tracing::info!(node_id, "Stopped screencopy capture");
        }
    }

    /// Handle the `buffer` event from a screencopy frame.
    ///
    /// Records the offered SHM format. For v1/v2 (no `buffer_done` event),
    /// immediately allocates the buffer and calls `frame.copy()`.
    pub fn on_frame_buffer(
        &mut self,
        node_id: u32,
        format_info: BufferFormatInfo,
        qh: &QueueHandle<WaylandState>,
    ) {
        if let Some(capture) = self.captures.get_mut(&node_id) {
            // Store the first offered SHM format (we prefer the first one)
            if capture.pending_format.is_none() {
                tracing::debug!(
                    node_id,
                    format = format_info.format_raw,
                    width = format_info.width,
                    height = format_info.height,
                    stride = format_info.stride,
                    "Screencopy frame buffer format received"
                );
                capture.pending_format = Some(format_info);
            }
        }

        // For v1/v2, there is no buffer_done event — allocate and copy immediately
        // after the first buffer event.
        if self.manager_version < 3 {
            self.allocate_and_copy(node_id, qh);
        }
    }

    /// Handle a `linux_dmabuf` event (v3+): The frame can be copied into a
    /// DMA-BUF of this DRM format and size.
    pub fn on_frame_dmabuf(&mut self, node_id: u32, format: u32, width: u32, height: u32) {
        if let Some(capture) = self.captures.get_mut(&node_id) {
            tracing::debug!(
                node_id,
                format = format!("{format:#010x}"),
                width,
                height,
                "Screencopy frame dmabuf format"
            );
            capture.dmabuf_formats.push((format, width, height));
        }
    }

    /// Tell the stream what the compositor takes as DMA-BUFs, or that it takes
    /// none, so its consumer can be offered them beside shared memory.
    fn offer_dmabuf(&self, node_id: u32) {
        let Some(pipewire) = &self.pipewire else {
            return;
        };
        pipewire.offer_dmabuf(node_id, self.dmabuf_offer(node_id));
    }

    /// What the compositor takes as DMA-BUFs for a stream's pictures: The
    /// formats of the frame's `linux_dmabuf` events, with the device and the
    /// modifiers its feedback names. Not for the direct channel, which reads
    /// the pixels itself, or for screenshots.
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
        let device = self.feedback.device()?;
        let &(_, width, height) = capture.dmabuf_formats.first()?;
        let formats: Vec<(u32, Vec<u64>)> = capture
            .dmabuf_formats
            .iter()
            .filter(|&&(_, w, h)| (w, h) == (width, height))
            .map(|&(format, ..)| (format, self.feedback.modifiers_for(format)))
            .filter(|(_, modifiers)| !modifiers.is_empty())
            .collect();
        (!formats.is_empty()).then_some(crate::pipewire::DmabufOffer {
            width,
            height,
            device,
            formats,
        })
    }

    /// Handle the `buffer_done` event (v3+).
    ///
    /// All buffer format events have been sent. Allocate the SHM buffer
    /// and call `frame.copy()`.
    pub fn on_frame_buffer_done(&mut self, node_id: u32, qh: &QueueHandle<WaylandState>) {
        if let Some(capture) = self.captures.get_mut(&node_id) {
            capture.buffer_done_received = true;
            self.offer_dmabuf(node_id);
            self.allocate_and_copy(node_id, qh);
        }
    }

    /// Allocate SHM buffer and initiate copy for a frame.
    ///
    /// Called after `buffer_done` (v3) or after the first `buffer` event
    /// when using v1/v2 protocol versions.
    fn allocate_and_copy(&mut self, node_id: u32, qh: &QueueHandle<WaylandState>) {
        let Some(shm) = &self.shm else {
            tracing::error!("Cannot allocate screencopy buffer: wl_shm not bound");
            return;
        };
        let shm = shm.clone();

        let Some(capture) = self.captures.get_mut(&node_id) else {
            return;
        };

        let Some(format) = capture.pending_format else {
            tracing::error!(node_id, "No buffer format available for frame copy");
            return;
        };

        // Reuse existing SHM buffer if format matches, otherwise allocate new one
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
                        "Allocated new SHM frame buffer"
                    );
                    capture.shm_buffer = Some(buf);
                }
                Err(e) => {
                    tracing::error!(node_id, error = %e, "Failed to allocate SHM buffer");
                    return;
                }
            }
        }

        capture.format_changed = needs_new_buffer;
        self.copy_frame(node_id, qh);
    }

    /// Ask the compositor to copy the pending frame: Into a stream buffer when
    /// it can write one, or into memory of our own. With no buffer free, the
    /// frame waits for one.
    ///
    /// Guard against re-issuing `copy()` on a frame object that already
    /// received one. The wlr-screencopy state machine permits multiple `buffer`
    /// events per frame (SHM format enumeration on v1/v2 where there's no
    /// `buffer_done` to delimit), so this can be entered repeatedly; the
    /// protocol only allows ONE `copy()` per frame object.
    fn copy_frame(&mut self, node_id: u32, qh: &QueueHandle<WaylandState>) {
        let damage_available = self.manager_version >= 2 && !self.plain_copy_only;
        if self
            .captures
            .get(&node_id)
            .is_none_or(|c| c.copy_sent || c.pending_frame.is_none() || c.shm_buffer.is_none())
        {
            return;
        }
        let lend = self.lend(node_id);
        let (shm, dmabuf) = (self.shm.clone(), self.linux_dmabuf.clone());
        let pipewire = self.pipewire.clone();
        let direct = self.frame_tx.is_some();
        let Some(capture) = self.captures.get_mut(&node_id) else {
            return;
        };
        capture.awaiting_buffer = matches!(lend, Lend::Wait);
        if capture.awaiting_buffer {
            return;
        }
        let (Some(frame), Some(buf)) = (&capture.pending_frame, &capture.shm_buffer) else {
            return;
        };
        let lent = match (lend, shm) {
            (
                Lend::Buffer {
                    id,
                    generation,
                    memory,
                },
                Some(shm),
            ) => {
                // wlr-screencopy copies the whole frame, so what the buffer
                // lacks needn't be said.
                let importers = super::lent::Importers {
                    shm: Some(&shm),
                    dmabuf: dmabuf.as_ref(),
                };
                // A dma-buf goes to the compositor only in a format and size
                // this frame's events named.
                let accepted = match &memory {
                    Memory::Shared(_) => true,
                    Memory::Dma(buffer) => capture.dmabuf_formats.contains(&(
                        buffer.fourcc,
                        buffer.width,
                        buffer.height,
                    )),
                };
                let borrowed = accepted
                    .then(|| {
                        capture
                            .lent
                            .borrow(importers, qh, id, generation, &memory, &buf.format)
                    })
                    .flatten();
                if borrowed.is_some() {
                    capture.borrowed = Some(id);
                } else if direct {
                    capture.direct.give_back(id);
                } else if let Some(pipewire) = &pipewire {
                    pipewire.give_back(node_id, id);
                }
                borrowed.map(|(buffer, _)| buffer)
            }
            _ => None,
        };
        let target = lent.as_ref().unwrap_or(&buf.buffer);
        capture.capture_started = Some(std::time::Instant::now());
        let with_damage = wants_damage(
            damage_available,
            capture.frames_delivered,
            capture.screenshot_reply.is_some(),
            capture.format_changed,
        );
        capture.damage_requested = with_damage;
        capture.pending_damage.clear();
        // `flags` comes after the copy and before `ready`, once per frame.
        capture.pending_claim = OrientationClaim::Unknown;
        if with_damage {
            frame.copy_with_damage(target);
        } else {
            frame.copy(target);
        }
        capture.copy_sent = true;
        tracing::trace!(node_id, with_damage, "Sent frame copy to compositor");
    }

    /// Where the pending frame goes: A buffer its consumer reads, of the direct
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
    /// channel's consumer takes them: A format the engines import without a
    /// channel swap, on the device the compositor named.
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
        capture.awaiting_buffer = false;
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

    /// Handle a `damage` event: one changed box of the frame being copied, sent
    /// before `ready` when the copy was `copy_with_damage()`.
    pub fn on_frame_damage(&mut self, node_id: u32, rect: DamageRect) {
        let Some(capture) = self.captures.get_mut(&node_id) else {
            return;
        };
        if capture.pending_damage.len() <= MAX_DAMAGE_RECTS {
            capture.pending_damage.push(rect);
        }
    }

    /// Handle a `flags` event: what the compositor says about the rows of the
    /// frame being copied, sent once before `ready`.
    pub fn on_frame_flags(&mut self, node_id: u32, y_inverted: bool) {
        if let Some(capture) = self.captures.get_mut(&node_id) {
            let output_transform = self
                .output_transforms
                .get(&capture.output_global_name)
                .copied();
            capture.pending_claim = screencopy_claim(output_transform, y_inverted);
        }
    }

    /// The output `output_global_name` stated its transform (a
    /// `wl_output.geometry`, sent again whenever the output changes). `None`
    /// is a value outside the eight, which leaves the transform unknown.
    pub(crate) fn note_output_transform(
        &mut self,
        output_global_name: u32,
        transform: Option<FrameTransform>,
    ) {
        match transform {
            Some(transform) => {
                self.output_transforms.insert(output_global_name, transform);
            }
            None => {
                self.output_transforms.remove(&output_global_name);
            }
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
        capture.frames_delivered += 1;
        let failed = std::mem::take(&mut capture.failures);
        if failed > 0 {
            tracing::info!(node_id, failed, "Screencopy delivers frames again");
        }
        let damage_regions = capture.take_damage();
        let claim = std::mem::replace(&mut capture.pending_claim, OrientationClaim::Unknown);

        let borrowed = capture.borrowed.take();
        capture.lent.captured(borrowed, &damage_regions);

        let Some(buf) = &capture.shm_buffer else {
            tracing::error!(node_id, "Frame ready but no SHM buffer");
            // If this was a screenshot, send error through reply
            if let Some(reply) = capture.screenshot_reply.take() {
                let _ = reply.send(Err("No SHM buffer available".to_string()));
            }
            return None;
        };

        // A lent buffer goes to the consumer as the compositor wrote it: The
        // direct channel's is the frame itself, the stream's is queued.
        let in_place = borrowed.is_some();
        let (data, borrowed, dmabuf) = match borrowed {
            Some(id) if self.frame_tx.is_some() => {
                let (data, dmabuf) = capture.direct.frame(id);
                (data, None, dmabuf)
            }
            Some(id) => (FrameData::default(), Some(id), None),
            None => (buf.read_pixels().into(), None, None),
        };
        Some(Finished {
            data,
            width: buf.format.width,
            height: buf.format.height,
            stride: buf.format.stride,
            format_raw: buf.format.format_raw,
            is_screenshot: capture.screenshot_reply.is_some(),
            damage_regions,
            claim,
            borrowed,
            in_place,
            dmabuf,
        })
    }

    /// Handle the `ready` event from a screencopy frame.
    ///
    /// The compositor has finished writing pixel data. Read from SHM,
    /// send to PipeWire (or reply channel for screenshots), and request
    /// the next frame (or remove the capture for screenshots).
    pub fn on_frame_ready(
        &mut self,
        node_id: u32,
        presentation_time: Option<std::time::Duration>,
        qh: &QueueHandle<WaylandState>,
    ) {
        self.frame_count += 1;

        // Measure capture latency
        let capture_latency = self
            .captures
            .get(&node_id)
            .and_then(|c| c.capture_started)
            .map(|start| start.elapsed());

        if self.frame_count <= 3 || self.frame_count.is_multiple_of(1000) {
            tracing::debug!(
                node_id,
                frame_count = self.frame_count,
                frames_sent_to_channel = self.frames_sent_to_channel,
                capture_latency_us = capture_latency.map(|d| d.as_micros() as u64),
                "Screencopy frame ready"
            );
        }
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
            // One-shot screenshot: send data through reply channel and remove capture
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
                tracing::info!(node_id, width, height, "Screenshot capture complete");
            }
        } else {
            // Continuous capture: send frame and request next
            // Zero damage boxes is a whole-frame update, counted as one.
            let damage_region_count =
                u32::try_from(damage_regions.len().max(1)).unwrap_or(u32::MAX);
            let captured = RawFrame {
                node_id,
                data,
                width,
                height,
                stride,
                format_raw,
                damage_regions,
                claim,
                presentation_time,
                cursor: None,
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
                (width * height * 4) as usize, // RGBA
                damage_region_count,
                in_place,
            );

            self.request_next_frame(node_id, qh);
        }
    }

    /// Hand a captured frame to the direct channel, or to PipeWire without one.
    fn deliver(&mut self, frame: RawFrame) {
        let (node_id, width, height) = (frame.node_id, frame.width, frame.height);
        if let Some(tx) = &self.frame_tx {
            // Direct channel path: raw frame data to an in-process consumer
            if tx.send(frame).is_err() {
                tracing::warn!(node_id, "Direct frame channel closed");
            } else {
                self.frames_sent_to_channel += 1;
                tracing::trace!(node_id, width, height, "Sent frame via direct channel");
            }
        } else if let Some(pw) = &self.pipewire {
            // PipeWire path, for external consumers
            pw.queue_frame(frame);
            tracing::trace!(node_id, width, height, "Queued frame to PipeWire");
        }
    }

    /// Emit the health event for a delivered frame.
    fn report_frame(
        &self,
        node_id: u32,
        capture_latency: Option<std::time::Duration>,
        presentation_time: Option<std::time::Duration>,
        frame_size_bytes: usize,
        damage_region_count: u32,
        in_place: bool,
    ) {
        if let Some(health_tx) = &self.health_tx {
            let _ = health_tx.try_send(crate::health::PortalHealthEvent::FrameCaptured {
                node_id,
                capture_latency: capture_latency.unwrap_or(std::time::Duration::ZERO),
                content_age: content_age(presentation_time),
                frame_size_bytes,
                frame_number: self.frame_count,
                damage_region_count,
                in_place,
            });
        }
    }

    /// Handle the `failed` event from a screencopy frame.
    ///
    /// The frame capture failed. For regular captures, retry. For screenshots,
    /// send an error through the reply channel.
    pub fn on_frame_failed(&mut self, node_id: u32, _qh: &QueueHandle<WaylandState>) {
        self.abandon_frame(node_id);
        if let Some(capture) = self.captures.get_mut(&node_id) {
            // The removed output's last frame can still fail after the removal
            if capture.lost_output.is_some() {
                return;
            }

            // For screenshots, send error and remove
            if capture.screenshot_reply.is_some() {
                if let Some(mut capture) = self.captures.remove(&node_id)
                    && let Some(reply) = capture.screenshot_reply.take()
                {
                    let _ = reply.send(Err("Screencopy frame capture failed".to_string()));
                }
                tracing::warn!(node_id, "Screenshot capture failed");
                return;
            }

            capture.failures = capture.failures.saturating_add(1);
            capture
                .schedule
                .hold(Instant::now() + pacing::retry_delay(capture.failures));
            if capture.failures == 1 {
                tracing::warn!(node_id, "Screencopy frame failed, retrying");
            } else {
                tracing::debug!(
                    node_id,
                    failures = capture.failures,
                    "Screencopy frame failed"
                );
            }

            // Emit health event for failed frame
            if let Some(health_tx) = &self.health_tx {
                let _ = health_tx.try_send(crate::health::PortalHealthEvent::FrameFailed {
                    node_id,
                    reason: "Screencopy frame capture failed".to_string(),
                });
            }
        }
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

    /// Request the next frame from the compositor, subject to pacing.
    ///
    /// A request that comes before its time is deferred, and
    /// `pump_paced_requests` issues it once due.
    fn request_next_frame(&mut self, node_id: u32, qh: &QueueHandle<WaylandState>) {
        let Some(capture) = self.captures.get_mut(&node_id) else {
            return;
        };
        if !capture.schedule.try_at(Instant::now()) {
            return;
        }
        self.issue_next_frame_request(node_id, qh);
    }

    /// Unconditionally issue the `capture_output` request for the next
    /// frame. Called from `request_next_frame` when pacing allows it
    /// immediately, or from `pump_paced_requests` once a deferred
    /// capture's pacing interval has elapsed.
    fn issue_next_frame_request(&mut self, node_id: u32, qh: &QueueHandle<WaylandState>) {
        let interval = self.frame_interval(node_id);
        let Some(manager) = &self.manager else { return };

        let Some(capture) = self.captures.get_mut(&node_id) else {
            return;
        };
        if capture.lost_output.is_some() {
            return;
        }

        // Reset per-frame state
        capture.pending_format = None;
        capture.dmabuf_formats.clear();
        capture.buffer_done_received = false;
        capture.copy_sent = false;

        // Request next frame
        let cursor = i32::from(capture.cursor_overlay);
        let frame = manager.capture_output(cursor, &capture.output, qh, node_id);
        capture.pending_frame = Some(frame);
        capture.schedule.issued(Instant::now(), interval);
    }

    /// Stop asking for frames that nothing takes, and ask again for those that
    /// are wanted once more. A capture delivers one frame first, so its stream
    /// knows the size and pixel order to offer.
    ///
    /// A resumed capture's first request is a plain copy, the whole screen as
    /// it is: One that waits for damage would show nothing on a still screen.
    pub(super) fn sync_activity(&mut self, qh: &QueueHandle<WaylandState>) {
        let mut suspend = Vec::new();
        let mut resume = Vec::new();
        for (&node_id, capture) in &self.captures {
            if capture.screenshot_reply.is_some() {
                continue;
            }
            let wanted =
                pacing::frames_wanted(self.pipewire.as_deref(), self.frame_tx.is_some(), node_id);
            if capture.idle && wanted {
                resume.push(node_id);
            } else if !capture.idle && !wanted && capture.frames_delivered > 0 {
                suspend.push(node_id);
            }
        }
        let mut renew = Vec::new();
        if let Some(pipewire) = &self.pipewire {
            for (&node_id, capture) in &mut self.captures {
                if capture.idle || capture.screenshot_reply.is_some() {
                    continue;
                }
                let generation = pipewire.buffer_generation(node_id);
                if capture.stream_generation.is_some() && generation != capture.stream_generation {
                    renew.push(node_id);
                }
                capture.stream_generation = generation;
            }
        }
        for node_id in renew {
            // Nothing else writes into new buffers until the screen changes.
            tracing::debug!(node_id, "New stream buffers: asking for a whole frame");
            self.abandon_frame(node_id);
            if let Some(capture) = self.captures.get_mut(&node_id) {
                capture.frames_delivered = 0;
            }
            self.issue_next_frame_request(node_id, qh);
        }
        for node_id in suspend {
            tracing::debug!(node_id, "Nothing takes the stream: asking for no frames");
            self.abandon_frame(node_id);
            if let Some(capture) = self.captures.get_mut(&node_id) {
                capture.pending_damage.clear();
                capture.pending_claim = OrientationClaim::Unknown;
                capture.idle = true;
            }
            if let Some(pipewire) = &self.pipewire {
                pipewire.discard_frame(node_id);
            }
        }
        for node_id in resume {
            tracing::debug!(node_id, "The stream is taken again: asking for a frame");
            if let Some(capture) = self.captures.get_mut(&node_id) {
                capture.idle = false;
                capture.frames_delivered = 0;
            }
            self.issue_next_frame_request(node_id, qh);
        }
    }

    /// Issue deferred frame requests whose pacing interval has elapsed.
    ///
    /// Pacing works by declining to issue a request immediately, so nothing
    /// else generates a Wayland event to re-enter `on_frame_ready` and try
    /// again. The event loop calls this periodically so paced captures
    /// still make progress.
    pub fn pump_paced_requests(&mut self, qh: &QueueHandle<WaylandState>) {
        let waiting: Vec<u32> = self
            .captures
            .iter()
            .filter(|(_, c)| c.awaiting_buffer && !c.idle)
            .map(|(&id, _)| id)
            .collect();
        for node_id in waiting {
            self.copy_frame(node_id, qh);
        }
        let now = Instant::now();
        let due: Vec<u32> = self
            .captures
            .iter()
            .filter(|(_, c)| {
                c.pending_frame.is_none()
                    && !c.idle
                    && c.screenshot_reply.is_none()
                    && c.schedule.is_overdue(now)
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
        self.captures
            .values()
            .filter(|c| c.pending_frame.is_none() && !c.idle && c.screenshot_reply.is_none())
            .filter_map(|c| c.schedule.wakeup())
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_nothing_was_said_about_claims_nothing() {
        assert_eq!(RawFrame::default().claim, OrientationClaim::Unknown);
    }

    #[test]
    fn y_invert_is_read_from_the_flags_event() {
        use zwlr_screencopy_frame_v1::Flags;

        assert!(y_inverted(WEnum::Value(Flags::YInvert)));
        assert!(!y_inverted(WEnum::Value(Flags::empty())));
        // A later protocol revision's flag beside it doesn't hide the bit.
        assert!(y_inverted(WEnum::Unknown(0b11)));
        assert!(!y_inverted(WEnum::Unknown(0b10)));
    }

    /// A picture whose every pixel is a different number, so that where each one
    /// went can be read back.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Picture {
        width: usize,
        height: usize,
        pixels: Vec<usize>,
    }

    impl Picture {
        fn numbered(width: usize, height: usize) -> Self {
            Self::from_fn(width, height, |x, y| y * width + x)
        }

        fn from_fn(width: usize, height: usize, pixel: impl Fn(usize, usize) -> usize) -> Self {
            let pixels = (0..height)
                .flat_map(|y| (0..width).map(move |x| (x, y)))
                .map(|(x, y)| pixel(x, y))
                .collect();
            Self {
                width,
                height,
                pixels,
            }
        }

        fn at(&self, x: usize, y: usize) -> usize {
            self.pixels[y * self.width + x]
        }

        fn mirrored(&self) -> Self {
            Self::from_fn(self.width, self.height, |x, y| {
                self.at(self.width - 1 - x, y)
            })
        }

        /// A quarter turn counter-clockwise: the right-hand column becomes the top row.
        fn turned(&self) -> Self {
            Self::from_fn(self.height, self.width, |x, y| {
                self.at(self.width - 1 - y, x)
            })
        }

        fn rows_reversed(&self) -> Self {
            Self::from_fn(self.width, self.height, |x, y| {
                self.at(x, self.height - 1 - y)
            })
        }

        /// The picture with a `wl_output.transform` value applied as wayland.xml
        /// defines it: a flip around the vertical axis for the flipped values,
        /// then quarter turns counter-clockwise.
        fn transformed(&self, wl_code: u32) -> Self {
            let flipped = if wl_code & 4 == 0 {
                self.clone()
            } else {
                self.mirrored()
            };
            (0..wl_code & 3).fold(flipped, |picture, _| picture.turned())
        }
    }

    #[test]
    fn a_frame_declares_what_was_done_to_its_buffer_at_every_output_transform() {
        let upright = Picture::numbered(5, 3);
        for wl_code in 0..8 {
            let output_transform = frame_transform(WEnum::from(wl_code));
            for y_inverted in [false, true] {
                // What the compositor hands over: the output's picture as it's
                // scanned out, its rows stored bottom-up when y_invert is set.
                let scanned_out = upright.transformed(wl_code);
                let buffer = if y_inverted {
                    scanned_out.rows_reversed()
                } else {
                    scanned_out
                };
                let OrientationClaim::Declared(declared) =
                    screencopy_claim(output_transform, y_inverted)
                else {
                    panic!("output transform {wl_code} declares nothing");
                };
                assert_eq!(
                    upright.transformed(declared.wl_code()),
                    buffer,
                    "output transform {wl_code}, y_invert {y_inverted}"
                );
            }
        }
        assert_eq!(screencopy_claim(None, true), OrientationClaim::Unknown);
    }

    /// A capture of a fake output, on a connection that nothing answers.
    fn capture_of(
        connection: &wayland_client::Connection,
        output_global_name: u32,
    ) -> ActiveCapture {
        use wayland_client::Proxy;

        ActiveCapture {
            output: WlOutput::inert(connection.backend().downgrade()),
            output_global_name,
            node_id: 9,
            cursor_overlay: false,
            shm_buffer: None,
            pending_frame: None,
            capture_started: None,
            pending_format: None,
            buffer_done_received: false,
            dmabuf_formats: Vec::new(),
            copy_sent: false,
            screenshot_reply: None,
            schedule: Schedule::new(Instant::now()),
            failures: 0,
            idle: false,
            lent: LentBuffers::default(),
            direct: DirectPool::default(),
            borrowed: None,
            awaiting_buffer: false,
            stream_generation: None,
            format_changed: false,
            frames_delivered: 0,
            damage_requested: false,
            pending_damage: Vec::new(),
            pending_claim: OrientationClaim::Unknown,
            output_mode: None,
            lost_output: None,
        }
    }

    #[test]
    fn a_capture_follows_its_outputs_transform_as_it_changes() {
        let (socket, _far_end) = std::os::unix::net::UnixStream::pair().expect("socket pair");
        let connection = wayland_client::Connection::from_socket(socket).expect("connection");
        let mut state = ScreencopyState::default();
        state.captures.insert(9, capture_of(&connection, 42));
        let claim = |state: &ScreencopyState| state.captures[&9].pending_claim;

        state.on_frame_flags(9, false);
        assert_eq!(
            claim(&state),
            OrientationClaim::Unknown,
            "before any geometry"
        );

        for wl_code in 0..8 {
            state.note_output_transform(42, frame_transform(WEnum::from(wl_code)));
            state.note_output_transform(43, Some(FrameTransform::Turned90));
            for y_inverted in [false, true] {
                state.on_frame_flags(9, y_inverted);
                let output_transform = FrameTransform::from_wl_code(wl_code).expect("one of eight");
                assert_eq!(
                    claim(&state),
                    OrientationClaim::Declared(output_transform.with_vertical_flip(y_inverted)),
                    "output transform {wl_code}, y_invert {y_inverted}"
                );
            }
        }

        state.note_output_transform(42, frame_transform(WEnum::Unknown(8)));
        state.on_frame_flags(9, false);
        assert_eq!(
            claim(&state),
            OrientationClaim::Unknown,
            "after a value outside the eight"
        );
    }

    #[test]
    fn a_wl_output_transform_keeps_its_number() {
        use wl_output::Transform;

        // wayland.xml numbers the wl_output.transform values 0 to 7 in this order.
        let pairs = [
            (Transform::Normal, FrameTransform::Upright),
            (Transform::_90, FrameTransform::Turned90),
            (Transform::_180, FrameTransform::Turned180),
            (Transform::_270, FrameTransform::Turned270),
            (Transform::Flipped, FrameTransform::Mirrored),
            (Transform::Flipped90, FrameTransform::MirroredTurned90),
            (Transform::Flipped180, FrameTransform::VerticalFlip),
            (Transform::Flipped270, FrameTransform::MirroredTurned270),
        ];
        for (sent, expected) in pairs {
            assert_eq!(frame_transform(WEnum::Value(sent)), Some(expected));
        }
        assert_eq!(frame_transform(WEnum::Unknown(8)), None);
    }

    #[test]
    fn test_buffer_format_info() {
        let info = BufferFormatInfo {
            format: wl_shm::Format::Argb8888,
            format_raw: 0,
            width: 1920,
            height: 1080,
            stride: 7680,
        };
        assert_eq!(info.width, 1920);
        assert_eq!(info.height, 1080);
        assert_eq!(info.stride, 7680);
    }

    #[test]
    fn test_screencopy_state_default() {
        let state = ScreencopyState::default();
        assert!(state.manager.is_none());
        assert!(state.captures.is_empty());
        assert!(state.pipewire.is_none());
        assert!(state.shm.is_none());
    }

    #[test]
    fn test_stop_capture_nonexistent() {
        let mut state = ScreencopyState::default();
        // Should not panic
        state.stop_capture(42);
        assert!(state.captures.is_empty());
    }

    #[test]
    fn wants_damage_except_where_a_frame_is_wanted_now() {
        // Later frames of a running capture wait for damage.
        assert!(wants_damage(true, 5, false, false));
        // The first frame, a screenshot and the frame after a resize don't.
        assert!(!wants_damage(true, 0, false, true));
        assert!(!wants_damage(true, 5, true, false));
        assert!(!wants_damage(true, 5, false, true));
        // Nor does anything when damage isn't available.
        assert!(!wants_damage(false, 5, false, false));
    }

    #[test]
    fn copy_with_damage_is_the_default() {
        let mut state = ScreencopyState::default();
        assert!(!state.plain_copy_only);
        state.set_copy_with_damage(false);
        assert!(state.plain_copy_only);
    }

    #[test]
    fn frame_damage_passes_boxes_only_from_a_damage_copy() {
        let rect = DamageRect {
            x: 10,
            y: 20,
            width: 30,
            height: 40,
        };

        let mut pending = vec![rect];
        assert_eq!(frame_damage(true, &mut pending), vec![rect]);
        assert_eq!(pending, Vec::new());

        // A plain copy has no damage to report: the whole frame.
        let mut pending = vec![rect];
        assert_eq!(frame_damage(false, &mut pending), Vec::new());
        assert_eq!(pending, Vec::new());

        // on_frame_damage keeps one box past the limit to mark the overflow.
        let mut pending = vec![rect; MAX_DAMAGE_RECTS + 1];
        assert_eq!(frame_damage(true, &mut pending), Vec::new());
        assert_eq!(pending, Vec::new());

        let mut pending = vec![rect; MAX_DAMAGE_RECTS];
        assert_eq!(frame_damage(true, &mut pending).len(), MAX_DAMAGE_RECTS);
    }
}
