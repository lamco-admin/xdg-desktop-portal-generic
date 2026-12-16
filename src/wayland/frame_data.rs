//! A frame's pixels as capture delivers them, and the buffers lent to the
//! direct frame channel: Shared memory, or GPU buffers for a consumer that
//! asked for them.
//!
//! The compositor writes into a pool buffer and the channel's consumer reads
//! or imports that memory itself; dropping the frame gives the buffer back.

use std::{
    collections::{HashMap, VecDeque},
    fmt,
    ops::{Deref, DerefMut},
    os::fd::{AsFd, BorrowedFd},
    sync::{Arc, Mutex, PoisonError},
};

use super::screencopy::BufferFormatInfo;
use crate::{
    dmabuf::{DmaBuffer, GbmDevice, render_node_of},
    pipewire::{Lend, Mapping, Memory},
};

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

/// A frame the compositor wrote into a GPU buffer, on the direct channel.
///
/// The consumer imports the buffer (an encoder's import, or a GL or Vulkan
/// one); nothing reads it back through the CPU. Dropping the last clone gives
/// the buffer back to capture, so keep it for as long as the GPU uses the
/// buffer. The compositor has finished writing when the frame arrives: The
/// protocol's `ready` says so, so there's no fence to wait for.
#[derive(Clone)]
pub struct DmaFrame(Arc<Held>);

struct Held {
    buffer: Arc<DmaBuffer>,
    device: u64,
    id: u64,
    returns: Returns,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.returns
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((self.id, false));
    }
}

/// One plane of a [`DmaFrame`].
#[derive(Debug, Clone, Copy)]
pub struct DmaPlane<'a> {
    /// The plane's memory. It stays open as long as the frame is held.
    pub fd: BorrowedFd<'a>,
    /// Where the plane starts in the buffer.
    pub offset: u32,
    /// The bytes between the starts of two rows.
    pub stride: u32,
}

impl DmaFrame {
    /// The DRM fourcc of the pixels (`XR24` for BGRx, `AR24` for BGRA).
    #[must_use]
    pub fn fourcc(&self) -> u32 {
        self.0.buffer.fourcc
    }

    /// Width in pixels.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.0.buffer.width
    }

    /// Height in pixels.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.0.buffer.height
    }

    /// The DRM format modifier the driver gave the buffer.
    #[must_use]
    pub fn modifier(&self) -> u64 {
        self.0.buffer.modifier
    }

    /// The `dev_t` of the device the buffer lives on, as the compositor named
    /// it. An importer on another GPU can't take the buffer.
    #[must_use]
    pub fn device(&self) -> u64 {
        self.0.device
    }

    /// The buffer's planes.
    pub fn planes(&self) -> impl ExactSizeIterator<Item = DmaPlane<'_>> {
        self.0.buffer.planes.iter().map(|plane| DmaPlane {
            fd: plane.fd.as_fd(),
            offset: plane.offset,
            stride: plane.stride,
        })
    }
}

impl fmt::Debug for DmaFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DmaFrame")
            .field("fourcc", &format_args!("{:#010x}", self.fourcc()))
            .field("width", &self.width())
            .field("height", &self.height())
            .field("modifier", &format_args!("{:#x}", self.modifier()))
            .field("planes", &self.0.buffer.planes.len())
            .finish()
    }
}

/// A new GPU buffer of `want`. The allocator is opened for the one buffer: A
/// pool makes at most a few of them when a capture starts or changes size, and
/// the buffer's descriptors don't depend on the allocator staying open.
fn allocate_on(want: &DirectDma<'_>) -> Option<DmaBuffer> {
    let Some(node) = render_node_of(want.device) else {
        tracing::warn!(
            device = want.device,
            "No render node for the compositor's device"
        );
        return None;
    };
    let gbm = GbmDevice::open(&node)
        .map_err(|error| tracing::warn!(%error, "Can't open the render node"))
        .ok()?;
    gbm.allocate(want.width, want.height, want.fourcc, want.modifiers)
        .map_err(|error| tracing::warn!(%error, "Can't allocate a GPU buffer"))
        .ok()
}

