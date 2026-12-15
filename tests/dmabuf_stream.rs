//! A stream's consumer that takes DMA-BUFs gets them, written by the compositor,
//! and its picture is the screen's.
//!
//! The test is ignored by default: It needs a running PipeWire daemon, and
//! `WAYLAND_DISPLAY` naming a wlroots compositor with one output whose content
//! keeps changing, which draws on a GPU render node (a headless compositor on a
//! device: `WLR_RENDER_DRM_DEVICE=/dev/dri/renderD129`):
//! `cargo test --test dmabuf_stream -- --ignored --nocapture`.
#![expect(
    clippy::expect_used,
    reason = "integration tests run as a separate crate where the library's cfg(test) allowance does not apply; expect is acceptable in test setup"
)]

use std::{
    sync::{Arc, atomic::Ordering, mpsc},
    thread,
    time::Duration,
};

use libspa::{
    param::video::VideoFormat,
    pod::{self, Pod, Value, serialize::PodSerializer},
    utils::{Choice, ChoiceEnum, ChoiceFlags, Direction, Id},
};
use pipewire::{
    loop_::Timeout,
    properties::properties,
    stream::{StreamBox, StreamFlags},
};
use xdg_desktop_portal_generic::{
    CursorMode,
    health::{PortalHealthEvent, health_channel},
    pipewire::{PipeWireManager, StreamConfig},
    wayland::{CaptureCommand, WaylandConnection},
};

/// `DRM_FORMAT_MOD_LINEAR`, which a consumer can read with the CPU.
const LINEAR: i64 = 0;

/// `DMA_BUF_IOCTL_SYNC`, `_IOW('b', 0, struct dma_buf_sync)`.
const DMA_BUF_IOCTL_SYNC: libc::c_ulong = 0x4008_6200;
const DMA_BUF_SYNC_READ: u64 = 1;
const DMA_BUF_SYNC_START: u64 = 0;
const DMA_BUF_SYNC_END: u64 = 4;

fn property(key: u32, flags: pod::PropertyFlags, value: Value) -> pod::Property {
    pod::Property { key, flags, value }
}

/// An EnumFormat for BGRx video as a DMA-BUF of the linear modifier.
fn linear_format() -> Vec<u8> {
    let mut bytes = Vec::new();
    PodSerializer::serialize(
        std::io::Cursor::new(&mut bytes),
        &Value::Object(pod::Object {
            type_: libspa::sys::SPA_TYPE_OBJECT_Format,
            id: libspa::sys::SPA_PARAM_EnumFormat,
            properties: vec![
                property(
                    libspa::sys::SPA_FORMAT_mediaType,
                    pod::PropertyFlags::empty(),
                    Value::Id(Id(libspa::sys::SPA_MEDIA_TYPE_video)),
                ),
                property(
                    libspa::sys::SPA_FORMAT_mediaSubtype,
                    pod::PropertyFlags::empty(),
                    Value::Id(Id(libspa::sys::SPA_MEDIA_SUBTYPE_raw)),
                ),
                property(
                    libspa::sys::SPA_FORMAT_VIDEO_format,
                    pod::PropertyFlags::empty(),
                    Value::Id(Id(VideoFormat::BGRx.as_raw())),
                ),
                property(
                    libspa::sys::SPA_FORMAT_VIDEO_modifier,
                    pod::PropertyFlags::MANDATORY,
                    Value::Long(LINEAR),
                ),
            ],
        }),
    )
    .expect("format pod");
    bytes
}

/// A buffer param that takes DMA-BUFs.
fn dmabuf_buffers() -> Vec<u8> {
    let mut bytes = Vec::new();
    PodSerializer::serialize(
        std::io::Cursor::new(&mut bytes),
        &Value::Object(pod::Object {
            type_: libspa::sys::SPA_TYPE_OBJECT_ParamBuffers,
            id: libspa::sys::SPA_PARAM_Buffers,
            properties: vec![property(
                libspa::sys::SPA_PARAM_BUFFERS_dataType,
                pod::PropertyFlags::empty(),
                Value::Choice(pod::ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Flags {
                        default: 1 << libspa::sys::SPA_DATA_DmaBuf,
                        flags: vec![],
                    },
                ))),
            )],
        }),
    )
    .expect("buffers pod");
    bytes
}

/// What a consumer saw in one buffer.
#[derive(Debug, Clone, Copy)]
struct Seen {
    /// The data block's `SPA_DATA_*` type.
    kind: u32,
    /// The first byte of the picture, which is read from the dma-buf.
    first: u8,
}

