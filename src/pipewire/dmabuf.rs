//! Negotiating DMA-BUF buffers with a stream's consumer.
//!
//! A compositor says which formats and modifiers it writes DMA-BUFs in; the
//! stream offers those, a consumer narrows the modifiers to the ones it can
//! import, and the stream settles on one by allocating a test buffer: The
//! driver picks the modifier it likes best from what's left. The buffers that
//! follow are allocated with that modifier.
//!
//! Every step that can fail drops back to shared memory, which is always
//! offered beside DMA-BUF.

use std::{collections::HashMap, rc::Rc, sync::Arc};

use libspa::{
    pod::{self, Pod, PodPropFlags, Value, deserialize::PodDeserializer},
    utils::{Choice, ChoiceEnum, ChoiceFlags, Id},
};

use super::{buffers::BufferLayout, stream::PipeWireVideoStream};
use crate::{
    dmabuf::{self, DmaBuffer, GbmDevice},
    error::PortalError,
};

/// What the compositor takes as DMA-BUFs for a stream's pictures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DmabufOffer {
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// The device buffers are allocated on (`dev_t`).
    pub(crate) device: u64,
    /// Each DRM format and the modifiers the compositor takes for it.
    pub(crate) formats: Vec<(u32, Vec<u64>)>,
}

/// A format the stream offers as DMA-BUFs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OfferedFormat {
    /// The SPA format a consumer sees: Screen content is opaque, so the
    /// formats with alpha are offered as the ones that ignore it.
    pub(super) spa: u32,
    /// The DRM format the buffers are made as, which the compositor takes.
    pub(super) drm: u32,
    pub(super) modifiers: Vec<u64>,
    /// How many planes a buffer of each modifier has, as a test allocation
    /// showed.
    pub(super) planes: HashMap<u64, usize>,
}

/// The formats an offer comes to: `BGRx` and `RGBx` where the compositor has
/// their DRM formats, each as the one without alpha if there is one.
pub(super) fn offered_formats(offer: &DmabufOffer) -> Vec<OfferedFormat> {
    let modifiers_of = |drm: u32| {
        offer
            .formats
            .iter()
            .find(|(format, modifiers)| *format == drm && !modifiers.is_empty())
            .map(|(_, modifiers)| modifiers.clone())
    };
    [
        (
            libspa::sys::SPA_VIDEO_FORMAT_BGRx,
            [dmabuf::XRGB8888, dmabuf::ARGB8888],
        ),
        (
            libspa::sys::SPA_VIDEO_FORMAT_RGBx,
            [dmabuf::XBGR8888, dmabuf::ABGR8888],
        ),
    ]
    .into_iter()
    .filter_map(|(spa, candidates)| {
        candidates.into_iter().find_map(|drm| {
            modifiers_of(drm).map(|modifiers| OfferedFormat {
                spa,
                drm,
                modifiers,
                planes: HashMap::new(),
            })
        })
    })
    .collect()
}

/// The modifiers a format carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FormatModifiers {
    pub(super) values: Vec<u64>,
    /// The consumer left the choice to the stream.
    pub(super) fixate: bool,
}

/// The modifiers of a negotiated format, or `None` for one without: Shared
/// memory.
pub(super) fn negotiated_modifiers(format: &Pod) -> Option<FormatModifiers> {
    let object = format.as_object().ok()?;
    let prop = object.find_prop(Id(libspa::sys::SPA_FORMAT_VIDEO_modifier))?;
    let (_, value) = PodDeserializer::deserialize_any_from(prop.value().as_bytes()).ok()?;
    let mut values = Vec::new();
    let mut add = |value: i64| {
        let value = value.cast_unsigned();
        if !values.contains(&value) {
            values.push(value);
        }
    };
    match value {
        Value::Long(value) => add(value),
        Value::Choice(pod::ChoiceValue::Long(Choice(_, choice))) => match choice {
            ChoiceEnum::None(value) => add(value),
            ChoiceEnum::Enum {
                default,
                alternatives,
            } => {
                add(default);
                alternatives.into_iter().for_each(add);
            }
            ChoiceEnum::Range { default, .. } | ChoiceEnum::Step { default, .. } => add(default),
            ChoiceEnum::Flags { default, flags } => {
                add(default);
                flags.into_iter().for_each(add);
            }
        },
        _ => return None,
    }
    (!values.is_empty()).then(|| FormatModifiers {
        values,
        fixate: prop.flags().contains(PodPropFlags::DONT_FIXATE),
    })
}