/// What a frame on the direct channel is to be written into, when the consumer
/// takes GPU buffers.
pub(super) struct DirectDma<'a> {
    /// The `dev_t` the compositor wants the buffers on.
    pub(super) device: u64,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) fourcc: u32,
    /// The modifiers the compositor takes for `fourcc`; the driver picks one.
    pub(super) modifiers: &'a [u64],
}

/// What a capture's next frame can be written into as a GPU buffer: One of
/// the compositor's formats that an importer takes as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DirectDmaOffer {
    pub(super) device: u64,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) fourcc: u32,
    pub(super) modifiers: Vec<u64>,
}

impl DirectDmaOffer {
    /// The first of `XRGB8888` and `ARGB8888` the compositor takes with a
    /// modifier. Other formats (the red-blue swapped ones) would need a
    /// channel swap, which only the CPU does.
    ///
    /// With `importable`, the formats and modifiers the consumer imports, only the
    /// modifiers that are in both lists are used, so that the driver can't pick a layout
    /// (a compressed tiling) the consumer would have to map through the CPU. A format
    /// with none in common isn't offered, and its frames go into memory.
    pub(super) fn of(
        offer: &crate::pipewire::DmabufOffer,
        importable: Option<&[(u32, Vec<u64>)]>,
    ) -> Option<Self> {
        [crate::dmabuf::XRGB8888, crate::dmabuf::ARGB8888]
            .into_iter()
            .find_map(|fourcc| {
                let (_, modifiers) = offer
                    .formats
                    .iter()
                    .find(|(format, modifiers)| *format == fourcc && !modifiers.is_empty())?;
                let modifiers: Vec<u64> = match importable {
                    None => modifiers.clone(),
                    Some(importable) => {
                        let (_, takes) = importable.iter().find(|(format, _)| *format == fourcc)?;
                        modifiers
                            .iter()
                            .copied()
                            .filter(|modifier| takes.contains(modifier))
                            .collect()
                    }
                };
                (!modifiers.is_empty()).then_some(Self {
                    device: offer.device,
                    width: offer.width,
                    height: offer.height,
                    fourcc,
                    modifiers,
                })
            })
    }
}

/// What the pool's buffers are for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Layout {
    /// Width, height, stride and `wl_shm` format.
    Shared(u32, u32, u32, u32),
    /// Width, height, fourcc and the modifiers the buffers were made from.
    Dma(u32, u32, u32, Vec<u64>),
}

/// The buffers one capture lends the direct channel.
#[derive(Debug, Default)]
pub(super) struct DirectPool {
    layout: Option<Layout>,
    /// Changes when the buffers are replaced.
    generation: u64,
    memory: HashMap<u64, Memory>,
    free: VecDeque<u64>,
    /// The id the next buffer gets. Ids aren't reused, so a buffer dropped
    /// after its layout went isn't taken for another.
    next_id: u64,
    returns: Returns,
    /// GPU buffers couldn't be had for this capture: Its frames use memory.
    dma_refused: bool,
    /// The device of the GPU buffers in the pool.
    dma_device: u64,
}

