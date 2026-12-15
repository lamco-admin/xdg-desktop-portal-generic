//! The `Metadata` cursor mode end to end: A virtual pointer moves, and a
//! PipeWire consumer reads the positions and image from `SPA_META_Cursor`.
//!
//! Ignored by default. It needs a PipeWire daemon and `WAYLAND_DISPLAY` naming
//! a compositor with cursor capture sessions, virtual pointers, a hardware
//! cursor and one output. `CURSOR_STILL` says the output's content stays still,
//! so pointer moves must come as cursor-only updates, and `CURSOR_TRANSFORM`
//! gives the output's `wl_output` transform, when it has one:
//! `cargo test --test live_cursor_metadata -- --ignored --nocapture`.
//! With `CURSOR_LATE_POINTER` set, the pointer appears after capture starts and
//! is removed at the end, which the stream reports as no pointer. That holds
//! only where the virtual pointer is the seat's only one.
//! With `CURSOR_EXTERNAL` set, for a compositor without virtual pointers, the
//! test prints `READY <width>x<height>` once capture has started and waits
//! while something else, such as a VM's tablet, moves the pointer to (100, 100),
//! (400, 300) and (640, 360), in that order.
#![expect(
    clippy::expect_used,
    reason = "integration tests run as a separate crate where the library's cfg(test) allowance does not apply; expect is acceptable in test setup"
)]

use std::{
    sync::{Arc, atomic::Ordering, mpsc},
    thread,
    time::Duration,
};

use lamco_frame_orientation::{FrameTransform, PicturePoint};
use libspa::{
    buffer::{ChunkFlags, meta::MetaCursor},
    pod::{self, ChoiceValue, Pod, Value, serialize::PodSerializer},
    utils::{Choice, ChoiceEnum, ChoiceFlags, Direction, Id},
};
use pipewire::{
    loop_::Timeout,
    properties::properties,
    stream::{StreamBox, StreamFlags},
};
use wayland_client::{
    Connection, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::wl_registry,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};
use xdg_desktop_portal_generic::{
    CursorMode,
    pipewire::{PipeWireManager, StreamConfig},
    wayland::{CaptureCommand, WaylandConnection},
};

/// A virtual pointer on its own connection.
struct Pointer {
    connection: Connection,
    device: ZwlrVirtualPointerV1,
}

struct Ignore;

impl wayland_client::Dispatch<wl_registry::WlRegistry, GlobalListContents> for Ignore {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &wayland_client::QueueHandle<Self>,
    ) {
    }
}
delegate_noop!(Ignore: ZwlrVirtualPointerManagerV1);
delegate_noop!(Ignore: ZwlrVirtualPointerV1);

impl Pointer {
    fn create() -> Self {
        let connection = Connection::connect_to_env().expect("compositor");
        let (globals, mut queue) = registry_queue_init::<Ignore>(&connection).expect("globals");
        let manager: ZwlrVirtualPointerManagerV1 = globals
            .bind(&queue.handle(), 1..=1, ())
            .expect("virtual pointer manager");
        let device = manager.create_virtual_pointer(None, &queue.handle(), ());
        queue.roundtrip(&mut Ignore).expect("roundtrip");
        Self { connection, device }
    }

    /// Move to a point of the upright picture, `extent` pixels in size.
    fn move_to(&self, x: u32, y: u32, extent: (u32, u32)) {
        self.device.motion_absolute(0, x, y, extent.0, extent.1);
        self.device.frame();
        self.connection.flush().expect("flush");
    }

    fn remove(&self) {
        self.device.destroy();
        self.connection.flush().expect("flush");
    }
}

/// What one buffer says.
#[derive(Debug, Clone)]
struct Seen {
    cursor_only: bool,
    id: u32,
    position: (i32, i32),
    hotspot: (i32, i32),
    /// The image's size, its bytes that aren't zero and a hash of them all,
    /// when one came. The hash is the same on every output transform.
    image: Option<(u32, u32, usize, u64)>,
    /// Which run of the stream it came in. A stream that restarts, as for a
    /// new format, sends the image again.
    run: u32,
}

/// The output's transform, from `CURSOR_TRANSFORM`.
fn output_transform() -> FrameTransform {
    let code = std::env::var("CURSOR_TRANSFORM")
        .ok()
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    FrameTransform::from_wl_code(code).expect("a wl_output transform")
}

