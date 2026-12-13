#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "live integration test"
)]

use std::{
    sync::{Arc, atomic::Ordering, mpsc},
    time::{Duration, Instant},
};

use xdg_desktop_portal_generic::{
    CursorMode, TransientOutputConfig,
    pipewire::PipeWireManager,
    wayland::{CaptureCommand, WaylandConnection},
};

#[test]
#[ignore = "requires a live compositor advertising ext-transient-output-v1 (e.g. wlroots!5490)"]
fn stage1_live_transient_output_library_lifecycle() {
    let conn = WaylandConnection::connect().expect("WaylandConnection::connect failed");
    let protos = conn.available_protocols().clone();
    println!(
        "Protocols: ext_transient_output={} ext_capture={} wlr_screencopy={}",
        protos.ext_transient_output, protos.ext_image_copy_capture, protos.wlr_screencopy
    );
    assert!(
        protos.ext_transient_output,
        "compositor must advertise ext_transient_output_manager_v1"
    );

    let pw = Arc::new(PipeWireManager::detached());
    let (frame_tx, frame_rx) = mpsc::channel();
    let (stop, shared, capture_tx, handle) =
        conn.spawn_event_loop_with_frame_channel(pw, Some(frame_tx));

    let initial_sources = shared.lock().unwrap().sources.len();
    println!("Initial sources in SharedWaylandState: {initial_sources}");

    // 1. Create a 1600x900 @ 1.5x (scale120=180) transient output
    let cfg = TransientOutputConfig {
        app_id: Some("io.lamco.rdp-server".to_string()),
        sink_tag: Some("rdp-monitor-0".to_string()),
        description: Some("RDP Monitor 0".to_string()),
        buffer_size: Some((1600, 900)),
        scale120: Some(180),
    };
    let (tx, rx) = mpsc::channel();
    capture_tx
        .send(CaptureCommand::CreateTransientOutput {
            config: cfg,
            reply: tx,
        })
        .unwrap();
    let global_name = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("timed out waiting for CreateTransientOutput")
        .expect("CreateTransientOutput failed");
    println!("Created transient output global_name={global_name}");

    // Check if global_name is ALREADY in SharedWaylandState right after CreateTransientOutput returns!
    let immediate_meta = shared
        .lock()
        .unwrap()
        .sources
        .iter()
        .find(|s| s.id == global_name)
        .cloned();
    println!("RACE CHECK immediate_meta={immediate_meta:?}");
    let imm = immediate_meta.clone().expect(
        "CreateTransientOutput must wait until wl_output metadata is ready in SharedWaylandState",
    );
    assert_eq!(imm.width, 1600);
    assert_eq!(imm.height, 900);
    assert_eq!(imm.x, 1280);

    // Wait up to 3s for wl_output metadata to populate
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut found_meta = immediate_meta;
    while found_meta
        .as_ref()
        .is_none_or(|m| m.width == 0 || m.height == 0)
        && Instant::now() < deadline
    {
        found_meta = shared
            .lock()
            .unwrap()
            .sources
            .iter()
            .find(|s| s.id == global_name)
            .cloned();
        std::thread::sleep(Duration::from_millis(20));
    }
    let meta = found_meta
        .expect("transient wl_output never appeared with positive size in SharedWaylandState");
    println!(
        "wl_output metadata: id={} name={:?} desc={:?} size={}x{} scale={} pos=({},{})",
        meta.id, meta.name, meta.description, meta.width, meta.height, meta.scale, meta.x, meta.y
    );

    // 2. Start capture on the transient output and verify real frames arrive
    capture_tx
        .send(CaptureCommand::StartCapture {
            output_global_name: global_name,
            node_id: 9001,
            width: 1600,
            height: 900,
            cursor_mode: CursorMode::Hidden,
        })
        .unwrap();

    let first_frame = frame_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("timed out waiting for first captured frame on transient output");
    println!(
        "Frame 1: node={} {}x{} len={} first_pixel={:02x?} claim={:?}",
        first_frame.node_id,
        first_frame.width,
        first_frame.height,
        first_frame.data.len(),
        &first_frame.data[..4.min(first_frame.data.len())],
        first_frame.claim
    );
    assert_eq!(first_frame.width, 1600);
    assert_eq!(first_frame.height, 900);
    assert!(
        first_frame.data.iter().any(|&b| b != 0),
        "captured frame should have non-zero backdrop pixels"
    );

    // 3. Reconfigure transient output to 1920x1080 @ 2.0x (scale120=240)
    let new_cfg = TransientOutputConfig {
        app_id: None,
        sink_tag: None,
        description: Some("RDP Monitor 0 Resized".to_string()),
        buffer_size: Some((1920, 1080)),
        scale120: Some(240),
    };
    let (rtx, rrx) = mpsc::channel();
    capture_tx
        .send(CaptureCommand::ReconfigureTransientOutput {
            global_name,
            config: new_cfg,
            reply: rtx,
        })
        .unwrap();
    rrx.recv_timeout(Duration::from_secs(5))
        .expect("timed out waiting for ReconfigureTransientOutput")
        .expect("ReconfigureTransientOutput failed");
    println!("Reconfigured transient output {global_name} to 1920x1080 @ 2.0x");

    let resize_deadline = Instant::now() + Duration::from_secs(5);
    let mut resized_frame = None;
    while Instant::now() < resize_deadline {
        if let Ok(f) = frame_rx.recv_timeout(Duration::from_millis(200)) {
            println!("Post-resize frame: {}x{}", f.width, f.height);
            if f.width == 1920 && f.height == 1080 {
                resized_frame = Some(f);
                break;
            }
        }
    }
    let rf =
        resized_frame.expect("never received 1920x1080 frame after ReconfigureTransientOutput");
    assert_eq!(rf.width, 1920);
    assert_eq!(rf.height, 1080);

    // Inspect updated wl_output metadata after reconfigure
    let after_meta = shared
        .lock()
        .unwrap()
        .sources
        .iter()
        .find(|s| s.id == global_name)
        .cloned();
    println!("Post-resize wl_output metadata: {after_meta:?}");

    // 4. Stop capture and destroy transient output
    capture_tx
        .send(CaptureCommand::StopCapture { node_id: 9001 })
        .unwrap();
    capture_tx
        .send(CaptureCommand::DestroyTransientOutput { global_name })
        .unwrap();

    let destroy_deadline = Instant::now() + Duration::from_secs(3);
    let mut removed = false;
    while Instant::now() < destroy_deadline {
        if !shared
            .lock()
            .unwrap()
            .sources
            .iter()
            .any(|s| s.id == global_name)
        {
            removed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    println!("Transient output removed from SharedWaylandState after Destroy: {removed}");
    assert!(
        removed,
        "wl_output global should be removed after DestroyTransientOutput"
    );

    stop.store(true, Ordering::SeqCst);
    let _ = handle.join();
}
