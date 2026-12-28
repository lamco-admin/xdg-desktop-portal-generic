//! Cursor capture with `ext-image-copy-capture-v1` cursor sessions, for the
//! ScreenCast `Metadata` cursor mode: The cursor isn't painted into the
//! frames, and each stream carries the pointer's position and image beside
//! them.
//!
//! The pointer image is delivered upright, and the position in the content
//! buffer's pixel coordinates, the space the buffer's damage is in.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use lamco_frame_orientation::{FrameTransform, PicturePoint};
use wayland_client::{QueueHandle, protocol::wl_shm};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_cursor_session_v1::ExtImageCopyCaptureCursorSessionV1,
    ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1,
    ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
};

use super::{
    dispatch::WaylandState, ext_capture::BufferConstraints, pacing::Schedule,
    screencopy::ShmFrameBuffer,
};

/// Events of a stream's cursor session.
#[derive(Debug, Clone, Copy)]
pub struct CursorSessionKey(pub u32);

/// Events of the capture session that produces a stream's cursor images, and of
/// its frames.
#[derive(Debug, Clone, Copy)]
pub struct CursorImageKey(pub u32);

/// The pointer's image, upright, as premultiplied BGRA rows with no padding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorImage {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `width * height * 4` bytes of premultiplied BGRA.
    pub pixels: Arc<[u8]>,
    /// The pointer's active point, in this image's pixels.
    pub hotspot: (i32, i32),
}

/// What a frame says about the pointer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameCursor {
    /// Whether the pointer is over the captured source. When it isn't, the
    /// other fields say nothing.
    pub inside: bool,
    /// The hotspot's position in the frame buffer's pixel coordinates. It can
    /// be negative or past the buffer's size near the edges.
    pub position: (i32, i32),
    /// The pointer's image, once it has been captured.
    pub image: Option<Arc<CursorImage>>,
    /// Changes whenever the image or its hotspot does, so a consumer can tell
    /// a new image from one it already has.
    pub image_serial: u64,
}

impl FrameCursor {
    /// The pointer isn't over the captured source.
    pub(super) fn outside() -> Self {
        Self {
            inside: false,
            position: (0, 0),
            image: None,
            image_serial: 0,
        }
    }
}

/// One stream's cursor session and what it has said so far.
pub(super) struct CursorCapture {
    session: ExtImageCopyCaptureCursorSessionV1,
    capture: ExtImageCopyCaptureSessionV1,
    constraints: BufferConstraints,
    buffer: Option<ShmFrameBuffer>,
    frame: Option<ExtImageCopyCaptureFrameV1>,
    /// The pending frame's `transform`.
    transform: FrameTransform,
    inside: bool,
    /// Whether a `position` has come since the last `enter`, which precedes it.
    positioned: bool,
    /// The hotspot's position as the session sends it, in the upright picture.
    position: (i32, i32),
    /// `hotspot` events take effect at the next frame's `ready`.
    pending_hotspot: Option<(i32, i32)>,
    hotspot: (i32, i32),
    image: Option<Arc<CursorImage>>,
    serial: u64,
    /// Set when the image capture failed or has nothing to copy, until the
    /// cursor next changes.
    waiting: bool,
    stopped: bool,
    /// When the next image may be asked for. A compositor may hold a frame
    /// until the pointer's image changes, but none has to: cosmic-comp answers
    /// each request at once, and asking again on every answer made a loop of
    /// captures as fast as the two could talk (bug 229).
    schedule: Schedule,
}

impl CursorCapture {
    /// Wrap a new cursor session and its image capture session.
    pub(super) fn new(
        session: ExtImageCopyCaptureCursorSessionV1,
        capture: ExtImageCopyCaptureSessionV1,
    ) -> Self {
        Self {
            session,
            capture,
            constraints: BufferConstraints::default(),
            buffer: None,
            frame: None,
            transform: FrameTransform::Upright,
            inside: false,
            positioned: false,
            position: (0, 0),
            pending_hotspot: None,
            hotspot: (0, 0),
            image: None,
            serial: 0,
            waiting: false,
            stopped: false,
            schedule: Schedule::new(Instant::now()),
        }
    }