/// The `modifier` property of an offered format: One value, which is fixed, or
/// several, which the consumer narrows and the stream fixes.
pub(super) fn modifier_property(modifiers: &[u64]) -> Option<pod::Property> {
    let value = match modifiers {
        [] => return None,
        [one] => Value::Long(one.cast_signed()),
        [first, ..] => Value::Choice(pod::ChoiceValue::Long(Choice(
            ChoiceFlags::empty(),
            ChoiceEnum::Enum {
                default: first.cast_signed(),
                alternatives: modifiers.iter().map(|m| m.cast_signed()).collect(),
            },
        ))),
    };
    let mut flags = pod::PropertyFlags::MANDATORY;
    if modifiers.len() > 1 {
        flags |= pod::PropertyFlags::DONT_FIXATE;
    }
    Some(pod::Property {
        key: libspa::sys::SPA_FORMAT_VIDEO_modifier,
        flags,
        value,
    })
}

/// The buffer param for dma-buf buffers of `planes` blocks.
pub(super) fn buffers_pod(planes: usize) -> Option<Vec<u8>> {
    use libspa::pod::serialize::PodSerializer;

    let property = |key, value| pod::Property {
        key,
        flags: pod::PropertyFlags::empty(),
        value,
    };
    let mut buffer = Vec::new();
    PodSerializer::serialize(
        &mut std::io::Cursor::new(&mut buffer),
        &Value::Object(pod::Object {
            type_: libspa::sys::SPA_TYPE_OBJECT_ParamBuffers,
            id: libspa::sys::SPA_PARAM_Buffers,
            properties: vec![
                property(
                    libspa::sys::SPA_PARAM_BUFFERS_buffers,
                    Value::Choice(pod::ChoiceValue::Int(Choice(
                        ChoiceFlags::empty(),
                        ChoiceEnum::Range {
                            default: 4,
                            min: 2,
                            max: 8,
                        },
                    ))),
                ),
                property(
                    libspa::sys::SPA_PARAM_BUFFERS_blocks,
                    Value::Int(i32::try_from(planes).ok()?),
                ),
                property(
                    libspa::sys::SPA_PARAM_BUFFERS_dataType,
                    Value::Choice(pod::ChoiceValue::Int(Choice(
                        ChoiceFlags::empty(),
                        ChoiceEnum::Flags {
                            default: 1 << libspa::sys::SPA_DATA_DmaBuf,
                            flags: vec![],
                        },
                    ))),
                ),
            ],
        }),
    )
    .ok()?;
    Some(buffer)
}

/// The modifiers to let the driver choose among: Those of a buffer with one
/// plane, when the consumer takes any. A modifier with an auxiliary plane, a
/// compression one as AMD's DCC, is what the driver likes best, but consumers
/// stumble on it (GStreamer's `glupload` rejects the buffer) and encoders import
/// it least well; a consumer that takes only those still gets them.
fn prefer_one_plane(candidates: &[u64], planes: &HashMap<u64, usize>) -> Vec<u64> {
    let single: Vec<u64> = candidates
        .iter()
        .copied()
        .filter(|modifier| planes.get(modifier) == Some(&1))
        .collect();
    if single.is_empty() {
        candidates.to_vec()
    } else {
        single
    }
}

/// What the stream settled on with its consumer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Fixated {
    pub(super) drm: u32,
    pub(super) modifier: u64,
    pub(super) planes: usize,
    pub(super) width: u32,
    pub(super) height: u32,
}

/// A stream's DMA-BUF side: What it offers and what it settled on. Shared
/// between the stream and its listener, which run on one thread.
#[derive(Default)]
pub(super) struct DmabufState {
    offer: Option<Arc<DmabufOffer>>,
    formats: Vec<OfferedFormat>,
    gbm: Option<Rc<GbmDevice>>,
    /// The shared-memory format, offered beside the DMA-BUF ones.
    shm_format: Vec<u8>,
    framerate: u32,
    fixated: Option<Fixated>,
}

