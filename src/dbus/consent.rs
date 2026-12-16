//! Explicit consent for screen capture and remote control.
//!
//! A source picker chooses what to capture, but choosing is not consent, and
//! an input-only `RemoteDesktop` session never reaches a picker at all. `Start`
//! therefore asks the user through the desktop's standard Access dialog
//! (`org.freedesktop.impl.portal.Access`, served by xdg-desktop-portal-gtk
//! unless `XDP_GENERIC_ACCESS_SERVICE` names another backend) before it
//! creates any capture or input context.

use std::collections::HashMap;

use tokio::sync::{oneshot, watch};
use zbus::{ObjectPath, OwnedVariant, Variant, fdo};

use crate::{
    session::SourceOffer,
    types::{DeviceTypes, SourceInfo},
};

const DEFAULT_ACCESS_SERVICE: &str = "org.freedesktop.impl.portal.desktop.gtk";
const ACCESS_PATH: &str = "/org/freedesktop/portal/desktop";
const ACCESS_INTERFACE: &str = "org.freedesktop.impl.portal.Access";
const REQUEST_INTERFACE: &str = "org.freedesktop.impl.portal.Request";

/// An Access dialog choice: id, label, values (empty for a checkbox), initial.
type AccessChoice = (String, String, Vec<(String, String)>, String);

/// The portal backend whose Access dialog asks for consent, and whether
/// `Start` asks at all.
///
/// The frontend doesn't route a backend's own calls, so the backend names
/// the Access implementation itself: xdg-desktop-portal-gtk by default, or
/// the well-known name in `XDP_GENERIC_ACCESS_SERVICE`, such as COSMIC's
/// `org.freedesktop.impl.portal.desktop.cosmic`. If that service is missing,
/// `Start` fails rather than starting without asking.
///
/// A machine nobody sits at (a headless desktop, a kiosk, a VM driven by
/// another program) has no one to answer a dialog. For it, and only for it,
/// `XDP_GENERIC_CONSENT=off` skips the dialog. Nothing else turns consent off:
/// a misspelled value, an invalid service name and an empty value all ask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AccessService {
    /// The well-known bus name of the Access implementation.
    name: String,
    /// Whether `Start` asks the user first. Only `XDP_GENERIC_CONSENT=off` clears it.
    ask: bool,
}

impl Default for AccessService {
    fn default() -> Self {
        Self {
            name: DEFAULT_ACCESS_SERVICE.to_string(),
            ask: true,
        }
    }
}

impl AccessService {
    /// Read `XDP_GENERIC_ACCESS_SERVICE` and `XDP_GENERIC_CONSENT`.
    ///
    /// Logs a warning, once per process, when consent is off.
    pub(crate) fn from_env() -> Self {
        let service = Self::parse(std::env::var("XDP_GENERIC_ACCESS_SERVICE").ok().as_deref())
            .with_consent(std::env::var("XDP_GENERIC_CONSENT").ok().as_deref());
        if !service.ask {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                tracing::warn!(
                    "XDP_GENERIC_CONSENT=off: ScreenCast and RemoteDesktop sessions start without \
                     asking the user, so any program that can reach this portal can capture the \
                     screen and send input. Use it only where no one is there to answer a dialog"
                );
            });
        }
        service
    }

    /// A well-known bus name, or the default for an unset, empty or invalid
    /// value. Every choice still asks: an invalid value can't turn consent off.
    pub(super) fn parse(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            None | Some("") => Self::default(),
            Some(name) if zbus::names::WellKnownName::try_from(name).is_ok() => Self {
                name: name.to_string(),
                ask: true,
            },
            Some(other) => {
                tracing::warn!(
                    value = other,
                    default = DEFAULT_ACCESS_SERVICE,
                    "XDP_GENERIC_ACCESS_SERVICE is not a well-known bus name, using the default"
                );
                Self::default()
            }
        }
    }

    /// Apply a `XDP_GENERIC_CONSENT` value. Only `off` (any case, trimmed)
    /// stops `Start` from asking; unset, empty, `ask` and anything else, such as
    /// `false`, `0` or a typo, keep asking, so a mistake never removes the check.
    pub(super) fn with_consent(mut self, value: Option<&str>) -> Self {
        match value.map(str::trim) {
            Some(setting) if setting.eq_ignore_ascii_case("off") => self.ask = false,
            None | Some("") => {}
            Some(setting) if setting.eq_ignore_ascii_case("ask") => {}
            Some(other) => {
                tracing::warn!(
                    value = other,
                    "XDP_GENERIC_CONSENT is neither \"ask\" nor \"off\", so the user is still asked"
                );
            }
        }
        self
    }
}

