//! Wayland state and Dispatch implementations.
//!
//! Central dispatch state for all Wayland protocol objects. All protocol
//! event handling is consolidated here so backends don't need their own
//! Wayland connections.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use wayland_client::{
    Connection, Dispatch, QueueHandle,
    globals::GlobalListContents,
    protocol::{
        wl_buffer::WlBuffer, wl_compositor::WlCompositor, wl_keyboard::WlKeyboard,
        wl_output::WlOutput, wl_pointer::WlPointer, wl_registry::WlRegistry, wl_seat::WlSeat,
        wl_shm::WlShm, wl_shm_pool::WlShmPool, wl_surface::WlSurface,
    },
};
use wayland_protocols::{
    ext::{
        image_capture_source::v1::client::{
            ext_image_capture_source_v1::ExtImageCaptureSourceV1,
            ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
        },
        image_copy_capture::v1::client::{
            ext_image_copy_capture_cursor_session_v1::{self, ExtImageCopyCaptureCursorSessionV1},
            ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
            ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
            ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
        },
    },
    wp::{
        linux_dmabuf::zv1::client::{
            zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
            zwp_linux_dmabuf_feedback_v1::{self, ZwpLinuxDmabufFeedbackV1},
            zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        },
        pointer_constraints::zv1::client::{
            zwp_locked_pointer_v1::{self, ZwpLockedPointerV1},
            zwp_pointer_constraints_v1::ZwpPointerConstraintsV1,
        },
        relative_pointer::zv1::client::{
            zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
            zwp_relative_pointer_v1::{self, ZwpRelativePointerV1},
        },
        text_input::zv3::client::{
            zwp_text_input_manager_v3::ZwpTextInputManagerV3,
            zwp_text_input_v3::{self, ZwpTextInputV3},
        },
    },
    xdg::xdg_output::zv1::client::{
        zxdg_output_manager_v1::ZxdgOutputManagerV1,
        zxdg_output_v1::{self, ZxdgOutputV1},
    },
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::{
    layer_shell::v1::client::{
        zwlr_layer_shell_v1::ZwlrLayerShellV1,
        zwlr_layer_surface_v1::{self, ZwlrLayerSurfaceV1},
    },
    screencopy::v1::client::{
        zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
        zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
    },
    virtual_pointer::v1::client::{
        zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
        zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
    },
};

use super::{
    cursor::{CursorImageKey, CursorSessionKey},
    ext_capture::ExtCaptureState,
    input_capture::{CachedKeymap, InputCaptureBarrierState},
    screencopy::ScreencopyState,
    transient_output::{
        ExtTransientOutputManagerV1, ExtTransientOutputV1, TransientOutputState,
        ext_transient_output_v1,
    },
};
use crate::types::{InputCaptureZone, SourceInfo};

/// Output information collected from wl_output events.
#[derive(Debug, Clone)]
pub struct OutputInfo {
    /// Global name from the registry.
    pub global_name: u32,
    /// Output name (from wl_output.name event, wayland 4+).
    pub name: Option<String>,
    /// Output description (from wl_output.description event).
    pub description: Option<String>,
    /// Physical width in mm.
    pub physical_width: i32,
    /// Physical height in mm.
    pub physical_height: i32,
    /// Current mode width in pixels.
    pub width: u32,
    /// Current mode height in pixels.
    pub height: u32,
    /// Current mode refresh rate in millihertz.
    pub refresh: u32,
    /// Position x.
    pub x: i32,
    /// Position y.
    pub y: i32,
    /// Integer buffer scale (`wl_output.scale`, default 1 if the compositor
    /// never sends the event -- matches the protocol's own default). Only
    /// the integer factor: this crate doesn't bind `wp_fractional_scale_v1`,
    /// so a compositor using true fractional scaling (1.25x, 1.5x) is
    /// rounded to the nearest integer scale a client would fall back to
    /// anyway; still strictly more correct than the `1.0` this replaces for
    /// the common 2x/3x HiDPI case.
    pub scale: i32,
    /// Whether this output info has received a 'done' event.
    pub done: bool,
    /// Whether `zxdg_output_v1.logical_position` has been received.
    pub xdg_position_received: bool,
}

impl Default for OutputInfo {
    fn default() -> Self {
        Self {
            global_name: 0,
            name: None,
            description: None,
            physical_width: 0,
            physical_height: 0,
            width: 0,
            height: 0,
            refresh: 0,
            x: 0,
            y: 0,
            scale: 1,
            done: false,
            xdg_position_received: false,
        }
    }
}

impl OutputInfo {
    /// Convert to a SourceInfo for the portal.
    pub fn to_source_info(&self) -> SourceInfo {
        SourceInfo {
            id: self.global_name,
            name: self
                .name
                .clone()
                .unwrap_or_else(|| format!("output-{}", self.global_name)),
            description: self.description.clone().unwrap_or_default(),
            width: self.width,
            height: self.height,
            refresh_rate: self.refresh,
            x: self.x,
            y: self.y,
            scale: self.scale,
            source_type: crate::types::SourceType::Monitor,
        }
    }
}

/// Shared Wayland state holding all bound globals and protocol objects.
///
/// This is the central state for all Wayland dispatch. It is wrapped in
/// `Arc<Mutex<>>` so backends can read bound globals without needing
/// their own Wayland connections.
#[derive(Default)]
pub struct WaylandState {
    // === Input managers ===
    /// Virtual pointer manager (wlr protocol).
    pub pointer_manager: Option<ZwlrVirtualPointerManagerV1>,
    /// Virtual keyboard manager (misc protocol).
    pub keyboard_manager: Option<ZwpVirtualKeyboardManagerV1>,

    // === Core ===
    /// Seat global.
    pub seat: Option<WlSeat>,
    /// Pointer object, bound from the seat once it advertises the Pointer
    /// capability. Used for InputCapture barrier locking (Phase 2b).
    pub pointer: Option<WlPointer>,
    /// Keyboard object, bound from the seat once it advertises the
    /// Keyboard capability. Used for InputCapture keyboard capture
    /// (Phase 2c).
    pub keyboard: Option<WlKeyboard>,
    /// Known outputs with their info.
    pub outputs: Vec<(WlOutput, Arc<Mutex<OutputInfo>>)>,
    /// `xdg_output` manager, used to read each output's real compositor-space
    /// logical position. `wl_output.geometry`'s x/y (`OutputInfo::x`/`y`'s
    /// other source) is legacy and reported as `(0, 0)` by wlroots and other
    /// modern compositors regardless of actual multi-monitor layout -- this
    /// is the protocol-correct source for real position. `None` when absent
    /// (older compositor), in which case `OutputInfo` keeps whatever
    /// `wl_output.geometry` reported.
    pub xdg_output_manager: Option<ZxdgOutputManagerV1>,

    // === Screen capture ===
    /// wlr-screencopy frame capture state.
    pub screencopy: ScreencopyState,
    /// ext-image-copy-capture state (preferred protocol).
    pub ext_capture: ExtCaptureState,
    /// ext-transient-output-v1 state (virtual output creation/reconfiguration).
    pub transient_output: TransientOutputState,

    // === InputCapture ===
    /// wl_compositor, used to create barrier surfaces.
    pub compositor: Option<WlCompositor>,
    /// Barrier surface lifecycle state (layer-shell, pointer-constraints,
    /// relative-pointer managers, plus live surfaces).
    pub input_capture: InputCaptureBarrierState,

    // === Initialization ===
    /// Whether initial roundtrip is complete.
    pub initialized: bool,
}

impl WaylandState {
    /// Get all completed output infos as SourceInfo.
    pub fn get_sources(&self) -> Vec<SourceInfo> {
        self.outputs
            .iter()
            .filter_map(|(_, info)| {
                let info = info.lock().ok()?;
                if info.done && info.width > 0 && info.height > 0 {
                    Some(info.to_source_info())
                } else {
                    None
                }
            })
            .collect()
    }

    /// Get all completed output infos as InputCapture zones.
    ///
    /// Sibling to [`Self::get_sources`], same completion filter, different
    /// output shape (raw geometry rather than `SourceInfo`) for
    /// `InputCapture.GetZones`.
    pub fn get_input_capture_zones(&self) -> Vec<InputCaptureZone> {
        self.outputs
            .iter()
            .filter_map(|(_, info)| {
                let info = info.lock().ok()?;
                if info.done && info.width > 0 && info.height > 0 {
                    Some(InputCaptureZone {
                        width: info.width,
                        height: info.height,
                        x: info.x,
                        y: info.y,
                    })
                } else {
                    None
                }
            })
            .collect()
    }

    /// Same as [`Self::get_input_capture_zones`], paired with each zone's
    /// `wl_output` global name. Used internally to map a [`PointerBarrier`](
    /// crate::types::PointerBarrier) to the specific output it lies on when
    /// creating barrier surfaces -- `GetZones`'s D-Bus response doesn't need
    /// the output identifier (per spec, just `a(uuii)`), so this stays a
    /// separate method rather than changing `get_input_capture_zones`'s
    /// public shape.
    pub fn get_input_capture_zones_with_output(&self) -> Vec<(u32, InputCaptureZone)> {
        self.outputs
            .iter()
            .filter_map(|(_, info)| {
                let info = info.lock().ok()?;
                if info.done && info.width > 0 && info.height > 0 {
                    Some((
                        info.global_name,
                        InputCaptureZone {
                            width: info.width,
                            height: info.height,
                            x: info.x,
                            y: info.y,
                        },
                    ))
                } else {
                    None
                }
            })
            .collect()
    }
}

// === Dispatch implementations ===

impl Dispatch<WlRegistry, GlobalListContents> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: <WlRegistry as wayland_client::Proxy>::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use wayland_client::protocol::wl_registry::Event;

        match event {
            // Handle new wl_output globals (output hotplug). Initial binding
            // happens at startup; this only fires after `state.initialized`.
            Event::Global {
                name,
                interface,
                version,
            } if interface == "wl_output" && state.initialized => {
                tracing::info!(name, version, "New wl_output global detected (hotplug)");
                let info = Arc::new(Mutex::new(OutputInfo {
                    global_name: name,
                    ..Default::default()
                }));
                let bind_version = version.min(4);
                let output: WlOutput = registry.bind(name, bind_version, qh, info.clone());
                if let Some(ref xdg_output_manager) = state.xdg_output_manager {
                    xdg_output_manager.get_xdg_output(&output, qh, info.clone());
                }
                state.outputs.push((output, info));
            }
            // Other Event::Global cases (pre-initialization, non-wl_output)
            // are handled by the wildcard arm below; initial binding for them
            // happens in WaylandConnection::new().
            Event::GlobalRemove { name } => {
                // Handle removed wl_output globals (output unplug)
                let idx = state
                    .outputs
                    .iter()
                    .position(|(_, info)| info.lock().is_ok_and(|i| i.global_name == name));
                if let Some(idx) = idx {
                    let (output, info) = state.outputs.remove(idx);
                    let output_name = info
                        .lock()
                        .ok()
                        .and_then(|i| i.name.clone())
                        .unwrap_or_else(|| format!("output-{name}"));
                    tracing::info!(
                        name,
                        output = %output_name,
                        "wl_output global removed (unplug)"
                    );
                    state.ext_capture.on_output_removed(name, &output_name);
                    state.screencopy.on_output_removed(name, &output_name);
                    output.release();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for WaylandState {
    fn event(
        state: &mut Self,
        proxy: &WlSeat,
        event: <WlSeat as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use wayland_client::protocol::wl_seat::{Capability, Event};
        match event {
            Event::Capabilities { capabilities } => {
                if let wayland_client::WEnum::Value(caps) = capabilities {
                    if caps.contains(Capability::Pointer) && state.pointer.is_none() {
                        let pointer = proxy.get_pointer(qh, ());
                        state.ext_capture.set_pointer(Some(pointer.clone()), qh);
                        state.pointer = Some(pointer);
                        tracing::debug!("Bound wl_pointer from seat capabilities");
                    }
                    if !caps.contains(Capability::Pointer)
                        && let Some(pointer) = state.pointer.take()
                    {
                        state.ext_capture.set_pointer(None, qh);
                        // `release` exists from version 3 of the seat.
                        if wayland_client::Proxy::version(&pointer) >= 3 {
                            pointer.release();
                        }
                        tracing::debug!("The seat lost its pointer");
                    }
                    if caps.contains(Capability::Keyboard) && state.keyboard.is_none() {
                        state.keyboard = Some(proxy.get_keyboard(qh, ()));
                        tracing::debug!("Bound wl_keyboard from seat capabilities");
                    }
                }
                tracing::debug!("Seat capabilities: {:?}", capabilities);
            }
            Event::Name { name } => {
                tracing::debug!("Seat name: {}", name);
            }
            _ => {}
        }
    }
}

impl Dispatch<WlPointer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &WlPointer,
        event: <WlPointer as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use wayland_client::protocol::wl_pointer::Event;
        match event {
            Event::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } => {
                let Some(pointer) = state.pointer.clone() else {
                    return;
                };
                state
                    .input_capture
                    .on_pointer_enter(qh, &pointer, &surface, surface_x, surface_y);
            }
            Event::Leave { surface, .. } => {
                state.input_capture.on_pointer_leave(&surface);
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpLockedPointerV1, (String, u32)> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ZwpLockedPointerV1,
        event: <ZwpLockedPointerV1 as wayland_client::Proxy>::Event,
        (session_id, barrier_id): &(String, u32),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwp_locked_pointer_v1::Event::Locked => {
                let Some(pointer) = state.pointer.clone() else {
                    return;
                };
                state
                    .input_capture
                    .on_locked(qh, &pointer, session_id, *barrier_id);
            }
            zwp_locked_pointer_v1::Event::Unlocked => {
                state.input_capture.on_unlocked(session_id, *barrier_id);
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpRelativePointerV1, (String, u32)> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ZwpRelativePointerV1,
        event: <ZwpRelativePointerV1 as wayland_client::Proxy>::Event,
        (session_id, barrier_id): &(String, u32),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let zwp_relative_pointer_v1::Event::RelativeMotion {
            utime_hi,
            utime_lo,
            dx,
            dy,
            ..
        } = event
        {
            let time_usec = (u64::from(utime_hi) << 32) | u64::from(utime_lo);
            state
                .input_capture
                .on_relative_motion(session_id, *barrier_id, dx, dy, time_usec);
        }
    }
}

impl Dispatch<WlKeyboard, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &WlKeyboard,
        event: <WlKeyboard as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use wayland_client::protocol::wl_keyboard::{Event, KeymapFormat};
        match event {
            Event::Keymap { format, fd, size } => {
                if let wayland_client::WEnum::Value(KeymapFormat::XkbV1) = format {
                    state.input_capture.pending_keymap = Some(CachedKeymap { fd, size });
                    tracing::debug!("Cached compositor keymap for InputCapture keyboard delivery");
                } else {
                    tracing::warn!(
                        ?format,
                        "Compositor keymap is not xkb_v1 -- InputCapture keyboard capture will \
                         run without a keymap"
                    );
                }
            }
            Event::Enter { surface, .. } => {
                let seat = state.seat.clone();
                state
                    .input_capture
                    .on_keyboard_enter(qh, seat.as_ref(), &surface);
            }
            Event::Leave { .. } => {
                state.input_capture.on_keyboard_leave();
            }
            Event::Key {
                time,
                key,
                state: wayland_client::WEnum::Value(key_state),
                ..
            } => {
                use wayland_client::protocol::wl_keyboard::KeyState;
                let pressed = key_state != KeyState::Released;
                state
                    .input_capture
                    .on_keyboard_key(key, pressed, u64::from(time) * 1000);
            }
            Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                state.input_capture.on_keyboard_modifiers(
                    mods_depressed,
                    mods_latched,
                    mods_locked,
                    group,
                );
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, Arc<Mutex<OutputInfo>>> for WaylandState {
    fn event(
        state: &mut Self,
        proxy: &WlOutput,
        event: <WlOutput as wayland_client::Proxy>::Event,
        data: &Arc<Mutex<OutputInfo>>,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use wayland_client::protocol::wl_output::Event;
        // The output's name and mode as of a `done`, handed to the captures below once the lock is released.
        let mut announced = None;
        // The output's transform from a `geometry`, handed to the screencopy captures the same way.
        let mut stated_transform = None;
        if let Ok(mut info) = data.lock() {
            match event {
                Event::Geometry {
                    x,
                    y,
                    physical_width,
                    physical_height,
                    transform,
                    ..
                } => {
                    stated_transform = Some((
                        info.global_name,
                        super::screencopy::frame_transform(transform),
                    ));
                    // wlroots and other modern compositors report (0, 0) here
                    // unconditionally regardless of real layout -- legacy
                    // wl_output.geometry was never extended for multi-monitor
                    // position. `Dispatch<ZxdgOutputV1, _>` below sets x/y from
                    // the real logical position when xdg_output is bound (every
                    // output gets one, see `detect_and_bind_globals`); both
                    // objects are created together and dispatched within the
                    // same roundtrip before any consumer reads `OutputInfo`, so
                    // whichever of the two fires last for a given output simply
                    // needs to be xdg_output's -- true in practice since real
                    // multi-monitor position only exists there in the first
                    // place, never a value worth reverting to.
                    info.x = x;
                    info.y = y;
                    info.physical_width = physical_width;
                    info.physical_height = physical_height;
                }
                Event::Mode {
                    flags,
                    width,
                    height,
                    refresh,
                } => {
                    use wayland_client::{WEnum, protocol::wl_output::Mode};
                    // Only use current mode
                    if let WEnum::Value(f) = flags
                        && f.contains(Mode::Current)
                    {
                        info.width = width as u32;
                        info.height = height as u32;
                        info.refresh = refresh as u32;
                    }
                }
                Event::Name { name } => {
                    info.name = Some(name);
                }
                Event::Description { description } => {
                    info.description = Some(description);
                }
                Event::Scale { factor } => {
                    info.scale = factor;
                }
                Event::Done => {
                    info.done = true;
                    tracing::debug!(
                        "Output {} done: {}x{}@{} ({})",
                        info.global_name,
                        info.width,
                        info.height,
                        info.refresh,
                        info.name.as_deref().unwrap_or("unnamed"),
                    );
                    announced =
                        Some((info.global_name, info.name.clone(), info.width, info.height));
                }
                _ => {}
            }
        }
        // A wlr-screencopy frame's rows are laid out by its output's transform, which its own events
        // don't state, so each frame's claim reads the transform the output last gave.
        if let Some((global_name, transform)) = stated_transform {
            state
                .screencopy
                .note_output_transform(global_name, transform);
        }
        // A mode change doesn't always reach a capture on its own: Hyprland neither sends an
        // ext-image-copy-capture session its new constraints nor ends the frame waiting for damage
        // until something on screen changes, which held the first frame at the new size for 50 s on
        // a still desktop. The captures restart themselves when the output's mode really changed.
        if let Some((global_name, name, width, height)) = announced {
            if let Some(name) = name {
                let mode = (width, height);
                state
                    .ext_capture
                    .on_output_ready(proxy, global_name, &name, mode, qh);
                state
                    .screencopy
                    .on_output_ready(proxy, global_name, &name, mode, qh);
            }
            state
                .ext_capture
                .on_output_mode(global_name, width, height, qh);
            state
                .screencopy
                .on_output_mode(global_name, width, height, qh);
        }
    }
}

impl Dispatch<ZxdgOutputV1, Arc<Mutex<OutputInfo>>> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ZxdgOutputV1,
        event: <ZxdgOutputV1 as wayland_client::Proxy>::Event,
        data: &Arc<Mutex<OutputInfo>>,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let zxdg_output_v1::Event::LogicalPosition { x, y } = event
            && let Ok(mut info) = data.lock()
        {
            info.x = x;
            info.y = y;
            info.xdg_position_received = true;
        }
    }
}

impl Dispatch<ZxdgOutputManagerV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ZxdgOutputManagerV1,
        _event: <ZxdgOutputManagerV1 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // No events
    }
}

impl Dispatch<ZwlrVirtualPointerManagerV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwlrVirtualPointerManagerV1,
        _event: <ZwlrVirtualPointerManagerV1 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // No events
    }
}