impl std::fmt::Debug for DmabufState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DmabufState")
            .field("offer", &self.offer)
            .field("fixated", &self.fixated)
            .finish_non_exhaustive()
    }
}

impl DmabufState {
    pub(super) fn new(framerate: u32) -> Self {
        Self {
            framerate,
            ..Self::default()
        }
    }

    /// The shared-memory format the stream offers now.
    pub(super) fn set_shm_format(&mut self, pod: Vec<u8>) {
        self.shm_format = pod;
    }

    /// What the compositor takes now, or nothing. Opens the device buffers are
    /// allocated on, anew for each offer: A compositor that moves to another
    /// device must not keep the old one. Returns whether DMA-BUFs are on offer
    /// after it.
    pub(super) fn set_offer(&mut self, offer: Option<Arc<DmabufOffer>>) -> bool {
        self.offer = None;
        self.formats.clear();
        self.gbm = None;
        let Some(offer) = offer else {
            self.fixated = None;
            return false;
        };
        let formats = offered_formats(&offer);
        // Buffers already made stay what the consumer settled on while the
        // compositor still takes it.
        if let Some(fixated) = self.fixated
            && !formats.iter().any(|format| {
                format.drm == fixated.drm && format.modifiers.contains(&fixated.modifier)
            })
        {
            self.fixated = None;
        }
        if formats.is_empty() {
            self.fixated = None;
            return false;
        }
        let Some(node) = dmabuf::render_node_of(offer.device) else {
            tracing::debug!(
                device = offer.device,
                "No render node for the DMA-BUF device"
            );
            self.fixated = None;
            return false;
        };
        let gbm = match GbmDevice::open(&node) {
            Ok(gbm) => gbm,
            Err(e) => {
                tracing::info!(error = %e, "DMA-BUF buffers aren't offered");
                self.fixated = None;
                return false;
            }
        };
        // What the compositor takes is no promise that the device allocates it,
        // as on a virtual GPU: Offer only what a test buffer comes of.
        let formats: Vec<OfferedFormat> = formats
            .into_iter()
            .filter_map(|mut format| {
                let mut planes = HashMap::new();
                format.modifiers.retain(|modifier| {
                    gbm.allocate(offer.width, offer.height, format.drm, &[*modifier])
                        .map(|test| planes.insert(*modifier, test.planes.len()))
                        .is_ok()
                });
                format.planes = planes;
                (!format.modifiers.is_empty()).then_some(format)
            })
            .collect();
        if formats.is_empty() {
            tracing::info!(
                device = %node.display(),
                "The device allocates none of the DMA-BUFs the compositor takes"
            );
            self.fixated = None;
            return false;
        }
        tracing::debug!(
            formats = formats.len(),
            modifiers = formats.iter().map(|f| f.modifiers.len()).sum::<usize>(),
            offered = ?formats
                .iter()
                .map(|f| (format!("{:#010x}", f.drm), f.modifiers.iter().map(|m| format!("{m:#x}")).collect::<Vec<_>>()))
                .collect::<Vec<_>>(),
            "Offering DMA-BUFs"
        );
        self.gbm = Some(gbm);
        self.offer = Some(offer);
        self.formats = formats;
        true
    }

    /// The formats to offer, DMA-BUF first so a consumer that can import takes
    /// them, then the shared-memory format.
    pub(super) fn enum_formats(&self) -> Vec<Vec<u8>> {
        let mut pods = self.dma_pods(None);
        if !self.shm_format.is_empty() {
            pods.push(self.shm_format.clone());
        }
        pods
    }

    /// The shared-memory format alone.
    pub(super) fn shm_only(&self) -> Vec<Vec<u8>> {
        vec![self.shm_format.clone()]
    }

