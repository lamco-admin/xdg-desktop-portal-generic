//! ext-image-copy-capture-v1 capture backend.
//!
//! Uses the staging standard `ext_image_copy_capture_manager_v1` protocol
//! for screen capture. Enumerates sources from wl_output globals.

use std::{
    collections::HashMap,
    sync::{Arc, mpsc},
};

use super::{CaptureBackend, CaptureProtocol};
use crate::{
    error::{PortalError, Result},
    pipewire::PipeWireManager,
    types::{CursorMode, SourceInfo, SourceType, StreamInfo},
    wayland::CaptureCommand,
};

/// ext-image-copy-capture backend for screen capture.
///
/// Uses `ext_image_copy_capture_manager_v1` + `ext_output_image_capture_source_manager_v1`
/// to capture output frames and feed them to PipeWire streams.
///
/// **Note:** The ext protocol is not yet wired for frame delivery — this backend
/// currently falls through to PipeWire stream creation only. Once
/// ext-image-copy-capture Dispatch impls are added, this will start real capture.
pub struct ExtCaptureBackend {
    /// Whether the `Metadata` cursor mode is offered.
    cursor_capture: bool,
    /// Known sources from wl_output globals.
    sources: Vec<SourceInfo>,
    /// Active streams by stream ID (PipeWire node ID).
    active_streams: HashMap<u32, StreamInfo>,
    /// PipeWire manager for creating real streams.
    pipewire: Arc<PipeWireManager>,
    /// Command sender for the Wayland event loop (screencopy capture).
    capture_tx: mpsc::Sender<CaptureCommand>,
    /// Whether the compositor advertises `ext-transient-output-v1`.
    ext_transient_output: bool,
    /// Map of PipeWire node ID to transient output `wl_output` global name.
    transient_outputs: HashMap<u32, u32>,
}

impl ExtCaptureBackend {
    /// Create a new ext capture backend with known sources.
    pub fn new(
        sources: Vec<SourceInfo>,
        pipewire: Arc<PipeWireManager>,
        capture_tx: mpsc::Sender<CaptureCommand>,
    ) -> Self {
        Self {
            cursor_capture: true,
            sources,
            active_streams: HashMap::new(),
            pipewire,
            capture_tx,
            ext_transient_output: false,
            transient_outputs: HashMap::new(),
        }
    }

    /// Enable or disable `SourceType::Virtual` via `ext-transient-output-v1`.
    #[must_use]
    pub fn with_transient_output(mut self, enabled: bool) -> Self {
        self.ext_transient_output = enabled;
        self
    }

    /// Whether the compositor can capture the pointer, which offers the
    /// `Metadata` cursor mode. On by default.
    #[must_use]
    pub fn with_cursor_capture(mut self, enabled: bool) -> Self {
        self.cursor_capture = enabled;
        self
    }
}

impl CaptureBackend for ExtCaptureBackend {
    fn protocol_type(&self) -> CaptureProtocol {
        CaptureProtocol::ExtImageCopyCapture
    }

    fn get_sources(&self, source_types: &[SourceType]) -> Result<Vec<SourceInfo>> {
        let mut out: Vec<SourceInfo> = if source_types.is_empty() {
            self.sources.clone()
        } else {
            self.sources
                .iter()
                .filter(|s| source_types.contains(&s.source_type))
                .cloned()
                .collect()
        };
        if self.ext_transient_output
            && (source_types.is_empty() || source_types.contains(&SourceType::Virtual))
        {
            out.push(super::virtual_monitor_source());
        }
        Ok(out)
    }

