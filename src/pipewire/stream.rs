//! PipeWire video source stream management.
//!
//! Each stream corresponds to one captured output. The stream is created as a
//! PipeWire Video/Source node and connected with `ALLOC_BUFFERS` so PipeWire
//! allocates the buffer pool. Frames are queued by copying screencopy data
//! into dequeued buffers, normalized to the stream's declared `BGRx` order
//! (see [`PipeWireVideoStream::queue_frame`]) since the compositor may
//! deliver a different in-memory byte order than what was captured at
//! stream-creation time.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use lamco_frame_orientation::FrameTransform;
use pipewire::{
    properties::properties,
    stream::{StreamBox, StreamFlags},
};

use super::{
    buffers::{BufferLayout, Mapping, Memory},
    damage::Damage,
    dmabuf::{self, DmabufState},
    signals::StreamSignals,
};
use crate::{
    error::PortalError,
    wayland::{
        cursor::{CursorImage, FrameCursor},
        screencopy::RawFrame,
    },
};

/// The most damage rectangles a buffer's damage meta is offered room for.
const DAMAGE_REGIONS_MAX: usize = 64;

/// The largest cursor image a buffer's cursor meta is offered room for.
const CURSOR_SIDE_MAX: usize = 384;

/// How many copied frames in a row a stream of dma-bufs waits through before it
/// gives them up for shared memory. Frames are copied for the first moments,
/// until the stream has buffers for the compositor; ones that keep coming
/// mean it never will.
const COPIES_BEFORE_LEAVING_DMABUF: u32 = 30;

/// How often a frame that had to wait for a buffer is sent again. `PipeWire` 1.4
/// can lose what's queued right after a consumer gives its buffers back. The
/// repeats get most of those through; one that's still lost is made up by the
/// next change on screen.
const REPEATS_AFTER_A_WAIT: u8 = 8;

/// The id a buffer was given in `add_buffer`.
#[expect(unsafe_code, reason = "reading a buffer's user data")]
fn buffer_id(pw_buffer: *mut pipewire::sys::pw_buffer) -> u64 {
    // SAFETY: the callbacks and dequeue pass a valid buffer of this stream.
    unsafe { (*pw_buffer).user_data as usize as u64 }
}

/// Give a new buffer its memory: A memfd of the negotiated size, which the
/// consumer maps and capture hands the compositor.
#[expect(
    unsafe_code,
    reason = "a new buffer's data block is set through raw SPA pointers"
)]
fn add_buffer(data: &mut ListenerData, pw_buffer: *mut pipewire::sys::pw_buffer) {
    let Some(layout) = data.negotiated.get() else {
        return;
    };
    if data.dmabuf.borrow().fixated().is_some() {
        add_dma_buffer(data, pw_buffer);
        return;
    }
    let size = u64::from(layout.width) * u64::from(layout.height) * 4;
    let mapping = match usize::try_from(size)
        .map_err(|_| PortalError::PipeWire("Stream buffer too large".to_string()))
        .and_then(Mapping::new)
    {
        Ok(mapping) => Arc::new(mapping),
        Err(e) => {
            tracing::error!(error = %e, "No memory for a stream buffer");
            return;
        }
    };
    let Ok(maxsize) = u32::try_from(size) else {
        return;
    };
    // SAFETY: PipeWire passes a valid buffer with the one data block the buffer
    // param asked for, to be filled in here.
    unsafe {
        let spa_buffer = (*pw_buffer).buffer;
        if spa_buffer.is_null() || (*spa_buffer).n_datas == 0 || (*spa_buffer).datas.is_null() {
            return;
        }
        let block = &mut *(*spa_buffer).datas;
        block.type_ = libspa::sys::SPA_DATA_MemFd;
        block.flags = libspa::sys::SPA_DATA_FLAG_READWRITE;
        block.fd = i64::from(std::os::fd::AsRawFd::as_raw_fd(&mapping.fd()));
        block.mapoffset = 0;
        block.maxsize = maxsize;
        block.data = mapping.data().cast();
        data.next_id += 1;
        (*pw_buffer).user_data = data.next_id as usize as *mut libc::c_void;
    }
    data.signals
        .pool()
        .add(data.next_id, Memory::Shared(mapping));
}

/// Give a new buffer a dma-buf of what the consumer and the stream settled on,
/// a data block for each plane.
#[expect(
    unsafe_code,
    reason = "a new buffer's data blocks are set through raw SPA pointers"
)]
fn add_dma_buffer(data: &mut ListenerData, pw_buffer: *mut pipewire::sys::pw_buffer) {
    let buffer = match data.dmabuf.borrow().allocate() {
        Ok(buffer) => Arc::new(buffer),
        Err(e) => {
            tracing::error!(error = %e, "No dma-buf for a stream buffer");
            return;
        }
    };
    // SAFETY: PipeWire passes a valid buffer with the data blocks the buffer
    // param asked for, one for each plane, to be filled in here.
    unsafe {
        let spa_buffer = (*pw_buffer).buffer;
        if spa_buffer.is_null()
            || (*spa_buffer).datas.is_null()
            || (*spa_buffer).n_datas as usize != buffer.planes.len()
        {
            tracing::error!(
                planes = buffer.planes.len(),
                "A stream buffer doesn't have a data block for each plane"
            );
            return;
        }
        for (index, plane) in buffer.planes.iter().enumerate() {
            let block = &mut *(*spa_buffer).datas.add(index);
            let Ok(size) = u32::try_from(plane.size) else {
                return;
            };
            block.type_ = libspa::sys::SPA_DATA_DmaBuf;
            block.flags = libspa::sys::SPA_DATA_FLAG_READWRITE;
            block.fd = i64::from(std::os::fd::AsRawFd::as_raw_fd(&plane.fd));
            block.mapoffset = 0;
            block.maxsize = size;
            block.data = std::ptr::null_mut();
            if !block.chunk.is_null() {
                let chunk = &mut *block.chunk;
                chunk.offset = plane.offset;
                chunk.size = size;
                chunk.stride = i32::try_from(plane.stride).unwrap_or(0);
                chunk.flags = 0;
            }
        }
        data.next_id += 1;
        (*pw_buffer).user_data = data.next_id as usize as *mut libc::c_void;
    }
    data.signals.pool().add(data.next_id, Memory::Dma(buffer));
}

/// Where a format with modifiers leaves the stream.
enum Settled {
    /// The stream chose a modifier and offered it: The consumer negotiates it
    /// next.
    Waiting,
    /// The format is fixed.
    Fixed(dmabuf::Fixated),
    /// Allocating failed: Shared memory alone is offered instead.
    SharedMemory,
}

/// Offer `pods` as the stream's formats.
fn update_formats(stream: &pipewire::stream::Stream, pods: &[Vec<u8>]) {
    let mut params: Vec<_> = pods.iter().map(|bytes| pod_from(bytes)).collect();
    if let Err(e) = stream.update_params(&mut params) {
        tracing::warn!(error = %e, "Failed to offer the formats");
    }
}

/// A consumer negotiated a format with modifiers. If it left several, the
/// stream picks one by allocating a test buffer and offers just that; if it's
/// one, buffers of it are what the stream is to allocate.
fn settle_on_dmabuf(
    stream: &pipewire::stream::Stream,
    data: &ListenerData,
    layout: Layout,
    modifiers: &dmabuf::FormatModifiers,
) -> Settled {
    let step = if modifiers.fixate {
        data.dmabuf
            .borrow_mut()
            .choose(layout.format, &modifiers.values)
            .map(Err)
    } else {
        data.dmabuf
            .borrow_mut()
            .fix(layout.format, modifiers.values[0])
            .map(Ok)
    };
    match step {
        Ok(Ok(fixated)) => Settled::Fixed(fixated),
        Ok(Err(pods)) => {
            // The format is settled by the offer that comes back; until then
            // there are no buffers.
            data.negotiated.set(None);
            data.signals.pool().negotiated(None, false);
            data.dmabuf.borrow_mut().unfix();
            update_formats(stream, &pods);
            Settled::Waiting
        }
        Err(e) => {
            tracing::info!(error = %e, "DMA-BUFs fall back to shared memory");
            data.negotiated.set(None);
            data.signals.pool().negotiated(None, false);
            let mut state = data.dmabuf.borrow_mut();
            state.set_offer(None);
            update_formats(stream, &state.shm_only());
            Settled::SharedMemory
        }
    }
}