/// What a session gets when nobody is asked: every offered source if a picker
/// or a restore grant chose them, otherwise the first one, as 2.0.1 selected.
fn unasked_selection(offer: Option<&SourceOffer>) -> Vec<SourceInfo> {
    offer.map_or_else(Vec::new, |offer| {
        if offer.preselect_all {
            offer.sources.clone()
        } else {
            offer.sources.first().cloned().into_iter().collect()
        }
    })
}

/// Ask the user to allow `offer`'s sources and `devices` for one session.
///
/// Returns the sources the user allowed, empty without an offer, or `None`
/// if the user denied or dismissed the dialog, or the session ended while it
/// was open. An ended session closes the dialog.
///
/// # Errors
///
/// Fails if the Access dialog can't be shown or answers malformed choices.
#[expect(
    clippy::too_many_arguments,
    reason = "the dialog needs the connection, the service, the request's three identifiers, what \
              is offered, the devices and the session's lifetime, all from D-Bus method arguments"
)]
pub(crate) async fn request_access(
    connection: &zbus::Connection,
    service: &AccessService,
    handle: &ObjectPath<'_>,
    app_id: &str,
    parent_window: &str,
    offer: Option<&SourceOffer>,
    devices: DeviceTypes,
    mut lifetime: watch::Receiver<()>,
) -> fdo::Result<Option<Vec<SourceInfo>>> {
    let sources = offer.map_or(&[][..], |offer| offer.sources.as_slice());
    let multiple = offer.is_some_and(|offer| offer.multiple);
    let preselect_all = offer.is_some_and(|offer| offer.preselect_all);
    if ended(&lifetime) || (sources.is_empty() && !devices.any()) {
        return Ok(None);
    }
    if !service.ask {
        return Ok(Some(unasked_selection(offer)));
    }

    let mut options: HashMap<&str, Variant<'static>> = HashMap::new();
    options.insert("modal", Variant::from(true));
    options.insert("deny_label", Variant::from("Deny"));
    options.insert("grant_label", Variant::from("Allow"));
    let choices = source_choices(sources, multiple, preselect_all);
    if !choices.is_empty() {
        options.insert("choices", Variant::from(choices));
    }
    let (title, subtitle, body) = dialog_text(app_id, !sources.is_empty(), devices);

    let (cancel_dialog, mut dialog_cancelled) = oneshot::channel();
    let _cancel_on_drop = CancelDialogOnDrop(Some(cancel_dialog));
    let connection = connection.clone();
    let handle = handle.to_owned();
    let app_id = app_id.to_owned();
    let parent_window = parent_window.to_owned();
    let service = service.name.clone();

    // The task outlives a dropped Start future long enough to close the
    // dialog. It isn't aborted: a D-Bus send cut off midway can leave a
    // partial message on the connection.
    let dialog = tokio::spawn(async move {
        let arguments = (
            &handle,
            app_id.as_str(),
            parent_window.as_str(),
            title,
            subtitle.as_str(),
            body.as_str(),
            &options,
        );
        let access = connection.call_method(
            Some(service.as_str()),
            ACCESS_PATH,
            Some(ACCESS_INTERFACE),
            "AccessDialog",
            &arguments,
        );
        tokio::pin!(access);
        tokio::select! {
            biased;
            reply = &mut access => reply.map(Some),
            _ = &mut dialog_cancelled => {
                let close = connection.call_method(
                    Some(service.as_str()),
                    handle.as_str(),
                    Some(REQUEST_INTERFACE),
                    "Close",
                    &(),
                );
                tokio::pin!(close);
                // Keep polling the dialog call until Close has been sent, so
                // Close can't reach the dialog before the call that opens it.
                let closed = tokio::select! {
                    biased;
                    _ = &mut access => close.await,
                    closed = &mut close => closed,
                };
                if let Err(error) = closed {
                    tracing::warn!(%error, "Could not close a cancelled Access dialog");
                }
                Ok(None)
            }
        }
    });

    let reply = tokio::select! {
        biased;
        () = session_ended(&mut lifetime) => return Ok(None),
        reply = dialog => reply
            .map_err(|error| fdo::Error::Failed(format!("Access dialog task failed: {error}")))?
            .map_err(|error| fdo::Error::Failed(format!("Access dialog failed: {error}")))?,
    };
    let Some(reply) = reply else {
        return Ok(None);
    };
    if ended(&lifetime) {
        return Ok(None);
    }
    let (response, results): (u32, HashMap<String, OwnedVariant>) = reply
        .body()
        .deserialize()
        .map_err(|error| fdo::Error::Failed(format!("Invalid Access dialog reply: {error}")))?;
    let selected = validate_response(response, results, sources.len(), multiple)?;
    Ok(selected.map(|indices| {
        indices
            .into_iter()
            .map(|index| sources[index].clone())
            .collect()
    }))
}

