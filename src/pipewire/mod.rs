//! PipeWire thread manager for screen capture streams.
//!
//! PipeWire requires its own main loop running on a dedicated OS thread.
//! This module provides [`PipeWireManager`] which spawns that thread and
//! communicates with it via [`pipewire::channel`] integrated into the PipeWire
//! main loop.
//!
//! # Architecture
//!
//! ```text
//! ┌─────────────────────────┐     pipewire::channel::Sender   ┌──────────────────────┐
//! │  Tokio async world      │ ──────────────────────────────> │  PipeWire OS thread  │
//! │  (D-Bus handlers,       │                                 │  - MainLoop          │
//! │   capture backends)     │ <────────────────────────────── │  - Context           │
//! │                         │     oneshot reply channels       │  - Core              │
//! └─────────────────────────┘                                 │  - Streams HashMap   │
//!                                                             └──────────────────────┘
//! ```

mod buffers;
mod damage;
mod dmabuf;
mod links;
mod signals;
pub mod stream;

use std::{
    collections::HashMap,
    os::unix::{io::OwnedFd, net::UnixStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use lamco_frame_orientation::{FrameTransform, OrientationClaim};
use pipewire::loop_::Timeout;
pub use stream::StreamConfig;
use tokio::sync::oneshot;

use self::{
    buffers::BufferLayout,
    signals::{StreamSignals, Waker},
};
pub(crate) use self::{
    buffers::{Lend, Mapping, Memory},
    damage::Damage,
    dmabuf::DmabufOffer,
};
use crate::{
    error::PortalError,
    wayland::{cursor::FrameCursor, screencopy::RawFrame},
};

/// Identifiers returned to the caller when a PipeWire stream is created.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct StreamIds {
    /// PipeWire node ID (still required by ScreenCast consumers at v6).
    pub node_id: u32,
    /// PipeWire `object.serial` of the stream node, when available.
    ///
    /// Emitted as the ScreenCast v6 `pipewire-serial` stream property.
    pub serial: Option<u64>,
}

/// Commands sent from async world to the PipeWire thread.
#[non_exhaustive]
pub enum PipeWireCommand {
    /// Create a new video source stream.
    CreateStream {
        /// Configuration for the stream.
        config: StreamConfig,
        /// Reply channel for the created stream's identifiers.
        reply: oneshot::Sender<Result<StreamIds, PortalError>>,
    },
    /// Destroy a stream by its node ID.
    DestroyStream {
        /// PipeWire node ID of the stream to destroy.
        node_id: u32,
        /// Reply channel.
        reply: oneshot::Sender<Result<(), PortalError>>,
    },
    /// Queue a frame into its stream, [`RawFrame::node_id`].
    QueueFrame(Box<RawFrame>),
    /// Queue a stream buffer that capture filled.
    QueueLent {
        /// The buffer's id in the stream.
        id: u64,
        /// What's in it; its data is empty.
        frame: Box<RawFrame>,
    },
    /// Forget a stream's newest frame.
    DiscardFrame {
        /// PipeWire node ID of the stream.
        node_id: u32,
    },
    /// Get a restricted PipeWire connection fd for a client.
    OpenRemote {
        /// Reply channel returning an OwnedFd.
        reply: oneshot::Sender<Result<OwnedFd, PortalError>>,
    },
    /// Shut down the PipeWire thread.
    Shutdown,
}

// Manual Debug impl since oneshot::Sender doesn't implement Debug
impl std::fmt::Debug for PipeWireCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CreateStream { config, .. } => f
                .debug_struct("CreateStream")
                .field("config", config)
                .finish(),
            Self::DestroyStream { node_id, .. } => f
                .debug_struct("DestroyStream")
                .field("node_id", node_id)
                .finish(),
            Self::QueueFrame(frame) => f
                .debug_struct("QueueFrame")
                .field("node_id", &frame.node_id)
                .field("width", &frame.width)
                .field("height", &frame.height)
                .field("stride", &frame.stride)
                .field("format", &frame.format_raw)
                .finish(),
            Self::QueueLent { id, frame } => f
                .debug_struct("QueueLent")
                .field("node_id", &frame.node_id)
                .field("id", id)
                .finish(),
            Self::DiscardFrame { node_id } => f
                .debug_struct("DiscardFrame")
                .field("node_id", node_id)
                .finish(),
            Self::OpenRemote { .. } => f.debug_struct("OpenRemote").finish(),
            Self::Shutdown => write!(f, "Shutdown"),
        }
    }
}