/// Configuration for creating a PipeWire video stream.
#[derive(Debug, Clone)]
pub struct StreamConfig {
    /// Source ID (wl_output global name).
    pub source_id: u32,
    /// Video width in pixels.
    pub width: u32,
    /// Video height in pixels.
    pub height: u32,
    /// The highest frame rate offered, usually the output's refresh rate. The
    /// consumer negotiates at or below it, and capture is paced to the result.
    pub framerate: u32,
    /// Whether buffers carry the pointer as `SPA_META_Cursor`.
    pub cursor_metadata: bool,
}

/// What a stream's listener writes to.
/// The stream's dequeued buffers, by the id each was given when it was added.
type Dequeued = Rc<RefCell<HashMap<u64, *mut pipewire::sys::pw_buffer>>>;

struct ListenerData {
    dequeued: Dequeued,
    /// The id the next added buffer gets.
    next_id: u64,
    /// The shape and pixel order the consumer negotiated.
    negotiated: Rc<Cell<Option<Layout>>>,
    /// Set each time the stream starts running, for the newest frame to go out
    /// again.
    restarted: Rc<Cell<bool>>,
    /// The meta params, sent again with the buffer params for each format.
    meta_params: Vec<Vec<u8>>,
    resend_cursor: Arc<AtomicBool>,
    signals: Arc<StreamSignals>,
    /// The interval of the offered rate, which applies until a consumer
    /// negotiates one.
    offered_interval: u64,
    /// What's offered as dma-bufs and what the consumer settled on.
    dmabuf: Rc<RefCell<DmabufState>>,
}

/// A picture's size and SPA pixel format.
type Layout = BufferLayout;

impl BufferLayout {
    /// The layout of a frame's own bytes. Screen content is opaque, so the
    /// formats with alpha are offered as the ones that ignore it.
    fn of(frame: &RawFrame) -> Self {
        Self {
            width: frame.width,
            height: frame.height,
            format: spa_format(frame.format_raw),
        }
    }

    /// Whether a consumer that negotiated `self` can take a frame of `frame`'s
    /// layout: The same size, in the frame's own pixel order or in `BGRx`,
    /// which is offered beside it.
    fn takes(self, frame: Self) -> bool {
        (self.width, self.height) == (frame.width, frame.height)
            && (self.format == frame.format || self.format == libspa::sys::SPA_VIDEO_FORMAT_BGRx)
    }
}

/// The SPA format whose bytes a `wl_shm` format has, alpha ignored.
pub(super) fn spa_format(format_raw: u32) -> u32 {
    if crate::types::wl_shm_format_needs_rb_swap(format_raw) {
        libspa::sys::SPA_VIDEO_FORMAT_RGBx
    } else {
        libspa::sys::SPA_VIDEO_FORMAT_BGRx
    }
}

/// The layout a negotiated format fixes.
fn negotiated_layout(format: &libspa::pod::Pod) -> Option<Layout> {
    let mut info = libspa::param::video::VideoInfoRaw::new();
    info.parse(format).ok()?;
    let size = info.size();
    Some(Layout {
        width: size.width,
        height: size.height,
        format: info.format().as_raw(),
    })
}

/// The buffer param for a negotiated layout: One block of four bytes a pixel.
fn buffers_pod(layout: Layout) -> Option<Vec<u8>> {
    use libspa::{
        pod::{self, ChoiceValue, Value, serialize::PodSerializer},
        utils::{Choice, ChoiceEnum, ChoiceFlags},
    };

    let property = |key, value| pod::Property {
        key,
        flags: pod::PropertyFlags::empty(),
        value,
    };
    let stride = i32::try_from(layout.width.checked_mul(4)?).ok()?;
    let size = stride.checked_mul(i32::try_from(layout.height).ok()?)?;
    let mut buffer = Vec::new();
    PodSerializer::serialize(
        &mut std::io::Cursor::new(&mut buffer),
        &Value::Object(pod::Object {
            type_: libspa::sys::SPA_TYPE_OBJECT_ParamBuffers,
            id: libspa::sys::SPA_PARAM_Buffers,
            properties: vec![
                property(
                    libspa::sys::SPA_PARAM_BUFFERS_buffers,
                    Value::Choice(ChoiceValue::Int(Choice(
                        ChoiceFlags::empty(),
                        ChoiceEnum::Range {
                            default: 4,
                            min: 2,
                            max: 8,
                        },
                    ))),
                ),
                property(libspa::sys::SPA_PARAM_BUFFERS_blocks, Value::Int(1)),
                property(libspa::sys::SPA_PARAM_BUFFERS_size, Value::Int(size)),
                property(libspa::sys::SPA_PARAM_BUFFERS_stride, Value::Int(stride)),
                property(
                    libspa::sys::SPA_PARAM_BUFFERS_dataType,
                    Value::Choice(ChoiceValue::Int(Choice(
                        ChoiceFlags::empty(),
                        ChoiceEnum::Flags {
                            default: 1 << libspa::sys::SPA_DATA_MemFd,

                            flags: vec![],
                        },
                    ))),
                ),
            ],
        }),
    )
    .ok()?;
    Some(buffer)
}

/// The time between frames at `num`/`denom` frames a second, in nanoseconds.
/// A rate of zero says nothing.
fn interval_nanos(num: u32, denom: u32) -> Option<u64> {
    (num > 0 && denom > 0).then(|| 1_000_000_000 * u64::from(denom) / u64::from(num))
}

/// The time between frames a negotiated format allows: Its `maxFramerate`, or
/// its `framerate` where that's all it fixes.
fn negotiated_interval(format: &libspa::pod::Pod) -> Option<u64> {
    let mut info = libspa::param::video::VideoInfoRaw::new();
    info.parse(format).ok()?;
    let (max, rate) = (info.max_framerate(), info.framerate());
    interval_nanos(max.num, max.denom).or_else(|| interval_nanos(rate.num, rate.denom))
}

/// A PipeWire video source stream.
///
/// Wraps a `pw_stream` that advertises as a Video/Source node. Consumers
/// (like the xdg-desktop-portal frontend) connect to this node to receive
/// screen capture frames.
pub struct PipeWireVideoStream {
    /// Notes when the stream starts streaming and what it negotiates. Declared
    /// before the stream, so it's dropped first.
    _listener: pipewire::stream::StreamListener<ListenerData>,
    /// Set when the stream starts streaming: A new consumer has no cursor
    /// image, so the next buffer carries it again.
    resend_cursor: Arc<AtomicBool>,
    /// The serial of the cursor image the consumer was last sent.
    cursor_sent: Option<u64>,
    /// Damage of frames that never went out, for the next one that does.
    unsent_damage: Damage,
    /// The newest frame. It's kept after it goes out: A stream that restarts,
    /// with a new consumer or a new format, sends it again, since a still
    /// screen brings no other.
    newest: Option<RawFrame>,
    /// The newest frame hasn't gone out: The consumer hasn't negotiated its
    /// layout or has no buffer free for it.
    pending: bool,
    /// The layout the offered format has.
    offered: Layout,
    /// The layout the consumer negotiated.
    negotiated: Rc<Cell<Option<Layout>>>,
    /// Set when the stream starts running.
    restarted: Rc<Cell<bool>>,
    /// The highest frame rate offered.
    framerate: u32,
    /// When a graph cycle was last asked for.
    last_cycle: Instant,
    /// The buffers dequeued and not queued back, lent to capture or free.
    dequeued: Dequeued,
    /// The newest frame found no buffer free.
    waited: bool,
    /// Whether a frame has gone in place, to say so once.
    in_place: bool,
    /// Times the newest frame is still to be sent again.
    repeats: u8,
    /// Copied frames in a row that a stream of dma-bufs couldn't take.
    copies_in_dmabuf: u32,
    /// The negotiated interval and whether the stream is running.
    signals: Arc<StreamSignals>,
    /// What's offered as dma-bufs and what the consumer settled on.
    dmabuf: Rc<RefCell<DmabufState>>,
    /// The version of the compositor's DMA-BUF offer that's been taken up.
    dmabuf_version: u64,
    /// The underlying PipeWire stream.
    // SAFETY: StreamBox borrows from CoreBox, but we ensure streams are destroyed
    // before the core in run_thread() cleanup. The 'static is a lifetime erasure
    // needed because we store streams in a HashMap that outlives the borrow scope.
    stream: StreamBox<'static>,
    /// The PipeWire node ID assigned to this stream.
    node_id: u32,
    /// Frames queued so far, the next buffer's `SPA_META_Header` sequence.
    sequence: u64,
}