    /// The pointer as a content frame of `width` by `height` pixels, declared
    /// `transform`, carries it.
    pub(super) fn snapshot(
        &self,
        transform: FrameTransform,
        width: u32,
        height: u32,
    ) -> FrameCursor {
        FrameCursor {
            inside: self.inside && self.positioned,
            position: buffer_position(self.position, transform, width, height),
            image: self.image.clone(),
            image_serial: self.serial,
        }
    }

    pub(super) fn on_enter(&mut self) {
        self.inside = true;
        self.waiting = false;
    }

    pub(super) fn on_leave(&mut self) {
        self.inside = false;
        self.positioned = false;
    }

    pub(super) fn on_position(&mut self, x: i32, y: i32) {
        self.position = (x, y);
        self.positioned = true;
        self.waiting = false;
    }

    pub(super) fn on_hotspot(&mut self, x: i32, y: i32) {
        self.pending_hotspot = Some((x, y));
    }

    pub(super) fn constraints_mut(&mut self) -> &mut BufferConstraints {
        // A new set of constraints starts after `done`.
        if self.constraints.done {
            self.constraints = BufferConstraints::default();
        }
        &mut self.constraints
    }

    pub(super) fn on_constraints_done(&mut self) {
        self.constraints.done = true;
        self.waiting = false;
        if let Some(frame) = self.frame.take() {
            frame.destroy();
        }
    }

    pub(super) fn on_stopped(&mut self) {
        self.stopped = true;
        if let Some(frame) = self.frame.take() {
            frame.destroy();
        }
    }

    pub(super) fn on_frame_transform(&mut self, transform: FrameTransform) {
        self.transform = transform;
    }

    /// The image frame failed. Changed constraints bring a new `done`; anything
    /// else waits for the cursor to change, since asking again at once would
    /// fail the same way.
    pub(super) fn on_frame_failed(&mut self, constraints_changed: bool) {
        if let Some(frame) = self.frame.take() {
            frame.destroy();
        }
        self.waiting = true;
        if constraints_changed {
            self.buffer = None;
        }
    }

    /// Take the captured image. Returns whether the image or hotspot changed.
    pub(super) fn on_frame_ready(&mut self) -> bool {
        if let Some(frame) = self.frame.take() {
            frame.destroy();
        }
        if let Some(hotspot) = self.pending_hotspot.take() {
            self.hotspot = hotspot;
        }
        let Some(buffer) = &mut self.buffer else {
            return false;
        };
        buffer.capture_finished();
        let format = &buffer.format;
        let image = upright_image(
            &buffer.read_pixels(),
            (format.width, format.height, format.stride),
            format.format,
            self.transform,
            self.hotspot,
        );
        self.transform = FrameTransform::Upright;
        if self.image.as_deref() == Some(&image) {
            return false;
        }
        self.image = Some(Arc::new(image));
        self.serial += 1;
        true
    }

    /// Ask for the next cursor image when there's none pending. The compositor
    /// answers when the image changes.
    pub(super) fn request_image(
        &mut self,
        node_id: u32,
        shm: &wayland_client::protocol::wl_shm::WlShm,
        qh: &QueueHandle<WaylandState>,
        interval: Duration,
    ) {
        if !self.wants_image() {
            return;
        }
        let now = Instant::now();
        if !self.schedule.try_at(now) {
            return;
        }
        let Some(format) = self.constraints.pick_format() else {
            return;
        };
        let fits = self.buffer.as_ref().is_some_and(|buffer| {
            buffer.format.width == format.width
                && buffer.format.height == format.height
                && buffer.format.format_raw == format.format_raw
        });
        if !fits {
            match ShmFrameBuffer::new(shm, qh, &format) {
                Ok(buffer) => self.buffer = Some(buffer),
                Err(e) => {
                    tracing::warn!(node_id, error = %e, "No buffer for the cursor image");
                    self.waiting = true;
                    return;
                }
            }
        }
        let Some(buffer) = &mut self.buffer else {
            return;
        };
        let frame = self.capture.create_frame(qh, CursorImageKey(node_id));
        frame.attach_buffer(&buffer.buffer);
        if let Some((width, height)) = buffer.begin_capture() {
            frame.damage_buffer(0, 0, width, height);
        }
        frame.capture();
        self.frame = Some(frame);
        self.schedule.issued(now, interval);
    }