/// The dialog's title, subtitle and body for a request from `app_id`.
fn dialog_text(
    app_id: &str,
    sharing: bool,
    devices: DeviceTypes,
) -> (&'static str, String, String) {
    let title = match (sharing, devices.any()) {
        (true, true) => "Allow screen sharing and remote control?",
        (true, false) => "Allow screen sharing?",
        (false, _) => "Allow remote control?",
    };
    let subtitle = if app_id.is_empty() {
        "An application that did not provide an application ID is requesting access.".to_string()
    } else {
        format!("Application ID: {app_id}")
    };
    let control = |requested: bool| {
        if requested {
            "Allow control"
        } else {
            "Not requested"
        }
    };
    let body = format!(
        "{}\n\nKeyboard (typing): {}\nPointer (mouse movement and clicks): {}\nTouchscreen input: {}\n\nOnly allow access if you trust this application. Access lasts for this session only.",
        if sharing {
            "Share only what is selected below."
        } else {
            "No screen sharing is requested."
        },
        control(devices.keyboard),
        control(devices.pointer),
        control(devices.touchscreen),
    );
    (title, subtitle, body)
}

/// Closes the dialog when the authorization is dropped before it is answered.
struct CancelDialogOnDrop(Option<oneshot::Sender<()>>);

impl Drop for CancelDialogOnDrop {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}

/// Whether the session behind `lifetime` is gone.
fn ended(lifetime: &watch::Receiver<()>) -> bool {
    lifetime.has_changed().is_err()
}

/// Resolve once the session behind `lifetime` is gone. Nothing is ever sent
/// on it, so only the sender's drop ends the wait.
async fn session_ended(lifetime: &mut watch::Receiver<()>) {
    while lifetime.changed().await.is_ok() {}
}

fn source_choices(
    sources: &[SourceInfo],
    multiple: bool,
    preselect_all: bool,
) -> Vec<AccessChoice> {
    if multiple {
        return sources
            .iter()
            .enumerate()
            .map(|(index, source)| {
                let initial = preselect_all || index == 0;
                (
                    format!("source_{index}"),
                    source_label(source),
                    Vec::new(),
                    initial.to_string(),
                )
            })
            .collect();
    }
    if sources.is_empty() {
        return Vec::new();
    }
    let values = sources
        .iter()
        .enumerate()
        .map(|(index, source)| (format!("source_{index}"), source_label(source)))
        .collect();
    vec![(
        "source".to_string(),
        "Share".to_string(),
        values,
        "source_0".to_string(),
    )]
}

fn source_label(source: &SourceInfo) -> String {
    if source.description.is_empty() || source.description == source.name {
        format!("{} ({}×{})", source.name, source.width, source.height)
    } else {
        format!(
            "{} — {} ({}×{})",
            source.name, source.description, source.width, source.height
        )
    }
}

