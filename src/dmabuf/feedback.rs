//! What a compositor takes as DMA-BUFs, as `zwp_linux_dmabuf_feedback_v1` says
//! it: Its main device, and the formats and modifiers of the tranches that
//! target that device.
//!
//! `wlr-screencopy` names only a format for each frame, with no device and no
//! modifiers, so a capture over it asks the compositor's feedback for them.
//! (`ext-image-copy-capture` says both in the session itself.)

/// One entry of the feedback's format table: A DRM format and a modifier that
/// go together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    format: u32,
    modifier: u64,
}

/// The bytes of one entry of the format table: A `u32` format, 4 bytes of
/// padding and a `u64` modifier.
const ENTRY_SIZE: usize = 16;

/// A compositor's DMA-BUF feedback, gathered from its events.
#[derive(Debug, Default, Clone)]
pub(crate) struct Feedback {
    table: Vec<Entry>,
    /// The device the compositor composites on, `dev_t`.
    main_device: Option<u64>,
    /// The tranche being read.
    target: Option<u64>,
    /// Entries a tranche on the main device accepts, in this round of feedback.
    building: Vec<Entry>,
    /// The same, once the round was `done`.
    accepted: Vec<Entry>,
    ready: bool,
}

impl Feedback {
    /// The format table: Entries of 16 bytes.
    pub(crate) fn set_table(&mut self, bytes: &[u8]) {
        self.table = bytes
            .as_chunks::<ENTRY_SIZE>()
            .0
            .iter()
            .map(
                |&[f0, f1, f2, f3, _, _, _, _, m0, m1, m2, m3, m4, m5, m6, m7]| Entry {
                    format: u32::from_ne_bytes([f0, f1, f2, f3]),
                    modifier: u64::from_ne_bytes([m0, m1, m2, m3, m4, m5, m6, m7]),
                },
            )
            .collect();
        self.building.clear();
        self.target = None;
    }

    /// The compositor's main device.
    pub(crate) fn set_main_device(&mut self, bytes: &[u8]) {
        self.main_device = device(bytes);
    }

    /// The device the tranche that follows targets.
    pub(crate) fn set_tranche_target(&mut self, bytes: &[u8]) {
        self.target = device(bytes);
    }

    /// The table entries the tranche that follows has, as `u16` indices.
    pub(crate) fn add_tranche_formats(&mut self, bytes: &[u8]) {
        // Only a tranche on the main device is one buffers are made for.
        if self.target.is_none() || self.target != self.main_device {
            return;
        }
        for &index in bytes.as_chunks::<2>().0 {
            let index = usize::from(u16::from_ne_bytes(index));
            if let Some(entry) = self.table.get(index)
                && !self.building.contains(entry)
            {
                self.building.push(*entry);
            }
        }
    }

    /// All of a round of feedback has been read.
    pub(crate) fn done(&mut self) {
        self.accepted = std::mem::take(&mut self.building);
        self.ready = !self.accepted.is_empty() && self.main_device.is_some();
        self.target = None;
    }

    /// The main device, once there's feedback.
    pub(crate) fn device(&self) -> Option<u64> {
        self.main_device.filter(|_| self.ready)
    }

    /// The modifiers the compositor takes for `format` on its main device.
    pub(crate) fn modifiers_for(&self, format: u32) -> Vec<u64> {
        let mut modifiers = Vec::new();
        for entry in self.accepted.iter().filter(|entry| entry.format == format) {
            if !modifiers.contains(&entry.modifier) {
                modifiers.push(entry.modifier);
            }
        }
        modifiers
    }
}