impl DirectPool {
    /// A buffer for a frame of `format`, or `Copy` when the consumer holds all
    /// of them. `written` is told each returned buffer the consumer wrote to.
    pub(super) fn lend(&mut self, format: &BufferFormatInfo, written: impl FnMut(u64)) -> Lend {
        self.prepare(
            Layout::Shared(
                format.width,
                format.height,
                format.stride,
                format.format_raw,
            ),
            written,
        );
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
                self.insert(Memory::Shared(Arc::new(memory)))
            }
            None => return Lend::Copy,
        };
        self.lent(id)
    }

    /// A GPU buffer for a frame of `want`, `Copy` when the consumer holds all
    /// of them, or `None` when this capture can't have GPU buffers and the
    /// frame is to go into shared memory.
    pub(super) fn lend_dma(
        &mut self,
        want: &DirectDma<'_>,
        written: impl FnMut(u64),
    ) -> Option<Lend> {
        if self.dma_refused {
            return None;
        }
        self.prepare(
            Layout::Dma(
                want.width,
                want.height,
                want.fourcc,
                want.modifiers.to_vec(),
            ),
            written,
        );
        let id = match self.free.pop_front() {
            Some(id) => id,
            None if self.memory.len() < BUFFERS => {
                let Some(buffer) = allocate_on(want) else {
                    self.dma_refused = true;
                    return None;
                };
                self.dma_device = want.device;
                self.insert(Memory::Dma(Arc::new(buffer)))
            }
            None => return Some(Lend::Copy),
        };
        Some(self.lent(id))
    }

    /// Start with `layout`: Buffers made for another one go, and buffers the
    /// consumer returned come back.
    fn prepare(&mut self, layout: Layout, mut written: impl FnMut(u64)) {
        if self.layout.as_ref() != Some(&layout) {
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
    }

    fn insert(&mut self, memory: Memory) -> u64 {
        self.next_id += 1;
        self.memory.insert(self.next_id, memory);
        self.next_id
    }

    fn lent(&self, id: u64) -> Lend {
        self.memory
            .get(&id)
            .map_or(Lend::Copy, |memory| Lend::Buffer {
                id,
                generation: self.generation,
                memory: memory.clone(),
            })
    }

    /// Buffer `id` holds a finished frame: It's the consumer's until dropped.
    /// A GPU buffer comes as the second value, with no pixels in the first.
    pub(super) fn frame(&self, id: u64) -> (FrameData, Option<DmaFrame>) {
        match self.memory.get(&id) {
            Some(Memory::Shared(memory)) => (
                FrameData(Data::Lent {
                    memory: Arc::clone(memory),
                    id,
                    written: false,
                    returns: Arc::clone(&self.returns),
                }),
                None,
            ),
            Some(Memory::Dma(buffer)) => (
                FrameData::default(),
                Some(DmaFrame(Arc::new(Held {
                    buffer: Arc::clone(buffer),
                    device: self.dma_device,
                    id,
                    returns: Arc::clone(&self.returns),
                }))),
            ),
            None => (FrameData::default(), None),
        }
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
        let (frame, _) = pool.frame(first);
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
                pool.frame(id).0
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
        drop(pool.frame(id).0);
        pool.lend(&format(4), |id| reported.push(id));
        assert_eq!(reported, []);
        pool.give_back(id);
        let mut frame = pool.frame(id).0;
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
        let frame = pool.frame(id).0;
        let other = lent(&mut pool, 8).expect("a buffer of the new size");
        assert_eq!(frame.len(), 32);
        assert_ne!(other, id);
        drop(frame);
        assert_ne!(lent(&mut pool, 8), Some(id), "a buffer of the old size");
    }

    fn offer(formats: Vec<(u32, Vec<u64>)>) -> crate::pipewire::DmabufOffer {
        crate::pipewire::DmabufOffer {
            width: 64,
            height: 32,
            device: 7,
            formats,
        }
    }

    #[test]
    fn the_offer_takes_xrgb_before_argb_and_nothing_swapped() {
        use crate::dmabuf::{ABGR8888, ARGB8888, XBGR8888, XRGB8888};
        let both = offer(vec![(ARGB8888, vec![0]), (XRGB8888, vec![0, 5])]);
        let chosen = DirectDmaOffer::of(&both, None).expect("an offer");
        assert_eq!(chosen.fourcc, XRGB8888);
        assert_eq!(chosen.modifiers, [0, 5]);
        assert_eq!((chosen.width, chosen.height, chosen.device), (64, 32, 7));

        let only_argb = offer(vec![(ARGB8888, vec![0])]);
        assert_eq!(
            DirectDmaOffer::of(&only_argb, None).map(|o| o.fourcc),
            Some(ARGB8888)
        );

        let swapped = offer(vec![(XBGR8888, vec![0]), (ABGR8888, vec![0])]);
        assert_eq!(DirectDmaOffer::of(&swapped, None), None);

        let no_modifier = offer(vec![(XRGB8888, vec![])]);
        assert_eq!(DirectDmaOffer::of(&no_modifier, None), None);
    }

    #[test]
    fn only_the_layouts_the_consumer_imports_are_offered() {
        use crate::dmabuf::{ARGB8888, XRGB8888};
        const CCS: u64 = 0x0100_0000_0000_0011;
        let compositor = offer(vec![(XRGB8888, vec![CCS, 5, 0]), (ARGB8888, vec![CCS])]);

        // Where both lists have a layout, those are used, in the compositor's order.
        let imports = [(XRGB8888, vec![0, 5, 9])];
        let chosen = DirectDmaOffer::of(&compositor, Some(&imports)).expect("an offer");
        assert_eq!((chosen.fourcc, chosen.modifiers), (XRGB8888, vec![5, 0]));

        // Neither format has a layout in common.
        let imports = [(XRGB8888, vec![9]), (ARGB8888, vec![0])];
        assert_eq!(DirectDmaOffer::of(&compositor, Some(&imports)), None);

        // A consumer that imports nothing gets no GPU buffer.
        assert_eq!(DirectDmaOffer::of(&compositor, Some(&[])), None);
    }

    /// The first render node of this machine, with its `dev_t`.
    fn render_node() -> Option<u64> {
        use std::os::unix::fs::MetadataExt;
        std::fs::read_dir("/dev/dri")
            .ok()?
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("renderD"))
            .find_map(|entry| entry.metadata().ok().map(|meta| meta.rdev()))
    }

    /// What lending a GPU buffer came to.
    #[derive(Debug, PartialEq, Eq)]
    enum Lent {
        /// This machine can't make GPU buffers.
        Unavailable,
        /// The consumer holds them all: The frame goes into memory.
        Memory,
        Gpu(u64),
    }

    fn lent_dma(pool: &mut DirectPool, device: u64) -> Lent {
        let want = DirectDma {
            device,
            width: 64,
            height: 32,
            fourcc: crate::dmabuf::XRGB8888,
            modifiers: &[0],
        };
        match pool.lend_dma(&want, |_| {}) {
            None => Lent::Unavailable,
            Some(Lend::Buffer { id, .. }) => Lent::Gpu(id),
            Some(_) => Lent::Memory,
        }
    }

    #[test]
    fn a_gpu_buffer_frame_gives_its_buffer_back_when_dropped() {
        let Some(device) = render_node() else {
            eprintln!("no render node: Skipped");
            return;
        };
        let mut pool = DirectPool::default();
        let Lent::Gpu(first) = lent_dma(&mut pool, device) else {
            eprintln!("no GPU buffers on this machine: Skipped");
            return;
        };
        let (data, dmabuf) = pool.frame(first);
        let frame = dmabuf.expect("a GPU buffer frame");
        assert!(data.is_empty());
        assert_eq!(
            (frame.width(), frame.height(), frame.fourcc()),
            (64, 32, crate::dmabuf::XRGB8888)
        );
        assert_eq!(frame.device(), device);
        assert!(frame.planes().len() >= 1);
        assert!(frame.planes().all(|plane| plane.stride >= 64 * 4));

        let again = frame.clone();
        drop(frame);
        assert_ne!(lent_dma(&mut pool, device), Lent::Gpu(first), "still held");
        drop(again);
        assert_eq!(lent_dma(&mut pool, device), Lent::Gpu(first));
    }

    #[test]
    fn a_consumer_holding_every_gpu_buffer_gets_memory_frames() {
        let Some(device) = render_node() else {
            return;
        };
        let mut pool = DirectPool::default();
        let mut held = Vec::new();
        for _ in 0..BUFFERS {
            let Lent::Gpu(id) = lent_dma(&mut pool, device) else {
                eprintln!("no GPU buffers on this machine: Skipped");
                return;
            };
            held.extend(pool.frame(id).1);
        }
        assert_eq!(lent_dma(&mut pool, device), Lent::Memory);
        drop(held);
        assert!(matches!(lent_dma(&mut pool, device), Lent::Gpu(_)));
    }

    #[test]
    fn into_vec_copies_lent_memory_and_moves_its_own() {
        let mut pool = DirectPool::default();
        let id = lent(&mut pool, 4).expect("a buffer");
        assert_eq!(pool.frame(id).0.into_vec(), vec![0; 32]);
        let owned: FrameData = vec![1, 2].into();
        let pointer = owned.as_ptr();
        let moved = owned.into_vec();
        assert_eq!(moved.as_ptr(), pointer);
    }
}