/// What each stream has negotiated, by node ID, shared with the PipeWire
/// thread.
type Signals = Arc<Mutex<HashMap<u32, Arc<StreamSignals>>>>;

/// Manages the PipeWire thread and provides an async command interface.
///
/// The manager spawns a dedicated OS thread running the PipeWire main loop.
/// All PipeWire operations are dispatched as commands to that thread via
/// `pipewire::channel`, which integrates directly with the PipeWire loop's
/// event system for zero-latency wakeups.
pub struct PipeWireManager {
    /// Command sender to the PipeWire thread.
    command_tx: mpsc::Sender<PipeWireCommand>,
    /// Whether the manager is running.
    running: Arc<AtomicBool>,
    /// Thread join handle.
    thread_handle: Option<thread::JoinHandle<()>>,
    /// The thread that follows the streams' links.
    link_thread: Option<thread::JoinHandle<()>>,
    /// Each stream's negotiation, as capture needs it.
    signals: Signals,
    /// Wakes capture when a stream starts or stops.
    waker: Arc<Waker>,
    /// Set for a manager made by [`PipeWireManager::detached`]: the next stream id it hands out.
    local_ids: Option<std::sync::atomic::AtomicU32>,
}

/// The first id a detached manager hands out, far above the ids PipeWire gives its objects, so
/// the two are never confused in a log.
const LOCAL_ID_BASE: u32 = 0x4000_0000;

impl PipeWireManager {
    /// Start the PipeWire manager on a dedicated thread.
    ///
    /// Initializes PipeWire, creates the main loop, context, and core,
    /// then enters the event loop. Commands are processed via a
    /// `pipewire::channel` receiver attached to the main loop.
    pub fn start() -> Result<Self, PortalError> {
        let (command_tx, command_rx) = mpsc::channel::<PipeWireCommand>();
        let running = Arc::new(AtomicBool::new(true));
        let running_clone = Arc::clone(&running);
        let signals = Signals::default();
        let signals_clone = Arc::clone(&signals);
        let waker = Arc::new(Waker::default());
        let waker_clone = Arc::clone(&waker);

        let thread_handle = thread::Builder::new()
            .name("pipewire-main".to_string())
            .spawn(move || {
                if let Err(e) =
                    Self::run_thread(&command_rx, &running_clone, &signals_clone, &waker_clone)
                {
                    tracing::error!("PipeWire thread exited with error: {}", e);
                }
            })
            .map_err(|e| PortalError::PipeWire(format!("Failed to spawn PipeWire thread: {e}")))?;

        // A thread of its own, on its own connection, which ends with `running`.
        // Without it, a consumer that pauses from PipeWire 1.6 on isn't seen.
        let (link_signals, link_running) = (Arc::clone(&signals), Arc::clone(&running));
        let link_thread = thread::Builder::new()
            .name("pipewire-links".to_string())
            .spawn(move || {
                if let Err(e) = links::follow(&link_signals, &link_running) {
                    tracing::warn!(error = %e, "Can't follow the streams' links");
                }
            })
            .map_err(|e| PortalError::PipeWire(format!("Failed to spawn PipeWire thread: {e}")))?;

        tracing::info!("PipeWire manager started");

        Ok(Self {
            command_tx,
            running,
            thread_handle: Some(thread_handle),
            link_thread: Some(link_thread),
            signals,
            waker,
            local_ids: None,
        })
    }