/// A `dev_t` as an event's array holds it: Native-endian, 8 bytes or 4.
fn device(bytes: &[u8]) -> Option<u64> {
    match bytes.len() {
        8 => bytes.try_into().ok().map(u64::from_ne_bytes),
        4 => bytes
            .try_into()
            .ok()
            .map(|bytes| u64::from(u32::from_ne_bytes(bytes))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dmabuf::{ARGB8888, XRGB8888};

    fn table(entries: &[(u32, u64)]) -> Vec<u8> {
        entries
            .iter()
            .flat_map(|(format, modifier)| {
                let mut entry = Vec::new();
                entry.extend_from_slice(&format.to_ne_bytes());
                entry.extend_from_slice(&[0; 4]);
                entry.extend_from_slice(&modifier.to_ne_bytes());
                entry
            })
            .collect()
    }

    fn indices(indices: &[u16]) -> Vec<u8> {
        indices.iter().flat_map(|i| i.to_ne_bytes()).collect()
    }

    #[test]
    fn a_tranche_on_the_main_device_gives_its_formats_and_modifiers() {
        let mut feedback = Feedback::default();
        feedback.set_table(&table(&[
            (XRGB8888, 0),
            (XRGB8888, 7),
            (ARGB8888, 0),
            (XRGB8888, 9),
        ]));
        feedback.set_main_device(&100_u64.to_ne_bytes());
        // A tranche for scanout on another device isn't ours.
        feedback.set_tranche_target(&200_u64.to_ne_bytes());
        feedback.add_tranche_formats(&indices(&[3]));
        feedback.set_tranche_target(&100_u64.to_ne_bytes());
        feedback.add_tranche_formats(&indices(&[0, 1, 2]));
        assert_eq!(feedback.device(), None, "not until the round is done");
        feedback.done();
        assert_eq!(feedback.device(), Some(100));
        assert_eq!(feedback.modifiers_for(XRGB8888), [0, 7]);
        assert_eq!(feedback.modifiers_for(ARGB8888), [0]);
        assert!(matches!(feedback.modifiers_for(1).as_slice(), []));
    }

    #[test]
    fn a_new_round_replaces_the_last() {
        let mut feedback = Feedback::default();
        feedback.set_table(&table(&[(XRGB8888, 0), (XRGB8888, 7)]));
        feedback.set_main_device(&100_u64.to_ne_bytes());
        feedback.set_tranche_target(&100_u64.to_ne_bytes());
        feedback.add_tranche_formats(&indices(&[0, 1]));
        feedback.done();
        feedback.set_table(&table(&[(XRGB8888, 7)]));
        feedback.set_main_device(&100_u64.to_ne_bytes());
        feedback.set_tranche_target(&100_u64.to_ne_bytes());
        feedback.add_tranche_formats(&indices(&[0]));
        feedback.done();
        assert_eq!(feedback.modifiers_for(XRGB8888), [7]);
    }

    #[test]
    fn an_index_past_the_table_and_a_short_entry_are_ignored() {
        let mut feedback = Feedback::default();
        let mut bytes = table(&[(XRGB8888, 0)]);
        bytes.extend_from_slice(&[1, 2, 3]);
        feedback.set_table(&bytes);
        feedback.set_main_device(&100_u64.to_ne_bytes());
        feedback.set_tranche_target(&100_u64.to_ne_bytes());
        feedback.add_tranche_formats(&indices(&[0, 5, 9]));
        feedback.done();
        assert_eq!(feedback.modifiers_for(XRGB8888), [0]);
    }

    #[test]
    fn no_tranche_on_the_main_device_is_no_feedback() {
        let mut feedback = Feedback::default();
        feedback.set_table(&table(&[(XRGB8888, 0)]));
        feedback.set_main_device(&100_u64.to_ne_bytes());
        feedback.set_tranche_target(&200_u64.to_ne_bytes());
        feedback.add_tranche_formats(&indices(&[0]));
        feedback.done();
        assert_eq!(feedback.device(), None);
    }

    #[test]
    fn a_device_is_four_bytes_or_eight() {
        assert_eq!(device(&5_u32.to_ne_bytes()), Some(5));
        assert_eq!(device(&5_u64.to_ne_bytes()), Some(5));
        assert_eq!(device(&[1, 2, 3]), None);
    }
}
