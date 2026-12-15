//! The PipeWire stream's buffers carry each frame's transform as
//! `SPA_META_VideoTransform`, its presentation time in `SPA_META_Header` and what
//! changed in `SPA_META_VideoDamage`, read back by a consumer on the same daemon.
//!
//! The tests are ignored by default. The first needs a running PipeWire
//! daemon:
//! `cargo test --test pipewire_buffer_meta each_buffer -- --ignored`.
//! The second also needs `WAYLAND_DISPLAY` to name a wlroots compositor with
//! one output whose content keeps changing:
//! `cargo test --test pipewire_buffer_meta live_compositor -- --ignored --nocapture`.
#![expect(
    clippy::expect_used,
    reason = "integration tests run as a separate crate where the library's cfg(test) allowance does not apply; expect is acceptable in test setup"
)]

use std::{
    sync::{Arc, atomic::Ordering, mpsc},
    thread,
    time::{Duration, Instant},
};

use lamco_frame_orientation::{FrameTransform, OrientationClaim};
use libspa::{
    buffer::meta::{MetaHeader, MetaVideoDamage, MetaVideoTransform},
    pod::{self, Pod, Value, serialize::PodSerializer},
    utils::{Direction, Id},
};
use pipewire::{
    loop_::Timeout,
    properties::properties,
    stream::{StreamBox, StreamFlags},
};
use xdg_desktop_portal_generic::{
    CursorMode, RawFrame,
    health::{PortalHealthEvent, health_channel},
    pipewire::{PipeWireManager, StreamConfig},
    types::DamageRect,
    wayland::{CaptureCommand, WaylandConnection},
};

const WIDTH: u32 = 64;
const HEIGHT: u32 = 32;
const XRGB8888: u32 = 1;
/// The damage rectangles the consumer takes a buffer.
const DAMAGE_SLOTS: usize = 3;

/// An EnumFormat for raw BGRx video of any size, at most `max_rate` frames a
/// second when given and at any rate otherwise.
fn bgrx_format(max_rate: Option<u32>) -> Vec<u8> {
    let property = |key, value| pod::Property {
        key,
        flags: pod::PropertyFlags::empty(),
        value,
    };
    let mut bytes = Vec::new();
    // The ranges lamco-pipewire offers: Any framerate, 0/1 included, and a
    // ceiling.
    let range = |key, default, min, max| {
        let fraction = |num| libspa::utils::Fraction { num, denom: 1 };
        property(
            key,
            Value::Choice(pod::ChoiceValue::Fraction(libspa::utils::Choice(
                libspa::utils::ChoiceFlags::empty(),
                libspa::utils::ChoiceEnum::Range {
                    default: fraction(default),
                    min: fraction(min),
                    max: fraction(max),
                },
            ))),
        )
    };
    let rates = max_rate.into_iter().flat_map(|rate| {
        [
            range(libspa::sys::SPA_FORMAT_VIDEO_framerate, rate, 0, 1000),
            range(libspa::sys::SPA_FORMAT_VIDEO_maxFramerate, rate, 1, rate),
        ]
    });
    PodSerializer::serialize(
        std::io::Cursor::new(&mut bytes),
        &Value::Object(pod::Object {
            type_: libspa::sys::SPA_TYPE_OBJECT_Format,
            id: libspa::sys::SPA_PARAM_EnumFormat,
            properties: [
                property(
                    libspa::sys::SPA_FORMAT_mediaType,
                    Value::Id(Id(libspa::sys::SPA_MEDIA_TYPE_video)),
                ),
                property(
                    libspa::sys::SPA_FORMAT_mediaSubtype,
                    Value::Id(Id(libspa::sys::SPA_MEDIA_SUBTYPE_raw)),
                ),
                property(
                    libspa::sys::SPA_FORMAT_VIDEO_format,
                    Value::Id(Id(libspa::sys::SPA_VIDEO_FORMAT_BGRx)),
                ),
            ]
            .into_iter()
            .chain(rates)
            .collect(),
        }),
    )
    .expect("format pod");
    bytes
}

/// A meta param asking for each buffer's `meta_type` area.
fn meta_param(meta_type: u32, size: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    PodSerializer::serialize(
        std::io::Cursor::new(&mut bytes),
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
                    value: Value::Int(i32::try_from(size).expect("meta size")),
                },
            ],
        }),
    )
    .expect("meta pod");
    bytes
}

/// What a consumer reads of one buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    /// Each damage rectangle as `(x, y, width, height)`.
    damage: Vec<(i32, i32, u32, u32)>,
    transform: u32,
    pts: i64,
    /// `CLOCK_MONOTONIC` when the consumer got the buffer.
    received_at: i64,
}

fn monotonic_nanos() -> i64 {
    let time = nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC).expect("clock");
    i64::try_from(Duration::from(time).as_nanos()).expect("nanoseconds")
}

