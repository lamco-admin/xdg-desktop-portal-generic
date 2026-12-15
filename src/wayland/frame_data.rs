//! A frame's pixels as capture delivers them, and the shared-memory buffers
//! lent to the direct frame channel.
//!
//! The compositor writes into a pool buffer and the channel's consumer reads
//! that memory itself; dropping the frame gives the buffer back.

use std::{
    collections::{HashMap, VecDeque},
    fmt,
    ops::{Deref, DerefMut},
    sync::{Arc, Mutex, PoisonError},
};

use super::screencopy::BufferFormatInfo;
use crate::pipewire::{Lend, Mapping, Memory};

/// The most buffers one capture lends its consumer. With all of them held,
/// frames are copied into memory of their own.
const BUFFERS: usize = 4;

/// Buffers dropped by the consumer: Each one's id, and whether it was written
/// to.
type Returns = Arc<Mutex<Vec<(u64, bool)>>>;

/// A frame's pixels. It reads and writes as a byte slice.
///
/// A frame on the direct channel may be the very memory the compositor wrote,
/// which goes back to capture when this is dropped. A consumer that keeps
/// frames gets copies once a few are held; one that needs a `Vec` takes
/// [`Self::into_vec`].
pub struct FrameData(Data);

enum Data {
    Owned(Vec<u8>),
    Lent {
        memory: Arc<Mapping>,
        id: u64,
        written: bool,
        returns: Returns,
    },
}

impl FrameData {
    /// The pixels as a `Vec`: Moved out, or copied from lent memory.
    #[must_use]
    pub fn into_vec(mut self) -> Vec<u8> {
        match &mut self.0 {
            Data::Owned(data) => std::mem::take(data),
            Data::Lent { .. } => self.to_vec(),
        }
    }

    /// Whether these are the compositor's own bytes, lent until dropped.
    #[must_use]
    pub fn is_lent(&self) -> bool {
        matches!(self.0, Data::Lent { .. })
    }
}

impl Deref for FrameData {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match &self.0 {
            Data::Owned(data) => data,
            // SAFETY: the mapping lives as long as `memory`, and the pool lends
            // the buffer to nothing else until this is dropped.
            #[expect(unsafe_code, reason = "reading lent shared memory")]
            Data::Lent { memory, .. } => unsafe {
                std::slice::from_raw_parts(memory.data(), memory.size())
            },
        }
    }
}

impl DerefMut for FrameData {
    fn deref_mut(&mut self) -> &mut [u8] {
        match &mut self.0 {
            Data::Owned(data) => data,
            Data::Lent {
                memory, written, ..
            } => {
                *written = true;
                // SAFETY: as for `deref`, and `&mut self` is the only way here.
                #[expect(unsafe_code, reason = "writing lent shared memory")]
                unsafe {
                    std::slice::from_raw_parts_mut(memory.data(), memory.size())
                }
            }
        }
    }
}

impl Drop for FrameData {
    fn drop(&mut self) {
        if let Data::Lent {
            id,
            written,
            returns,
            ..
        } = &self.0
        {
            returns
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((*id, *written));
        }
    }
}

impl AsRef<[u8]> for FrameData {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl AsMut<[u8]> for FrameData {
    fn as_mut(&mut self) -> &mut [u8] {
        self
    }
}

impl From<Vec<u8>> for FrameData {
    fn from(data: Vec<u8>) -> Self {
        Self(Data::Owned(data))
    }
}

/// As [`FrameData::into_vec`].
impl From<FrameData> for Vec<u8> {
    fn from(data: FrameData) -> Self {
        data.into_vec()
    }
}

impl Default for FrameData {
    fn default() -> Self {
        Vec::new().into()
    }
}

/// A clone is a copy of its own: A lent buffer has one holder.
impl Clone for FrameData {
    fn clone(&self) -> Self {
        self.to_vec().into()
    }
}

impl fmt::Debug for FrameData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameData")
            .field("len", &self.len())
            .field("lent", &self.is_lent())
            .finish()
    }
}

/// The buffers one capture lends the direct channel.
#[derive(Debug, Default)]
pub(super) struct DirectPool {
    /// The width, height, stride and format the buffers are for.
    layout: Option<(u32, u32, u32, u32)>,
    /// Changes when the buffers are replaced.
    generation: u64,
    memory: HashMap<u64, Arc<Mapping>>,
    free: VecDeque<u64>,
    /// The id the next buffer gets. Ids aren't reused, so a buffer dropped
    /// after its layout went isn't taken for another.
    next_id: u64,
    returns: Returns,
}