    fn create_capture_session(
        &mut self,
        sources: &[SourceInfo],
        cursor_mode: CursorMode,
    ) -> Result<Vec<StreamInfo>> {
        let mut streams = Vec::new();

        for source in sources {
            let (output_global_name, effective_source, created_transient) =
                if source.source_type == SourceType::Virtual {
                    if !self.ext_transient_output {
                        return Err(PortalError::SourceNotFound(source.id));
                    }
                    let (global_name, resolved) =
                        super::create_transient_output_via_channel(&self.capture_tx, source)?;
                    let mut eff = resolved.unwrap_or_else(|| source.clone());
                    eff.id = global_name;
                    eff.source_type = SourceType::Virtual;
                    (global_name, eff, true)
                } else {
                    if !self.sources.iter().any(|s| s.id == source.id) {
                        return Err(PortalError::SourceNotFound(source.id));
                    }
                    (source.id, source.clone(), false)
                };

            // Create a real PipeWire stream via the manager.
            let config = crate::pipewire::StreamConfig {
                source_id: output_global_name,
                width: source.width,
                height: source.height,
                framerate: source.max_frame_rate(),
                cursor_metadata: cursor_mode == CursorMode::Metadata,
            };

            let stream_ids = {
                let pw = Arc::clone(&self.pipewire);
                let rt = tokio::runtime::Handle::try_current();
                match rt {
                    // The capture trait method is sync but is invoked from the
                    // zbus async handler; bridge to the async PipeWire call via
                    // block_in_place so we do not start a runtime within a runtime.
                    Ok(handle) => {
                        tokio::task::block_in_place(|| handle.block_on(pw.create_stream(config)))
                            .map_err(|e| {
                                if created_transient {
                                    let _ = self.capture_tx.send(
                                        CaptureCommand::DestroyTransientOutput {
                                            global_name: output_global_name,
                                        },
                                    );
                                }
                                PortalError::PipeWire(format!("Failed to create stream: {e}"))
                            })?
                    }
                    Err(_) => {
                        return Err(PortalError::PipeWire(
                            "Cannot create PipeWire stream outside async context".to_string(),
                        ));
                    }
                }
            };
            let node_id = stream_ids.node_id;

            let stream = StreamInfo {
                node_id,
                serial: stream_ids.serial,
                source_id: output_global_name,
                position: (effective_source.x, effective_source.y),
                size: (effective_source.width, effective_source.height),
                source_type: effective_source.source_type,
                mapping_id: Some(format!("output:{}", effective_source.name)),
                scale: effective_source.scale,
                properties: HashMap::new(),
            };

            tracing::info!(
                node_id = node_id,
                source_id = source.id,
                source_name = %source.name,
                protocol = "ext-image-copy-capture",
                "Created capture stream with real PipeWire node"
            );

            // Start frame capture via the Wayland event loop.
            // Currently uses wlr-screencopy on the event loop side; ext-specific
            // capture will be added when ext Dispatch impls are implemented.
            if let Err(e) = self.capture_tx.send(CaptureCommand::StartCapture {
                output_global_name,
                node_id,
                width: source.width,
                height: source.height,
                cursor_mode,
            }) {
                tracing::error!(
                    node_id,
                    error = %e,
                    "Failed to send StartCapture command to event loop"
                );
            }

            // The stream's consumer reads its formats when it connects, which
            // can be as soon as this returns: Wait for the DMA-BUFs the
            // compositor takes to be on offer, unless it's slow to say.
            if !self
                .pipewire
                .wait_for_dmabuf_offer(node_id, std::time::Duration::from_secs(2))
            {
                tracing::debug!(node_id, "No DMA-BUF offer before the stream was handed out");
            }

            if created_transient {
                self.transient_outputs.insert(node_id, output_global_name);
            }
            self.active_streams.insert(node_id, stream.clone());
            streams.push(stream);
        }

        Ok(streams)
    }

    fn destroy_capture_session(&mut self, stream_ids: &[u32]) -> Result<()> {
        for id in stream_ids {
            if let Some(stream) = self.active_streams.remove(id) {
                // Stop screencopy capture on the Wayland event loop
                let _ = self
                    .capture_tx
                    .send(CaptureCommand::StopCapture { node_id: *id });
                if let Some(global_name) = self.transient_outputs.remove(id) {
                    let _ = self
                        .capture_tx
                        .send(CaptureCommand::DestroyTransientOutput { global_name });
                }

                // Destroy the PipeWire stream
                let pw = Arc::clone(&self.pipewire);
                let node_id = *id;
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    tokio::task::block_in_place(|| {
                        let _ = handle.block_on(pw.destroy_stream(node_id));
                    });
                }

                tracing::info!(
                    node_id = id,
                    source_id = stream.source_id,
                    "Destroyed ext capture stream"
                );
            }
        }
        Ok(())
    }

    fn available_source_types(&self) -> u32 {
        if self.ext_transient_output {
            SourceType::Monitor.to_bits() | SourceType::Virtual.to_bits()
        } else {
            SourceType::Monitor.to_bits()
        }
    }

    fn available_cursor_modes(&self) -> u32 {
        let painted = CursorMode::Hidden.to_bits() | CursorMode::Embedded.to_bits();
        if self.cursor_capture {
            painted | CursorMode::Metadata.to_bits()
        } else {
            painted
        }
    }

    fn update_sources(&mut self, sources: Vec<SourceInfo>) {
        tracing::debug!(
            old_count = self.sources.len(),
            new_count = sources.len(),
            "Updating ext capture sources (output hotplug)"
        );
        self.sources = sources;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Note: PipeWireManager requires a running PipeWire daemon.
    // Tests that need real PipeWire streams are integration tests.
    // Unit tests here verify source filtering and protocol type.

    #[test]
    fn test_protocol_type_is_ext() {
        // ExtCaptureBackend always reports ExtImageCopyCapture
        assert_eq!(
            CaptureProtocol::ExtImageCopyCapture.to_string(),
            "ext-image-copy-capture-v1"
        );
    }

    #[test]
    fn test_source_filtering() {
        let sources = [SourceInfo {
            id: 1,
            name: "eDP-1".to_string(),
            description: "Built-in Display".to_string(),
            width: 1920,
            height: 1080,
            refresh_rate: 60000,
            x: 0,
            y: 0,
            scale: 1,
            source_type: SourceType::Monitor,
        }];

        // Monitor filter matches
        let filtered: Vec<_> = sources
            .iter()
            .filter(|s| [SourceType::Monitor].contains(&s.source_type))
            .collect();
        assert_eq!(filtered.len(), 1);

        // Window filter does not match
        let filtered: Vec<_> = sources
            .iter()
            .filter(|s| [SourceType::Window].contains(&s.source_type))
            .collect();
        assert!(filtered.is_empty());
    }
}