impl PipeWireVideoStream {
    /// Create and connect a new video source stream.
    ///
    /// The stream is created with `media.class=Video/Source` and connected
    /// as an output direction, with buffers PipeWire allocates.
    pub fn create(
        core: &pipewire::core::CoreBox<'_>,
        config: &StreamConfig,
    ) -> Result<Self, PortalError> {
        let source_id = config.source_id;
        let node_name = format!("xdp-capture-{source_id}");
        let node_desc = format!("Screen Capture Source {source_id}");

        // Create stream with media properties identifying it as a video source.
        // stream.is-live: this stream produces data in real-time.
        // node.want-driver: request a driver to schedule graph cycles.
        let stream = StreamBox::new(
            core,
            "xdp-screen-capture",
            properties! {
                "media.class" => "Video/Source",
                "media.role" => "Screen",
                "media.category" => "Capture",
                "node.name" => node_name,
                "node.description" => node_desc,
                "stream.is-live" => "true",
                "node.want-driver" => "true",
            },
        )
        .map_err(|e| PortalError::PipeWire(format!("Failed to create stream: {e}")))?;

        // SAFETY: Erase lifetime to 'static. The stream is stored in a HashMap
        // alongside the core. Streams are always destroyed before the core in
        // run_thread() cleanup, maintaining the borrow invariant.
        #[expect(
            unsafe_code,
            reason = "lifetime erasure for HashMap storage; drop order enforced"
        )]
        let stream: StreamBox<'static> = unsafe { std::mem::transmute(stream) };

        let param_bytes = Self::connect_params(config)?;
        let negotiated = Rc::new(Cell::new(None));
        let restarted = Rc::new(Cell::new(false));
        let mut params: Vec<_> = param_bytes.iter().map(|bytes| pod_from(bytes)).collect();

        let resend_cursor = Arc::new(AtomicBool::new(false));
        let offered_interval = interval_nanos(config.framerate.max(1), 1).unwrap_or(0);
        let signals = Arc::new(StreamSignals::new(offered_interval));
        let dequeued = Dequeued::default();
        let dmabuf = Rc::new(RefCell::new(DmabufState::new(config.framerate)));
        dmabuf.borrow_mut().set_shm_format(param_bytes[0].clone());
        let listener = Self::listen(
            &stream,
            ListenerData {
                dequeued: Rc::clone(&dequeued),
                next_id: 0,
                negotiated: Rc::clone(&negotiated),
                restarted: Rc::clone(&restarted),
                meta_params: param_bytes[1..].to_vec(),
                resend_cursor: Arc::clone(&resend_cursor),
                signals: Arc::clone(&signals),
                offered_interval,
                dmabuf: Rc::clone(&dmabuf),
            },
        )?;
        // Connect as an output (we produce frames).
        // ALLOC_BUFFERS: We give the buffers their memory, so capture can
        // hand it to the compositor.
        // DRIVER: this stream drives the graph timing (it's a live source).
        // The meta params give every buffer areas for the frame's transform,
        // timestamp, damage and pointer.
        stream
            .connect(
                libspa::utils::Direction::Output,
                None,
                StreamFlags::ALLOC_BUFFERS | StreamFlags::DRIVER,
                &mut params,
            )
            .map_err(|e| PortalError::PipeWire(format!("Failed to connect stream: {e}")))?;

        // node_id() may return SPA_ID_INVALID (u32::MAX) immediately after
        // connect() because node assignment is asynchronous. The caller must
        // run main loop iterations and call refresh_node_id() to get the real ID.
        let node_id = stream.node_id();

        // A driving stream says when its graph runs. Queueing a buffer used to
        // do it unasked, and stops doing so after the first explicit request, so
        // every cycle is asked for, from the start on. `PipeWire` before 1.0
        // refuses a stream that isn't running yet, which changes nothing.
        let _ = stream.trigger_process();

        Ok(Self {
            _listener: listener,
            resend_cursor,
            cursor_sent: None,
            unsent_damage: Damage::Whole,
            newest: None,
            pending: false,
            offered: Layout {
                width: config.width,
                height: config.height,
                format: libspa::sys::SPA_VIDEO_FORMAT_BGRx,
            },
            negotiated,
            restarted,
            framerate: config.framerate,
            last_cycle: Instant::now(),
            dequeued,
            waited: false,
            in_place: false,
            repeats: 0,
            copies_in_dmabuf: 0,
            signals,
            dmabuf,
            dmabuf_version: 0,
            stream,
            node_id,
            sequence: 0,
        })
    }

    /// Follow what the stream negotiates and whether it's running.
    fn listen(
        stream: &StreamBox<'static>,
        data: ListenerData,
    ) -> Result<pipewire::stream::StreamListener<ListenerData>, PortalError> {
        stream
            .add_local_listener_with_user_data(data)
            .state_changed(|_stream, data, _old, new| {
                let streaming = matches!(new, pipewire::stream::StreamState::Streaming);
                data.signals.set_streaming(streaming);
                if streaming {
                    data.resend_cursor.store(true, Ordering::Relaxed);
                    data.restarted.set(true);
                }
            })
            .param_changed(|stream, data, id, param| {
                if id != libspa::sys::SPA_PARAM_Format {
                    return;
                }
                let layout = param.and_then(negotiated_layout);
                let modifiers = param.and_then(dmabuf::negotiated_modifiers);
                let mut dma = None;
                if let (Some(layout), Some(modifiers)) = (layout, &modifiers) {
                    match settle_on_dmabuf(stream, data, layout, modifiers) {
                        Settled::Waiting | Settled::SharedMemory => return,
                        Settled::Fixed(fixated) => dma = Some(fixated),
                    }
                } else {
                    data.dmabuf.borrow_mut().unfix();
                }
                data.negotiated.set(layout);
                data.signals.pool().negotiated(layout, dma.is_some());
                let buffers = match &dma {
                    Some(fixated) => dmabuf::buffers_pod(fixated.planes),
                    None => layout.and_then(buffers_pod),
                };
                if let Some(buffers) = buffers {
                    let mut params: Vec<_> = std::iter::once(&buffers)
                        .chain(&data.meta_params)
                        .map(|bytes| pod_from(bytes))
                        .collect();
                    if let Err(e) = stream.update_params(&mut params) {
                        tracing::warn!(error = %e, "Failed to set the buffer params");
                    }
                }
                // No format means the consumer left.
                let interval = param
                    .and_then(negotiated_interval)
                    .unwrap_or(data.offered_interval);
                data.signals
                    .frame_interval
                    .store(interval, Ordering::Relaxed);
                tracing::debug!(interval_ns = interval, "Stream frame interval");
            })
            .add_buffer(|_stream, data, pw_buffer| add_buffer(data, pw_buffer))
            .remove_buffer(|_stream, data, pw_buffer| {
                let id = buffer_id(pw_buffer);
                data.signals.pool().remove(id);
                data.dequeued.borrow_mut().remove(&id);
            })
            .register()
            .map_err(|e| PortalError::PipeWire(format!("Failed to listen to stream: {e}")))
    }

    /// The params a stream connects with: Its video format, then a meta param
    /// for each thing a buffer says about its frame.
    fn connect_params(config: &StreamConfig) -> Result<Vec<Vec<u8>>, PortalError> {
        let built = |what: &str, pod: Option<Vec<u8>>| {
            pod.ok_or_else(|| PortalError::PipeWire(format!("Failed to build SPA {what} pod")))
        };
        let mut params = vec![
            built(
                "video format",
                Self::build_video_format_pod(
                    Layout {
                        width: config.width,
                        height: config.height,
                        format: libspa::sys::SPA_VIDEO_FORMAT_BGRx,
                    },
                    config.framerate,
                    None,
                ),
            )?,
            built(
                "video transform meta",
                Self::build_meta_pod(
                    libspa::sys::SPA_META_VideoTransform,
                    std::mem::size_of::<libspa::sys::spa_meta_videotransform>(),
                ),
            )?,
            built(
                "header meta",
                Self::build_meta_pod(
                    libspa::sys::SPA_META_Header,
                    std::mem::size_of::<libspa::sys::spa_meta_header>(),
                ),
            )?,
            built("video damage meta", Self::build_damage_meta_pod())?,
        ];
        if config.cursor_metadata {
            params.push(built("cursor meta", Self::build_cursor_meta_pod())?);
        }
        Ok(params)
    }

    /// Build a raw SPA video format POD.
    ///
    /// Creates an Object pod with SPA_TYPE_OBJECT_Format containing:
    /// - mediaType = video
    /// - mediaSubtype = raw
    /// - format = the layout's, or BGRx
    /// - size = width x height
    /// - framerate = 0/1, so a variable rate
    /// - maxFramerate = 1/1 to num/1, num/1 by default
    pub(super) fn build_video_format_pod(
        layout: Layout,
        framerate: u32,
        modifiers: Option<&[u64]>,
    ) -> Option<Vec<u8>> {
        let Layout {
            width,
            height,
            format,
        } = layout;
        use libspa::{
            pod::{self, Value, serialize::PodSerializer},
            utils::Id,
        };

        // Use the libspa-sys generated constants for SPA format properties.
        // These are the raw C enum values from spa/param/format.h.
        let spa_type_object_format = libspa::sys::SPA_TYPE_OBJECT_Format;
        let spa_param_enum_format = libspa::sys::SPA_PARAM_EnumFormat;
        let spa_format_media_type = libspa::sys::SPA_FORMAT_mediaType;
        let spa_format_media_subtype = libspa::sys::SPA_FORMAT_mediaSubtype;
        let spa_format_video_format = libspa::sys::SPA_FORMAT_VIDEO_format;
        let spa_format_video_size = libspa::sys::SPA_FORMAT_VIDEO_size;
        let spa_format_video_framerate = libspa::sys::SPA_FORMAT_VIDEO_framerate;

        // SPA media type and subtype IDs
        let spa_media_type_video = libspa::sys::SPA_MEDIA_TYPE_video;
        let spa_media_subtype_raw = libspa::sys::SPA_MEDIA_SUBTYPE_raw;
        // The frames' own order, with BGRx for a consumer that only takes that.
        let bgrx = libspa::sys::SPA_VIDEO_FORMAT_BGRx;
        // With modifiers it's one format: They're the modifiers of its DRM format.
        let formats = if format == bgrx || modifiers.is_some() {
            Value::Id(Id(format))
        } else {
            Value::Choice(pod::ChoiceValue::Id(libspa::utils::Choice(
                libspa::utils::ChoiceFlags::empty(),
                libspa::utils::ChoiceEnum::Enum {
                    default: Id(format),
                    alternatives: vec![Id(format), Id(bgrx)],
                },
            )))
        };

        let max_framerate = libspa::utils::Fraction {
            num: framerate.max(1),
            denom: 1,
        };

        let mut buffer = Vec::<u8>::with_capacity(1024);
        let mut cursor = std::io::Cursor::new(&mut buffer);

        let mut properties = vec![
            pod::Property {
                key: spa_format_media_type,
                flags: pod::PropertyFlags::empty(),
                value: Value::Id(Id(spa_media_type_video)),
            },
            pod::Property {
                key: spa_format_media_subtype,
                flags: pod::PropertyFlags::empty(),
                value: Value::Id(Id(spa_media_subtype_raw)),
            },
            pod::Property {
                key: spa_format_video_format,
                flags: pod::PropertyFlags::empty(),
                value: formats,
            },
            pod::Property {
                key: spa_format_video_size,
                flags: pod::PropertyFlags::empty(),
                value: Value::Rectangle(libspa::utils::Rectangle { width, height }),
            },
            pod::Property {
                key: spa_format_video_framerate,
                flags: pod::PropertyFlags::empty(),
                value: Value::Fraction(libspa::utils::Fraction { num: 0, denom: 1 }),
            },
            pod::Property {
                key: libspa::sys::SPA_FORMAT_VIDEO_maxFramerate,
                flags: pod::PropertyFlags::empty(),
                value: Value::Choice(pod::ChoiceValue::Fraction(libspa::utils::Choice(
                    libspa::utils::ChoiceFlags::empty(),
                    libspa::utils::ChoiceEnum::Range {
                        default: max_framerate,
                        min: libspa::utils::Fraction { num: 1, denom: 1 },
                        max: max_framerate,
                    },
                ))),
            },
        ];
        if let Some(property) = modifiers.and_then(dmabuf::modifier_property) {
            properties.push(property);
        }
        let result = PodSerializer::serialize(
            &mut cursor,
            &Value::Object(pod::Object {
                type_: spa_type_object_format,
                id: spa_param_enum_format,
                properties,
            }),
        );

        match result {
            Ok((_cursor, _)) => Some(buffer),
            Err(e) => {
                tracing::error!("Failed to serialize video format pod: {:?}", e);
                None
            }
        }
    }

    /// Build the SPA meta param that gives each buffer an area of `meta_type`:
    /// an Object pod of `SPA_TYPE_OBJECT_ParamMeta` with the meta type and its
    /// size.
    fn build_meta_pod(meta_type: u32, size: usize) -> Option<Vec<u8>> {
        use libspa::{
            pod::{self, Value, serialize::PodSerializer},
            utils::Id,
        };

        let size = i32::try_from(size).ok()?;
        let mut buffer = Vec::<u8>::with_capacity(128);
        let mut cursor = std::io::Cursor::new(&mut buffer);

        let result = PodSerializer::serialize(
            &mut cursor,
            &Value::Object(pod::Object {
                type_: libspa::sys::SPA_TYPE_OBJECT_ParamMeta,
                id: libspa::sys::SPA_PARAM_Meta,
                properties: vec![
                    pod::Property {
                        key: libspa::sys::SPA_PARAM_META_type,
                        flags: pod::PropertyFlags::empty(),
                        value: Value::Id(Id(meta_type)),
                    },
                    pod::Property {
                        key: libspa::sys::SPA_PARAM_META_size,
                        flags: pod::PropertyFlags::empty(),
                        value: Value::Int(size),
                    },
                ],
            }),
        );

        match result {
            Ok((_cursor, _)) => Some(buffer),
            Err(e) => {
                tracing::error!("Failed to serialize meta pod: {:?}", e);
                None
            }
        }
    }

    /// Build the meta param that gives each buffer a `SPA_META_Cursor` area,
    /// sized for any image up to [`CURSOR_SIDE_MAX`] square.
    fn build_cursor_meta_pod() -> Option<Vec<u8>> {
        Self::build_ranged_meta_pod(
            libspa::sys::SPA_META_Cursor,
            cursor_area(1),
            cursor_area(CURSOR_SIDE_MAX),
        )
    }

    /// Build the meta param that gives each buffer a `SPA_META_VideoDamage`
    /// area, for as many rectangles as the consumer takes, up to
    /// [`DAMAGE_REGIONS_MAX`].
    fn build_damage_meta_pod() -> Option<Vec<u8>> {
        let region = std::mem::size_of::<libspa::sys::spa_meta_region>();
        Self::build_ranged_meta_pod(
            libspa::sys::SPA_META_VideoDamage,
            region,
            region * DAMAGE_REGIONS_MAX,
        )
    }

    /// A meta param for an area of `meta_type` of `min` to `max` bytes, `max`
    /// by default.
    fn build_ranged_meta_pod(meta_type: u32, min: usize, max: usize) -> Option<Vec<u8>> {
        use libspa::{
            pod::{self, ChoiceValue, Value, serialize::PodSerializer},
            utils::{Choice, ChoiceEnum, ChoiceFlags, Id},
        };

        let (min, max) = (i32::try_from(min).ok()?, i32::try_from(max).ok()?);
        let mut buffer = Vec::<u8>::with_capacity(128);
        let mut cursor = std::io::Cursor::new(&mut buffer);
        let result = PodSerializer::serialize(
            &mut cursor,
            &Value::Object(pod::Object {
                type_: libspa::sys::SPA_TYPE_OBJECT_ParamMeta,
                id: libspa::sys::SPA_PARAM_Meta,
                properties: vec![
                    pod::Property {
                        key: libspa::sys::SPA_PARAM_META_type,
                        flags: pod::PropertyFlags::empty(),
                        value: Value::Id(Id(meta_type)),
                    },
                    pod::Property {
                        key: libspa::sys::SPA_PARAM_META_size,
                        flags: pod::PropertyFlags::empty(),
                        value: Value::Choice(ChoiceValue::Int(Choice(
                            ChoiceFlags::empty(),
                            ChoiceEnum::Range {
                                default: max,
                                min,
                                max,
                            },
                        ))),
                    },
                ],
            }),
        );
        match result {
            Ok((_cursor, _)) => Some(buffer),
            Err(e) => {
                tracing::error!("Failed to serialize meta pod: {:?}", e);
                None
            }
        }
    }

    /// What capture needs of the stream's negotiation, kept current.
    pub(super) fn signals(&self) -> Arc<StreamSignals> {
        Arc::clone(&self.signals)
    }

    /// Forget the newest frame, so that a stream that starts again shows none
    /// older than the pause.
    pub(super) fn discard_newest(&mut self) {
        self.newest = None;
        self.pending = false;
        self.waited = false;
        self.repeats = 0;
        self.unsent_damage = Damage::Whole;
    }

    /// Get the PipeWire node ID for this stream.
    pub fn node_id(&self) -> u32 {
        self.node_id
    }

    /// Re-read the node ID from the underlying PipeWire stream.
    ///
    /// After connect(), the node ID is not immediately available.
    /// Call this after running main loop iterations to get the real ID
    /// once PipeWire has assigned it.
    pub fn refresh_node_id(&mut self) -> u32 {
        self.node_id = self.stream.node_id();
        self.node_id
    }

    /// Read this stream node's PipeWire `object.serial`.
    ///
    /// Available once the node has been assigned (i.e. after the node ID is
    /// valid). Returns `None` when the property is absent, unparseable, or
    /// zero. This is the value emitted as the ScreenCast v6 `pipewire-serial`
    /// stream property, letting consumers re-follow the stream across output
    /// reconfiguration without depending on the node ID.
    pub fn object_serial(&self) -> Option<u64> {
        // `PW_KEY_OBJECT_SERIAL` is a stable PipeWire property key; using the
        // literal avoids gating the pipewire crate's `v0_3_41` feature solely
        // for the typed `keys::OBJECT_SERIAL` constant.
        self.stream
            .properties()
            .get("object.serial")
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&serial| serial != 0)
    }

    /// Queue a frame into the stream.
    ///
    /// The stream's format follows the frame's size and pixel order, so a
    /// rotated or resized output renegotiates it. A frame the consumer can't
    /// take yet, for its format or for want of a free buffer, goes out later,
    /// unless a newer one replaces it; its damage is carried over either way.
    pub fn queue_frame(&mut self, frame: RawFrame) -> Result<(), PortalError> {
        if frame.data.is_empty() {
            // The pointer of the newest frame moves on with every update.
            if let Some(newest) = &mut self.newest {
                newest.cursor.clone_from(&frame.cursor);
            }
            return if self.pending {
                Ok(())
            } else {
                self.send(&frame).map(drop)
            };
        }
        let layout = Layout::of(&frame);
        let dma = self.signals.pool().is_dma();
        if dma {
            self.copies_in_dmabuf += 1;
            if self.copies_in_dmabuf >= COPIES_BEFORE_LEAVING_DMABUF {
                self.copies_in_dmabuf = 0;
                self.leave_dmabuf();
            }
        }
        if layout != self.offered {
            if dma && (layout.width, layout.height) == (self.offered.width, self.offered.height) {
                // Only the shared-memory format's pixel order differs, which
                // isn't worth renegotiating buffers that work.
                self.note_shm_layout(layout);
            } else {
                self.offer(layout)?;
            }
        }
        if let Some(replaced) = self.newest.replace(frame)
            && self.pending
        {
            self.unsent_damage
                .add(&Damage::of_frame(&replaced.damage_regions));
        }
        self.pending = true;
        self.flush()
    }

    /// Send the newest frame if it's waiting, or the stream restarted, and the
    /// consumer can take it now.
    pub(super) fn flush(&mut self) -> Result<(), PortalError> {
        self.follow_dmabuf_offer();
        // Capture waits for a buffer, which only a cycle brings back.
        if self.signals.is_streaming() && self.signals.pool().is_waiting() {
            self.run_cycle_if_due();
        }
        if self.signals.is_streaming() && self.restarted.replace(false) && self.newest.is_some() {
            self.pending = true;
        }
        let spacing = Duration::from_nanos(self.signals.frame_interval.load(Ordering::Relaxed));
        if !self.pending && self.repeats > 0 && self.last_cycle.elapsed() >= spacing {
            self.repeats -= 1;
            self.pending = true;
            self.unsent_damage = Damage::Whole;
        }
        if !self.pending {
            return Ok(());
        }
        let Some(frame) = self.newest.take() else {
            return Ok(());
        };
        let sent = self.send(&frame);
        self.newest = Some(frame);
        if sent? {
            self.pending = false;
            if std::mem::take(&mut self.waited) {
                self.repeats = REPEATS_AFTER_A_WAIT;
            }
        } else if self.signals.is_streaming() {
            if self.repeats == 0 {
                self.waited = true;
            }
            // Only a cycle brings returned buffers back, and nothing queued
            // asks for one: A consumer that held every buffer would otherwise
            // never get another frame.
            self.run_cycle_if_due();
        }
        Ok(())
    }

    /// [`Self::run_cycle`], at most once a frame interval.
    fn run_cycle_if_due(&mut self) {
        let spacing = Duration::from_nanos(self.signals.frame_interval.load(Ordering::Relaxed));
        if self.last_cycle.elapsed() >= spacing {
            self.run_cycle();
        }
    }

    /// Ask for a graph cycle, which carries queued buffers to the consumer and
    /// returned ones back.
    fn run_cycle(&mut self) {
        if let Err(e) = self.stream.trigger_process() {
            tracing::debug!(node_id = self.node_id, error = %e, "No graph cycle");
        }
        self.last_cycle = Instant::now();
    }

    /// Take up what the compositor takes as DMA-BUFs when it changes: Offer
    /// those formats beside the shared-memory one, or only the shared-memory
    /// one when there's nothing.
    fn follow_dmabuf_offer(&mut self) {
        let (version, offer) = self.signals.dmabuf_offer();
        if version == self.dmabuf_version {
            return;
        }
        self.dmabuf_version = version;
        // Said once the formats are offered, below.
        let applied = |signals: &StreamSignals| signals.dmabuf_applied(version);
        let offering = self.dmabuf.borrow_mut().set_offer(offer);
        tracing::debug!(node_id = self.node_id, offering, "DMA-BUF offer changed");
        let pods = self.dmabuf.borrow().enum_formats();
        let mut params: Vec<_> = pods.iter().map(|bytes| pod_from(bytes)).collect();
        if let Err(e) = self.stream.update_params(&mut params) {
            tracing::warn!(node_id = self.node_id, error = %e, "Failed to offer the DMA-BUF formats");
        }
        applied(&self.signals);
        self.unsent_damage = Damage::Whole;
    }

    /// Frames that must be copied can't go into dma-bufs: Offer shared memory
    /// alone until the compositor's offer changes.
    fn leave_dmabuf(&mut self) {
        let pods = {
            let mut state = self.dmabuf.borrow_mut();
            state.set_offer(None);
            state.shm_only()
        };
        tracing::info!(
            node_id = self.node_id,
            "Frames are copied: Offering shared memory only"
        );
        let mut params: Vec<_> = pods.iter().map(|bytes| pod_from(bytes)).collect();
        if let Err(e) = self.stream.update_params(&mut params) {
            tracing::warn!(node_id = self.node_id, error = %e, "Failed to offer shared memory");
        }
    }

    /// Remember the layout shared-memory frames have, to offer with the next
    /// format change.
    fn note_shm_layout(&mut self, layout: Layout) {
        if let Some(format) = Self::build_video_format_pod(layout, self.framerate, None) {
            self.dmabuf.borrow_mut().set_shm_format(format);
            self.offered = layout;
        }
    }

    /// Offer the format again with another layout.
    fn offer(&mut self, layout: Layout) -> Result<(), PortalError> {
        let format =
            Self::build_video_format_pod(layout, self.framerate, None).ok_or_else(|| {
                PortalError::PipeWire("Failed to build SPA video format pod".to_string())
            })?;
        tracing::debug!(node_id = self.node_id, ?layout, "Offering a new format");
        // DMA-BUF formats stay on offer beside the new shared-memory one.
        let pods = {
            let mut state = self.dmabuf.borrow_mut();
            state.set_shm_format(format);
            state.enum_formats()
        };
        let mut params: Vec<_> = pods.iter().map(|bytes| pod_from(bytes)).collect();
        self.stream
            .update_params(&mut params)
            .map_err(|e| PortalError::PipeWire(format!("Failed to offer a new format: {e}")))?;
        self.offered = layout;
        self.unsent_damage = Damage::Whole;
        Ok(())
    }

    /// Take back buffers for capture once it has none left. Only then: On
    /// `PipeWire` 1.6, taking each back as it returns stops them returning
    /// after a consumer has held them all.
    pub(super) fn refill(&mut self) {
        if self.signals.pool().is_empty() {
            self.collect();
        }
    }

    /// Dequeue the buffers the consumer gave back, for capture or a copied
    /// frame to use.
    fn collect(&mut self) {
        loop {
            // SAFETY: `dequeue_raw_buffer` returns null or a buffer this stream
            // owns until it's queued again, which only `put` does, taking it
            // from `dequeued` first; `remove_buffer` takes it from there too.
            #[expect(
                unsafe_code,
                reason = "the raw buffer API is the only way to write a buffer's metadata"
            )]
            let pw_buffer = unsafe { self.stream.dequeue_raw_buffer() };
            if pw_buffer.is_null() {
                return;
            }
            let id = buffer_id(pw_buffer);
            self.dequeued.borrow_mut().insert(id, pw_buffer);
            if self.signals.pool().free(id) {
                self.signals.wake_capture();
            }
        }
    }

    /// Queue a buffer that capture filled, with `frame` saying what's in it.
    pub(super) fn queue_lent(&mut self, id: u64, frame: &RawFrame) -> Result<(), PortalError> {
        // Replaced with the rest of the buffers since it was lent.
        if !self.dequeued.borrow().contains_key(&id) {
            return Ok(());
        }
        // A buffer queued while the stream isn't running may never arrive.
        if !self.signals.is_streaming() {
            self.signals.pool().free(id);
            return Ok(());
        }
        // It's newer than any copied frame still waiting.
        self.newest = None;
        self.pending = false;
        self.waited = false;
        self.repeats = 0;
        self.copies_in_dmabuf = 0;
        if !std::mem::replace(&mut self.in_place, true) {
            tracing::debug!(
                node_id = self.node_id,
                "The compositor writes into the stream's buffers"
            );
        }
        self.meet_new_consumer();
        let mut damage = std::mem::replace(&mut self.unsent_damage, Damage::nothing());
        damage.add(&Damage::of_frame(&frame.damage_regions));
        self.put(id, frame, Picture::InPlace, &damage)
    }

    /// Copy a frame or a pointer update into a free buffer. `Ok(false)` means
    /// the consumer can't take it now.
    fn send(&mut self, frame: &RawFrame) -> Result<bool, PortalError> {
        let cursor_only = frame.data.is_empty();
        let Some(negotiated) = self
            .negotiated
            .get()
            .filter(|_| self.signals.is_streaming())
        else {
            return Ok(false);
        };
        let layout = Layout::of(frame);
        if !cursor_only && !negotiated.takes(layout) {
            return Ok(false);
        }
        // A copied picture can't go into a dma-buf; it waits for one the
        // compositor wrote, or for the stream to leave dma-bufs.
        if !cursor_only && self.signals.pool().is_dma() {
            return Ok(false);
        }
        self.collect();
        let Some(id) = self.signals.pool().take() else {
            return Ok(false);
        };
        self.meet_new_consumer();
        let damage = if cursor_only {
            Damage::nothing()
        } else {
            let mut damage = std::mem::replace(&mut self.unsent_damage, Damage::nothing());
            damage.add(&Damage::of_frame(&frame.damage_regions));
            damage
        };
        let picture = if cursor_only {
            Picture::None
        } else {
            Picture::Copied {
                data: &frame.data,
                swap_red_and_blue: negotiated.format != layout.format,
            }
        };
        self.put(id, frame, picture, &damage)?;
        Ok(true)
    }

    /// A new consumer has neither the cursor image nor the picture.
    fn meet_new_consumer(&mut self) {
        if self.resend_cursor.swap(false, Ordering::Relaxed) {
            self.cursor_sent = None;
            self.unsent_damage = Damage::Whole;
        }
    }

    /// Write a dequeued buffer's picture and metadata and queue it back.
    fn put(
        &mut self,
        id: u64,
        frame: &RawFrame,
        picture: Picture<'_>,
        damage: &Damage,
    ) -> Result<(), PortalError> {
        let Some(pw_buffer) = self.dequeued.borrow_mut().remove(&id) else {
            return Ok(());
        };
        let cursor = frame.cursor.as_ref();
        let send_image = cursor.is_some_and(|cursor| self.cursor_sent != Some(cursor.image_serial));
        let header = FrameMeta {
            cursor,
            send_image,
            damage,
            ..FrameMeta::new(
                frame.claim.transform().unwrap_or_default(),
                self.sequence,
                frame.presentation_time,
            )
        };
        self.sequence += 1;
        let filled = fill_buffer(
            pw_buffer,
            picture,
            frame.width,
            frame.height,
            frame.stride,
            header,
        );

        // SAFETY: `pw_buffer` was dequeued from this stream and hasn't been
        // queued since; it's no longer in `dequeued`. The raw API is the only
        // way to write a buffer's metadata.
        #[expect(unsafe_code, reason = "queueing the raw buffer")]
        unsafe {
            self.stream.queue_raw_buffer(pw_buffer);
        }
        self.run_cycle();
        if filled? && let Some(cursor) = cursor {
            self.cursor_sent = Some(cursor.image_serial);
        }
        Ok(())
    }

    /// Disconnect and clean up the stream.
    pub fn disconnect(self) {
        let _ = self.stream.disconnect();
        // Stream is dropped here, calling pw_stream_destroy
    }
}