/// Connects to `node_id` and sends what every buffer it gets says, until
/// `stop` says so.
fn consume(
    node_id: u32,
    max_rate: Option<u32>,
    seen: mpsc::Sender<Seen>,
    stop: &mpsc::Receiver<()>,
) {
    let mainloop = pipewire::main_loop::MainLoopBox::new(None).expect("main loop");
    let context = pipewire::context::ContextBox::new(mainloop.loop_(), None).expect("context");
    let core = context.connect(None).expect("a running PipeWire daemon");
    let stream = StreamBox::new(
        &core,
        "video-transform-test",
        properties! {
            "media.type" => "Video",
            "media.category" => "Capture",
            "media.role" => "Screen",
        },
    )
    .expect("consumer stream");
    let _listener = stream
        .add_local_listener_with_user_data(seen)
        .process(|stream, seen| {
            let Some(buffer) = stream.dequeue_buffer() else {
                return;
            };
            if let (Some(transform), Some(header)) = (
                buffer.find_meta::<MetaVideoTransform>(),
                buffer.find_meta::<MetaHeader>(),
            ) {
                let damage = buffer
                    .find_meta::<MetaVideoDamage>()
                    .map(|damage| {
                        damage
                            .iter()
                            .map(|region| {
                                let (at, size) = (region.position(), region.size());
                                (at.x, at.y, size.width, size.height)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let _ = seen.send(Seen {
                    damage,
                    transform: transform.as_raw().transform,
                    pts: header.pts(),
                    received_at: monotonic_nanos(),
                });
            }
        })
        .register()
        .expect("listener");
    let format = bgrx_format(max_rate);
    // PipeWire gives a buffer only the metas both ends offer, so the consumer
    // asks for these, as OBS does.
    let transform_meta = meta_param(
        libspa::sys::SPA_META_VideoTransform,
        std::mem::size_of::<libspa::sys::spa_meta_videotransform>(),
    );
    let header_meta = meta_param(
        libspa::sys::SPA_META_Header,
        std::mem::size_of::<libspa::sys::spa_meta_header>(),
    );
    let damage_meta = meta_param(
        libspa::sys::SPA_META_VideoDamage,
        std::mem::size_of::<libspa::sys::spa_meta_region>() * DAMAGE_SLOTS,
    );
    stream
        .connect(
            Direction::Input,
            Some(node_id),
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut [
                Pod::from_bytes(&format).expect("format pod"),
                Pod::from_bytes(&transform_meta).expect("meta pod"),
                Pod::from_bytes(&header_meta).expect("meta pod"),
                Pod::from_bytes(&damage_meta).expect("meta pod"),
            ],
        )
        .expect("connect to the portal's stream");
    while stop.try_recv().is_err() {
        mainloop
            .loop_()
            .iterate(Timeout::Finite(Duration::from_millis(10)));
    }
}

/// The format a consumer negotiated and the first bytes of one buffer's picture.
#[derive(Debug, Default, Clone)]
struct Picture {
    size: (u32, u32),
    format: u32,
    stride: i32,
    bytes: Vec<u8>,
}

/// Connects to `node_id`, taking BGRx or RGBx, and sends the first buffer it
/// gets.
fn consume_picture(node_id: u32, seen: mpsc::Sender<Picture>, stop: &mpsc::Receiver<()>) {
    let mainloop = pipewire::main_loop::MainLoopBox::new(None).expect("main loop");
    let context = pipewire::context::ContextBox::new(mainloop.loop_(), None).expect("context");
    let core = context.connect(None).expect("a running PipeWire daemon");
    let stream = StreamBox::new(
        &core,
        "picture-test",
        properties! {
            "media.type" => "Video",
            "media.category" => "Capture",
            "media.role" => "Screen",
        },
    )
    .expect("consumer stream");
    let _listener = stream
        .add_local_listener_with_user_data((Picture::default(), seen))
        .param_changed(|_stream, (picture, _), id, param| {
            let Some(param) = param.filter(|_| id == libspa::sys::SPA_PARAM_Format) else {
                return;
            };
            let mut info = libspa::param::video::VideoInfoRaw::new();
            if info.parse(param).is_ok() {
                picture.size = (info.size().width, info.size().height);
                picture.format = info.format().as_raw();
            }
        })
        .process(|stream, (picture, seen)| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let (stride, length) = (data.chunk().stride(), data.chunk().size() as usize);
            if let Some(bytes) = data.data().and_then(|bytes| bytes.get(..length)) {
                let _ = seen.send(Picture {
                    stride,
                    bytes: bytes.to_vec(),
                    ..picture.clone()
                });
            }
        })
        .register()
        .expect("listener");
    let format = picture_format();
    stream
        .connect(
            Direction::Input,
            Some(node_id),
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut [Pod::from_bytes(&format).expect("format pod")],
        )
        .expect("connect to the portal's stream");
    while stop.try_recv().is_err() {
        mainloop
            .loop_()
            .iterate(Timeout::Finite(Duration::from_millis(10)));
    }
}

/// An EnumFormat for BGRx or RGBx video of any size and rate.
fn picture_format() -> Vec<u8> {
    format_preferring(false)
}

/// The pixel orders a consumer takes, the preferred one first.
fn format_preferring(rgbx: bool) -> Vec<u8> {
    let property = |key, value| pod::Property {
        key,
        flags: pod::PropertyFlags::empty(),
        value,
    };
    let mut formats = [
        libspa::sys::SPA_VIDEO_FORMAT_BGRx,
        libspa::sys::SPA_VIDEO_FORMAT_RGBx,
    ];
    if rgbx {
        formats.reverse();
    }
    let mut bytes = Vec::new();
    PodSerializer::serialize(
        std::io::Cursor::new(&mut bytes),
        &Value::Object(pod::Object {
            type_: libspa::sys::SPA_TYPE_OBJECT_Format,
            id: libspa::sys::SPA_PARAM_EnumFormat,
            properties: vec![
                property(
                    libspa::sys::SPA_FORMAT_mediaType,
                    Value::Id(Id(libspa::sys::SPA_MEDIA_TYPE_video)),
                ),
                property(
                    libspa::sys::SPA_FORMAT_mediaSubtype,
                    Value::Id(Id(libspa::sys::SPA_MEDIA_SUBTYPE_raw)),
                ),
                property(
                    libspa::sys::SPA_FORMAT_VIDEO_format,
                    Value::Choice(pod::ChoiceValue::Id(libspa::utils::Choice(
                        libspa::utils::ChoiceFlags::empty(),
                        libspa::utils::ChoiceEnum::Enum {
                            default: Id(formats[0]),
                            alternatives: formats.into_iter().map(Id).collect(),
                        },
                    ))),
                ),
            ],
        }),
    )
    .expect("format pod");
    bytes
}

/// A rotated or resized output gives frames of another shape than the stream
/// started with, and some compositors give red first. The frame is queued once,
/// before any consumer, as on a screen that then stays still.
/// What a test tells its consumer to do.
#[derive(Debug, Clone, Copy)]
enum Ask {
    Pause,
    Resume,
    /// Keep every buffer that comes instead of giving it back.
    Hold,
    /// Give back the kept buffers, and keep no more.
    Release,
}

/// Connects to `node_id`, sends the first byte of every buffer's picture, and
/// does what `asked` says until the channel closes.
fn consume_marks(
    node_id: u32,
    format: &[u8],
    marks: mpsc::Sender<u8>,
    asked: &mpsc::Receiver<Ask>,
) {
    let mainloop = pipewire::main_loop::MainLoopBox::new(None).expect("main loop");
    let context = pipewire::context::ContextBox::new(mainloop.loop_(), None).expect("context");
    let core = context.connect(None).expect("a running PipeWire daemon");
    let stream = StreamBox::new(
        &core,
        "marks-test",
        properties! {
            "media.type" => "Video",
            "media.category" => "Capture",
            "media.role" => "Screen",
        },
    )
    .expect("consumer stream");
    let holding = std::rc::Rc::new(std::cell::Cell::new(false));
    let kept = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let _listener = stream
        .add_local_listener_with_user_data((marks, holding.clone(), kept.clone()))
        .process(|stream, (marks, holding, kept)| {
            if holding.get() {
                // SAFETY: the buffer is this stream's until it's queued back,
                // which `Release` does.
                #[expect(unsafe_code, reason = "a buffer is kept past its callback")]
                let buffer = unsafe { stream.dequeue_raw_buffer() };
                if !buffer.is_null() {
                    kept.borrow_mut().push(buffer);
                }
                return;
            }
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            if data.chunk().size() > 0
                && let Some(&mark) = data.data().and_then(|bytes| bytes.first())
            {
                let _ = marks.send(mark);
            }
        })
        .register()
        .expect("listener");
    stream
        .connect(
            Direction::Input,
            Some(node_id),
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut [Pod::from_bytes(format).expect("format pod")],
        )
        .expect("connect to the portal's stream");
    loop {
        match asked.try_recv() {
            Ok(Ask::Pause) => stream.set_active(false).expect("pause"),
            Ok(Ask::Resume) => stream.set_active(true).expect("resume"),
            Ok(Ask::Hold) => holding.set(true),
            Ok(Ask::Release) => {
                holding.set(false);
                for buffer in kept.borrow_mut().drain(..) {
                    // SAFETY: dequeued from this stream and not queued since.
                    #[expect(unsafe_code, reason = "giving a kept buffer back")]
                    unsafe {
                        stream.queue_raw_buffer(buffer);
                    }
                }
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => break,
        }
        mainloop
            .loop_()
            .iterate(Timeout::Finite(Duration::from_millis(10)));
    }
}

/// A portal stream, a consumer on it, and a way to send it marked frames.
struct Marked {
    manager: PipeWireManager,
    node_id: u32,
    marks: mpsc::Receiver<u8>,
    ask: mpsc::Sender<Ask>,
    consumer: thread::JoinHandle<()>,
}

impl Marked {
    async fn start() -> Self {
        let manager = PipeWireManager::start().expect("PipeWire manager");
        let node_id = manager
            .create_stream(StreamConfig {
                source_id: 3,
                width: WIDTH,
                height: HEIGHT,
                framerate: 30,
                cursor_metadata: false,
            })
            .await
            .expect("portal stream")
            .node_id;
        let (mark_tx, marks) = mpsc::channel();
        let (ask, asked) = mpsc::channel();
        let consumer =
            thread::spawn(move || consume_marks(node_id, &picture_format(), mark_tx, &asked));
        Self {
            manager,
            node_id,
            marks,
            ask,
            consumer,
        }
    }

    fn send(&self, mark: u8) {
        let mut frame = RawFrame::default();
        frame.node_id = self.node_id;
        frame.width = WIDTH;
        frame.height = HEIGHT;
        frame.stride = WIDTH * 4;
        frame.format_raw = XRGB8888;
        frame.data = vec![mark; (WIDTH * HEIGHT * 4) as usize].into();
        self.manager.queue_frame(frame);
    }

    /// Send frames marked `mark` until one of them arrives.
    fn gets(&self, mark: u8) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            self.send(mark);
            thread::sleep(Duration::from_millis(30));
            if self.marks.try_iter().any(|got| got == mark) {
                return true;
            }
        }
        false
    }

    fn ask(&self, ask: Ask) {
        self.ask.send(ask).expect("consumer");
        thread::sleep(Duration::from_millis(100));
    }

    fn end(self) {
        drop(self.ask);
        self.consumer.join().expect("consumer thread");
    }
}

fn before_pipewire_1_6() -> bool {
    // SAFETY: returns the library's version, a static string.
    #[expect(unsafe_code, reason = "reading the library's version")]
    let version = unsafe { std::ffi::CStr::from_ptr(pipewire::sys::pw_get_library_version()) };
    let mut parts = version.to_str().unwrap_or_default().split('.');
    let mut number = || parts.next().and_then(|part| part.parse::<u32>().ok());
    (number(), number()) < (Some(1), Some(6))
}

#[tokio::test]
#[ignore = "needs a running PipeWire daemon"]
async fn frames_keep_coming_after_a_consumer_pauses_and_resumes() {
    let stream = Marked::start().await;
    assert!(stream.gets(1), "before the pause");
    for mark in 2..5 {
        stream.ask(Ask::Pause);
        // Frames go on coming while paused, as from a screen that changes.
        for _ in 0..12 {
            stream.send(mark);
            thread::sleep(Duration::from_millis(30));
        }
        stream.ask(Ask::Resume);
        assert!(stream.gets(mark + 10), "after pause {}", mark - 1);
    }
    stream.end();
}

#[tokio::test]
#[ignore = "needs a running PipeWire daemon"]
async fn the_newest_frame_arrives_after_a_consumer_ran_it_out_of_buffers() {
    let stream = Marked::start().await;
    assert!(stream.gets(1), "before the shortage");
    for round in 0..3 {
        stream.ask(Ask::Hold);
        for _ in 0..16 {
            stream.send(20 + round);
            thread::sleep(Duration::from_millis(30));
        }
        // The last picture before the screen goes still.
        stream.send(30 + round);
        thread::sleep(Duration::from_millis(100));
        let _ = stream.marks.try_iter().count();
        stream.ask(Ask::Release);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut got = Vec::new();
        while !got.contains(&(30 + round)) && Instant::now() < deadline {
            got.extend(stream.marks.recv_timeout(Duration::from_millis(50)));
        }
        // Before 1.6, PipeWire can lose even a repeated frame there; the stream
        // must still go on.
        if !got.contains(&(30 + round)) && before_pipewire_1_6() {
            assert!(stream.gets(40 + round), "stalled after round {round}");
        } else {
            assert!(got.contains(&(30 + round)), "round {round}: got {got:?}");
        }
    }
    stream.end();
}

#[tokio::test]
#[ignore = "needs a running PipeWire daemon"]
async fn a_frame_of_another_shape_reaches_a_consumer_as_it_is() {
    const XBGR8888: u32 = 0x3432_4258;
    let manager = PipeWireManager::start().expect("PipeWire manager");
    let node_id = manager
        .create_stream(StreamConfig {
            source_id: 2,
            width: WIDTH,
            height: HEIGHT,
            framerate: 30,
            cursor_metadata: false,
        })
        .await
        .expect("portal stream")
        .node_id;

    let mut frame = RawFrame::default();
    frame.node_id = node_id;
    frame.width = HEIGHT;
    frame.height = WIDTH;
    frame.stride = HEIGHT * 4;
    frame.format_raw = XBGR8888;
    // Red 10, green 20, blue 30.
    frame.data = [10, 20, 30, 0].repeat((WIDTH * HEIGHT) as usize).into();
    manager.queue_frame(frame);

    let consume_one = || {
        let (seen_tx, seen) = mpsc::channel();
        let (stop_tx, stop) = mpsc::channel();
        let consumer = thread::spawn(move || consume_picture(node_id, seen_tx, &stop));
        let picture = seen.recv_timeout(Duration::from_secs(10));
        let _ = stop_tx.send(());
        consumer.join().expect("consumer thread");
        picture
    };

    let picture = consume_one().expect("the frame");
    // A consumer that comes later, with nothing new to show, gets it too.
    let again = consume_one().expect("the frame again");
    assert_eq!((again.size, &again.bytes), (picture.size, &picture.bytes));
    assert_eq!(picture.size, (HEIGHT, WIDTH));
    assert_eq!(picture.stride, i32::try_from(HEIGHT * 4).expect("stride"));
    assert_eq!(picture.bytes.len(), (WIDTH * HEIGHT * 4) as usize);
    let expected = if picture.format == libspa::sys::SPA_VIDEO_FORMAT_RGBx {
        [10, 20, 30]
    } else {
        [30, 20, 10]
    };
    assert_eq!(picture.bytes[..3], expected, "format {}", picture.format);
}

#[tokio::test]
#[ignore = "needs a running PipeWire daemon"]
async fn each_buffer_carries_its_frames_transform_and_presentation_time() {
    let manager = PipeWireManager::start().expect("PipeWire manager");
    let ids = manager
        .create_stream(StreamConfig {
            source_id: 1,
            width: WIDTH,
            height: HEIGHT,
            framerate: 30,
            cursor_metadata: false,
        })
        .await
        .expect("portal stream");
    let node_id = ids.node_id;

    let (seen_tx, seen) = mpsc::channel();
    let (stop_tx, stop) = mpsc::channel();
    let consumer = thread::spawn(move || consume(node_id, None, seen_tx, &stop));

    let pixels = vec![0_u8; (WIDTH * HEIGHT * 4) as usize];
    let rect = |x, y, width, height| DamageRect {
        x,
        y,
        width,
        height,
    };
    let whole = vec![(0, 0, WIDTH, HEIGHT)];
    for (transform, presentation_time, damage_regions, reported) in [
        (
            FrameTransform::Turned90,
            Some(Duration::new(12, 345)),
            Vec::new(),
            whole.clone(),
        ),
        (
            FrameTransform::MirroredTurned270,
            None,
            vec![rect(1, 2, 3, 4), rect(10, 20, 100, 100)],
            vec![(1, 2, 3, 4), (10, 20, 54, 12)],
        ),
        (
            FrameTransform::VerticalFlip,
            Some(Duration::new(5_000, 1)),
            // Two more than fit: The last three become one box.
            vec![
                rect(0, 0, 1, 1),
                rect(2, 2, 1, 1),
                rect(4, 4, 1, 1),
                rect(8, 8, 1, 1),
                rect(16, 16, 2, 2),
            ],
            vec![(0, 0, 1, 1), (2, 2, 1, 1), (4, 4, 14, 14)],
        ),
        (FrameTransform::Upright, None, Vec::new(), whole),
    ] {
        let sent = (
            transform.wl_code(),
            presentation_time.map_or(-1, |time| i64::try_from(time.as_nanos()).expect("pts")),
        );
        let mut frame = RawFrame::default();
        frame.node_id = node_id;
        frame.data = pixels.clone().into();
        frame.width = WIDTH;
        frame.height = HEIGHT;
        frame.stride = WIDTH * 4;
        frame.format_raw = XRGB8888;
        frame.claim = OrientationClaim::Declared(transform);
        frame.presentation_time = presentation_time;
        frame.damage_regions = damage_regions;
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut received = None;
        while received != Some(sent) && Instant::now() < deadline {
            manager.queue_frame(frame.clone());
            let got = seen.recv_timeout(Duration::from_millis(50)).ok();
            received = got.as_ref().map(|got| (got.transform, got.pts));
            // A buffer that carries damage over from a dropped frame says more,
            // so wait for one that says exactly this frame's.
            if received == Some(sent) && got.is_some_and(|got| got.damage != reported) {
                received = None;
            }
        }
        assert_eq!(received, Some(sent), "{transform:?}");
    }

    let _ = stop_tx.send(());
    consumer.join().expect("consumer thread");
}

#[tokio::test]
#[ignore = "needs PipeWire and a wlroots compositor"]
async fn live_compositor_presentation_time_reaches_the_consumer() {
    let started = monotonic_nanos();
    let mut connection = WaylandConnection::connect().expect("compositor");
    let (health_tx, mut health) = health_channel();
    connection.set_health_sender(health_tx);
    let manager = Arc::new(PipeWireManager::start().expect("PipeWire manager"));
    let (stop, shared, capture_tx, event_loop) =
        connection.spawn_event_loop_with_frame_channel(Arc::clone(&manager), None);

    let output = shared
        .lock()
        .expect("state")
        .sources
        .first()
        .cloned()
        .expect("an output");
    let node_id = manager
        .create_stream(StreamConfig {
            source_id: output.id,
            width: output.width,
            height: output.height,
            framerate: 60,
            cursor_metadata: false,
        })
        .await
        .expect("portal stream")
        .node_id;
    let (seen_tx, seen) = mpsc::channel();
    let (consumer_stop_tx, consumer_stop) = mpsc::channel();
    let consumer = thread::spawn(move || consume(node_id, None, seen_tx, &consumer_stop));
    // Let the consumer link before the first frame is queued.
    thread::sleep(Duration::from_millis(500));

    capture_tx
        .send(CaptureCommand::StartCapture {
            output_global_name: output.id,
            node_id,
            width: output.width,
            height: output.height,
            cursor_mode: CursorMode::Hidden,
        })
        .expect("start capture");
    thread::sleep(Duration::from_secs(3));

    stop.store(true, Ordering::SeqCst);
    event_loop.join().expect("event loop");
    let _ = consumer_stop_tx.send(());
    consumer.join().expect("consumer thread");

    let mut ages = Vec::new();
    let mut waits = Vec::new();
    while let Ok(event) = health.try_recv() {
        if let PortalHealthEvent::FrameCaptured {
            content_age,
            capture_latency,
            ..
        } = event
        {
            ages.push(content_age.expect("the compositor gives a time"));
            waits.push(capture_latency);
        }
    }
    let buffers: Vec<Seen> = seen.try_iter().collect();
    let delays: Vec<i64> = buffers
        .iter()
        .map(|buffer| buffer.received_at - buffer.pts)
        .collect();
    println!(
        "{} frames captured, {} buffers consumed",
        ages.len(),
        buffers.len()
    );
    ages.sort();
    waits.sort();
    let mut sorted = delays.clone();
    sorted.sort_unstable();
    let middle = |v: &[Duration]| {
        (
            v.first().copied(),
            v.get(v.len() / 2).copied(),
            v.last().copied(),
        )
    };
    println!(
        "content age at arrival (min, median, max): {:?}",
        middle(&ages)
    );
    println!("request to ready (min, median, max): {:?}", middle(&waits));
    println!(
        "sampled to consumer, ns (min, median, max): {:?} {:?} {:?}",
        sorted.first(),
        sorted.get(sorted.len() / 2),
        sorted.last()
    );

    assert!(ages.len() > 30, "too few frames: {}", ages.len());
    assert!(buffers.len() > 30, "too few buffers: {}", buffers.len());
    // Every request is timed from when it was sent, not from the first.
    assert!(
        waits.last() < Some(&Duration::from_millis(500)),
        "request to ready: {:?}",
        waits.last()
    );
    assert!(buffers.iter().all(|buffer| buffer.pts > started));
    assert!(delays.iter().all(|&delay| delay > 0));
    assert!(buffers.windows(2).all(|pair| pair[0].pts < pair[1].pts));
}

#[tokio::test]
#[ignore = "needs PipeWire and a wlroots compositor"]
async fn live_compositor_capture_is_paced_to_the_negotiated_rate() {
    let mut connection = WaylandConnection::connect().expect("compositor");
    let (health_tx, mut health) = health_channel();
    connection.set_health_sender(health_tx);
    let manager = Arc::new(PipeWireManager::start().expect("PipeWire manager"));
    let (stop, shared, capture_tx, event_loop) =
        connection.spawn_event_loop_with_frame_channel(Arc::clone(&manager), None);

    let output = shared
        .lock()
        .expect("state")
        .sources
        .first()
        .cloned()
        .expect("an output");
    let node_id = manager
        .create_stream(StreamConfig {
            source_id: output.id,
            width: output.width,
            height: output.height,
            framerate: 60,
            cursor_metadata: false,
        })
        .await
        .expect("portal stream")
        .node_id;
    assert_eq!(
        manager.frame_interval(node_id),
        Some(Duration::from_nanos(1_000_000_000 / 60)),
        "the offered rate applies before a consumer negotiates"
    );
    let (seen_tx, seen) = mpsc::channel();
    let (consumer_stop_tx, consumer_stop) = mpsc::channel();
    let consumer = thread::spawn(move || consume(node_id, Some(10), seen_tx, &consumer_stop));
    thread::sleep(Duration::from_millis(500));
    assert_eq!(
        manager.frame_interval(node_id),
        Some(Duration::from_millis(100))
    );

    capture_tx
        .send(CaptureCommand::StartCapture {
            output_global_name: output.id,
            node_id,
            width: output.width,
            height: output.height,
            cursor_mode: CursorMode::Hidden,
        })
        .expect("start capture");
    thread::sleep(Duration::from_secs(3));

    stop.store(true, Ordering::SeqCst);
    event_loop.join().expect("event loop");
    let _ = consumer_stop_tx.send(());
    consumer.join().expect("consumer thread");

    let captured = std::iter::from_fn(|| health.try_recv().ok())
        .filter(|event| matches!(event, PortalHealthEvent::FrameCaptured { .. }))
        .count();
    let buffers = seen.try_iter().count();
    println!("{captured} frames captured, {buffers} buffers consumed in 3 s at 10 a second");
    assert!((24..=32).contains(&captured), "frames captured: {captured}");
    assert!((24..=32).contains(&buffers), "buffers consumed: {buffers}");
}

#[tokio::test]
#[ignore = "needs PipeWire and a wlroots compositor"]
async fn live_compositor_capture_runs_only_while_a_consumer_streams() {
    let mut connection = WaylandConnection::connect().expect("compositor");
    let (health_tx, mut health) = health_channel();
    connection.set_health_sender(health_tx);
    let manager = Arc::new(PipeWireManager::start().expect("PipeWire manager"));
    let (stop, shared, capture_tx, event_loop) =
        connection.spawn_event_loop_with_frame_channel(Arc::clone(&manager), None);
    let output = shared
        .lock()
        .expect("state")
        .sources
        .first()
        .cloned()
        .expect("an output");
    let node_id = manager
        .create_stream(StreamConfig {
            source_id: output.id,
            width: output.width,
            height: output.height,
            framerate: 30,
            cursor_metadata: false,
        })
        .await
        .expect("portal stream")
        .node_id;
    let mut captured = move || {
        std::iter::from_fn(|| health.try_recv().ok())
            .filter(|event| matches!(event, PortalHealthEvent::FrameCaptured { .. }))
            .count()
    };
    capture_tx
        .send(CaptureCommand::StartCapture {
            output_global_name: output.id,
            node_id,
            width: output.width,
            height: output.height,
            cursor_mode: CursorMode::Hidden,
        })
        .expect("start capture");

    thread::sleep(Duration::from_millis(1500));
    let alone = captured();
    println!("frames captured with no consumer: {alone}");
    assert!((1..=2).contains(&alone), "with no consumer: {alone}");

    let (mark_tx, marks) = mpsc::channel();
    let (ask, asked) = mpsc::channel();
    let consumer =
        thread::spawn(move || consume_marks(node_id, &picture_format(), mark_tx, &asked));
    let arrives = || marks.recv_timeout(Duration::from_secs(3)).is_ok();
    assert!(arrives(), "a picture when the consumer connects");

    for pause in 1..=2 {
        ask.send(Ask::Pause).expect("consumer");
        thread::sleep(Duration::from_millis(500));
        captured();
        let _ = marks.try_iter().count();
        thread::sleep(Duration::from_secs(1));
        let paused = captured();
        assert_eq!(paused, 0, "captured while paused, pause {pause}");
        ask.send(Ask::Resume).expect("consumer");
        assert!(arrives(), "a picture after pause {pause}");
    }

    drop(ask);
    consumer.join().expect("consumer thread");
    thread::sleep(Duration::from_millis(500));
    captured();
    thread::sleep(Duration::from_secs(1));
    assert_eq!(captured(), 0, "captured after the consumer left");

    stop.store(true, Ordering::SeqCst);
    event_loop.join().expect("event loop");
}

/// The compositor writes into the consumer's own buffers: Its pixels arrive,
/// a consumer that keeps every buffer holds capture back, and capture goes on
/// once they return. The screen has to keep changing.
#[tokio::test]
#[ignore = "needs PipeWire and a wlroots compositor"]
async fn live_compositor_writes_into_the_consumers_buffers() {
    let mut connection = WaylandConnection::connect().expect("compositor");
    let (health_tx, mut health) = health_channel();
    connection.set_health_sender(health_tx);
    let manager = Arc::new(PipeWireManager::start().expect("PipeWire manager"));
    let (stop, shared, capture_tx, event_loop) =
        connection.spawn_event_loop_with_frame_channel(Arc::clone(&manager), None);
    let output = shared
        .lock()
        .expect("state")
        .sources
        .first()
        .cloned()
        .expect("an output");
    let node_id = manager
        .create_stream(StreamConfig {
            source_id: output.id,
            width: output.width,
            height: output.height,
            framerate: 30,
            cursor_metadata: false,
        })
        .await
        .expect("portal stream")
        .node_id;
    // Frames captured, and how many of them in place.
    let mut captured = move || {
        std::iter::from_fn(|| health.try_recv().ok()).fold((0, 0), |(all, in_place), event| {
            match event {
                PortalHealthEvent::FrameCaptured { in_place: true, .. } => (all + 1, in_place + 1),
                PortalHealthEvent::FrameCaptured { .. } => (all + 1, in_place),
                _ => (all, in_place),
            }
        })
    };
    capture_tx
        .send(CaptureCommand::StartCapture {
            output_global_name: output.id,
            node_id,
            width: output.width,
            height: output.height,
            cursor_mode: CursorMode::Hidden,
        })
        .expect("start capture");
    // The stream learns the compositor's pixel order from the first frame, so
    // the consumer comes after it: One already connected keeps the BGRx it
    // agreed on. It takes red first where it can, which is what a consumer
    // gets as it is from a compositor that writes that.
    thread::sleep(Duration::from_millis(500));
    captured();
    let (mark_tx, marks) = mpsc::channel();
    let (ask, asked) = mpsc::channel();
    let consumer =
        thread::spawn(move || consume_marks(node_id, &format_preferring(true), mark_tx, &asked));

    // The compositor's background: The same gray in every channel.
    let first = marks
        .recv_timeout(Duration::from_secs(3))
        .expect("a picture");
    assert!(first > 0, "an empty picture");
    thread::sleep(Duration::from_secs(1));
    let (all, in_place) = captured();
    println!("{all} frames captured, {in_place} in place");
    assert!(
        all >= 1 && in_place + 1 >= all,
        "{in_place} of {all} in place"
    );
    assert!(
        marks.try_iter().all(|mark| mark == first),
        "a picture unlike the screen"
    );

    ask.send(Ask::Hold).expect("consumer");
    thread::sleep(Duration::from_millis(700));
    captured();
    thread::sleep(Duration::from_secs(1));
    assert_eq!(captured().0, 0, "captured with every buffer held");

    ask.send(Ask::Release).expect("consumer");
    let again = marks
        .recv_timeout(Duration::from_secs(3))
        .expect("a picture after the buffers return");
    assert_eq!(again, first);
    thread::sleep(Duration::from_millis(500));
    let (all, in_place) = captured();
    assert!(
        all >= 1 && in_place + 1 >= all,
        "{in_place} of {all} in place"
    );

    drop(ask);
    consumer.join().expect("consumer thread");
    stop.store(true, Ordering::SeqCst);
    event_loop.join().expect("event loop");
}

#[test]
#[ignore = "needs a wlroots compositor with a screen that keeps changing"]
fn live_compositor_presentation_time_reaches_the_direct_channel() {
    let started = monotonic_nanos();
    let connection = WaylandConnection::connect().expect("compositor");
    let (frame_tx, frames) = mpsc::channel();
    let (stop, shared, capture_tx, event_loop) = connection
        .spawn_event_loop_with_frame_channel(Arc::new(PipeWireManager::detached()), Some(frame_tx));
    let output = shared
        .lock()
        .expect("state")
        .sources
        .first()
        .cloned()
        .expect("an output");
    capture_tx
        .send(CaptureCommand::StartCapture {
            output_global_name: output.id,
            node_id: 9001,
            width: output.width,
            height: output.height,
            cursor_mode: CursorMode::Hidden,
        })
        .expect("start capture");

    let mut times = Vec::new();
    while times.len() < 30 {
        let frame = frames
            .recv_timeout(Duration::from_secs(5))
            .expect("a frame");
        let sampled = frame
            .presentation_time
            .expect("the compositor gives a time");
        times.push(i64::try_from(sampled.as_nanos()).expect("nanoseconds"));
    }
    stop.store(true, Ordering::SeqCst);
    event_loop.join().expect("event loop");

    let now = monotonic_nanos();
    assert!(times.iter().all(|&time| time > started && time < now));
    assert!(times.windows(2).all(|pair| pair[0] < pair[1]));
}

/// The direct channel's frames are the compositor's own memory until dropped:
/// A consumer that keeps them gets copies, without capture stopping, and lent
/// memory again once it lets go. The screen has to keep changing.
#[test]
#[ignore = "needs a wlroots compositor"]
fn live_compositor_lends_the_direct_channel_its_frames() {
    let connection = WaylandConnection::connect().expect("compositor");
    let (frame_tx, frames) = mpsc::channel();
    let (stop, shared, capture_tx, event_loop) = connection
        .spawn_event_loop_with_frame_channel(Arc::new(PipeWireManager::detached()), Some(frame_tx));
    let output = shared
        .lock()
        .expect("state")
        .sources
        .first()
        .cloned()
        .expect("an output");
    capture_tx
        .send(CaptureCommand::StartCapture {
            output_global_name: output.id,
            node_id: 9002,
            width: output.width,
            height: output.height,
            cursor_mode: CursorMode::Hidden,
        })
        .expect("start capture");
    let next = || {
        frames
            .recv_timeout(Duration::from_secs(5))
            .expect("a frame")
    };

    // Dropped as they come: Lent, and the same buffers again and again.
    let mut places = std::collections::HashSet::new();
    for _ in 0..30 {
        let frame = next();
        assert!(frame.data.is_lent(), "a copy while nothing was held");
        assert_eq!(frame.data.len(), (frame.stride * frame.height) as usize);
        places.insert(frame.data.as_ptr() as usize);
    }
    assert!(places.len() <= 4, "{} buffers for 30 frames", places.len());

    // Kept: The frames go on, as copies once the buffers are all held, and a
    // kept frame stays as it was.
    let held: Vec<RawFrame> = (0..12).map(|_| next()).collect();
    let lent = held.iter().filter(|frame| frame.data.is_lent()).count();
    let copies: Vec<u8> = held[0].data.to_vec();
    println!("{lent} of {} kept frames lent", held.len());
    assert!((1..=4).contains(&lent), "{lent} lent");
    assert!(held[0].data[..] == copies[..], "a held frame changed");
    drop(held);

    // Let go: Lent again, after the frames already on their way.
    for _ in 0..8 {
        next();
    }
    let mut frame = next();
    assert!(frame.data.is_lent());
    // A consumer may write its frame, as one that swaps red and blue does.
    let first = frame.data[0];
    frame.data[0] = !first;
    let written = frame.data.as_ptr() as usize;
    drop(frame);
    // The compositor writes the whole of that buffer again.
    let again = std::iter::repeat_with(next)
        .take(12)
        .find(|frame| frame.data.as_ptr() as usize == written)
        .expect("that buffer again");
    assert_eq!(again.data[0], first, "the consumer's writing left behind");

    stop.store(true, Ordering::SeqCst);
    event_loop.join().expect("event loop");
}