impl DirectPool {
    /// A buffer for a frame of `format`, or `Copy` when the consumer holds all
    /// of them. `written` is told each returned buffer the consumer wrote to.
    pub(super) fn lend(&mut self, format: &BufferFormatInfo, mut written: impl FnMut(u64)) -> Lend {
        let layout = (
            format.width,
            format.height,
            format.stride,
            format.format_raw,
        );
        if self.layout != Some(layout) {
            self.layout = Some(layout);
            self.generation += 1;
            self.memory.clear();
            self.free.clear();
        }
        let returned =
            std::mem::take(&mut *self.returns.lock().unwrap_or_else(PoisonError::into_inner));
        for (id, was_written) in returned {
            if self.memory.contains_key(&id) {
                if was_written {
                    written(id);
                }
                self.free.push_back(id);
            }
        }
        let id = match self.free.pop_front() {
            Some(id) => id,
            None if self.memory.len() < BUFFERS => {
                let size = u64::from(format.stride) * u64::from(format.height);
                let Some(memory) = usize::try_from(size)
                    .ok()
                    .and_then(|size| Mapping::new(size).ok())
                else {
                    return Lend::Copy;
                };
                self.next_id += 1;
                self.memory.insert(self.next_id, Arc::new(memory));
                self.next_id
            }
            None => return Lend::Copy,
        };
        self.memory
            .get(&id)
            .map_or(Lend::Copy, |memory| Lend::Buffer {
                id,
                generation: self.generation,
                memory: Memory::Shared(Arc::clone(memory)),
            })
    }

    /// Buffer `id` holds a finished frame: It's the consumer's until dropped.
    pub(super) fn frame(&self, id: u64) -> FrameData {
        self.memory
            .get(&id)
            .map_or_else(FrameData::default, |memory| {
                FrameData(Data::Lent {
                    memory: Arc::clone(memory),
                    id,
                    written: false,
                    returns: Arc::clone(&self.returns),
                })
            })
    }

    /// Nothing was delivered from buffer `id`.
    pub(super) fn give_back(&mut self, id: u64) {
        if self.memory.contains_key(&id) {
            self.free.push_back(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(width: u32) -> BufferFormatInfo {
        BufferFormatInfo {
            format: wayland_client::protocol::wl_shm::Format::Xrgb8888,
            format_raw: 1,
            width,
            height: 2,
            stride: width * 4,
        }
    }

    fn lent(pool: &mut DirectPool, width: u32) -> Option<u64> {
        match pool.lend(&format(width), |_| {}) {
            Lend::Buffer { id, .. } => Some(id),
            _ => None,
        }
    }

    #[test]
    fn a_dropped_frame_gives_its_buffer_back() {
        let mut pool = DirectPool::default();
        let first = lent(&mut pool, 4).expect("a buffer");
        let frame = pool.frame(first);
        assert!(frame.is_lent());
        assert_eq!(frame.len(), 32);
        assert_ne!(lent(&mut pool, 4), Some(first), "still held");
        drop(frame);
        assert_eq!(lent(&mut pool, 4), Some(first));
    }

    #[test]
    fn a_consumer_holding_every_buffer_gets_copies() {
        let mut pool = DirectPool::default();
        let held: Vec<_> = (0..BUFFERS)
            .map(|_| {
                let id = lent(&mut pool, 4).expect("a buffer");
                pool.frame(id)
            })
            .collect();
        assert_eq!(lent(&mut pool, 4), None);
        drop(held);
        assert!(lent(&mut pool, 4).is_some());
    }

    #[test]
    fn only_a_written_buffer_is_reported() {
        let mut pool = DirectPool::default();
        let id = lent(&mut pool, 4).expect("a buffer");
        let mut reported = Vec::new();
        drop(pool.frame(id));
        pool.lend(&format(4), |id| reported.push(id));
        assert_eq!(reported, []);
        pool.give_back(id);
        let mut frame = pool.frame(id);
        frame[0] = 9;
        assert_eq!(frame[0], 9);
        drop(frame);
        pool.lend(&format(4), |id| reported.push(id));
        assert_eq!(reported, [id]);
    }

    #[test]
    fn a_frame_outlives_the_buffers_it_came_from() {
        let mut pool = DirectPool::default();
        let id = lent(&mut pool, 4).expect("a buffer");
        let frame = pool.frame(id);
        let other = lent(&mut pool, 8).expect("a buffer of the new size");
        assert_eq!(frame.len(), 32);
        assert_ne!(other, id);
        drop(frame);
        assert_ne!(lent(&mut pool, 8), Some(id), "a buffer of the old size");
    }

    #[test]
    fn into_vec_copies_lent_memory_and_moves_its_own() {
        let mut pool = DirectPool::default();
        let id = lent(&mut pool, 4).expect("a buffer");
        assert_eq!(pool.frame(id).into_vec(), vec![0; 32]);
        let owned: FrameData = vec![1, 2].into();
        let pointer = owned.as_ptr();
        let moved = owned.into_vec();
        assert_eq!(moved.as_ptr(), pointer);
    }
}
