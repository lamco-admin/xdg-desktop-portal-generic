//! The `wl_buffer`s a capture has for the stream buffers lent to it, so the
//! compositor writes straight into what the stream's consumer reads.

use std::{
    collections::{HashMap, hash_map::Entry},
    os::fd::AsFd,
    sync::Arc,
};

use wayland_client::{
    Proxy, QueueHandle,
    protocol::{wl_buffer::WlBuffer, wl_shm::WlShm},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::Flags, zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};

use super::{dispatch::WaylandState, screencopy::BufferFormatInfo};
use crate::{
    dmabuf::DmaBuffer,
    pipewire::{Damage, Mapping, Memory},
    types::DamageRect,
};

/// The globals that turn a stream buffer's memory into a `wl_buffer`.
#[derive(Clone, Copy, Default)]
pub(super) struct Importers<'a> {
    pub(super) shm: Option<&'a WlShm>,
    pub(super) dmabuf: Option<&'a ZwpLinuxDmabufV1>,
}

/// A `wl_buffer` of a stream buffer's shared memory.
fn shared_buffer(
    shm: &WlShm,
    qh: &QueueHandle<WaylandState>,
    memory: &Arc<Mapping>,
    format: &BufferFormatInfo,
) -> WlBuffer {
    let size = i32::try_from(memory.size()).unwrap_or(i32::MAX);
    let side = |value: u32| i32::try_from(value).unwrap_or(i32::MAX);
    let pool = shm.create_pool(memory.fd(), size, qh, ());
    let buffer = pool.create_buffer(
        0,
        side(format.width),
        side(format.height),
        side(format.stride),
        format.format,
        qh,
        (),
    );
    // The buffer keeps the pool's memory.
    pool.destroy();
    buffer
}

/// A `wl_buffer` of a stream buffer's dma-buf, imported all at once: A
/// compositor that can't take it ends the connection with a protocol error, so
/// what's imported is what its session offered.
fn dma_buffer(
    dmabuf: &ZwpLinuxDmabufV1,
    qh: &QueueHandle<WaylandState>,
    buffer: &DmaBuffer,
) -> Option<WlBuffer> {
    // `create_immed` is version 2 of the protocol.
    if dmabuf.version() < 2 {
        return None;
    }
    let side = |value: u32| i32::try_from(value).unwrap_or(i32::MAX);
    let params = dmabuf.create_params(qh, ());
    for (index, plane) in buffer.planes.iter().enumerate() {
        params.add(
            plane.fd.as_fd(),
            u32::try_from(index).ok()?,
            plane.offset,
            plane.stride,
            (buffer.modifier >> 32) as u32,
            buffer.modifier as u32,
        );
    }
    let imported = params.create_immed(
        side(buffer.width),
        side(buffer.height),
        buffer.fourcc,
        Flags::empty(),
        qh,
        (),
    );
    params.destroy();
    Some(imported)
}

/// The most rectangles declared for one buffer before it's declared whole.
const DECLARED_MAX: usize = 16;

#[derive(Debug)]
struct Lent {
    buffer: WlBuffer,
    /// What changed on screen since the compositor last filled it.
    stale: Damage,
}

impl Drop for Lent {
    fn drop(&mut self) {
        self.buffer.destroy();
    }
}

/// One capture's lent buffers, by their id in the stream.
#[derive(Debug, Default)]
pub(super) struct LentBuffers {
    /// The stream's buffer generation these were made for.
    generation: u64,
    buffers: HashMap<u64, Lent>,
}

impl LentBuffers {
    /// The `wl_buffer` of stream buffer `id`, made on first use, and the damage
    /// to declare before capturing into it: What it lacks of the screen, the
    /// whole buffer the first time.
    ///
    /// `None` when the compositor can't be given this memory: The global it
    /// needs isn't there.
    pub(super) fn borrow(
        &mut self,
        importers: Importers<'_>,
        qh: &QueueHandle<WaylandState>,
        id: u64,
        generation: u64,
        memory: &Memory,
        format: &BufferFormatInfo,
    ) -> Option<(WlBuffer, Vec<DamageRect>)> {
        if generation != self.generation {
            self.buffers.clear();
            self.generation = generation;
        }
        let lent = match self.buffers.entry(id) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(new) => {
                let buffer = match memory {
                    Memory::Shared(mapping) => shared_buffer(importers.shm?, qh, mapping, format),
                    Memory::Dma(buffer) => dma_buffer(importers.dmabuf?, qh, buffer)?,
                };
                new.insert(Lent {
                    buffer,
                    stale: Damage::Whole,
                })
            }
        };
        let declare = lent
            .stale
            .rectangles(format.width, format.height, DECLARED_MAX);
        Some((lent.buffer.clone(), declare))
    }

    /// The compositor finished a frame into buffer `into` (`None` for memory of
    /// capture's own), in which `damage` changed: Every other buffer now lacks
    /// it.
    pub(super) fn captured(&mut self, into: Option<u64>, damage: &[DamageRect]) {
        let changed = Damage::of_frame(damage);
        for (&id, lent) in &mut self.buffers {
            if into == Some(id) {
                lent.stale = Damage::nothing();
            } else {
                lent.stale.add(&changed);
            }
        }
    }

    /// Buffer `id` may hold part of a frame: All of it is to be written again.
    pub(super) fn spoiled(&mut self, id: u64) {
        if let Some(lent) = self.buffers.get_mut(&id) {
            lent.stale = Damage::Whole;
        }
    }
}