impl Dispatch<ZwlrVirtualPointerV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwlrVirtualPointerV1,
        _event: <ZwlrVirtualPointerV1 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // No events
    }
}

impl Dispatch<ZwpVirtualKeyboardManagerV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpVirtualKeyboardManagerV1,
        _event: <ZwpVirtualKeyboardManagerV1 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // No events
    }
}

impl Dispatch<ZwpVirtualKeyboardV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpVirtualKeyboardV1,
        _event: <ZwpVirtualKeyboardV1 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // No events
    }
}

// === SHM buffer protocol Dispatch impls ===

impl Dispatch<WlShm, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &WlShm,
        event: <WlShm as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use wayland_client::protocol::wl_shm::Event;
        if let Event::Format { format } = event {
            tracing::trace!("wl_shm supports format: {:?}", format);
        }
    }
}

impl Dispatch<ZwpLinuxDmabufV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpLinuxDmabufV1,
        _event: <ZwpLinuxDmabufV1 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // The formats a capture session takes are in its own events.
    }
}

impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ZwpLinuxDmabufFeedbackV1,
        event: <ZwpLinuxDmabufFeedbackV1 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use zwp_linux_dmabuf_feedback_v1::Event;
        let feedback = &mut state.screencopy.feedback;
        match event {
            Event::FormatTable { fd, size } => {
                // The table is a file the compositor wrote and passed on.
                let mut table = vec![0; size as usize];
                let read = std::os::unix::fs::FileExt::read_exact_at(
                    &std::fs::File::from(fd),
                    &mut table,
                    0,
                );
                match read {
                    Ok(()) => feedback.set_table(&table),
                    Err(e) => tracing::debug!(error = %e, "Can't read the DMA-BUF format table"),
                }
            }
            Event::MainDevice { device } => feedback.set_main_device(&device),
            Event::TrancheTargetDevice { device } => feedback.set_tranche_target(&device),
            Event::TrancheFormats { indices } => feedback.add_tranche_formats(&indices),
            Event::Done => feedback.done(),
            // Tranche flags and ends say nothing the format lists don't.
            _ => {}
        }
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpLinuxBufferParamsV1,
        event: <ZwpLinuxBufferParamsV1 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // Buffers are made with `create_immed`, which has no reply: A failure
        // is a protocol error.
        tracing::trace!(?event, "dma-buf buffer params event");
    }
}