/// The first byte of the dma-buf behind descriptor `fd`, read as the kernel
/// wants a CPU read of one done: Mapped, with the access bracketed.
#[expect(unsafe_code, reason = "mapping a dma-buf to read it")]
fn first_byte(fd: i32, size: usize) -> Option<u8> {
    let sync = |flags: u64| {
        // SAFETY: `DMA_BUF_IOCTL_SYNC` takes a pointer to one `u64`.
        unsafe { libc::ioctl(fd, DMA_BUF_IOCTL_SYNC, &flags) }
    };
    // SAFETY: A read-only shared mapping of a descriptor the stream owns, which
    // is unmapped below.
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    if map == libc::MAP_FAILED {
        return None;
    }
    sync(DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ);
    // SAFETY: The mapping is `size` bytes, and `size` isn't zero.
    let first = unsafe { *map.cast::<u8>() };
    sync(DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
    // SAFETY: Mapped above with this size.
    unsafe { libc::munmap(map, size) };
    Some(first)
}

/// Connects to `node_id` for linear DMA-BUFs and sends what each buffer is,
/// until the channel closes.
fn consume(node_id: u32, seen: mpsc::Sender<Seen>, stop: &mpsc::Receiver<()>) {
    let mainloop = pipewire::main_loop::MainLoopBox::new(None).expect("main loop");
    let context = pipewire::context::ContextBox::new(mainloop.loop_(), None).expect("context");
    let core = context.connect(None).expect("a running PipeWire daemon");
    let stream = StreamBox::new(
        &core,
        "dmabuf-test",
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
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            if data.chunk().size() == 0 {
                return;
            }
            let raw = data.as_raw();
            let (kind, fd, size) = (raw.type_, raw.fd, raw.maxsize as usize);
            if kind != libspa::sys::SPA_DATA_DmaBuf {
                let _ = seen.send(Seen { kind, first: 0 });
                return;
            }
            if let Ok(fd) = i32::try_from(fd)
                && let Some(first) = first_byte(fd, size)
            {
                let _ = seen.send(Seen { kind, first });
            }
        })
        .register()
        .expect("listener");
    let (format, buffers) = (linear_format(), dmabuf_buffers());
    stream
        .connect(
            Direction::Input,
            Some(node_id),
            StreamFlags::AUTOCONNECT,
            &mut [
                Pod::from_bytes(&format).expect("format pod"),
                Pod::from_bytes(&buffers).expect("buffers pod"),
            ],
        )
        .expect("connect to the portal's stream");
    while stop.try_recv() != Err(mpsc::TryRecvError::Disconnected) {
        mainloop
            .loop_()
            .iterate(Timeout::Finite(Duration::from_millis(10)));
    }
}

/// The compositor writes DMA-BUFs for a consumer that takes them: They arrive
/// as DMA-BUFs, in place, and show the screen.
#[tokio::test]
#[ignore = "needs PipeWire and a wlroots compositor on a GPU render node, with a changing screen"]
async fn live_compositor_writes_into_a_consumers_dmabufs() {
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
    // The compositor says what DMA-BUFs it takes with its first constraints,
    // and the stream offers them once it knows.
    thread::sleep(Duration::from_millis(500));
    captured();
    let (seen_tx, seen) = mpsc::channel();
    let (stop_consumer, stopped) = mpsc::channel::<()>();
    let consumer = thread::spawn(move || consume(node_id, seen_tx, &stopped));

    let first = seen
        .recv_timeout(Duration::from_secs(5))
        .expect("a picture");
    assert_eq!(
        first.kind,
        libspa::sys::SPA_DATA_DmaBuf,
        "the consumer took DMA-BUFs"
    );
    // The compositor's background: The same gray in every channel.
    assert!(first.first > 0, "an empty picture");
    thread::sleep(Duration::from_secs(1));
    let (all, in_place) = captured();
    println!("{all} frames captured, {in_place} in place");
    assert!(
        all >= 1 && in_place + 1 >= all,
        "{in_place} of {all} in place"
    );
    assert!(
        seen.try_iter()
            .all(|got| got.kind == libspa::sys::SPA_DATA_DmaBuf && got.first == first.first),
        "a picture unlike the screen, or one that isn't a DMA-BUF"
    );

    drop(stop_consumer);
    consumer.join().expect("consumer thread");
    stop.store(true, Ordering::SeqCst);
    event_loop.join().expect("event loop");
}