/// The offered sources a granted Access dialog chose, or `None` if access
/// was not granted or nothing was chosen.
fn validate_response(
    response: u32,
    mut results: HashMap<String, OwnedVariant>,
    source_count: usize,
    multiple: bool,
) -> fdo::Result<Option<Vec<usize>>> {
    match response {
        0 => {}
        1 | 2 => return Ok(None),
        _ => {
            return Err(fdo::Error::Failed(
                "Unknown Access dialog response code".to_string(),
            ));
        }
    }
    let expected = if multiple {
        source_count
    } else {
        usize::from(source_count != 0)
    };
    let returned: Vec<(String, String)> = match results.remove("choices") {
        Some(value) => value.try_into().map_err(|error| {
            fdo::Error::Failed(format!("Invalid Access dialog choices: {error}"))
        })?,
        None if expected == 0 => Vec::new(),
        None => {
            return Err(fdo::Error::Failed(
                "Access dialog omitted the source choices".to_string(),
            ));
        }
    };
    if returned.len() != expected {
        return Err(fdo::Error::Failed(
            "Access dialog returned incomplete source choices".to_string(),
        ));
    }
    let mut selected = Vec::new();
    for (position, (id, value)) in returned.iter().enumerate() {
        if returned[..position]
            .iter()
            .any(|(previous, _)| previous == id)
        {
            return Err(fdo::Error::Failed(
                "Access dialog returned duplicate source choices".to_string(),
            ));
        }
        if multiple {
            let index = offered_source_index(id, source_count)?;
            match value.as_str() {
                "true" => selected.push(index),
                "false" => {}
                _ => {
                    return Err(fdo::Error::Failed(
                        "Access dialog returned an invalid checkbox value".to_string(),
                    ));
                }
            }
        } else if id == "source" {
            selected.push(offered_source_index(value, source_count)?);
        } else {
            return Err(fdo::Error::Failed(
                "Access dialog returned an unknown source choice".to_string(),
            ));
        }
    }
    if source_count != 0 && selected.is_empty() {
        return Ok(None);
    }
    Ok(Some(selected))
}

fn offered_source_index(id: &str, source_count: usize) -> fdo::Result<usize> {
    id.strip_prefix("source_")
        .filter(|number| {
            number.bytes().all(|byte| byte.is_ascii_digit())
                && !(number.starts_with('0') && *number != "0")
        })
        .and_then(|number| number.parse::<usize>().ok())
        .filter(|index| *index < source_count)
        .ok_or_else(|| {
            fdo::Error::Failed("Access dialog selected a source that was not offered".to_string())
        })
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "deterministic test fixtures")]
mod tests {
    use super::*;
    use crate::types::{CursorMode, SourceType};

    fn sources() -> Vec<SourceInfo> {
        ["eDP-1", "DP-1", "HDMI-A-1"]
            .into_iter()
            .zip(10..)
            .map(|(name, id)| SourceInfo {
                id,
                name: name.to_string(),
                description: format!("Display {id}"),
                width: 1920,
                height: 1080,
                refresh_rate: 60_000,
                x: 0,
                y: 0,
                scale: 1,
                source_type: SourceType::Monitor,
            })
            .collect()
    }

    fn results(choices: &[(&str, &str)]) -> HashMap<String, OwnedVariant> {
        HashMap::from([(
            "choices".to_string(),
            OwnedVariant::try_from(Variant::from(choices.to_vec())).unwrap(),
        )])
    }