impl Dispatch<WlShmPool, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &WlShmPool,
        _event: <WlShmPool as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // No events
    }
}

impl Dispatch<WlBuffer, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &WlBuffer,
        event: <WlBuffer as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use wayland_client::protocol::wl_buffer::Event;
        if let Event::Release = event {
            // Buffer released by compositor — we track this via frame events instead
            tracing::trace!("wl_buffer released");
        }
    }
}

// === wlr-screencopy Dispatch impls ===

impl Dispatch<ZwlrScreencopyManagerV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwlrScreencopyManagerV1,
        _event: <ZwlrScreencopyManagerV1 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // Manager has no events
    }
}

/// Dispatch for screencopy frame events.
///
/// User data is the PipeWire node_id (`u32`) identifying which active capture
/// this frame belongs to. Events route through to [`ScreencopyState`] methods.
impl Dispatch<ZwlrScreencopyFrameV1, u32> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ZwlrScreencopyFrameV1,
        event: <ZwlrScreencopyFrameV1 as wayland_client::Proxy>::Event,
        data: &u32,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let node_id = *data;

        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => match format {
                wayland_client::WEnum::Value(f) => {
                    let info = super::screencopy::BufferFormatInfo {
                        format: f,
                        format_raw: f as u32,
                        width,
                        height,
                        stride,
                    };
                    state.screencopy.on_frame_buffer(node_id, info, qh);
                }
                wayland_client::WEnum::Unknown(_) => {
                    tracing::warn!(node_id, "Unknown SHM format in screencopy buffer event");
                }
            },

            zwlr_screencopy_frame_v1::Event::Flags { flags } => {
                let y_inverted = super::screencopy::y_inverted(flags);
                tracing::trace!(node_id, y_inverted, "Screencopy frame flags received");
                state.screencopy.on_frame_flags(node_id, y_inverted);
            }

            zwlr_screencopy_frame_v1::Event::Ready {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                let presentation_time = protocol_time(tv_sec_hi, tv_sec_lo, tv_nsec);
                state
                    .screencopy
                    .on_frame_ready(node_id, presentation_time, qh);
            }

            zwlr_screencopy_frame_v1::Event::Failed => {
                state.screencopy.on_frame_failed(node_id, qh);
            }

            zwlr_screencopy_frame_v1::Event::Damage {
                x,
                y,
                width,
                height,
            } => {
                // u32 on the wire; an output is far smaller than i32::MAX.
                let to_i32 = |v: u32| i32::try_from(v).unwrap_or(i32::MAX);
                state.screencopy.on_frame_damage(
                    node_id,
                    crate::types::DamageRect {
                        x: to_i32(x),
                        y: to_i32(y),
                        width: to_i32(width),
                        height: to_i32(height),
                    },
                );
            }

            zwlr_screencopy_frame_v1::Event::LinuxDmabuf {
                format,
                width,
                height,
            } => {
                state
                    .screencopy
                    .on_frame_dmabuf(node_id, format, width, height);
                tracing::trace!(node_id, "Screencopy frame dmabuf format offered");
            }

            zwlr_screencopy_frame_v1::Event::BufferDone => {
                // v3: all buffer format events sent, allocate and copy
                state.screencopy.on_frame_buffer_done(node_id, qh);
            }

            _ => {}
        }
    }
}