    /// A manager that connects to no PipeWire daemon, for a consumer that takes every frame in
    /// process through the direct frame channel
    /// ([`crate::wayland::WaylandConnection::spawn_event_loop_with_frame_channel`]).
    ///
    /// With that channel set, frames never reach PipeWire, so a stream there is a Video/Source
    /// node nothing consumes (and other applications can see), and connecting at all makes the
    /// capture depend on a socket it doesn't use: a confined application whose PipeWire access
    /// isn't granted couldn't capture. `create_stream` hands out local stream ids instead (with
    /// no serial), `destroy_stream` and `queue_frame` do nothing, and `open_remote` fails, since
    /// there's no remote to hand a client.
    #[must_use]
    pub fn detached() -> Self {
        let (command_tx, _) = mpsc::channel::<PipeWireCommand>();
        tracing::info!("PipeWire manager detached: frames go through the direct channel only");
        Self {
            command_tx,
            running: Arc::new(AtomicBool::new(false)),
            thread_handle: None,
            link_thread: None,
            signals: Signals::default(),
            waker: Arc::default(),
            local_ids: Some(std::sync::atomic::AtomicU32::new(LOCAL_ID_BASE)),
        }
    }

    /// The shortest time between frames that stream `node_id`'s consumer
    /// negotiated, or the offered rate's before one has. `None` for a stream
    /// this manager doesn't have, as with a detached one.
    pub fn frame_interval(&self, node_id: u32) -> Option<Duration> {
        let nanos = self
            .signals
            .lock()
            .ok()?
            .get(&node_id)?
            .frame_interval
            .load(Ordering::Relaxed);
        (nanos > 0).then(|| Duration::from_nanos(nanos))
    }

    /// Whether a consumer is taking stream `node_id`'s frames. `None` for a
    /// stream this manager doesn't have, as with a detached one.
    pub fn is_streaming(&self, node_id: u32) -> Option<bool> {
        Some(self.signals.lock().ok()?.get(&node_id)?.is_streaming())
    }

    /// Whether stream `node_id` has had a consumer and none takes its frames
    /// now, as its links tell it. `None` for a stream this manager doesn't
    /// have.
    pub fn is_untaken(&self, node_id: u32) -> Option<bool> {
        Some(self.signals.lock().ok()?.get(&node_id)?.is_untaken())
    }

    /// Write a byte to `to` whenever a stream starts or stops being taken.
    pub(crate) fn wake_on_stream_changes(&self, to: UnixStream) {
        self.waker.set(to);
    }

    /// Forget stream `node_id`'s newest frame, for a capture that stops while
    /// nothing takes its frames: What it sent last would be old when something
    /// does.
    pub(crate) fn discard_frame(&self, node_id: u32) {
        let _ = self
            .command_tx
            .send(PipeWireCommand::DiscardFrame { node_id });
    }

    /// A buffer of stream `node_id` for capture to fill with a frame of
    /// `width` by `height` pixels in `wl_shm` format `format_raw`, its rows
    /// `stride` bytes long.
    pub(crate) fn lend(
        &self,
        node_id: u32,
        width: u32,
        height: u32,
        stride: u32,
        format_raw: u32,
    ) -> Lend {
        let Some(signals) = self
            .signals
            .lock()
            .ok()
            .and_then(|s| s.get(&node_id).cloned())
        else {
            return Lend::Copy;
        };
        // A buffer queued while the stream isn't running may never arrive.
        if !signals.is_streaming() {
            return Lend::Copy;
        }
        let layout = BufferLayout {
            width,
            height,
            format: stream::spa_format(format_raw),
        };
        signals.pool().lend(layout, stride)
    }

    /// Queue the lent buffer `id`, filled with `frame`.
    pub(crate) fn queue_lent(&self, id: u64, frame: RawFrame) {
        let _ = self.command_tx.send(PipeWireCommand::QueueLent {
            id,
            frame: Box::new(frame),
        });
    }