    #[test]
    fn single_source_choice_offers_every_source() {
        let choices = source_choices(&sources(), false, false);
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].0, "source");
        assert_eq!(choices[0].3, "source_0");
        assert_eq!(choices[0].2.len(), 3);
        assert!(choices[0].2[1].1.contains("DP-1"));
        assert_eq!(
            validate_response(0, results(&[("source", "source_1")]), 3, false).unwrap(),
            Some(vec![1])
        );
    }

    #[test]
    fn multiple_sources_use_checkboxes_preselected_as_offered() {
        let choices = source_choices(&sources(), true, false);
        assert!(choices.iter().all(|choice| choice.2.is_empty()));
        let initial: Vec<_> = choices.iter().map(|choice| choice.3.as_str()).collect();
        assert_eq!(initial, ["true", "false", "false"]);
        let chosen = source_choices(&sources(), true, true);
        assert!(chosen.iter().all(|choice| choice.3 == "true"));
        assert_eq!(
            validate_response(
                0,
                results(&[
                    ("source_2", "true"),
                    ("source_0", "true"),
                    ("source_1", "false")
                ]),
                3,
                true
            )
            .unwrap(),
            Some(vec![2, 0]),
        );
    }

    #[test]
    fn non_success_response_never_grants_access() {
        for response in [1, 2] {
            assert_eq!(
                validate_response(response, results(&[("source", "source_0")]), 3, false).unwrap(),
                None
            );
        }
        for response in [3, u32::MAX] {
            assert!(
                validate_response(response, results(&[("source", "source_0")]), 3, false).is_err()
            );
        }
    }

    #[test]
    fn missing_or_malformed_choices_are_rejected() {
        assert!(validate_response(0, HashMap::new(), 3, false).is_err());
        assert!(
            validate_response(
                0,
                HashMap::from([("choices".to_string(), OwnedVariant::from(true))]),
                3,
                false
            )
            .is_err()
        );
        assert!(validate_response(0, results(&[]), 3, false).is_err());
        assert!(validate_response(0, results(&[("source_0", "true")]), 3, true).is_err());
    }

    #[test]
    fn unknown_duplicate_or_invalid_choices_are_rejected() {
        assert!(validate_response(0, results(&[("other", "source_0")]), 3, false).is_err());
        for id in [
            "source_3",
            "source_01",
            "source_+1",
            "source_-1",
            "source_",
            "DP-1",
        ] {
            assert!(validate_response(0, results(&[("source", id)]), 3, false).is_err());
        }
        let duplicate = results(&[
            ("source_0", "true"),
            ("source_0", "false"),
            ("source_2", "true"),
        ]);
        assert!(validate_response(0, duplicate, 3, true).is_err());
        let invalid = results(&[
            ("source_0", "yes"),
            ("source_1", "false"),
            ("source_2", "false"),
        ]);
        assert!(validate_response(0, invalid, 3, true).is_err());
        let unknown = results(&[
            ("source_0", "true"),
            ("source_1", "false"),
            ("source_3", "false"),
        ]);
        assert!(validate_response(0, unknown, 3, true).is_err());
    }

    #[test]
    fn no_checked_source_cancels_instead_of_using_a_default() {
        let none = results(&[
            ("source_0", "false"),
            ("source_1", "false"),
            ("source_2", "false"),
        ]);
        assert_eq!(validate_response(0, none, 3, true).unwrap(), None);
    }

    #[test]
    fn input_only_consent_has_no_source_choices() {
        assert_eq!(source_choices(&[], false, false).len(), 0);
        assert_eq!(
            validate_response(0, HashMap::new(), 0, false).unwrap(),
            Some(vec![])
        );
        assert_eq!(
            validate_response(0, results(&[]), 0, true).unwrap(),
            Some(vec![])
        );
        assert!(validate_response(0, results(&[("source", "source_0")]), 0, false).is_err());
    }

    #[test]
    fn access_service_takes_a_well_known_name_and_otherwise_the_default() {
        let cosmic = "org.freedesktop.impl.portal.desktop.cosmic";
        assert_eq!(AccessService::parse(Some(cosmic)).name, cosmic);
        for value in [
            None,
            Some(""),
            Some("  "),
            Some(":1.42"),
            Some("not a name"),
        ] {
            assert_eq!(AccessService::parse(value), AccessService::default());
        }
    }

    #[test]
    fn the_user_is_asked_unless_consent_is_deliberately_off() {
        assert!(AccessService::default().ask);
        for value in [
            None,
            Some(""),
            Some("  "),
            Some("ask"),
            Some("ASK"),
            Some("on"),
            Some("true"),
            Some("false"),
            Some("0"),
            Some("no"),
            Some("disabled"),
            Some("of"),
            Some("offf"),
        ] {
            assert!(
                AccessService::default().with_consent(value).ask,
                "{value:?} must keep asking"
            );
        }
        for value in [Some("off"), Some("OFF"), Some(" Off ")] {
            assert!(
                !AccessService::default().with_consent(value).ask,
                "{value:?} turns consent off"
            );
        }
    }

    #[test]
    fn a_service_name_and_the_consent_setting_are_independent() {
        let cosmic = "org.freedesktop.impl.portal.desktop.cosmic";
        let off = AccessService::parse(Some(cosmic)).with_consent(Some("off"));
        assert_eq!(off.name, cosmic);
        assert!(!off.ask);
        let invalid_name = AccessService::parse(Some("not a name")).with_consent(Some("off"));
        assert_eq!(invalid_name.name, DEFAULT_ACCESS_SERVICE);
        assert!(!invalid_name.ask);
    }

    #[test]
    fn nobody_asked_gets_the_first_source_or_the_choice_already_made() {
        let every = SourceOffer {
            sources: sources(),
            multiple: true,
            preselect_all: false,
            cursor_mode: CursorMode::default(),
        };
        let names = |sources: Vec<SourceInfo>| -> Vec<String> {
            sources.into_iter().map(|source| source.name).collect()
        };
        assert_eq!(names(unasked_selection(Some(&every))), ["eDP-1"]);
        let chosen = SourceOffer::chosen(sources()[1..].to_vec(), true, CursorMode::default());
        assert_eq!(
            names(unasked_selection(Some(&chosen))),
            ["DP-1", "HDMI-A-1"]
        );
        assert_eq!(unasked_selection(None).len(), 0);
    }
}