/// What a buffer's metadata says about its frame.
#[derive(Clone, Copy)]
struct FrameMeta<'a> {
    /// The pointer, for streams that carry it.
    cursor: Option<&'a FrameCursor>,
    /// Whether the consumer needs the pointer's image again.
    send_image: bool,
    /// The transform the frame declares.
    transform: FrameTransform,
    /// What changed since the consumer's last buffer.
    damage: &'a Damage,
    /// Counts the stream's frames.
    sequence: u64,
    /// The presentation time in nanoseconds, or -1 when unknown.
    pts: i64,
}

impl FrameMeta<'_> {
    fn new(transform: FrameTransform, sequence: u64, presentation_time: Option<Duration>) -> Self {
        let pts = presentation_time
            .and_then(|time| i64::try_from(time.as_nanos()).ok())
            .unwrap_or(-1);
        Self {
            cursor: None,
            send_image: false,
            transform,
            damage: &Damage::Whole,
            sequence,
            pts,
        }
    }
}

/// What goes into a buffer besides its metadata.
#[derive(Clone, Copy)]
enum Picture<'a> {
    /// These rows, copied in.
    Copied {
        data: &'a [u8],
        swap_red_and_blue: bool,
    },
    /// The compositor wrote the buffer already.
    InPlace,
    /// Nothing: A pointer update.
    None,
}

