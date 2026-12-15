//! A stream's buffers, shared with capture so the compositor writes straight
//! into what the consumer reads.
//!
//! The stream allocates them (`ALLOC_BUFFERS`) as memfds. The `PipeWire` thread
//! dequeues those the consumer isn't holding and puts them here as free;
//! capture borrows one, has the compositor fill it, and hands it back to be
//! queued.

use std::{
    collections::{HashMap, VecDeque},
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    sync::Arc,
};

use nix::sys::memfd::{MFdFlags, memfd_create};

use crate::{dmabuf::DmaBuffer, error::PortalError};

/// The memory of one buffer, mapped here for frames that are copied into it.
#[derive(Debug)]
pub(crate) struct Mapping {
    fd: OwnedFd,
    data: *mut u8,
    size: usize,
}

// SAFETY: The mapping is valid for as long as the value lives. It's written only
// by whoever holds the buffer: The PipeWire thread while it's dequeued, or the
// compositor through its own mapping of the descriptor while capture borrows it.
#[expect(unsafe_code, reason = "a raw pointer to shared memory")]
unsafe impl Send for Mapping {}
// SAFETY: As above.
#[expect(unsafe_code, reason = "a raw pointer to shared memory")]
unsafe impl Sync for Mapping {}

impl Mapping {
    /// New zeroed memory of `size` bytes.
    pub(crate) fn new(size: usize) -> Result<Self, PortalError> {
        let fail = |what: &str, e: std::io::Error| {
            PortalError::PipeWire(format!("Failed to {what} a frame buffer: {e}"))
        };
        let fd = memfd_create(c"xdp-stream", MFdFlags::MFD_CLOEXEC)
            .map_err(|e| fail("create", e.into()))?;
        let length = i64::try_from(size)
            .map_err(|_| PortalError::PipeWire("Stream buffer too large".to_string()))?;
        nix::unistd::ftruncate(&fd, length).map_err(|e| fail("size", e.into()))?;
        // SAFETY: a new shared mapping of a descriptor of `size` bytes, which
        // is unmapped in Drop.
        #[expect(unsafe_code, reason = "mmap of the buffer's memfd")]
        let data = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                std::os::fd::AsRawFd::as_raw_fd(&fd),
                0,
            )
        };
        if data == libc::MAP_FAILED {
            return Err(fail("map", std::io::Error::last_os_error()));
        }
        Ok(Self {
            fd,
            data: data.cast(),
            size,
        })
    }

    /// The descriptor, for `wl_shm` and the consumer.
    pub(crate) fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    pub(crate) fn data(&self) -> *mut u8 {
        self.data
    }

    pub(crate) fn size(&self) -> usize {
        self.size
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: mapped in `new` with this size, and unused from here on.
        #[expect(unsafe_code, reason = "unmapping the buffer")]
        unsafe {
            libc::munmap(self.data.cast(), self.size);
        }
    }
}

/// The size and pixel format buffers were allocated for: Four bytes a pixel,
/// rows without padding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BufferLayout {
    pub(super) width: u32,
    pub(super) height: u32,
    /// The SPA video format.
    pub(super) format: u32,
}

/// The memory of a stream buffer: Shared memory the consumer maps, or a
/// dma-buf it imports.
#[derive(Debug, Clone)]
pub(crate) enum Memory {
    Shared(Arc<Mapping>),
    Dma(Arc<DmaBuffer>),
}

/// What capture is to fill its next frame into.
#[derive(Debug)]
pub(crate) enum Lend {
    /// This buffer, to hand back once filled or not.
    Buffer {
        id: u64,
        /// Changes when the stream's buffers are replaced.
        generation: u64,
        memory: Memory,
    },
    /// The consumer holds every buffer; capture again once one comes back.
    Wait,
    /// Memory of capture's own: The stream has no buffers the compositor can
    /// write as they are.
    Copy,
}

/// The buffers of one stream that the consumer isn't holding.
#[derive(Debug, Default)]
pub(super) struct BufferPool {
    layout: Option<BufferLayout>,
    /// The negotiated buffers are dma-bufs.
    dma: bool,
    generation: u64,
    memory: HashMap<u64, Memory>,
    /// Dequeued and not lent.
    free: VecDeque<u64>,
    /// Capture waits for one to come free.
    waiting: bool,
}

impl BufferPool {
    /// The consumer negotiated `layout`, with dma-bufs or shared memory, or no
    /// format: The buffers to come are new ones.
    pub(super) fn negotiated(&mut self, layout: Option<BufferLayout>, dma: bool) {
        self.layout = layout;
        self.dma = dma;
        self.generation += 1;
        self.free.clear();
    }