    /// Whether an image could be asked for now, were it time.
    fn wants_image(&self) -> bool {
        !self.stopped && !self.waiting && self.frame.is_none() && self.constraints.done
    }

    /// Whether a request that waited for its time may go at `now`.
    pub(super) fn image_overdue(&self, now: Instant) -> bool {
        self.wants_image() && self.schedule.is_overdue(now)
    }

    /// When a request that waits for its time is due, if one waits.
    pub(super) fn image_wakeup(&self) -> Option<Instant> {
        self.wants_image().then(|| self.schedule.wakeup()).flatten()
    }
}

impl Drop for CursorCapture {
    fn drop(&mut self) {
        if let Some(frame) = self.frame.take() {
            frame.destroy();
        }
        self.capture.destroy();
        self.session.destroy();
    }
}

/// The cursor session's position, which is in the upright picture, in the
/// pixel coordinates of a `width` by `height` buffer declared `transform`.
fn buffer_position(
    position: (i32, i32),
    transform: FrameTransform,
    width: u32,
    height: u32,
) -> (i32, i32) {
    let (upright_width, upright_height) = transform.inverse().output_extent(width, height);
    let point = transform.map_point(
        PicturePoint {
            x: position.0,
            y: position.1,
        },
        upright_width,
        upright_height,
    );
    (point.x, point.y)
}

/// Turn a captured cursor buffer, declared `transform`, into an upright
/// premultiplied BGRA image with its hotspot.
///
/// The protocol gives the hotspot "in buffer coordinates", so it's corrected
/// with the pixels. wlroots up to at least b419b7c3 (2026-12) sends a rotated
/// image with an upright hotspot, which puts the hotspot wrong on a rotated
/// output there. On an unrotated output both readings agree.
fn upright_image(
    data: &[u8],
    (width, height, stride): (u32, u32, u32),
    format: wl_shm::Format,
    transform: FrameTransform,
    hotspot: (i32, i32),
) -> CursorImage {
    let correction = transform.inverse();
    let (out_width, out_height) = correction.output_extent(width, height);
    let mut pixels = vec![0_u8; out_width as usize * out_height as usize * 4];
    let swap = matches!(format, wl_shm::Format::Abgr8888 | wl_shm::Format::Xbgr8888);
    let opaque = matches!(format, wl_shm::Format::Xrgb8888 | wl_shm::Format::Xbgr8888);

    for y in 0..height {
        for x in 0..width {
            let from = y as usize * stride as usize + x as usize * 4;
            let Some(source) = data.get(from..from + 4) else {
                continue;
            };
            let mut pixel = [source[0], source[1], source[2], source[3]];
            if swap {
                pixel.swap(0, 2);
            }
            if opaque {
                pixel[3] = 0xff;
            }
            let to = correction.map_point(point(x, y), width, height);
            let index = (to.y as usize * out_width as usize + to.x as usize) * 4;
            pixels[index..index + 4].copy_from_slice(&pixel);
        }
    }

    // A hotspot is a point between pixels, as wlroots maps a hardware cursor's:
    // (0, 0) is the image's corner, so it turns onto a corner.
    let hotspot = correction.map_point(
        PicturePoint {
            x: hotspot.0,
            y: hotspot.1,
        },
        width + 1,
        height + 1,
    );
    CursorImage {
        width: out_width,
        height: out_height,
        pixels: pixels.into(),
        hotspot: (hotspot.x, hotspot.y),
    }
}