    fn dma_pods(&self, fixed: Option<(u32, u64)>) -> Vec<Vec<u8>> {
        let Some(offer) = &self.offer else {
            return Vec::new();
        };
        self.formats
            .iter()
            .filter_map(|format| {
                let modifiers = match fixed {
                    Some((spa, modifier)) if spa == format.spa => vec![modifier],
                    Some(_) => return None,
                    None => format.modifiers.clone(),
                };
                PipeWireVideoStream::build_video_format_pod(
                    BufferLayout {
                        width: offer.width,
                        height: offer.height,
                        format: format.spa,
                    },
                    self.framerate,
                    Some(&modifiers),
                )
            })
            .collect()
    }

    /// The consumer left the modifier to the stream: Allocate a test buffer
    /// from `candidates` to see which the driver picks, and say what to offer
    /// next: That format with the one modifier first, then everything.
    pub(super) fn choose(
        &mut self,
        spa: u32,
        candidates: &[u64],
    ) -> Result<Vec<Vec<u8>>, PortalError> {
        let (gbm, offer, format) = self.parts(spa)?;
        let candidates = prefer_one_plane(candidates, &format.planes);
        let test = gbm.allocate(offer.width, offer.height, format.drm, &candidates)?;
        tracing::debug!(
            candidates = candidates.len(),
            chosen = format!("{:#x}", test.modifier),
            planes = test.planes.len(),
            "Chose a DMA-BUF modifier"
        );
        let mut pods = self.dma_pods(Some((spa, test.modifier)));
        if pods.is_empty() {
            return Err(PortalError::PipeWire(
                "DMA-BUF: no format to fix".to_string(),
            ));
        }
        pods.extend(self.enum_formats());
        Ok(pods)
    }

    /// The consumer settled on `modifier` for `spa`: Note what buffers are to
    /// be, and how many planes they have.
    pub(super) fn fix(&mut self, spa: u32, modifier: u64) -> Result<Fixated, PortalError> {
        let (gbm, offer, format) = self.parts(spa)?;
        let test = gbm.allocate(offer.width, offer.height, format.drm, &[modifier])?;
        let fixated = Fixated {
            drm: format.drm,
            modifier: test.modifier,
            planes: test.planes.len(),
            width: offer.width,
            height: offer.height,
        };
        tracing::debug!(
            drm = format!("{:#010x}", fixated.drm),
            modifier = format!("{:#x}", fixated.modifier),
            planes = fixated.planes,
            width = fixated.width,
            height = fixated.height,
            "Stream buffers are DMA-BUFs"
        );
        self.fixated = Some(fixated);
        Ok(fixated)
    }

    /// The consumer didn't take DMA-BUFs.
    pub(super) fn unfix(&mut self) {
        self.fixated = None;
    }

    pub(super) fn fixated(&self) -> Option<Fixated> {
        self.fixated
    }

    /// A new buffer of what was fixed.
    pub(super) fn allocate(&self) -> Result<DmaBuffer, PortalError> {
        let (Some(fixated), Some(gbm)) = (self.fixated, &self.gbm) else {
            return Err(PortalError::PipeWire("DMA-BUF: nothing fixed".to_string()));
        };
        gbm.allocate(
            fixated.width,
            fixated.height,
            fixated.drm,
            &[fixated.modifier],
        )
    }

