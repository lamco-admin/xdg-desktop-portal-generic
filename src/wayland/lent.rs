//! The `wl_buffer`s a capture has for the stream buffers lent to it, so the
//! compositor writes straight into what the stream's consumer reads.

use std::{collections::HashMap, sync::Arc};

use wayland_client::{
    QueueHandle,
    protocol::{wl_buffer::WlBuffer, wl_shm::WlShm},
};

use super::{dispatch::WaylandState, screencopy::BufferFormatInfo};
use crate::{
    pipewire::{Damage, Mapping},
    types::DamageRect,
};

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
    pub(super) fn borrow(
        &mut self,
        shm: &WlShm,
        qh: &QueueHandle<WaylandState>,
        id: u64,
        generation: u64,
        memory: &Arc<Mapping>,
        format: &BufferFormatInfo,
    ) -> (WlBuffer, Vec<DamageRect>) {
        if generation != self.generation {
            self.buffers.clear();
            self.generation = generation;
        }
        let lent = self.buffers.entry(id).or_insert_with(|| {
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
            Lent {
                buffer,
                stale: Damage::Whole,
            }
        });
        let declare = lent
            .stale
            .rectangles(format.width, format.height, DECLARED_MAX);
        (lent.buffer.clone(), declare)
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