// === ext-image-copy-capture Dispatch impls ===

impl Dispatch<ExtOutputImageCaptureSourceManagerV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ExtOutputImageCaptureSourceManagerV1,
        _event: <ExtOutputImageCaptureSourceManagerV1 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // Manager has no events
    }
}

impl Dispatch<ExtImageCaptureSourceV1, u32> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ExtImageCaptureSourceV1,
        _event: <ExtImageCaptureSourceV1 as wayland_client::Proxy>::Event,
        _data: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // Source is an opaque handle; no events
    }
}

impl Dispatch<ExtImageCopyCaptureManagerV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ExtImageCopyCaptureManagerV1,
        _event: <ExtImageCopyCaptureManagerV1 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // Manager has no events
    }
}

/// Dispatch for ext-image-copy-capture session events.
///
/// User data is the PipeWire node_id (`u32`) identifying which active capture
/// this session belongs to. Events route through to [`ExtCaptureState`] methods.
impl Dispatch<ExtImageCopyCaptureSessionV1, u32> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ExtImageCopyCaptureSessionV1,
        event: <ExtImageCopyCaptureSessionV1 as wayland_client::Proxy>::Event,
        data: &u32,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let node_id = *data;

        match event {
            ext_image_copy_capture_session_v1::Event::BufferSize { width, height } => {
                state
                    .ext_capture
                    .on_session_buffer_size(node_id, width, height);
            }
            ext_image_copy_capture_session_v1::Event::ShmFormat { format } => {
                state
                    .ext_capture
                    .on_session_shm_format(node_id, format.into());
            }
            ext_image_copy_capture_session_v1::Event::DmabufDevice { device } => {
                state.ext_capture.on_session_dmabuf_device(node_id, &device);
            }
            ext_image_copy_capture_session_v1::Event::DmabufFormat { format, modifiers } => {
                state
                    .ext_capture
                    .on_session_dmabuf_format(node_id, format, &modifiers);
            }
            ext_image_copy_capture_session_v1::Event::Done => {
                state.ext_capture.on_session_done(node_id, qh);
            }
            ext_image_copy_capture_session_v1::Event::Stopped => {
                state.ext_capture.on_session_stopped(node_id);
            }
            ref other => {
                tracing::warn!(
                    node_id,
                    event = ?other,
                    "ext capture session: unhandled event variant — possibly a newer protocol revision the bindings don't yet recognize"
                );
            }
        }
    }
}