    /// Whether the negotiated buffers are dma-bufs.
    pub(super) fn is_dma(&self) -> bool {
        self.dma
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    pub(super) fn add(&mut self, id: u64, memory: Memory) {
        self.memory.insert(id, memory);
    }

    pub(super) fn remove(&mut self, id: u64) {
        self.memory.remove(&id);
        self.free.retain(|&free| free != id);
    }

    /// Buffer `id` came free. Returns whether capture was waiting for one.
    pub(super) fn free(&mut self, id: u64) -> bool {
        if !self.memory.contains_key(&id) {
            return false;
        }
        if !self.free.contains(&id) {
            self.free.push_back(id);
        }
        std::mem::take(&mut self.waiting)
    }

    /// The free buffer that's been free longest.
    pub(super) fn take(&mut self) -> Option<u64> {
        self.free.pop_front()
    }

    /// Whether no buffer is free for capture.
    pub(super) fn is_empty(&self) -> bool {
        self.free.is_empty()
    }

    pub(super) fn is_waiting(&self) -> bool {
        self.waiting
    }

    /// Lend capture a buffer for a frame of `frame`'s layout with rows of
    /// `stride` bytes.
    pub(super) fn lend(&mut self, frame: BufferLayout, stride: u32) -> Lend {
        let fits = match self.layout {
            // A dma-buf has the stride its driver gave it, and the compositor's
            // formats are the ones it was made from: Only the size must match.
            Some(layout) if self.dma => {
                (layout.width, layout.height) == (frame.width, frame.height)
            }
            Some(layout) => layout == frame && frame.width.checked_mul(4) == Some(stride),
            None => false,
        };
        if !fits {
            return Lend::Copy;
        }
        while let Some(id) = self.take() {
            if let Some(memory) = self.memory.get(&id) {
                return Lend::Buffer {
                    id,
                    generation: self.generation,
                    memory: memory.clone(),
                };
            }
        }
        self.waiting = true;
        Lend::Wait
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAYOUT: BufferLayout = BufferLayout {
        width: 4,
        height: 2,
        format: 8,
    };

    fn pool_with(ids: &[u64]) -> BufferPool {
        let mut pool = BufferPool::default();
        pool.negotiated(Some(LAYOUT), false);
        for &id in ids {
            pool.add(
                id,
                Memory::Shared(Arc::new(Mapping::new(32).expect("mapping"))),
            );
            pool.free(id);
        }
        pool
    }

    fn lent(lend: &Lend) -> u64 {
        match lend {
            Lend::Buffer { id, .. } => *id,
            other => panic!("not lent: {other:?}"),
        }
    }

    #[test]
    fn a_matching_layout_borrows_the_buffer_longest_free() {
        let mut pool = pool_with(&[1, 2]);
        assert_eq!(lent(&pool.lend(LAYOUT, 16)), 1);
        assert_eq!(lent(&pool.lend(LAYOUT, 16)), 2);
        assert!(matches!(pool.lend(LAYOUT, 16), Lend::Wait));
        assert!(pool.is_waiting());
        assert!(pool.free(2), "capture was waiting");
        assert!(!pool.free(1));
        assert_eq!(lent(&pool.lend(LAYOUT, 16)), 2);
    }

    #[test]
    fn another_layout_or_padded_rows_are_copied() {
        let mut pool = pool_with(&[1]);
        let other = BufferLayout {
            format: 7,
            ..LAYOUT
        };
        assert!(matches!(pool.lend(other, 16), Lend::Copy));
        assert!(matches!(pool.lend(LAYOUT, 32), Lend::Copy));
        pool.negotiated(None, false);
        assert!(matches!(pool.lend(LAYOUT, 16), Lend::Copy));
    }

    #[test]
    fn removed_and_replaced_buffers_are_not_lent() {
        let mut pool = pool_with(&[1, 2]);
        pool.remove(1);
        assert!(!pool.free(1));
        assert_eq!(lent(&pool.lend(LAYOUT, 16)), 2);
        let before = pool.generation();
        pool.negotiated(Some(LAYOUT), false);
        assert!(pool.generation() > before);
        assert!(matches!(pool.lend(LAYOUT, 16), Lend::Wait));
    }

    #[test]
    fn a_mapping_is_its_descriptor_and_its_memory() {
        let mapping = Mapping::new(4096).expect("mapping");
        assert_eq!(mapping.size(), 4096);
        let stat = nix::sys::stat::fstat(mapping.fd()).expect("fstat");
        assert_eq!(stat.st_size, 4096);
    }
}