/// Where a point of the upright picture is in the buffer.
fn in_buffer((x, y): (u32, u32), transform: FrameTransform, upright: (u32, u32)) -> (i32, i32) {
    let point = transform.map_point(
        PicturePoint {
            x: i32::try_from(x).expect("x"),
            y: i32::try_from(y).expect("y"),
        },
        upright.0,
        upright.1,
    );
    (point.x, point.y)
}

fn cursor_param() -> Vec<u8> {
    let area = |side: usize| {
        i32::try_from(
            std::mem::size_of::<libspa::sys::spa_meta_cursor>()
                + std::mem::size_of::<libspa::sys::spa_meta_bitmap>()
                + side * side * 4,
        )
        .expect("size")
    };
    let property = |key, value| pod::Property {
        key,
        flags: pod::PropertyFlags::empty(),
        value,
    };
    let mut bytes = Vec::new();
    PodSerializer::serialize(
        std::io::Cursor::new(&mut bytes),
        &Value::Object(pod::Object {
            type_: libspa::sys::SPA_TYPE_OBJECT_ParamMeta,
            id: libspa::sys::SPA_PARAM_Meta,
            properties: vec![
                property(
                    libspa::sys::SPA_PARAM_META_type,
                    Value::Id(Id(libspa::sys::SPA_META_Cursor)),
                ),
                property(
                    libspa::sys::SPA_PARAM_META_size,
                    Value::Choice(ChoiceValue::Int(Choice(
                        ChoiceFlags::empty(),
                        ChoiceEnum::Range {
                            default: area(64),
                            min: area(1),
                            max: area(1024),
                        },
                    ))),
                ),
            ],
        }),
    )
    .expect("meta pod");
    bytes
}

fn format_param() -> Vec<u8> {
    let property = |key, value| pod::Property {
        key,
        flags: pod::PropertyFlags::empty(),
        value,
    };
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
                    Value::Id(Id(libspa::sys::SPA_VIDEO_FORMAT_BGRx)),
                ),
            ],
        }),
    )
    .expect("format pod");
    bytes
}

fn consume(node_id: u32, seen: mpsc::Sender<Seen>, stop: &mpsc::Receiver<()>) {
    let mainloop = pipewire::main_loop::MainLoopBox::new(None).expect("main loop");
    let context = pipewire::context::ContextBox::new(mainloop.loop_(), None).expect("context");
    let core = context.connect(None).expect("a running PipeWire daemon");
    let stream = StreamBox::new(
        &core,
        "cursor-metadata-test",
        properties! {
            "media.type" => "Video",
            "media.category" => "Capture",
            "media.role" => "Screen",
        },
    )
    .expect("consumer stream");
    let _listener = stream
        .add_local_listener_with_user_data((seen, 0_u32))
        .state_changed(|_stream, (_, run), _old, new| {
            if matches!(new, pipewire::stream::StreamState::Streaming) {
                *run += 1;
            }
        })
        .process(|stream, (seen, run)| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let cursor = buffer.find_meta::<MetaCursor>().map(|cursor| {
                let image = cursor
                    .bitmap()
                    .filter(|bitmap| bitmap.is_valid())
                    .and_then(|bitmap| {
                        let size = bitmap.size();
                        let data = bitmap.bitmap_data()?;
                        let set = data.iter().filter(|&&b| b != 0).count();
                        // FNV-1a
                        let hash = data.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, &b| {
                            (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
                        });
                        Some((size.width, size.height, set, hash))
                    });
                let position = cursor.position();
                let hotspot = cursor.hotspot();
                Seen {
                    cursor_only: false,
                    id: cursor.id(),
                    position: (position.x, position.y),
                    hotspot: (hotspot.x, hotspot.y),
                    image,
                    run: *run,
                }
            });
            let Some(mut cursor) = cursor else {
                return;
            };
            if let Some(data) = buffer.datas_mut().first_mut() {
                let chunk = data.chunk();
                cursor.cursor_only =
                    chunk.size() == 0 && chunk.flags().contains(ChunkFlags::CORRUPTED);
            }
            let _ = seen.send(cursor);
        })
        .register()
        .expect("listener");
    let format = format_param();
    let meta = cursor_param();
    stream
        .connect(
            Direction::Input,
            Some(node_id),
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut [
                Pod::from_bytes(&format).expect("format pod"),
                Pod::from_bytes(&meta).expect("meta pod"),
            ],
        )
        .expect("connect to the portal's stream");
    while stop.try_recv().is_err() {
        mainloop
            .loop_()
            .iterate(Timeout::Finite(Duration::from_millis(10)));
    }
}