// === Cursor capture Dispatch impls ===

impl Dispatch<ExtImageCopyCaptureCursorSessionV1, CursorSessionKey> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ExtImageCopyCaptureCursorSessionV1,
        event: ext_image_copy_capture_cursor_session_v1::Event,
        data: &CursorSessionKey,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_cursor_session_v1::Event;
        let node_id = data.0;
        let Some(cursor) = state.ext_capture.cursor_mut(node_id) else {
            return;
        };
        // A hotspot alone changes nothing until the next image is ready.
        let changed = match event {
            Event::Enter => {
                cursor.on_enter();
                true
            }
            Event::Leave => {
                cursor.on_leave();
                true
            }
            Event::Position { x, y } => {
                cursor.on_position(x, y);
                true
            }
            Event::Hotspot { x, y } => {
                cursor.on_hotspot(x, y);
                false
            }
            other => {
                tracing::warn!(node_id, event = ?other, "cursor session: unknown event");
                false
            }
        };
        state.ext_capture.after_cursor_event(node_id, changed, qh);
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, CursorImageKey> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        data: &CursorImageKey,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event;
        let node_id = data.0;
        let Some(cursor) = state.ext_capture.cursor_mut(node_id) else {
            return;
        };
        match event {
            Event::BufferSize { width, height } => {
                let constraints = cursor.constraints_mut();
                constraints.width = width;
                constraints.height = height;
            }
            Event::ShmFormat { format } => {
                cursor.constraints_mut().shm_formats.push(format.into());
            }
            // The image is read by the CPU, so only shared memory is used.
            Event::DmabufDevice { .. } | Event::DmabufFormat { .. } => {}
            Event::Done => cursor.on_constraints_done(),
            Event::Stopped => cursor.on_stopped(),
            other => {
                tracing::warn!(node_id, event = ?other, "cursor image session: unknown event");
            }
        }
        state.ext_capture.after_cursor_event(node_id, false, qh);
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, CursorImageKey> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        data: &CursorImageKey,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::{Event, FailureReason};
        let node_id = data.0;
        let Some(cursor) = state.ext_capture.cursor_mut(node_id) else {
            return;
        };
        let changed = match event {
            Event::Transform { transform } => {
                if let Some(transform) = super::screencopy::frame_transform(transform) {
                    cursor.on_frame_transform(transform);
                }
                false
            }
            // The image is read whole, and its time says nothing a consumer uses.
            Event::Damage { .. } | Event::PresentationTime { .. } => false,
            Event::Ready => cursor.on_frame_ready(),
            Event::Failed { reason } => {
                cursor.on_frame_failed(
                    reason == wayland_client::WEnum::Value(FailureReason::BufferConstraints),
                );
                false
            }
            other => {
                tracing::warn!(node_id, event = ?other, "cursor image frame: unknown event");
                false
            }
        };
        state.ext_capture.after_cursor_event(node_id, changed, qh);
    }
}