    /// Say what the compositor takes as DMA-BUFs for stream `node_id`'s
    /// pictures, or `None` for nothing: The stream offers them to its consumer
    /// beside shared memory.
    pub(crate) fn offer_dmabuf(&self, node_id: u32, offer: Option<DmabufOffer>) {
        if let Some(signals) = self
            .signals
            .lock()
            .ok()
            .and_then(|s| s.get(&node_id).cloned())
        {
            signals.set_dmabuf_offer(offer);
        }
    }

    /// Wait until stream `node_id` offers its consumer what DMA-BUFs the
    /// compositor takes, for at most `timeout`. A consumer that reads the
    /// node's formats before then sees shared memory only. Returns whether it
    /// came to that.
    pub(crate) fn wait_for_dmabuf_offer(&self, node_id: u32, timeout: Duration) -> bool {
        let Some(signals) = self
            .signals
            .lock()
            .ok()
            .and_then(|s| s.get(&node_id).cloned())
        else {
            return false;
        };
        let start = std::time::Instant::now();
        while !signals.dmabuf_settled() {
            if start.elapsed() >= timeout {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    /// Hand back a lent buffer that nothing was captured into.
    pub(crate) fn give_back(&self, node_id: u32, id: u64) {
        if let Some(signals) = self
            .signals
            .lock()
            .ok()
            .and_then(|s| s.get(&node_id).cloned())
        {
            signals.pool().free(id);
        }
    }

    /// Changes each time stream `node_id`'s buffers are replaced.
    pub(crate) fn buffer_generation(&self, node_id: u32) -> Option<u64> {
        let signals = self.signals.lock().ok()?.get(&node_id).cloned()?;
        let generation = signals.pool().generation();
        Some(generation)
    }

    /// Whether this manager was made by [`PipeWireManager::detached`].
    pub fn is_detached(&self) -> bool {
        self.local_ids.is_some()
    }

    /// Run the PipeWire event loop on the dedicated thread.
    ///
    /// Uses a manual iterate loop with `std::sync::mpsc` for commands.
    /// pipewire-rs 0.10 uses lifetime-bound Box types that prevent Clone/move
    /// into closures, so we poll for commands on each loop iteration.
    #[expect(
        clippy::too_many_lines,
        reason = "PipeWire setup is inherently sequential"
    )]
    fn run_thread(
        command_rx: &mpsc::Receiver<PipeWireCommand>,
        running: &Arc<AtomicBool>,
        signals: &Signals,
        waker: &Arc<Waker>,
    ) -> Result<(), PortalError> {
        let mainloop = pipewire::main_loop::MainLoopBox::new(None)
            .map_err(|e| PortalError::PipeWire(format!("Failed to create main loop: {e}")))?;

        let context = pipewire::context::ContextBox::new(mainloop.loop_(), None)
            .map_err(|e| PortalError::PipeWire(format!("Failed to create context: {e}")))?;

        let core = context.connect(None).map_err(|e| {
            PortalError::PipeWire(format!("Failed to connect to PipeWire daemon: {e}"))
        })?;

        tracing::info!("Connected to PipeWire daemon");

        let mut streams: HashMap<u32, stream::PipeWireVideoStream> = HashMap::new();

        // Manual event loop: process PipeWire events + poll commands
        while running.load(Ordering::Relaxed) {
            // Process all pending commands
            while let Ok(command) = command_rx.try_recv() {
                match command {
                    PipeWireCommand::CreateStream { config, reply } => {
                        let result = stream::PipeWireVideoStream::create(&core, &config);
                        match result {
                            Ok(mut pw_stream) => {
                                // node_id() returns SPA_ID_INVALID right after connect()
                                // because node assignment is async. Run main loop iterations
                                // to let PipeWire process the connection and assign a real ID.
                                let mut node_id = pw_stream.node_id();
                                if node_id == u32::MAX {
                                    for attempt in 0..50 {
                                        mainloop
                                            .loop_()
                                            .iterate(Timeout::Finite(Duration::from_millis(10)));
                                        node_id = pw_stream.refresh_node_id();
                                        if node_id != u32::MAX {
                                            tracing::debug!(
                                                node_id,
                                                attempts = attempt + 1,
                                                "Node ID assigned after main loop iterations"
                                            );
                                            break;
                                        }
                                    }
                                    if node_id == u32::MAX {
                                        tracing::error!(
                                            "PipeWire stream node ID still invalid after 500ms"
                                        );
                                        let _ = reply.send(Err(PortalError::PipeWire(
                                            "Stream node ID not assigned (SPA_ID_INVALID)"
                                                .to_string(),
                                        )));
                                        continue;
                                    }
                                }
                                // object.serial is normally present in the
                                // stream's local property dict by the time the
                                // node id is assigned, but on some PipeWire
                                // builds it can land a few iterations later.
                                // Best-effort poll (bounded, never fatal); a
                                // missing serial simply degrades to v5 (no
                                // pipewire-serial emitted), e.g. on libpipewire
                                // older than 0.3.64.
                                let mut serial = pw_stream.object_serial();
                                if serial.is_none() {
                                    for _ in 0..10 {
                                        mainloop
                                            .loop_()
                                            .iterate(Timeout::Finite(Duration::from_millis(10)));
                                        serial = pw_stream.object_serial();
                                        if serial.is_some() {
                                            break;
                                        }
                                    }
                                }
                                tracing::info!(
                                    node_id = node_id,
                                    serial = ?serial,
                                    width = config.width,
                                    height = config.height,
                                    "PipeWire stream created"
                                );
                                let shared = pw_stream.signals();
                                shared.wake(Arc::clone(waker));
                                if let Ok(mut signals) = signals.lock() {
                                    signals.insert(node_id, shared);
                                }
                                streams.insert(node_id, pw_stream);
                                let _ = reply.send(Ok(StreamIds { node_id, serial }));
                            }
                            Err(e) => {
                                tracing::error!("Failed to create PipeWire stream: {}", e);
                                let _ = reply.send(Err(e));
                            }
                        }
                    }

                    PipeWireCommand::DestroyStream { node_id, reply } => {
                        if let Ok(mut signals) = signals.lock() {
                            signals.remove(&node_id);
                        }
                        if let Some(pw_stream) = streams.remove(&node_id) {
                            pw_stream.disconnect();
                            tracing::info!(node_id = node_id, "PipeWire stream destroyed");
                            let _ = reply.send(Ok(()));
                        } else {
                            let _ = reply.send(Err(PortalError::PipeWire(format!(
                                "Stream not found: {node_id}"
                            ))));
                        }
                    }

                    PipeWireCommand::QueueFrame(frame) => {
                        let node_id = frame.node_id;
                        if let Some(pw_stream) = streams.get_mut(&node_id) {
                            if let Err(e) = pw_stream.queue_frame(*frame) {
                                tracing::warn!(node_id, error = %e, "Failed to queue frame");
                            }
                        } else {
                            tracing::trace!(node_id, "QueueFrame for unknown stream");
                        }
                    }

                    PipeWireCommand::QueueLent { id, frame } => {
                        let node_id = frame.node_id;
                        if let Some(pw_stream) = streams.get_mut(&node_id)
                            && let Err(e) = pw_stream.queue_lent(id, &frame)
                        {
                            tracing::warn!(node_id, error = %e, "Failed to queue a captured buffer");
                        }
                    }

                    PipeWireCommand::DiscardFrame { node_id } => {
                        if let Some(pw_stream) = streams.get_mut(&node_id) {
                            pw_stream.discard_newest();
                        }
                    }

                    PipeWireCommand::OpenRemote { reply } => {
                        match Self::create_remote_fd(&context) {
                            Ok(fd) => {
                                let _ = reply.send(Ok(fd));
                            }
                            Err(e) => {
                                let _ = reply.send(Err(e));
                            }
                        }
                    }

                    PipeWireCommand::Shutdown => {
                        tracing::info!("PipeWire thread shutting down");
                        running.store(false, Ordering::Relaxed);
                    }
                }
            }

            // Run one PipeWire main loop iteration (process stream events)
            mainloop
                .loop_()
                .iterate(Timeout::Finite(Duration::from_millis(10)));

            // Buffers for capture, then frames held for a format or a free
            // buffer.
            for (node_id, pw_stream) in &mut streams {
                pw_stream.refill();
                if let Err(e) = pw_stream.flush() {
                    tracing::warn!(node_id, error = %e, "Failed to queue a held frame");
                }
            }
        }

        // Clean up all streams before dropping core/context
        for (node_id, pw_stream) in streams.drain() {
            pw_stream.disconnect();
            tracing::debug!(node_id = node_id, "Cleaned up PipeWire stream on shutdown");
        }

        tracing::info!("PipeWire thread exited cleanly");
        Ok(())
    }

    /// Create a PipeWire remote connection fd for a client.
    ///
    /// This creates a new context connection that the portal client can use
    /// to access the portal's PipeWire stream nodes.
    fn create_remote_fd(
        context: &pipewire::context::ContextBox<'_>,
    ) -> Result<OwnedFd, PortalError> {
        // Create a socket pair — one end for the new PipeWire connection,
        // the other returned to the client.
        let (server_socket, client_socket) = {
            use std::os::unix::net::UnixStream;
            UnixStream::pair()
                .map_err(|e| PortalError::PipeWire(format!("Failed to create socket pair: {e}")))?
        };

        // Convert to OwnedFd via Into<OwnedFd>
        let server_fd: OwnedFd = server_socket.into();
        let client_fd: OwnedFd = client_socket.into();

        // Connect using the server end of the socket pair.
        // The client gets the other end to talk to PipeWire through.
        // We keep _core alive as long as we need the connection, but drop it after
        // the fd is connected — the client side keeps the connection alive.
        let _core = context
            .connect_fd(server_fd, None)
            .map_err(|e| PortalError::PipeWire(format!("Failed to connect fd to PipeWire: {e}")))?;

        Ok(client_fd)
    }

    /// Create a new video source stream.
    ///
    /// Returns the created stream's identifiers (PipeWire node ID and, when
    /// available, its `object.serial`).
    pub async fn create_stream(&self, config: StreamConfig) -> Result<StreamIds, PortalError> {
        if let Some(ids) = &self.local_ids {
            let node_id = ids.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(
                node_id,
                ?config,
                "Detached manager: local stream id, no PipeWire node"
            );
            return Ok(StreamIds {
                node_id,
                serial: None,
            });
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        self.command_tx
            .send(PipeWireCommand::CreateStream {
                config,
                reply: reply_tx,
            })
            .map_err(|_| PortalError::PipeWire("PipeWire thread not running".to_string()))?;

        reply_rx
            .await
            .map_err(|_| PortalError::PipeWire("PipeWire thread dropped reply".to_string()))?
    }

    /// Destroy a stream by node ID.
    pub async fn destroy_stream(&self, node_id: u32) -> Result<(), PortalError> {
        if self.local_ids.is_some() {
            return Ok(());
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        self.command_tx
            .send(PipeWireCommand::DestroyStream {
                node_id,
                reply: reply_tx,
            })
            .map_err(|_| PortalError::PipeWire("PipeWire thread not running".to_string()))?;

        reply_rx
            .await
            .map_err(|_| PortalError::PipeWire("PipeWire thread dropped reply".to_string()))?
    }

    /// Queue a frame into its stream (fire-and-forget).
    ///
    /// The frame's transform is written into the buffer's
    /// `SPA_META_VideoTransform` as xdg-desktop-portal-wlr writes it; a frame
    /// that declares nothing is queued with `FrameTransform::Upright`. Its
    /// presentation time goes into `SPA_META_Header`, its damage into
    /// `SPA_META_VideoDamage` and its pointer into `SPA_META_Cursor`, each when
    /// the consumer takes that meta.
    pub fn queue_frame(&self, frame: RawFrame) {
        let _ = self
            .command_tx
            .send(PipeWireCommand::QueueFrame(Box::new(frame)));
    }

    /// Queue a cursor-only update (fire-and-forget): The pointer moved or
    /// changed while the picture didn't. `width`, `height`, `format` and
    /// `transform` describe the last frame.
    pub fn queue_cursor(
        &self,
        node_id: u32,
        width: u32,
        height: u32,
        format: u32,
        transform: FrameTransform,
        cursor: FrameCursor,
    ) {
        self.queue_frame(RawFrame {
            node_id,
            width,
            height,
            stride: width * 4,
            format_raw: format,
            claim: OrientationClaim::Declared(transform),
            cursor: Some(cursor),
            ..RawFrame::default()
        });
    }

    /// Get a PipeWire remote connection fd for a client.
    pub async fn open_remote(&self) -> Result<OwnedFd, PortalError> {
        if self.local_ids.is_some() {
            return Err(PortalError::PipeWire(
                "This PipeWire manager is detached: frames go through the direct channel and there's no remote"
                    .to_string(),
            ));
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        self.command_tx
            .send(PipeWireCommand::OpenRemote { reply: reply_tx })
            .map_err(|_| PortalError::PipeWire("PipeWire thread not running".to_string()))?;

        reply_rx
            .await
            .map_err(|_| PortalError::PipeWire("PipeWire thread dropped reply".to_string()))?
    }

    /// Check if the PipeWire manager is running.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    /// Shut down the PipeWire manager.
    pub fn shutdown(&self) {
        let _ = self.command_tx.send(PipeWireCommand::Shutdown);
    }
}

impl Drop for PipeWireManager {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(handle) = self.thread_handle.take() {
            let _ = handle.join();
        }
        self.running.store(false, Ordering::Relaxed);
        if let Some(handle) = self.link_thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod detached_tests {
    use super::*;

    #[tokio::test]
    async fn detached_manager_hands_out_local_ids_without_pipewire() {
        let manager = PipeWireManager::detached();
        assert!(manager.is_detached());
        assert!(!manager.is_running());
        let config = || StreamConfig {
            source_id: 1,
            width: 1280,
            height: 800,
            framerate: 30,
            cursor_metadata: false,
        };
        let first = manager.create_stream(config()).await.expect("a local id");
        let second = manager.create_stream(config()).await.expect("a local id");
        assert_eq!(first.node_id, LOCAL_ID_BASE);
        assert_eq!(second.node_id, LOCAL_ID_BASE + 1);
        assert!(first.serial.is_none());
        manager
            .destroy_stream(first.node_id)
            .await
            .expect("a no-op");
        assert!(manager.open_remote().await.is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pipewire_command_debug() {
        let config = StreamConfig {
            source_id: 1,
            width: 1920,
            height: 1080,
            framerate: 30,
            cursor_metadata: false,
        };
        let (tx, _rx) = oneshot::channel();
        let cmd = PipeWireCommand::CreateStream { config, reply: tx };
        let debug = format!("{cmd:?}");
        assert!(debug.contains("CreateStream"));
        assert!(debug.contains("1920"));
    }

    #[test]
    fn test_stream_config() {
        let config = StreamConfig {
            source_id: 1,
            width: 2560,
            height: 1440,
            framerate: 60,
            cursor_metadata: false,
        };
        assert_eq!(config.source_id, 1);
        assert_eq!(config.width, 2560);
        assert_eq!(config.height, 1440);
        assert_eq!(config.framerate, 60);
    }

    #[test]
    fn test_command_shutdown_debug() {
        let cmd = PipeWireCommand::Shutdown;
        assert_eq!(format!("{cmd:?}"), "Shutdown");
    }
}