/// Fill a dequeued buffer's first data block, set its chunk, and
/// write `transform` into its `SPA_META_VideoTransform` and `header` into its
/// `SPA_META_Header` when it has them: a consumer that didn't take a meta param
/// gets buffers without it. An empty `data` with a pointer is a cursor-only
/// update: a corrupted, zero-size chunk, as Mutter sends them. Returns whether
/// the pointer's image was written.
#[expect(
    unsafe_code,
    reason = "a dequeued buffer's data, chunk and metadata are reached through raw SPA pointers"
)]
fn fill_buffer(
    pw_buffer: *mut pipewire::sys::pw_buffer,
    picture: Picture<'_>,
    width: u32,
    height: u32,
    stride: u32,
    header: FrameMeta<'_>,
) -> Result<bool, PortalError> {
    // SAFETY: `pw_buffer` is non-null and dequeued, so the `spa_buffer` it
    // points at, with its data blocks, chunks and metadata, is valid and ours
    // until it's queued again.
    let spa_buffer = unsafe { (*pw_buffer).buffer };
    // SAFETY: as above, for a non-null `spa_buffer`.
    if spa_buffer.is_null()
        || unsafe { (*spa_buffer).n_datas == 0 || (*spa_buffer).datas.is_null() }
    {
        return Err(PortalError::PipeWire(
            "PipeWire buffer has no data blocks".to_string(),
        ));
    }
    // SAFETY: `datas` points at `n_datas` data blocks, and there's at least one.
    let block = unsafe { &mut *(*spa_buffer).datas };
    // A dma-buf isn't mapped: The compositor writes it and the consumer imports
    // it, and nothing here copies into it.
    let dma = block.type_ == libspa::sys::SPA_DATA_DmaBuf;
    if block.data.is_null() && !dma {
        return Err(PortalError::PipeWire(
            "PipeWire buffer data not mapped".to_string(),
        ));
    }
    if dma && matches!(picture, Picture::Copied { .. }) {
        return Err(PortalError::PipeWire(
            "A frame can't be copied into a dma-buf".to_string(),
        ));
    }

    let cursor_only = matches!(picture, Picture::None);
    if let Picture::Copied {
        data,
        swap_red_and_blue,
    } = picture
    {
        // SAFETY: `add_buffer` pointed the block at `maxsize` bytes of its
        // mapping, which nothing else touches while the buffer is dequeued.
        let dest = unsafe {
            std::slice::from_raw_parts_mut(block.data.cast::<u8>(), block.maxsize as usize)
        };
        if data.len() > dest.len() {
            // A buffer left from a smaller layout: Nothing usable goes in it.
            if !block.chunk.is_null() {
                // SAFETY: a data block's chunk is valid as long as its buffer is.
                let chunk = unsafe { &mut *block.chunk };
                chunk.size = 0;
                chunk.flags = libspa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32;
            }
            return Err(PortalError::PipeWire(
                "PipeWire buffer is smaller than the frame".to_string(),
            ));
        }
        let copy_len = data.len();
        dest[..copy_len].copy_from_slice(data);
        if swap_red_and_blue {
            crate::types::swap_rb_channels_in_place(&mut dest[..copy_len], width, height, stride);
        }
    }

    if !block.chunk.is_null() {
        // SAFETY: a data block's chunk is valid as long as its buffer is.
        let chunk = unsafe { &mut *block.chunk };
        if dma {
            // The offset and stride are the driver's, set with the buffer.
            chunk.size = if cursor_only { 0 } else { block.maxsize };
        } else {
            chunk.offset = 0;
            chunk.size = if cursor_only { 0 } else { stride * height };
            chunk.stride = stride as i32;
        }
        // A recycled buffer keeps the last chunk's flags.
        chunk.flags = if cursor_only {
            libspa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32
        } else {
            0
        };
    }

    let meta_size = std::mem::size_of::<libspa::sys::spa_meta_videotransform>();
    // SAFETY: `spa_buffer` is valid (above); the function only reads its meta
    // table and returns null or a pointer to a meta area of at least `meta_size`
    // bytes, valid as long as the buffer is.
    let meta = unsafe {
        libspa::sys::spa_buffer_find_meta_data(
            spa_buffer,
            libspa::sys::SPA_META_VideoTransform,
            meta_size,
        )
    };
    if !meta.is_null() {
        // SAFETY: as above, and SPA lays meta areas out at 8-byte alignment,
        // enough for the struct's one u32.
        unsafe {
            (*meta.cast::<libspa::sys::spa_meta_videotransform>()).transform =
                header.transform.wl_code();
        }
    }

    let header_size = std::mem::size_of::<libspa::sys::spa_meta_header>();
    // SAFETY: as for the transform meta above, with at least `header_size` bytes.
    let meta = unsafe {
        libspa::sys::spa_buffer_find_meta_data(
            spa_buffer,
            libspa::sys::SPA_META_Header,
            header_size,
        )
    };
    if !meta.is_null() {
        // SAFETY: as above, and SPA's 8-byte alignment is what the struct needs.
        let written = unsafe { &mut *meta.cast::<libspa::sys::spa_meta_header>() };
        written.flags = 0;
        written.offset = 0;
        written.pts = header.pts;
        written.dts_offset = 0;
        written.seq = header.sequence;
    }

    write_damage(spa_buffer, header.damage, width, height);

    Ok(header
        .cursor
        .is_some_and(|cursor| write_cursor(spa_buffer, cursor, header.send_image)))
}