/// A protocol timestamp. All zeros, or out of range, is none: an out-of-range
/// `tv_nsec` mustn't panic.
fn protocol_time(tv_sec_hi: u32, tv_sec_lo: u32, tv_nsec: u32) -> Option<Duration> {
    let seconds = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
    Duration::from_secs(seconds)
        .checked_add(Duration::from_nanos(u64::from(tv_nsec)))
        .filter(|time| !time.is_zero())
}

/// Dispatch for ext-image-copy-capture frame events.
///
/// User data is the PipeWire node_id (`u32`) for routing.
impl Dispatch<ExtImageCopyCaptureFrameV1, u32> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ExtImageCopyCaptureFrameV1,
        event: <ExtImageCopyCaptureFrameV1 as wayland_client::Proxy>::Event,
        data: &u32,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let node_id = *data;

        match event {
            ext_image_copy_capture_frame_v1::Event::Transform { transform } => {
                match super::screencopy::frame_transform(transform) {
                    Some(transform) => {
                        tracing::trace!(node_id, ?transform, "ext frame transform received");
                        state.ext_capture.on_frame_transform(node_id, transform);
                    }
                    None => {
                        tracing::warn!(
                            node_id,
                            value = u32::from(transform),
                            "ext capture frame: transform value outside wl_output.transform, the frame claims nothing"
                        );
                    }
                }
            }
            ext_image_copy_capture_frame_v1::Event::Damage {
                x,
                y,
                width,
                height,
            } => {
                tracing::trace!(node_id, x, y, width, height, "ext frame damage received");
                state
                    .ext_capture
                    .on_frame_damage(node_id, x, y, width, height);
            }
            ext_image_copy_capture_frame_v1::Event::PresentationTime {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                if let Some(presentation_time) = protocol_time(tv_sec_hi, tv_sec_lo, tv_nsec) {
                    state
                        .ext_capture
                        .on_frame_presentation_time(node_id, presentation_time);
                }
            }
            ext_image_copy_capture_frame_v1::Event::Ready => {
                state.ext_capture.on_frame_ready(node_id, qh);
            }
            ext_image_copy_capture_frame_v1::Event::Failed { reason } => {
                let reason_val = match reason {
                    wayland_client::WEnum::Value(r) => r as u32,
                    wayland_client::WEnum::Unknown(_) => 0,
                };
                state.ext_capture.on_frame_failed(node_id, reason_val, qh);
            }
            ref other => {
                tracing::warn!(
                    node_id,
                    event = ?other,
                    "ext capture frame: unhandled event variant — possibly a newer protocol revision"
                );
            }
        }
    }
}

