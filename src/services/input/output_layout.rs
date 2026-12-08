//! The compositor's logical output layout, read on a Wayland connection of the input
//! backend's own.
//!
//! A virtual pointer bound to no output spans the box around every output, shared or not,
//! in logical coordinates. A stream's pixel size isn't its output's logical size when the
//! output is scaled or rotated, and only `zxdg_output_v1` states it exactly.

use std::collections::BTreeMap;

use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_output, wl_registry},
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::{self, ZxdgOutputManagerV1},
    zxdg_output_v1::{self, ZxdgOutputV1},
};

/// An output's place and size in the compositor's logical coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct OutputRect {
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) width: u32,
    pub(super) height: u32,
}

/// The outputs as the compositor currently lays them out.
pub(super) struct OutputLayout {
    queue: EventQueue<Outputs>,
    outputs: Outputs,
}

struct Outputs {
    manager: ZxdgOutputManagerV1,
    /// By the `wl_output` global's registry name, which every client sees alike.
    by_global: BTreeMap<u32, Output>,
}

struct Output {
    wl: wl_output::WlOutput,
    xdg: ZxdgOutputV1,
    position: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
}

impl Output {
    fn rect(&self) -> Option<OutputRect> {
        let ((x, y), (width, height)) = (self.position?, self.size?);
        Some(OutputRect {
            x,
            y,
            width: u32::try_from(width).ok().filter(|w| *w > 0)?,
            height: u32::try_from(height).ok().filter(|h| *h > 0)?,
        })
    }
}

impl Outputs {
    fn add(
        &mut self,
        registry: &wl_registry::WlRegistry,
        global: u32,
        version: u32,
        qh: &QueueHandle<Self>,
    ) {
        let wl: wl_output::WlOutput = registry.bind(global, version.min(3), qh, ());
        let xdg = self.manager.get_xdg_output(&wl, qh, global);
        self.by_global.insert(
            global,
            Output {
                wl,
                xdg,
                position: None,
                size: None,
            },
        );
    }

    fn remove(&mut self, global: u32) {
        let Some(output) = self.by_global.remove(&global) else {
            return;
        };
        output.xdg.destroy();
        if wayland_client::Proxy::version(&output.wl) >= 3 {
            output.wl.release();
        }
    }
}

impl OutputLayout {
    /// Blocking: two Wayland roundtrips. `None` without a Wayland connection or
    /// `zxdg_output_manager_v1`.
    pub(super) fn connect() -> Option<Self> {
        let conn = Connection::connect_to_env().ok()?;
        let (globals, mut queue) = registry_queue_init::<Outputs>(&conn).ok()?;
        let qh = queue.handle();
        let mut outputs = Outputs {
            manager: globals.bind(&qh, 1..=3, ()).ok()?,
            by_global: BTreeMap::new(),
        };
        globals.contents().with_list(|list| {
            for global in list.iter().filter(|g| g.interface == "wl_output") {
                outputs.add(globals.registry(), global.name, global.version, &qh);
            }
        });
        queue.roundtrip(&mut outputs).ok()?;
        Some(Self { queue, outputs })
    }

    /// Takes in what the compositor has sent since the last call, without waiting.
    pub(super) fn refresh(&mut self) {
        // A broken connection leaves the last known layout, and injecting an event on
        // the backend's own connection reports the loss.
        let _ = self.queue.dispatch_pending(&mut self.outputs);
        if let Some(guard) = self.queue.prepare_read() {
            let _ = guard.read();
        }
        let _ = self.queue.dispatch_pending(&mut self.outputs);
        let _ = self.queue.flush();
    }

    pub(super) fn rects(&self) -> Vec<OutputRect> {
        self.outputs
            .by_global
            .values()
            .filter_map(Output::rect)
            .collect()
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Outputs {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "wl_output" => state.add(registry, name, version, qh),
            wl_registry::Event::GlobalRemove { name } => state.remove(name),
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for Outputs {
    fn event(
        _: &mut Self,
        _: &wl_output::WlOutput,
        _: wl_output::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZxdgOutputManagerV1, ()> for Outputs {
    fn event(
        _: &mut Self,
        _: &ZxdgOutputManagerV1,
        _: zxdg_output_manager_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZxdgOutputV1, u32> for Outputs {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.by_global.get_mut(global) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => output.position = Some((x, y)),
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                output.size = Some((width, height));
            }
            _ => {}
        }
    }
}