/// Write `damage` into a buffer's `SPA_META_VideoDamage`, when it has one: The
/// rectangles, then a zero-sized region unless they fill it.
#[expect(
    unsafe_code,
    reason = "a dequeued buffer's metadata is reached through raw SPA pointers"
)]
fn write_damage(
    spa_buffer: *mut libspa::sys::spa_buffer,
    damage: &Damage,
    width: u32,
    height: u32,
) {
    // SAFETY: `spa_buffer` is a dequeued buffer's, valid until it's queued
    // again; the function only reads its meta table and returns null or one of
    // its entries.
    let meta =
        unsafe { libspa::sys::spa_buffer_find_meta(spa_buffer, libspa::sys::SPA_META_VideoDamage) };
    // SAFETY: a non-null result points at the buffer's meta entry.
    let Some(meta) = (unsafe { meta.as_ref() }) else {
        return;
    };
    if meta.data.is_null() {
        return;
    }
    let capacity = meta.size as usize / std::mem::size_of::<libspa::sys::spa_meta_region>();
    // SAFETY: the meta area holds `meta.size` bytes, so `capacity` regions, at
    // SPA's 8-byte alignment, and nothing else touches it while the buffer is
    // dequeued.
    let regions = unsafe {
        std::slice::from_raw_parts_mut(meta.data.cast::<libspa::sys::spa_meta_region>(), capacity)
    };
    let rectangles = damage.rectangles(width, height, capacity);
    // Clipped rectangles have no negative sides.
    let unsigned = |side: i32| u32::try_from(side).unwrap_or(0);
    for (slot, region) in regions.iter_mut().enumerate() {
        let rectangle = rectangles.get(slot);
        region.region.position.x = rectangle.map_or(0, |r| r.x);
        region.region.position.y = rectangle.map_or(0, |r| r.y);
        region.region.size.width = rectangle.map_or(0, |r| unsigned(r.width));
        region.region.size.height = rectangle.map_or(0, |r| unsigned(r.height));
    }
}