// === InputCapture barrier surface Dispatch impls ===

impl Dispatch<WlCompositor, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &WlCompositor,
        _event: <WlCompositor as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // No events
    }
}

impl Dispatch<WlSurface, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &WlSurface,
        _event: <WlSurface as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // Enter/Leave (output association) not needed for barrier surfaces.
    }
}

impl Dispatch<ZwlrLayerShellV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwlrLayerShellV1,
        _event: <ZwlrLayerShellV1 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // No events
    }
}

impl Dispatch<ZwpPointerConstraintsV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpPointerConstraintsV1,
        _event: <ZwpPointerConstraintsV1 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // No events. Bound in Phase 2a, used starting Phase 2b.
    }
}

impl Dispatch<ZwpRelativePointerManagerV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpRelativePointerManagerV1,
        _event: <ZwpRelativePointerManagerV1 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // No events. Bound in Phase 2a, used starting Phase 2b.
    }
}

impl Dispatch<ZwpTextInputManagerV3, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpTextInputManagerV3,
        _event: <ZwpTextInputManagerV3 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // No events.
    }
}

impl Dispatch<ZwpTextInputV3, ()> for WaylandState {
    fn event(
        state: &mut Self,
        proxy: &ZwpTextInputV3,
        event: <ZwpTextInputV3 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwp_text_input_v3::Event::CommitString { text } => {
                state.input_capture.on_text_input_commit_string(proxy, text);
            }
            zwp_text_input_v3::Event::Done { .. } => {
                state.input_capture.on_text_input_done(proxy);
            }
            // `preedit_string` is live, uncommitted composition -- never
            // forwarded (see the module-level design notes in
            // input_capture.rs). `enter`/`leave` mirror keyboard focus,
            // which we already track independently via wl_keyboard. We
            // never call `set_surrounding_text`, so there is no
            // surrounding text on our side for `delete_surrounding_text`
            // to act on. This also covers any future event variant.
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, (String, u32)> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ZwlrLayerSurfaceV1,
        event: <ZwlrLayerSurfaceV1 as wayland_client::Proxy>::Event,
        (session_id, barrier_id): &(String, u32),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                state.input_capture.on_configure(
                    qh,
                    session_id,
                    *barrier_id,
                    serial,
                    width,
                    height,
                );
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.input_capture.on_closed(session_id, *barrier_id);
            }
            _ => {}
        }
    }
}