#[tokio::test]
#[ignore = "needs PipeWire and a still compositor with cursor capture"]
async fn a_metadata_stream_carries_the_pointer() {
    let transform = output_transform();
    let late = std::env::var_os("CURSOR_LATE_POINTER").is_some();
    let external = std::env::var_os("CURSOR_EXTERNAL").is_some();
    let early = (!late && !external).then(Pointer::create);

    let connection = WaylandConnection::connect().expect("compositor");
    let capable = connection.available_protocols().cursor_capture;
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
    // The pointer's moves span the output, whatever its scale.
    let upright = transform.output_extent(output.width, output.height);
    if let Some(pointer) = &early {
        pointer.move_to(20, 20, upright);
    }
    let node_id = manager
        .create_stream(StreamConfig {
            source_id: output.id,
            width: output.width,
            height: output.height,
            framerate: 60,
            cursor_metadata: true,
        })
        .await
        .expect("portal stream")
        .node_id;
    let (seen_tx, seen) = mpsc::channel();
    let (consumer_stop_tx, consumer_stop) = mpsc::channel();
    let consumer = thread::spawn(move || consume(node_id, seen_tx, &consumer_stop));
    thread::sleep(Duration::from_millis(500));
    capture_tx
        .send(CaptureCommand::StartCapture {
            output_global_name: output.id,
            node_id,
            width: output.width,
            height: output.height,
            cursor_mode: CursorMode::Metadata,
        })
        .expect("start capture");
    thread::sleep(Duration::from_millis(500));
    let pointer = (!external).then(|| early.unwrap_or_else(Pointer::create));
    thread::sleep(Duration::from_millis(200));

    if let Some(pointer) = &pointer {
        for (x, y) in [(100, 100), (400, 300), (640, 360)] {
            pointer.move_to(x, y, upright);
            thread::sleep(Duration::from_millis(300));
        }
    } else {
        println!("READY {}x{}", output.width, output.height);
        thread::sleep(Duration::from_secs(10));
    }

    if late && let Some(pointer) = &pointer {
        pointer.remove();
        thread::sleep(Duration::from_millis(500));
    }
    let moves = [(100, 100), (400, 300), (640, 360)].map(|to| in_buffer(to, transform, upright));
    stop.store(true, Ordering::SeqCst);
    event_loop.join().expect("event loop");
    let _ = consumer_stop_tx.send(());
    consumer.join().expect("consumer thread");

    let buffers: Vec<Seen> = seen.try_iter().collect();
    if capable {
        // A VM's tablet rounds to its own coordinates.
        check(&buffers, moves, late, if external { 2 } else { 0 });
    } else {
        println!("no cursor capture here: {} buffers", buffers.len());
        assert!(
            buffers.iter().all(|b| b.id == 0 && b.image.is_none()),
            "a pointer from a compositor that can't capture one"
        );
    }
}

/// The stream followed every move, sent the image and updated a still picture.
fn check(buffers: &[Seen], moves: [(i32, i32); 3], late: bool, tolerance: i32) {
    let near = |at: &(i32, i32), to: (i32, i32)| {
        (at.0 - to.0).abs() <= tolerance && (at.1 - to.1).abs() <= tolerance
    };
    for buffer in buffers {
        println!("{buffer:?}");
    }
    let positions: Vec<(i32, i32)> = buffers
        .iter()
        .filter(|b| b.id != 0)
        .map(|b| b.position)
        .collect();
    for expected in moves {
        assert!(
            positions.iter().any(|at| near(at, expected)),
            "no update at {expected:?}"
        );
    }
    assert!(
        positions.last().is_some_and(|at| near(at, moves[2])),
        "the last update is the last move: {:?}",
        positions.last()
    );
    if late {
        assert_eq!(
            buffers.last().map(|b| b.id),
            Some(0),
            "a removed pointer is reported as none"
        );
    }
    let sent: Vec<_> = buffers
        .iter()
        .filter_map(|b| b.image.map(|image| (b.run, image)))
        .collect();
    let images: Vec<(u32, u32, usize, u64)> = sent.iter().map(|&(_, image)| image).collect();
    assert!(!images.is_empty(), "no pointer image");
    assert!(
        images
            .iter()
            .all(|&(w, h, set, _)| w > 0 && h > 0 && set > 0),
        "an empty image"
    );
    // Sent only when it changes. A real desktop changes the pointer over panels.
    assert!(
        sent.windows(2)
            .all(|pair| pair[0].0 != pair[1].0 || pair[0].1.3 != pair[1].1.3),
        "an unchanged image is resent: {sent:?}"
    );
    let (width, height, _, _) = images[0];
    assert!(
        buffers.iter().filter(|b| b.id != 0).all(|b| {
            (0..=i32::try_from(width).expect("width")).contains(&b.hotspot.0)
                && (0..=i32::try_from(height).expect("height")).contains(&b.hotspot.1)
        }),
        "a hotspot outside the image"
    );
    if std::env::var_os("CURSOR_STILL").is_some() {
        assert!(
            buffers.iter().any(|b| b.cursor_only),
            "a still picture needs cursor-only updates"
        );
    }
    println!(
        "{} buffers, {} cursor-only, {} images",
        buffers.len(),
        buffers.iter().filter(|b| b.cursor_only).count(),
        images.len()
    );
}

