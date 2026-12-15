//! What changed between the frames a stream's consumer gets, for its
//! `SPA_META_VideoDamage`.

use crate::types::DamageRect;

/// The changes a buffer reports, in its pixel coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Damage {
    /// Anything may have changed.
    Whole,
    /// Only these rectangles changed; none of them means nothing did.
    Regions(Vec<DamageRect>),
}

/// Past this many rectangles carried over from frames that weren't sent, the
/// whole frame is reported: Tracking them costs more than it saves.
const MAX_CARRIED: usize = 64;

impl Damage {
    /// A frame's damage, where an empty list means the whole frame, as in
    /// [`crate::RawFrame::damage_regions`].
    pub(crate) fn of_frame(regions: &[DamageRect]) -> Self {
        if regions.is_empty() {
            Self::Whole
        } else {
            Self::Regions(regions.to_vec())
        }
    }

    pub(crate) fn nothing() -> Self {
        Self::Regions(Vec::new())
    }

    /// Add what `other` changed, for a buffer that stands for both.
    pub(crate) fn add(&mut self, other: &Self) {
        match (&mut *self, other) {
            (Self::Regions(mine), Self::Regions(theirs))
                if mine.len() + theirs.len() <= MAX_CARRIED =>
            {
                mine.extend_from_slice(theirs);
            }
            _ => *self = Self::Whole,
        }
    }

    /// The rectangles to write where there's room for `capacity` of them,
    /// inside a `width` by `height` frame. When there are more, the last one is
    /// the bounding box of those that don't fit.
    pub(crate) fn rectangles(&self, width: u32, height: u32, capacity: usize) -> Vec<DamageRect> {
        if capacity == 0 {
            return Vec::new();
        }
        let width = i32::try_from(width).unwrap_or(i32::MAX);
        let height = i32::try_from(height).unwrap_or(i32::MAX);
        let mut rectangles: Vec<DamageRect> = match self {
            Self::Whole => vec![DamageRect {
                x: 0,
                y: 0,
                width,
                height,
            }],
            Self::Regions(regions) => regions
                .iter()
                .filter_map(|r| clip(r, width, height))
                .collect(),
        };
        if rectangles.len() > capacity {
            let rest = rectangles.split_off(capacity - 1);
            rectangles.extend(rest.into_iter().reduce(|a, b| bounds(&a, &b)));
        }
        rectangles
    }
}

/// The part of `rect` inside the frame, if any.
fn clip(rect: &DamageRect, width: i32, height: i32) -> Option<DamageRect> {
    let x = rect.x.max(0);
    let y = rect.y.max(0);
    let right = rect.x.saturating_add(rect.width).min(width);
    let bottom = rect.y.saturating_add(rect.height).min(height);
    (right > x && bottom > y).then_some(DamageRect {
        x,
        y,
        width: right - x,
        height: bottom - y,
    })
}

/// The smallest rectangle holding both, which are inside the frame.
fn bounds(a: &DamageRect, b: &DamageRect) -> DamageRect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    DamageRect {
        x,
        y,
        width: (a.x + a.width).max(b.x + b.width) - x,
        height: (a.y + a.height).max(b.y + b.height) - y,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: i32, height: i32) -> DamageRect {
        DamageRect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn a_frame_with_no_rectangles_is_wholly_damaged() {
        assert_eq!(
            Damage::of_frame(&[]).rectangles(100, 50, 4),
            [rect(0, 0, 100, 50)]
        );
        assert_eq!(Damage::nothing().rectangles(100, 50, 4).len(), 0);
    }

    #[test]
    fn rectangles_are_clipped_to_the_frame() {
        let damage = Damage::of_frame(&[
            rect(-5, -5, 10, 10),
            rect(90, 40, 50, 50),
            rect(200, 0, 10, 10),
            rect(10, 10, 0, 10),
        ]);
        assert_eq!(
            damage.rectangles(100, 50, 4),
            [rect(0, 0, 5, 5), rect(90, 40, 10, 10)]
        );
    }

    #[test]
    fn what_does_not_fit_becomes_one_bounding_box() {
        let damage = Damage::of_frame(&[rect(0, 0, 1, 1), rect(10, 10, 5, 5), rect(30, 20, 5, 5)]);
        assert_eq!(
            damage.rectangles(100, 50, 2),
            [rect(0, 0, 1, 1), rect(10, 10, 25, 15)]
        );
        assert_eq!(damage.rectangles(100, 50, 1), [rect(0, 0, 35, 25)]);
        assert_eq!(damage.rectangles(100, 50, 0).len(), 0);
    }

    #[test]
    fn damage_carried_over_adds_up_until_it_is_the_whole_frame() {
        let mut carried = Damage::nothing();
        carried.add(&Damage::of_frame(&[rect(0, 0, 1, 1)]));
        carried.add(&Damage::of_frame(&[rect(2, 2, 1, 1)]));
        assert_eq!(
            carried,
            Damage::Regions(vec![rect(0, 0, 1, 1), rect(2, 2, 1, 1)])
        );
        for _ in 0..MAX_CARRIED {
            carried.add(&Damage::of_frame(&[rect(1, 1, 1, 1)]));
        }
        assert_eq!(carried, Damage::Whole);
        carried.add(&Damage::nothing());
        assert_eq!(carried, Damage::Whole);
    }
}