/// View a pod `PodSerializer` just wrote as a `Pod`, for `connect()`.
#[expect(
    unsafe_code,
    reason = "SPA pod pointer cast requires unsafe; alignment is validated by libspa serializer"
)]
#[expect(
    clippy::cast_ptr_alignment,
    reason = "SPA pod alignment is validated by libspa"
)]
fn pod_from(bytes: &[u8]) -> &libspa::pod::Pod {
    // SAFETY: the bytes are a serialized pod, and the reference borrows them.
    unsafe { libspa::pod::Pod::from_raw(bytes.as_ptr().cast::<libspa::sys::spa_pod>()) }
}

/// The bytes a cursor meta area needs for an image `side` pixels square.
const fn cursor_area(side: usize) -> usize {
    std::mem::size_of::<libspa::sys::spa_meta_cursor>()
        + std::mem::size_of::<libspa::sys::spa_meta_bitmap>()
        + side * side * 4
}

/// Write the pointer into a buffer's `SPA_META_Cursor`, when it has one.
/// Returns whether its image went with it.
#[expect(
    unsafe_code,
    reason = "a dequeued buffer's metadata is reached through raw SPA pointers"
)]
fn write_cursor(
    spa_buffer: *mut libspa::sys::spa_buffer,
    cursor: &FrameCursor,
    send_image: bool,
) -> bool {
    // SAFETY: the caller's `spa_buffer` is valid while its buffer is dequeued,
    // and the function returns null or one of its metas.
    let meta =
        unsafe { libspa::sys::spa_buffer_find_meta(spa_buffer, libspa::sys::SPA_META_Cursor) };
    if meta.is_null() {
        return false;
    }
    // SAFETY: as above, `meta` points at a `spa_meta` of this buffer.
    let (data, size) = unsafe { ((*meta).data, (*meta).size as usize) };
    let head = std::mem::size_of::<libspa::sys::spa_meta_cursor>();
    if data.is_null() || size < head {
        return false;
    }
    let image = cursor
        .image
        .as_deref()
        .filter(|_| cursor.inside && send_image);
    let image_fits = image.is_some_and(|image| {
        size >= head + std::mem::size_of::<libspa::sys::spa_meta_bitmap>() + image.pixels.len()
    });
    // SAFETY: the area holds at least a `spa_meta_cursor`, and SPA aligns meta
    // areas to 8 bytes.
    let written = unsafe { &mut *data.cast::<libspa::sys::spa_meta_cursor>() };
    // An id of 0 is SPA's "no new cursor data", which Mutter and KWin also send
    // when the pointer isn't on the stream.
    written.id = u32::from(cursor.inside);
    written.flags = 0;
    written.position = libspa::sys::spa_point {
        x: if cursor.inside { cursor.position.0 } else { 0 },
        y: if cursor.inside { cursor.position.1 } else { 0 },
    };
    let hotspot = cursor
        .image
        .as_deref()
        .map_or((0, 0), |image| image.hotspot);
    written.hotspot = libspa::sys::spa_point {
        x: hotspot.0,
        y: hotspot.1,
    };
    written.bitmap_offset = 0;
    let Some(image) = image else {
        return false;
    };
    if !image_fits {
        tracing::warn!(
            width = image.width,
            height = image.height,
            "The cursor image doesn't fit the consumer's cursor meta"
        );
        return false;
    }
    written.bitmap_offset = head as u32;
    // SAFETY: `image_fits` checked the area holds the bitmap header and pixels
    // after the cursor struct.
    unsafe { write_bitmap(data.cast::<u8>().add(head), image) };
    true
}