// === ext-transient-output-v1 Dispatch ===

impl Dispatch<ExtTransientOutputManagerV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ExtTransientOutputManagerV1,
        _event: <ExtTransientOutputManagerV1 as wayland_client::Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        // Manager has no events.
    }
}

impl Dispatch<ExtTransientOutputV1, u64> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ExtTransientOutputV1,
        event: ext_transient_output_v1::Event,
        data: &u64,
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        state.transient_output.handle_event(*data, &event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wayland_state_default() {
        let state = WaylandState::default();
        assert!(state.pointer_manager.is_none());
        assert!(state.keyboard_manager.is_none());
        assert!(state.seat.is_none());
        assert!(state.outputs.is_empty());
        assert!(!state.initialized);
    }

    #[test]
    fn test_output_info_to_source_info() {
        let info = OutputInfo {
            global_name: 1,
            name: Some("eDP-1".to_string()),
            description: Some("Built-in Display".to_string()),
            width: 1920,
            height: 1080,
            refresh: 60000,
            x: 1920,
            y: 588,
            done: true,
            ..Default::default()
        };

        let source = info.to_source_info();
        assert_eq!(source.id, 1);
        assert_eq!(source.name, "eDP-1");
        assert_eq!(source.description, "Built-in Display");
        assert_eq!(source.width, 1920);
        assert_eq!(source.height, 1080);
        assert_eq!(source.refresh_rate, 60000);
        // Position must survive the conversion (issue #70: SourceInfo used to have
        // no position fields at all, so every output reported (0, 0) regardless of
        // its actual compositor-layout position).
        assert_eq!(source.x, 1920);
        assert_eq!(source.y, 588);
        // Default scale (no wl_output.scale event received) must be 1, per
        // the protocol's own default, not 0 from a naively-derived Default.
        assert_eq!(source.scale, 1);
    }

    #[test]
    fn test_output_info_scale_survives_to_source_info() {
        let info = OutputInfo {
            global_name: 1,
            width: 3840,
            height: 2160,
            done: true,
            scale: 2,
            ..Default::default()
        };

        assert_eq!(info.to_source_info().scale, 2);
    }

    #[test]
    fn test_two_outputs_get_distinct_source_info() {
        // Regression test for issue #70: two OutputInfo records for two real,
        // distinct outputs must convert to two SourceInfos that actually differ
        // -- proving nothing downstream of OutputInfo collapses them back
        // together. This doesn't cover the actual root cause (the startup
        // binding loop rebinding the same wl_output for every global_name,
        // fixed in WaylandConnection::detect_and_bind_globals) since that needs
        // a live compositor connection; it guards the data-shape half of the
        // bug, which is testable in isolation.
        let first = OutputInfo {
            global_name: 53,
            name: Some("DP-3".to_string()),
            width: 2560,
            height: 1440,
            refresh: 120_000,
            x: 4480,
            y: 0,
            done: true,
            ..Default::default()
        };
        let second = OutputInfo {
            global_name: 54,
            name: Some("DP-1".to_string()),
            width: 3440,
            height: 1440,
            refresh: 120_000,
            x: 5920,
            y: 588,
            done: true,
            ..Default::default()
        };

        let a = first.to_source_info();
        let b = second.to_source_info();

        assert_ne!(a.id, b.id);
        assert_ne!(a.name, b.name);
        assert_ne!(a.width, b.width);
        assert_ne!((a.x, a.y), (b.x, b.y));
    }

    #[test]
    fn test_get_sources_filters_incomplete() {
        let state = WaylandState::default();
        // No outputs, no sources
        assert!(state.get_sources().is_empty());
    }

    #[test]
    fn test_get_input_capture_zones_filters_incomplete() {
        let state = WaylandState::default();
        // No outputs, no zones
        assert_eq!(
            state.get_input_capture_zones(),
            Vec::<InputCaptureZone>::new()
        );
    }

    #[test]
    fn test_output_info_zone_geometry() {
        let info = OutputInfo {
            global_name: 1,
            width: 2560,
            height: 1440,
            x: 1920,
            y: 0,
            done: true,
            ..Default::default()
        };
        let zone = crate::types::InputCaptureZone {
            width: info.width,
            height: info.height,
            x: info.x,
            y: info.y,
        };
        assert_eq!(zone.width, 2560);
        assert_eq!(zone.height, 1440);
        assert_eq!(zone.x, 1920);
        assert_eq!(zone.y, 0);
    }
}