/// A started `Metadata` stream of one output and what its consumer sees.
struct Stream {
    seen: mpsc::Receiver<Seen>,
    stop: mpsc::Sender<()>,
    consumer: thread::JoinHandle<()>,
}

impl Stream {
    fn finish(self) -> Vec<Seen> {
        let _ = self.stop.send(());
        self.consumer.join().expect("consumer thread");
        self.seen.try_iter().collect()
    }
}

#[tokio::test]
#[ignore = "needs PipeWire and a still compositor with cursor capture and two outputs"]
async fn each_output_stream_sees_the_pointer_only_on_its_output() {
    let pointer = Pointer::create();
    let connection = WaylandConnection::connect().expect("compositor");
    let manager = Arc::new(PipeWireManager::start().expect("PipeWire manager"));
    let (stop, shared, capture_tx, event_loop) =
        connection.spawn_event_loop_with_frame_channel(Arc::clone(&manager), None);
    let mut outputs = shared.lock().expect("state").sources.clone();
    outputs.sort_by_key(|output| output.x);
    let [left, right] = outputs.as_slice() else {
        panic!("needs two outputs, not {}", outputs.len());
    };
    // Both outputs side by side, which the pointer's absolute moves span.
    let layout = (left.width + right.width, left.height.max(right.height));
    pointer.move_to(20, 20, layout);

    let mut streams = Vec::new();
    for output in [left, right] {
        let node_id = manager
            .create_stream(StreamConfig {
                source_id: output.id,
                width: output.width,
                height: output.height,
                framerate: 60,
                cursor_metadata: true,
            })
            .await
            .expect("portal stream")
            .node_id;
        let (seen_tx, seen) = mpsc::channel();
        let (stop_tx, consumer_stop) = mpsc::channel();
        let consumer = thread::spawn(move || consume(node_id, seen_tx, &consumer_stop));
        thread::sleep(Duration::from_millis(500));
        capture_tx
            .send(CaptureCommand::StartCapture {
                output_global_name: output.id,
                node_id,
                width: output.width,
                height: output.height,
                cursor_mode: CursorMode::Metadata,
            })
            .expect("start capture");
        streams.push(Stream {
            seen,
            stop: stop_tx,
            consumer,
        });
    }
    thread::sleep(Duration::from_millis(500));

    for to in [(100, 100), (left.width + 200, 150), (300, 300)] {
        pointer.move_to(to.0, to.1, layout);
        thread::sleep(Duration::from_millis(300));
    }
    stop.store(true, Ordering::SeqCst);
    event_loop.join().expect("event loop");

    // Where each stream saw the pointer, `None` while it was on the other one,
    // with repeats of the same place dropped.
    let visits: Vec<Vec<Option<(i32, i32)>>> = streams
        .into_iter()
        .map(|stream| {
            let mut places: Vec<Option<(i32, i32)>> = stream
                .finish()
                .iter()
                .map(|buffer| (buffer.id != 0).then_some(buffer.position))
                .collect();
            places.dedup();
            places
        })
        .collect();
    println!("left {:?}\nright {:?}", visits[0], visits[1]);
    assert!(
        visits[0].ends_with(&[Some((100, 100)), None, Some((300, 300))]),
        "left stream: {:?}",
        visits[0]
    );
    assert!(
        visits[1].ends_with(&[Some((200, 150)), None]),
        "right stream: {:?}",
        visits[1]
    );
}