/// Write a `spa_meta_bitmap` and its pixels at `at`.
///
/// # Safety
///
/// `at` must be 4-byte aligned and have room for the header and the pixels.
#[expect(unsafe_code, reason = "writes into a buffer's metadata area")]
unsafe fn write_bitmap(at: *mut u8, image: &CursorImage) {
    let offset = std::mem::size_of::<libspa::sys::spa_meta_bitmap>();
    // SAFETY: the caller guarantees alignment and room.
    unsafe {
        #[expect(
            clippy::cast_ptr_alignment,
            reason = "the caller's alignment covers the header's 4-byte fields"
        )]
        let bitmap = &mut *at.cast::<libspa::sys::spa_meta_bitmap>();
        bitmap.format = libspa::sys::SPA_VIDEO_FORMAT_BGRA;
        bitmap.size = libspa::sys::spa_rectangle {
            width: image.width,
            height: image.height,
        };
        bitmap.stride = (image.width * 4) as i32;
        bitmap.offset = offset as u32;
        std::ptr::copy_nonoverlapping(image.pixels.as_ptr(), at.add(offset), image.pixels.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stream_config_creation() {
        let config = StreamConfig {
            source_id: 1,
            width: 1920,
            height: 1080,
            framerate: 30,
            cursor_metadata: false,
        };
        assert_eq!(config.width, 1920);
        assert_eq!(config.height, 1080);
    }

    /// A fixated video format with the given `(key, frames a second)` rates.
    fn format_with_rates(rates: &[(u32, u32)]) -> Vec<u8> {
        use libspa::pod::{self, Value, serialize::PodSerializer};

        let property = |key, value| pod::Property {
            key,
            flags: pod::PropertyFlags::empty(),
            value,
        };
        let id = |value| Value::Id(libspa::utils::Id(value));
        let mut properties = vec![
            property(
                libspa::sys::SPA_FORMAT_mediaType,
                id(libspa::sys::SPA_MEDIA_TYPE_video),
            ),
            property(
                libspa::sys::SPA_FORMAT_mediaSubtype,
                id(libspa::sys::SPA_MEDIA_SUBTYPE_raw),
            ),
        ];
        properties.extend(rates.iter().map(|&(key, num)| {
            property(
                key,
                Value::Fraction(libspa::utils::Fraction { num, denom: 1 }),
            )
        }));
        let mut bytes = Vec::new();
        PodSerializer::serialize(
            std::io::Cursor::new(&mut bytes),
            &Value::Object(pod::Object {
                type_: libspa::sys::SPA_TYPE_OBJECT_Format,
                id: libspa::sys::SPA_PARAM_Format,
                properties,
            }),
        )
        .expect("format pod");
        bytes
    }

    #[test]
    fn the_negotiated_max_frame_rate_sets_the_interval() {
        let interval = |rates: &[(u32, u32)]| {
            let bytes = format_with_rates(rates);
            negotiated_interval(libspa::pod::Pod::from_bytes(&bytes).expect("pod"))
        };
        let (rate, max) = (
            libspa::sys::SPA_FORMAT_VIDEO_framerate,
            libspa::sys::SPA_FORMAT_VIDEO_maxFramerate,
        );
        assert_eq!(interval(&[(rate, 0), (max, 30)]), Some(33_333_333));
        assert_eq!(interval(&[(rate, 25)]), Some(40_000_000));
        assert_eq!(interval(&[(rate, 0)]), None);
        assert_eq!(interval(&[]), None);
    }

    #[test]
    fn test_build_video_format_pod() {
        // Initialize PipeWire/SPA so the pod serializer works
        pipewire::init();

        let pod = PipeWireVideoStream::build_video_format_pod(
            Layout {
                width: 1920,
                height: 1080,
                format: libspa::sys::SPA_VIDEO_FORMAT_RGBx,
            },
            30,
            None,
        );
        assert!(pod.is_some());
        let bytes = pod.unwrap();
        // The pod should have some reasonable size (header + properties)
        assert!(bytes.len() > 32);
    }
}