fn point(x: u32, y: u32) -> PicturePoint {
    PicturePoint {
        x: i32::try_from(x).unwrap_or(i32::MAX),
        y: i32::try_from(y).unwrap_or(i32::MAX),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 3 by 2 image whose pixels are numbered in reading order.
    fn numbered() -> Vec<u8> {
        (0_u8..6).flat_map(|n| [n, 0, 0, 0xff]).collect()
    }

    fn numbers(image: &CursorImage) -> Vec<u8> {
        image.pixels.chunks(4).map(|p| p[0]).collect()
    }

    #[test]
    fn an_upright_buffer_is_copied_as_it_is() {
        let image = upright_image(
            &numbered(),
            (3, 2, 12),
            wl_shm::Format::Argb8888,
            FrameTransform::Upright,
            (1, 0),
        );
        assert_eq!((image.width, image.height, image.hotspot), (3, 2, (1, 0)));
        assert_eq!(numbers(&image), [0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn a_turned_buffer_is_turned_back_with_its_hotspot() {
        // Declared 90: The buffer is the picture turned a quarter counter-clockwise, so
        // correcting it turns it clockwise.
        let image = upright_image(
            &numbered(),
            (3, 2, 12),
            wl_shm::Format::Argb8888,
            FrameTransform::Turned90,
            (2, 0),
        );
        assert_eq!((image.width, image.height), (2, 3));
        assert_eq!(numbers(&image), [3, 0, 4, 1, 5, 2]);
        assert_eq!(image.hotspot, (2, 2));
    }

    #[test]
    fn every_transform_round_trips() {
        for transform in FrameTransform::ALL {
            let once = upright_image(
                &numbered(),
                (3, 2, 12),
                wl_shm::Format::Argb8888,
                transform,
                (2, 1),
            );
            let back = upright_image(
                &once.pixels,
                (once.width, once.height, once.width * 4),
                wl_shm::Format::Argb8888,
                transform.inverse(),
                once.hotspot,
            );
            assert_eq!(numbers(&back), [0, 1, 2, 3, 4, 5], "{transform:?}");
            assert_eq!(back.hotspot, (2, 1), "{transform:?}");
        }
    }

    #[test]
    fn channel_order_and_opacity_come_from_the_format() {
        let data = [10, 20, 30, 40];
        let one = |format| {
            upright_image(&data, (1, 1, 4), format, FrameTransform::Upright, (0, 0))
                .pixels
                .to_vec()
        };
        assert_eq!(one(wl_shm::Format::Argb8888), [10, 20, 30, 40]);
        assert_eq!(one(wl_shm::Format::Xrgb8888), [10, 20, 30, 255]);
        assert_eq!(one(wl_shm::Format::Abgr8888), [30, 20, 10, 40]);
        assert_eq!(one(wl_shm::Format::Xbgr8888), [30, 20, 10, 255]);
    }

    #[test]
    fn a_position_is_mapped_into_the_buffer() {
        // A 1920x1080 output turned 90: The buffer is 1080x1920.
        assert_eq!(
            buffer_position((0, 0), FrameTransform::Turned90, 1080, 1920),
            (0, 1919)
        );
        assert_eq!(
            buffer_position((5, 7), FrameTransform::Upright, 1920, 1080),
            (5, 7)
        );
        for transform in FrameTransform::ALL {
            // The buffer of a 6x4 picture.
            let (width, height) = transform.output_extent(6, 4);
            let (x, y) = buffer_position((1, 2), transform, width, height);
            let back = transform
                .inverse()
                .map_point(PicturePoint { x, y }, width, height);
            assert_eq!((back.x, back.y), (1, 2), "{transform:?}");
        }
    }
}