    fn parts(
        &self,
        spa: u32,
    ) -> Result<(&Rc<GbmDevice>, &Arc<DmabufOffer>, &OfferedFormat), PortalError> {
        let missing = || PortalError::PipeWire("DMA-BUF: no such format offered".to_string());
        let format = self
            .formats
            .iter()
            .find(|format| format.spa == spa)
            .ok_or_else(missing)?;
        let (Some(gbm), Some(offer)) = (&self.gbm, &self.offer) else {
            return Err(missing());
        };
        Ok((gbm, offer, format))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dmabuf::{ABGR8888, ARGB8888, MODIFIER_INVALID, MODIFIER_LINEAR, XRGB8888};

    fn offer(formats: Vec<(u32, Vec<u64>)>) -> DmabufOffer {
        DmabufOffer {
            width: 64,
            height: 32,
            device: 0,
            formats,
        }
    }

    fn layout() -> BufferLayout {
        BufferLayout {
            width: 64,
            height: 32,
            format: libspa::sys::SPA_VIDEO_FORMAT_BGRx,
        }
    }

    #[test]
    fn a_format_without_alpha_is_offered_as_itself() {
        let formats = offered_formats(&offer(vec![
            (ARGB8888, vec![MODIFIER_LINEAR]),
            (XRGB8888, vec![MODIFIER_LINEAR, 7]),
        ]));
        assert_eq!(
            formats,
            [OfferedFormat {
                spa: libspa::sys::SPA_VIDEO_FORMAT_BGRx,
                drm: XRGB8888,
                modifiers: vec![MODIFIER_LINEAR, 7],
                planes: HashMap::new(),
            }]
        );
    }

    #[test]
    fn a_format_with_alpha_alone_is_offered_without_it() {
        let formats = offered_formats(&offer(vec![
            (ABGR8888, vec![MODIFIER_INVALID]),
            (0x3231_564e, vec![0]),
        ]));
        assert_eq!(formats.len(), 1);
        assert_eq!(formats[0].spa, libspa::sys::SPA_VIDEO_FORMAT_RGBx);
        assert_eq!(formats[0].drm, ABGR8888);
    }

    #[test]
    fn a_modifier_with_one_plane_is_preferred_to_one_with_an_auxiliary_plane() {
        let planes = HashMap::from([(0, 1), (7, 2), (9, 1)]);
        assert_eq!(prefer_one_plane(&[7, 9, 0], &planes), [9, 0]);
        // A consumer that takes only the two-plane one still gets it, and so
        // does one whose modifiers weren't probed.
        assert_eq!(prefer_one_plane(&[7], &planes), [7]);
        assert_eq!(prefer_one_plane(&[5], &planes), [5]);
    }

    #[test]
    fn a_format_with_no_modifiers_isnt_offered() {
        assert!(matches!(
            offered_formats(&offer(vec![(XRGB8888, vec![])])).as_slice(),
            []
        ));
    }

    #[test]
    fn modifiers_round_trip_through_a_format_pod() {
        let build = |modifiers: &[u64]| {
            PipeWireVideoStream::build_video_format_pod(layout(), 60, Some(modifiers))
                .expect("a pod")
        };
        let several = build(&[MODIFIER_LINEAR, 0x0100_0000_0000_0001, MODIFIER_INVALID]);
        let read =
            negotiated_modifiers(Pod::from_bytes(&several).expect("a pod")).expect("modifiers");
        assert_eq!(
            read.values,
            [MODIFIER_LINEAR, 0x0100_0000_0000_0001, MODIFIER_INVALID]
        );
        assert!(
            read.fixate,
            "several modifiers are left for the stream to fix"
        );

        let one = build(&[0x0100_0000_0000_0001]);
        let read = negotiated_modifiers(Pod::from_bytes(&one).expect("a pod")).expect("modifiers");
        assert_eq!(read.values, [0x0100_0000_0000_0001]);
        assert!(!read.fixate);
    }

    #[test]
    fn a_format_without_modifiers_is_shared_memory() {
        let pod = PipeWireVideoStream::build_video_format_pod(layout(), 60, None).expect("a pod");
        assert!(negotiated_modifiers(Pod::from_bytes(&pod).expect("a pod")).is_none());
    }

    #[test]
    fn the_buffer_param_asks_for_a_block_per_plane() {
        let pod = buffers_pod(2).expect("a pod");
        let object = Pod::from_bytes(&pod)
            .expect("a pod")
            .as_object()
            .expect("an object");
        let blocks = object
            .find_prop(Id(libspa::sys::SPA_PARAM_BUFFERS_blocks))
            .expect("blocks")
            .value()
            .get_int()
            .expect("an int");
        assert_eq!(blocks, 2);
    }

    #[test]
    fn nothing_offered_means_shared_memory_alone() {
        let mut state = DmabufState::new(60);
        state.set_shm_format(vec![1, 2, 3]);
        assert!(!state.set_offer(None));
        assert_eq!(state.enum_formats(), [vec![1, 2, 3]]);
        assert!(
            state
                .choose(libspa::sys::SPA_VIDEO_FORMAT_BGRx, &[0])
                .is_err()
        );
        assert!(state.allocate().is_err());
    }
}
