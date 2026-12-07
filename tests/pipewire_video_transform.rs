//! The PipeWire stream's buffers carry each frame's transform as
//! `SPA_META_VideoTransform`, read back by a consumer on the same daemon.
//!
//! Needs a running PipeWire daemon, so it's ignored by default:
//! `cargo test --test pipewire_video_transform -- --ignored`.
#![expect(
    clippy::expect_used,
    reason = "integration tests run as a separate crate where the library's cfg(test) allowance does not apply; expect is acceptable in test setup"
)]

use std::{
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use lamco_frame_orientation::FrameTransform;
use libspa::{
    buffer::meta::MetaVideoTransform,
    pod::{self, Pod, Value, serialize::PodSerializer},
    utils::{Direction, Id},
};
use pipewire::{
    loop_::Timeout,
    properties::properties,
    stream::{StreamBox, StreamFlags},
};
use xdg_desktop_portal_generic::pipewire::{PipeWireManager, StreamConfig};

const WIDTH: u32 = 64;
const HEIGHT: u32 = 32;
const XRGB8888: u32 = 1;

/// An EnumFormat for raw BGRx video of any size and rate.
fn bgrx_format() -> Vec<u8> {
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

/// A meta param asking for each buffer's `SPA_META_VideoTransform`.
fn video_transform_meta() -> Vec<u8> {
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
                    value: Value::Id(Id(libspa::sys::SPA_META_VideoTransform)),
                },
                pod::Property {
                    key: libspa::sys::SPA_PARAM_META_size,
                    flags: pod::PropertyFlags::empty(),
                    value: Value::Int(4),
                },
            ],
        }),
    )
    .expect("meta pod");
    bytes
}

/// Connects to `node_id` and sends the transform of every buffer it gets,
/// until `stop` says so.
fn consume(node_id: u32, transforms: mpsc::Sender<u32>, stop: &mpsc::Receiver<()>) {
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
        .add_local_listener_with_user_data(transforms)
        .process(|stream, transforms| {
            let Some(buffer) = stream.dequeue_buffer() else {
                return;
            };
            if let Some(meta) = buffer.find_meta::<MetaVideoTransform>() {
                let _ = transforms.send(meta.as_raw().transform);
            }
        })
        .register()
        .expect("listener");
    let format = bgrx_format();
    // PipeWire gives a buffer only the metas both ends offer, so the consumer
    // asks for this one, as OBS does.
    let meta = video_transform_meta();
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
#[ignore = "needs a running PipeWire daemon"]
async fn each_buffer_carries_the_transform_its_frame_declares() {
    let manager = PipeWireManager::start().expect("PipeWire manager");
    let ids = manager
        .create_stream(StreamConfig {
            source_id: 1,
            width: WIDTH,
            height: HEIGHT,
            framerate: 30,
        })
        .await
        .expect("portal stream");
    let node_id = ids.node_id;

    let (transforms_tx, transforms) = mpsc::channel();
    let (stop_tx, stop) = mpsc::channel();
    let consumer = thread::spawn(move || consume(node_id, transforms_tx, &stop));

    let pixels = vec![0_u8; (WIDTH * HEIGHT * 4) as usize];
    for sent in [
        FrameTransform::Turned90,
        FrameTransform::MirroredTurned270,
        FrameTransform::VerticalFlip,
        FrameTransform::Upright,
    ] {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut received = None;
        while received != Some(sent.wl_code()) && Instant::now() < deadline {
            manager.queue_buffer(
                node_id,
                pixels.clone(),
                WIDTH,
                HEIGHT,
                WIDTH * 4,
                XRGB8888,
                sent,
            );
            received = transforms.recv_timeout(Duration::from_millis(50)).ok();
        }
        assert_eq!(received, Some(sent.wl_code()), "{sent:?}");
    }

    let _ = stop_tx.send(());
    consumer.join().expect("consumer thread");
}
