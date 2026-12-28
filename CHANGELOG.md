# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [4.2.0] - 2026-12-28

Input for remote desktops on wlroots compositors is more exact: The pointer is on the pixel it's sent to, a
symbol that needs Shift types itself, and a client's Caps Lock and Num Lock can be set. The cursor mode a
client chooses is used, following the pointer's image no longer overloads COSMIC, and a consumer is told when
the compositor goes away. zbus is 6.9.0, which fixes RUSTSEC-2026-0724. Thanks to ParticleG for the cursor
mode and the Shift fixes, and to Gaurav Juvekar for the EIS fix.

### Changed

- **Breaking: `PortalHealthEvent` has a new variant and is `#[non_exhaustive]`.** A `match` on it needs a
  wildcard arm from now on, and a later variant breaks nothing.

### Fixed

- **A screen cast captures the cursor in the mode chosen with its sources.** `cursor_mode` is an
  option of `SelectSources`, but it was read from `Start`'s options, which never carry it, so every
  ScreenCast session embedded the cursor. A RemoteDesktop session with sources didn't read it at
  all. Both now capture with the mode `SelectSources` was given: hidden, embedded or metadata.
- **A keysym that needs Shift types its own symbol.** A keysym the keymap has on a key's shifted
  level, such as `!` or `A`, was sent as that key without Shift, so `!` typed `1` and `A` typed `a`,
  for `NotifyKeyboardKeysym` and for `ei_text`. Shift is now pressed and released around the key's
  press, unless the modifiers already held type the symbol.
- **Typing a character the layout has no key for no longer turns the locks off.** Such a character gets a
  key of its own in a new keymap, and the keyboard's state started over with it, so Caps Lock, Num Lock and
  a modifier held at that moment were forgotten.
- **Following the pointer's image no longer overloads COSMIC.** The next image was asked for as soon as one
  arrived, and cosmic-comp answers at once, so the two went round as fast as they could: a full core, and
  1.67 GB more memory in cosmic-comp after a minute. Images are now asked for no more often than cursor
  updates go out. Sway answers only when the image changes and was never affected.
- **The pointer is on the pixel it is sent to.** Absolute positions went to the compositor's virtual
  pointer on a grid of 10000 steps over all outputs together, cut off to the step before, so the pointer
  stood up to a pixel short of the point, and with more than 10000 pixels of outputs side by side some
  columns couldn't be reached. The grid is 262144 steps now, and a position goes to the next one.

- **An EIS client is told at once that a device resumed or went away.** The `resumed` and `destroyed` events
  stayed in the EIS socket's buffer until something else was sent, so a client of `ei_device` version 3 could
  wait before it typed or moved anything. The socket is now flushed after both.

### Security

- **A D-Bus message with an unknown header field no longer cuts the portal off from the bus**
  (RUSTSEC-2026-0724). zbus before 6.9.0 stopped reading its connection at such a message. zbus is now 6.9.0.

### Added

- **`InputBackend::keysym_key_events`**, a provided method: the key events that type a keysym,
  including the Shift it may need. `keysym_to_keycode` still returns the key alone.
- **`PortalHealthEvent::CompositorDisconnected`** says that the Wayland connection ended while the event loop
  was running: The compositor exited, was killed or closed it. A consumer saw only that no more frames came,
  as on a still screen.
- **Caps Lock and Num Lock can be set.** `InputBackend::set_lock_states` sets both for the keys a session
  types, for a remote desktop whose client says which locks are on at its end. The wlroots virtual keyboard
  does it, also behind EIS; other backends answer `false`. With Caps Lock on, a keysym still types its own
  symbol: `a` is pressed with Shift, `A` without.

## [4.1.0] - 2026-12-16

The direct frame channel can carry a frame as a GPU buffer, so a hardware encoder on a wlroots or Smithay
compositor reads the compositor's picture without a copy through the CPU. It is off unless the consumer
turns it on, so a consumer that reads `RawFrame::data` needs nothing changed. `RawFrame` and
`CaptureCommand` are `#[non_exhaustive]`, so the new field and variants aren't breaking.

### Added

- **GPU buffers on the direct frame channel.** `WaylandConnection::enable_direct_dmabuf(true)` makes the
  capture write frames into GPU buffers it allocates through libgbm on the compositor's device, and the
  frame arrives as `RawFrame::dmabuf`, a `DmaFrame`, with no pixels in `data`. `DmaFrame` and `DmaPlane`
  give the consumer the planes' file descriptors, offsets and strides, and the buffer's DRM fourcc, size,
  modifier and `dev_t`. The compositor has finished writing when the frame arrives, since the protocol's
  `ready` says so, so there is no fence to wait for. Dropping the last clone of a `DmaFrame` gives the
  buffer back to the capture's pool of four, so a consumer keeps the frame for as long as the GPU uses the
  buffer. Both `ext-image-copy-capture-v1` and `wlr-screencopy` carry them.

- **The consumer can say which layouts it imports.**
  `WaylandConnection::set_direct_dmabuf_importable` takes each DRM fourcc with the modifiers the consumer's
  importer accepts, and a buffer is allocated only in a modifier that is on both that list and the
  compositor's. Without it the driver picks any layout the compositor takes, which can be a compressed
  tiling (Battlemage's, for one) that the consumer would have to map through the CPU.

- **GPU buffers can be switched while capture runs.** `CaptureCommand::SetDirectDmabuf` and
  `CaptureCommand::SetDirectDmabufImportable` do what the two calls above do. The frame being copied keeps the
  kind of buffer it has, and the next one uses the new setting.

### Changed

- A frame is a GPU buffer only when the compositor takes `XRGB8888` or `ARGB8888` with a modifier the
  consumer imports. The red-blue swapped formats would need a channel swap, which only the CPU does, so
  they and any format with no layout in common go into shared memory as before, and the consumer gets
  both kinds of frame. `RawFrame::dmabuf` is `None` for those.

- A direct channel buffer that isn't used for a frame is returned to the pool at once, not kept until the
  capture ends.

## [4.0.0] - 2026-12-15

### Added

- **The `Metadata` cursor mode**, with `ext-image-copy-capture-v1` cursor sessions: The pointer's
  position, hotspot and image go beside each PipeWire buffer as `SPA_META_Cursor` and with each
  direct channel frame as `RawFrame::cursor`, and pointer changes on a still screen arrive as
  cursor-only updates. It was advertised before and never sent. It isn't offered on Hyprland, whose
  cursor capture draws theme cursors transparent.

- **Frames carry the compositor's presentation time**, from `ext-image-copy-capture`'s
  `presentation_time` event or `wlr-screencopy`'s `ready`. It's each PipeWire buffer's
  `SPA_META_Header` timestamp and each direct channel frame's `RawFrame::presentation_time`, and
  `PortalHealthEvent::FrameCaptured` reports the time from it to arrival as `content_age`.

- **PipeWire buffers say what changed**, as `SPA_META_VideoDamage`, with as many rectangles as the
  consumer takes and a bounding box beyond that. The damage was collected and dropped before. A
  frame that finds no free buffer passes its damage to the next one.

- **`PipeWire` consumers are offered DMA-BUF buffers** on `ext-image-copy-capture-v1`, beside
  shared memory. The compositor says which formats and modifiers it writes (`dmabuf_device`,
  `dmabuf_format`); the stream offers those, a consumer narrows the modifiers to what it can
  import, and the stream fixes one by allocating a test buffer through libgbm on the compositor's
  render device, so the driver picks its best, tiled or compressed ones included. The compositor
  then writes into the stream's own buffers, as it does with shared memory. Measured on an Intel
  B60 with a 1080p video playing, per 500 frames: The compositor used 110 ms of CPU against
  500 ms with shared memory and the portal 60 ms against 1270 ms, and a GPU consumer
  (GStreamer's `glupload`) got the same picture as through shared memory. libgbm is loaded when
  needed: Without it, or if allocating fails, or if a run of frames has to be copied, the stream
  offers shared memory alone. Of the modifiers a consumer takes, one with a single plane is
  preferred to one with an auxiliary plane (AMD's DCC is two): GStreamer's `glupload` rejects the
  two-plane buffer and encoders import compressed surfaces badly; a consumer that takes only the
  two-plane ones still gets them. `XDG_DESKTOP_PORTAL_GENERIC_DMABUF=0` turns it off. On
  `wlr-screencopy` the frame names only a format, so the device and the modifiers come from the
  compositor's `zwp_linux_dmabuf_feedback_v1`. Not offered to the direct channel, where reading a
  DMA-BUF costs more than the copy it saves, or to screenshots. There's no explicit sync yet.

### Changed

- **The direct channel's frames are the compositor's own memory.** Capture lends its consumer up
  to four shared-memory buffers per output, and dropping a frame gives its buffer back; a consumer
  that keeps them gets copies, so capture never stops. `RawFrame::data` is a `FrameData`
  (breaking): It reads and writes as a byte slice, and `into_vec` copies it out. Copies no longer
  zero their memory first.

- **The compositor writes frames straight into the buffers a `PipeWire` consumer reads.** The
  stream allocates them as memfds and lends them to capture, so no frame is copied on the way to
  the consumer; before, each was copied twice. Each lent buffer is told the damage it lacks. A
  consumer that holds every buffer delays the next capture. Frames are still copied for a
  consumer on `BGRx` where the compositor writes red first (one that prefers `BGRx`, or that
  connected before the first frame), and screenshots.
  `PortalHealthEvent::FrameCaptured` has a new `in_place` field (breaking).

- **A `PipeWire` stream is captured only while its consumer streams.** It was captured from the
  session's start whether or not anything took the frames. Capture now takes one frame at the start,
  so the stream knows its size and pixel order, then runs only while the stream is streaming. It
  starts afresh each time, so the first picture is the whole screen as it is. From `PipeWire` 1.6
  a consumer that pauses or leaves can leave the stream streaming, so the stream's links are
  followed too, on a connection of their own. The direct frame channel isn't affected.
- **Breaking:** `PipeWireManager::queue_buffer` and its list of parameters are replaced by
  `queue_frame`, which takes a `RawFrame`.
- **Breaking:** `PortalHealthEvent::FrameCaptured` and `RawFrame` have new fields (`content_age`;
  `presentation_time` and `cursor`), and `StreamConfig` has a new `cursor_metadata` field. A
  `RawFrame` with a cursor and no `data` is a cursor-only update.

### Fixed
- A capture the compositor keeps refusing, as one of a locked or powered-off output is, is asked
  for again after 50 ms, doubling to once a second, and no longer at the full frame rate with a
  warning each time. The first failure of a run is a warning and the return of frames is logged.

- **A PipeWire stream keeps going after its consumer pauses or runs it out of buffers.** Frames
  were queued while paused, and then nothing ran the graph again; a consumer that held every buffer
  got no more either. Frames are now queued only while streaming, every graph cycle is asked for,
  and the newest frame goes out again after a restart or a wait for a buffer. On PipeWire 1.4 the
  last picture before a still screen can still be lost after a consumer held every buffer.
  The `pipewire` crate's `v0_3_34` feature is now enabled.

- **A rotated or resized output's frames keep their shape on PipeWire.** The stream's format was
  set from the output's mode once, so frames of another size went into it as if they had that one.
  The stream now renegotiates to each frame's size, offers the compositor's pixel order beside
  `BGRx` (swapping red and blue only for a consumer that takes `BGRx`), and keeps the newest frame
  until the consumer can take it, so a frame on a still screen isn't lost.

- **Capture is paced to the negotiated frame rate.** Streams claimed a fixed 30 frames a second
  and the standalone portal captured as fast as the compositor answered, which on COSMIC is about
  100 a second on a still screen. Streams now offer a variable rate with a `maxFramerate` up to the
  output's refresh, and each capture is paced to what its consumer negotiates.
  `set_min_frame_interval` still applies as a floor.

- **Capture requests declare only the damage a buffer lacks.** Every `ext-image-copy-capture`
  frame marked its whole buffer as changed, so a compositor copying by damage redid the whole
  buffer each time. The whole buffer is now marked only when it doesn't hold a finished frame.

- **A seat that loses its pointer releases it.** A later pointer is picked up again.

- **`capture_latency` is timed from each frame's own request.** With
  `ext-image-copy-capture-v1`, only the first request recorded when it was sent, so the value
  grew for as long as the capture ran.

### Security

- **ScreenCast and RemoteDesktop ask the user before a session starts.**
  A RemoteDesktop session that selected only devices started without any
  prompt, so any client on the session bus got keyboard and pointer control
  through the frontend. With no source picker, a screen cast captured the
  first output without asking, and a restore token or a picker's choice was
  treated as consent. `Start` on either interface now shows an Access
  dialog, naming the application, the outputs
  offered and the devices requested, before it creates a capture or an input
  context. Denying or dismissing it cancels the request; closing the session
  or the request closes the dialog. Only what the dialog allowed is captured.
- **`ScreenCast.Start` refuses a session with selected devices.** Its dialog
  asks about the screen only, so it can't start a RemoteDesktop session whose
  devices the user was never asked about.
- Reported privately, and fixed, by ParticleG.

- **`XDP_GENERIC_CONSENT=off` turns the question off, for a machine nobody sits
  at.** A headless desktop, a kiosk or a VM driven by another program can't
  answer a dialog, and without one `Start` fails. With the setting, sessions
  start without asking, as in 2.0.1 through 3.1.1, and the backend logs a
  warning at startup. Only the exact word `off` does it: `ask`, an empty value
  and any other value, including `false`, `0` and typos, keep asking.

### Upgrading from 3.1

- `Start` needs an Access dialog on the session bus: xdg-desktop-portal-gtk
  by default, or the backend named by the new `XDP_GENERIC_ACCESS_SERVICE`,
  such as `org.freedesktop.impl.portal.desktop.cosmic`. Without one, `Start`
  fails instead of starting unprompted. On a machine nobody sits at, set
  `XDP_GENERIC_CONSENT=off` to restore the old behavior knowingly.
- With no source picker, the dialog offers every output, the first
  preselected; `XDP_GENERIC_AUTO_SELECT=none` still cancels instead.
- A program that links the crate, such as lamco-rdp-server, needs source changes:
  `PipeWireManager::queue_buffer` is replaced by `queue_frame`, which takes a
  `RawFrame`; `RawFrame::data` is a `FrameData`; and `RawFrame`,
  `PortalHealthEvent::FrameCaptured` and `StreamConfig` have new fields (see
  Changed above). People who run the portal as a service aren't affected by those.

## [3.1.1] - 2026-12-13

### Fixed

- **`CreateTransientOutput` waits for the new `wl_output` metadata before replying.** On a live
  compositor (`wlroots!5490`), `ext_transient_output_v1.created` and `ack_commit` arrive before the
  new `wl_output` global finishes `wl_output.done` and `zxdg_output_v1.logical_position`. The event
  loop now defers the create reply until the output is bound and published in `SharedWaylandState`
  (with a 500 ms fallback), eliminating races when callers immediately query output geometry or
  start capture.
- **Virtual `ScreenCast` streams report the transient output's real name, position, and size.**
  `ExtCaptureBackend` and `WlrCaptureBackend` now query the newly bound `wl_output` via
  `CaptureCommand::QueryOutputInfo` instead of copying the synthetic `virtual-monitor` placeholder
  at `(0, 0)`, which previously caused `use_logical_sizes` to overwrite the virtual stream's size
  with whatever output sat at `(0, 0)`.

## [3.1.0] - 2026-12-12

### Added

- **`ext-transient-output-v1` client and portal support.** Bundles the `ext-transient-output-v1`
  protocol XML (from `wayland-protocols!546`), generates `wayland-scanner` client bindings, binds
  the manager global, and re-exports `TransientOutputConfig`, `TransientOutputResult`, and
  `TransientOutputState` at the crate root alongside `CaptureCommand::{CreateTransientOutput,
  ReconfigureTransientOutput, DestroyTransientOutput}` for library embedders. On the standalone
  D-Bus portal side, `ExtCaptureBackend` and `WlrCaptureBackend` advertise `SourceType::Virtual`
  when the compositor exposes `ext_transient_output_manager_v1` and create and destroy transient
  outputs for virtual ScreenCast streams. Verified with unit tests and an in-process
  `wayland-server` wire lifecycle test.

### Fixed

- **An absolute pointer position lands on the shared output.** The wlr virtual pointer spans every
  output of the compositor, but positions were placed in a box around the shared streams only, so
  sharing one of several outputs spread the pointer across all of them. Output sizes were also
  taken in pixels, which put positions wrong when an output was scaled. The input backend now reads
  the compositor's logical layout, and the EIS pointer regions follow it.
- **`NotifyPointerMotionAbsolute` takes stream coordinates**, as the portal specification says: "the
  new pointer position in the streams logical coordinate space". The backend read them as fractions
  from 0 to 1, so any position past 1 landed on the far edge.
- **A stream's `size` is its size in compositor coordinates**, not the captured buffer's pixels. The
  two differ on a scaled or rotated output.
- **`RemoteDesktop.ConnectToEIS` answers.** It locked the session manager a second time while still
  holding it, so the call never returned and every later call on any session hung with it.
- **EIS clients are served.** The daemon never read their sockets, so the handshake didn't finish
  and no device appeared, for `RemoteDesktop` and `InputCapture` alike.
- **An EIS device only carries interfaces the client knows.** `ei_text` was added for every client
  with a keyboard, and libei builds without it dropped the connection.
- **The `Notify*` methods work without `ConnectToEIS`.** Input devices were only made there, so each
  call failed with "Session not found". `Start` makes them now.

## [3.0.0] - 2026-12-07

### Breaking

- **`RawFrame` has a new public field, `claim`, and is `#[non_exhaustive]`.**
  Code outside this crate can't build a `RawFrame` with a struct literal any
  more, with `..Default::default()` or without. Marking it non-exhaustive in
  this release means the next field it gains can come in a minor release.
- **`PipeWireManager::queue_buffer` takes the frame's transform** as a new
  last parameter, as does `pipewire::stream::PipeWireVideoStream::queue_frame`,
  and `PipeWireCommand::QueueBuffer` has a `transform` field.
- **A new dependency, lamco-frame-orientation 0.1.** `RawFrame::claim` is
  its `OrientationClaim`, which this crate re-exports with `FrameTransform`
  and `Basis`.

### Upgrading from 2.x

- A consumer that only reads `RawFrame`'s fields, as lamco-rdp-server's
  embedded portal does, needs nothing but the new version.
- Code that builds a `RawFrame` itself, in a test for example, starts from
  `RawFrame::default()` and sets the fields it needs.
- Code that names `OrientationClaim` or `FrameTransform` takes them from
  this crate's root, or from lamco-frame-orientation 0.1 directly.
- Code that calls `PipeWireManager::queue_buffer` or
  `PipeWireVideoStream::queue_frame` passes the frame's transform,
  `FrameTransform::Upright` for a frame with none.

### Fixed

- **The picture no longer stays at the old size for up to a minute after an
  output's mode changes.** Hyprland sends an ext-image-copy-capture session no
  new buffer constraints when the output's mode changes, and keeps the frame
  it already has waiting for damage that a mode change doesn't produce. After
  a remote client resized the desktop from 1280x800 to 1920x1080, the first
  frame at the new size came 51 s later, when something on screen moved. A
  capture now restarts when its output announces a different mode: An
  ext-image-copy-capture session is replaced by a new one, which the
  compositor must answer with the current constraints, and a pending
  wlr-screencopy frame is dropped and asked for again at the new size.

### Added

- **A direct-channel frame says what the compositor said about its rows.**
  `RawFrame` has a new field, `claim`, an `OrientationClaim` from the new
  dependency lamco-frame-orientation 0.1, the types lamco-pipewire's frames
  use: The transform that was applied to the upright picture to give the
  buffer, which a consumer undoes with its inverse. A wlr-screencopy frame
  declares its output's `wl_output` transform, followed by a vertical flip
  when its `flags` event has `y_invert`, and follows the output when its
  transform changes. An ext-image-copy-capture frame declares the transform
  its `transform` event sent. A frame the compositor said nothing about is
  `Unknown`. Before, the flag and the transform event were dropped and a
  rotated output's transform wasn't passed on, so a consumer showed a rotated
  output's picture sideways, as on sway at each of its four rotations. The
  pixels and the damage rectangles are still delivered as the compositor wrote
  them.
- **The PipeWire stream carries each frame's transform.** A consumer that
  asks for `SPA_META_VideoTransform` gets, in every buffer, the transform the
  frame declares, as xdg-desktop-portal-wlr writes it, so a consumer that
  applies it, OBS for one, can show a rotated output upright. A frame that
  declares nothing is sent as SPA's "none".
- **The damage rectangles' coordinates are stated.** `DamageRect` and
  `RawFrame::damage_regions` now say that a rectangle is in the buffer's
  coordinates, the picture as `claim` declares it, so a consumer that undoes
  the claim's transform moves the damage with the pixels. ext-image-copy-capture
  states those coordinates; for wlr-screencopy they're assumed, and a frame
  with `y_invert` or on a rotated output is untested.
- **The orientation types are re-exported** from the crate root, as
  lamco-pipewire does: `Basis`, `FrameTransform` and `OrientationClaim`, so a
  consumer can read a frame's `claim` without depending on
  lamco-frame-orientation itself.

## [2.0.4] - 2026-11-30

### Fixed

- **Stream sizes are sent as `(ii)`, as the portal specification gives them.**
  The ScreenCast and combined RemoteDesktop stream results sent `size` as
  `(uu)`, and xdg-desktop-portal looks it up with exactly `(ii)`, so it got no
  size for any stream. The frontend checks absolute pointer motion against
  that size. Contributed by ParticleG (@ParticleG) in #2.

### Added

- **Prebuilt release tarballs** for x86_64 and aarch64, requested in #5. Each
  holds the binary, the portal, D-Bus and systemd files, and `install.sh`,
  which puts them where `make install` does. They're built on Debian 12, so
  they need glibc 2.34 or newer, and they're GPG-signed along with a
  `SHA256SUMS`. `packaging/dist.sh` builds one.

## [2.0.3] - 2026-11-26

### Fixed

- **A change of output mode no longer ends every capture (ext-image-copy-capture).**
  When an output changed its mode while a frame was pending, the compositor
  sent the new buffer constraints and the backend created the next frame
  without destroying the pending one. A capture session takes one frame at a
  time, so the compositor answered with the `duplicate_frame` protocol error,
  which closes the whole Wayland connection: every capture stopped and stayed
  stopped. Seen on Hyprland 0.56, where a resize from a remote client left the
  picture at its old size. The pending frame is now destroyed first.

## [2.0.2] - 2026-11-25

### Changed

- **`nix` 0.32 is accepted as well as 0.31** (`>=0.31, <0.33`), here and in
  lamco-data-control 1.0.2, so a build that already carries either doesn't get
  a second copy. The released binary is built with 0.32.

## [2.0.1] - 2026-11-21

### Fixed

- **With no source picker, the first source is captured again, as in 1.x.**
  2.0.0 cancelled every ScreenCast request on a backend without
  `XDP_GENERIC_SOURCE_PICKER` unless `XDP_GENERIC_AUTO_SELECT=first` was set,
  so screen sharing stopped for anyone running it without a picker. Unset
  `XDP_GENERIC_AUTO_SELECT` selects the first source again, and the new value
  `none` cancels such requests, for a desktop where every screen cast should
  go through a picker. A picker that is cancelled, fails or selects nothing
  still cancels the request, which was the consent problem 2.0.0 fixed.

## [2.0.0] - 2026-11-21

### Breaking

- **With no source picker, every ScreenCast request is cancelled.** A
  backend without `XDP_GENERIC_SOURCE_PICKER` used to capture the first
  output without asking. It now answers `Response::Cancelled` unless the new
  setting `XDP_GENERIC_AUTO_SELECT=first` is set (see Security below).
- **`restore_data` is version 2**, `("generic", 2, <token>)`. Version 1
  restore data is ignored, so applications that persisted a cast ask the
  user once more. `RestoreData` holds the token in place of
  `output_names`.
- **API:** `SessionInterface::new` takes a `SessionResources` in place of
  the four backend handles. `RequestInterface::new` and `for_session` take
  the calling peer, and `for_session` also takes `SessionResources`.
  `PendingWriteEntry` gains `session_handle`.

### Upgrading from 1.x

- A desktop that relied on the backend picking the first output by itself
  needs either a source picker (`XDP_GENERIC_SOURCE_PICKER`) or
  `XDP_GENERIC_AUTO_SELECT=first` in the backend's environment, for example
  in its systemd user unit. Without one of them, screen sharing is refused.
  Set `XDP_GENERIC_AUTO_SELECT=first` only where capturing without asking is
  acceptable, such as a kiosk or a test machine.
- Code that builds `SessionInterface`, `RequestInterface`, `RestoreData` or
  `PendingWriteEntry` itself needs the new arguments and fields above. A
  consumer that only embeds the backends and doesn't run
  `PortalBackend::run` is otherwise unaffected.

### Security

These apply to the D-Bus portal service. A consumer that embeds the
backends and doesn't run `PortalBackend::run` isn't affected by them.

- **Only the peer that created a session may act on it.** The
  RemoteDesktop `Notify*` methods, `ScreenCast.OpenPipeWireRemote`,
  `Session.Close`, `Request.Close` and the Clipboard methods found the
  session by its path alone, and session paths can be read by
  introspecting the backend. Any peer on the bus could inject input into
  another peer's session, take a PipeWire connection for it, close it, or
  answer its pastes. Each now compares the caller with the session's
  creator and refuses anyone else with `AccessDenied`. `Notify*` also
  refuses a session that hasn't been started.
- **Started sessions no longer expire.** Activity was never recorded, so
  every started session was dropped 10 minutes after it was created, and
  the cleanup left its capture, PipeWire streams and input context running
  with no owner. Started sessions now last until `Session.Close` or their
  owner leaves the bus. Sessions that never start still expire, and every
  way a session ends releases its resources the same way.
- **Clipboard transfers go only to the selection owner.** A transfer went
  to every session with the clipboard enabled, and whichever answered
  first supplied the pasted data. Only the session whose `SetSelection` is
  current is asked now, and `SelectionWrite` and `SelectionWriteDone`
  refuse a serial that wasn't issued to the caller.
- **Request objects don't outlive a failed call.** A call that failed its
  checks left its Request registered, and closing that Request removed the
  session it named from the manager without stopping anything. Requests are
  removed on every return path, a handle already in use is refused, and
  `Request.Close` checks the caller and ends the session properly.
- **A second `Start` creates no capture.** It used to create one before
  finding the session already started, leaving a capture nothing stopped.
- **`NotifyKeyboardKeycode` and `NotifyPointerButton` refuse codes outside
  the evdev range**, as the EIS path does, and the absolute pointer and
  touch methods refuse a stream id that isn't the session's own.
- **A ScreenCast request captures only what someone chose.** With no
  `XDP_GENERIC_SOURCE_PICKER`, `SelectSources` used to capture the first
  output without asking, and a picker that exited non-zero or printed
  nothing fell through to the same auto-select, although the picker
  protocol documents both as a cancel. Each of these now answers
  `Response::Cancelled`. The picker runs on a blocking thread and without
  the session manager lock, so other sessions keep working while the user
  chooses.
- **`restore_data` can't be forged.** It carried output names, and any
  caller presenting matching names skipped the picker. It's now a token
  for a selection the backend issued at `Start`, bound to the application
  ID, single-use and held in memory (at most a day for transient grants,
  30 days for persistent ones, and never past the backend's exit).

### Changed

- **New setting `XDP_GENERIC_AUTO_SELECT=first`** restores the old
  no-picker behaviour of capturing the first source without asking. Set it
  only where that is acceptable, such as a kiosk or a test machine.
  Without it, a backend with no source picker cancels every ScreenCast
  request. `XDP_GENERIC_SOURCE_PICKER` and `XDP_GENERIC_AUTO_SELECT` are
  read once at startup; the picker used to be read on every request.
- The pipe reads and writes behind `SelectionWrite` and `SelectionRead`
  run on blocking threads, so a client that never closes its end no longer
  holds an async worker.

## [1.3.0] - 2026-11-19

### Added

- **`PipeWireManager::detached()`** for a consumer that takes every frame in
  process through the direct frame channel
  (`spawn_event_loop_with_frame_channel`). With that channel set, frames never
  reach PipeWire, yet each capture still made a PipeWire Video/Source node that
  nothing consumed (and other applications could see), and capture failed
  wherever the PipeWire socket couldn't be reached, as in a Snap whose
  `pipewire` interface isn't connected. A detached manager connects to no
  daemon: `create_stream` hands out local stream ids with no serial,
  `destroy_stream` and `queue_buffer` do nothing, `open_remote` fails, and
  `is_detached()` says which kind a manager is.

## [1.2.1] - 2026-11-19

### Fixed

- **The first frame after a resize arrives at once.** Frames after a capture's
  first are asked for with `copy_with_damage()`, which the compositor answers
  only once something on the output changes, and a compositor needn't count its
  own mode change as a change. niri doesn't: after a resize it held the first
  frame at the new size until something else moved, 5.5 s on a still desktop
  (sway answered in 50 ms), long enough for an RDP client to give up and
  reconnect. When the buffer changes size or format the frame is now asked for
  with a plain `copy()`, as a capture's first frame always was.

## [1.2.0] - 2026-11-06

### Changed

- **Moves to zbus 6**, since zbus 5 is no longer maintained (RUSTSEC-2026-0370,
  RUSTSEC-2026-0371 and RUSTSEC-2026-0372 flag its `zbus_names`, `zvariant`
  and `zvariant_derive`). Code that uses this crate's zbus types needs zbus 6
  too: Option maps are `HashMap<String, zbus::OwnedVariant>` (was
  `zvariant::OwnedValue`), in `get_option_u32`, `get_option_bool`,
  `empty_results`, `activated_options`, `deactivated_options` and the D-Bus
  interface methods, and errors are zbus 6's. The separate `zvariant`
  dependency is gone; zbus re-exports what's needed.
- MSRV 1.89, which zbus 6 requires.

## [1.1.0] - 2026-10-30

### Added

- `WaylandConnection::set_screencopy_damage(enabled)`. Damage-driven capture
  is on by default; `false` restores a plain copy for every frame, for a
  compositor that draws a hardware cursor into the copy without damaging the
  output.

### Fixed

- **wlr-screencopy no longer captures an unchanged output at the full frame
  rate.** Frames after a capture's first use `copy_with_damage` when the
  manager is version 2 or later, so the compositor answers only once the
  output changes, and its damage boxes arrive in `RawFrame::damage_regions`
  (more than 64 are reported as the whole frame). The first frame and
  screenshots still use a plain copy. On a still desktop with a client
  connected, lamco-rdp-server's CPU went from 3.4 to 0.7 percent on niri and
  from 7.9 to 0.8 on Wayfire.

### Changed

- tokio 1.54 in the lockfile, for RUSTSEC-2026-0386 (`AsyncFd` constructors).

## [1.0.0] - 2026-09-30

### Breaking

- **Clipboard now runs on the new `lamco-data-control` crate.** The
  data-control client moved out of this crate into a standalone workspace
  member, and the portal talks to it over its own Wayland connection.
  `WaylandConnection::spawn_event_loop` and
  `spawn_event_loop_with_frame_channel` no longer return the clipboard command
  sender and shared clipboard state, so their return tuple is now
  `(stop, shared_state, capture_tx, thread)`. `create_clipboard_backend` no
  longer takes those two values. `ClipboardCommand`, `SharedClipboardState`,
  `ExtClipboardBackend` and `WlrClipboardBackend` are removed, replaced by
  `DataControlBackend`. The `ClipboardBackend` trait is unchanged.

### Added

- **`lamco-data-control` 1.0.0**, the standalone data-control clipboard client
  this crate now uses, is published from this repository as a workspace member.
  It has no dependency on D-Bus, PipeWire or an RDP stack and can be used on
  its own.

### Changed

- A selection that another client has since replaced is no longer served from
  a local cache on read-back; reads always go to the compositor.
- A read whose source stalls for five seconds now fails with an error
  instead of returning the bytes received so far.
- Both data-control protocols are now reported as available when the
  compositor offers both, where before only the one that was bound was.

## [0.10.0] - 2026-09-30

### Breaking

- **`RawFrame` gained a public `node_id: u32` field.** It is the per-output
  identifier (the PipeWire node ID convention `StreamInfo::node_id` uses) of
  the output a frame was captured from. The direct-frame channel multiplexes
  every monitor's captures, so a consumer had nothing to route or composite
  frames by. `RawFrame` is public and re-exported from the crate root, so any
  caller that constructs or exhaustively destructures it must add the field;
  callers that only read fields are unaffected.

### Added

- **Delayed rendering for data-control clipboard sources.** A paste of an
  advertised MIME type with no cached data no longer gets an empty pipe
  when a consumer registered `ClipboardBackend::on_transfer_requested`: the
  paste is held, the callback receives a serial and the MIME type, and
  `ClipboardBackend::complete_transfer` writes the answer to every paste
  waiting on that type and caches it for later ones. Data-control puts no
  deadline on the `send` fd, so a remote-desktop server can fetch data from
  its client only when something pastes it. Without a callback the old
  behaviour is unchanged. `ClipboardBackend::clear_selection` gives up our
  selection when the remote that supplied it has gone.

### Fixed

- **Setting the clipboard no longer empties it for a moment.** The old
  source was destroyed before the new one became the selection; Klipper's
  "prevent empty clipboard" answered the gap by re-offering its last history
  item. The new source now replaces the old one first.
- **A large paste no longer blocks the Wayland event loop.** Source data is
  written to the requesting fd on a worker thread.
- **A data-control client no longer sees its own selection reported back as
  another client's change.** The compositor sends a selection event for every
  selection, including the one this client just set, so consumers saw their
  own copy come back and had to guess echoes by timing; a real copy made
  shortly after one of ours could be lost that way. While our source is live
  and the offer matches the MIME types we advertised, the selection is ours:
  the shared state stays current but the change callback is not called. Another
  client taking the selection cancels our source, so its copy is still
  reported.
- **`OutputInfo::x`/`y` now carry the real compositor-space position.** They
  were filled only from the legacy `wl_output.geometry` event, which wlroots
  and other modern compositors report as `(0, 0)` regardless of the real
  multi-monitor layout. The crate now binds `zxdg_output_v1` for every
  `wl_output` (at startup and on hotplug) and reads its logical position,
  which also corrects `get_input_capture_zones` and
  `get_input_capture_zones_with_output`, since both read the same fields.
- **The crate builds on its declared MSRV (1.87) again.** The own-selection
  filter and the xdg-output position handler used let-chains, which are stable
  only from Rust 1.88, so the MSRV job failed on both.

## [0.9.0] - 2026-09-10

### Fixed

- **Chromium/Electron silently dropped EIS text/keysym injection for any
  out-of-layout character** (CJK, accented Latin, EuroSign, etc). The
  `DynamicKeysymPool` reserved keycodes past the base keymap's own maximum
  (evdev ~701-732), entirely outside Chromium's `dom_code_data.inc`
  evdev-to-DomCode lookup table (highest covered code: 633,
  `PrivacyScreenToggle`), so Chromium's own keyboard dispatch dropped the
  key before ever consulting the keymap. The identical bug class KWin fixed
  upstream (commit `584bba048`, 2026-08-14) for its own single scratch
  keycode. Fixed by reserving 32 existing F13-F23/consumer keycodes instead
  (all covered by Chromium's table, all already declared in the standard
  "evdev" XKB ruleset), resolved by name at startup rather than hardcoded,
  with startup failing closed if an expected keycode is missing.
- **The EIS absolute-pointer region's `mapping_id` never matched the
  corresponding ScreenCast stream's own `mapping_id` property.** The
  capture side tagged a stream `"output:<name>"`; the EIS side sent a
  stringified PipeWire node ID instead. A spec-compliant multi-monitor
  client correlating a video stream to its input region by `mapping_id`
  string equality (the mechanism GNOME and KDE both use) could never
  succeed. `PointerRegion.mapping_id` now carries the same string the
  ScreenCast stream advertises.
- **`StreamInfo.position` was hardcoded to `(0, 0)`** instead of the
  source's real compositor-global x/y, even though `SourceInfo` already
  had the real value. This fed directly into both the RemoteDesktop and
  ScreenCast D-Bus `position` property and the input backend's region
  offsets, so every monitor other than one already at the origin reported
  and used the wrong position.
- **`ei_scroll.scroll_discrete` events were forwarded roughly 120x too
  fast.** The wire value is "fractions or multiples of 120" per the libei
  protocol (one full wheel click == 120); a single real click was passed
  straight through as 120 discrete steps to both wlr and uinput injection,
  which expect a plain click count. Fixed with a per-session remainder
  accumulator that folds the raw value into whole clicks and carries any
  leftover fraction forward, so high-resolution devices sending sub-120
  deltas per event also scroll correctly instead of losing their input to
  integer-division-to-zero.
- **`ei_device.region`'s scale argument was hardcoded to `1.0`** regardless
  of the output's real buffer scale. Nothing in the crate tracked
  `wl_output.scale` at all; the event fell through a wildcard match and was
  discarded. Now bound and threaded through `SourceInfo`/`StreamInfo`/
  `StreamOutputMapping` into `PointerRegion.scale`, matching Mutter's
  `eis_region_set_physical_scale` and cosmic-comp/Smithay's `EiRegion.scale`.
- **`InputCapture.ConnectToEIS`'s `NotSupported` error return could crash
  the entire portal daemon on an unpatched `flatpak/xdg-desktop-portal`
  frontend** (issue #2138, filed 2026-09-09), not just the failing session.
  `CreateSession` (v1) and `Start` (v2) now refuse a session on a non-EIS
  backend with a normal `Response::Other` before the session is considered
  started, so `ConnectToEIS` is never reached for this avoidable case. The
  `NotSupported` check itself remains as defense in depth.
- **An ungraceful client disconnect (process killed, D-Bus name lost
  without an explicit `Close()` call) never removed the session's own
  D-Bus object**, unlike the explicit `Session.Close()` path. Every other
  cleanup step (EIS context teardown, InputCapture barrier-surface
  destruction, capture stream/PipeWire teardown) was already identical
  between the two paths.

### Breaking

- **`PointerRegion.mapping_id` changed from `Option<u32>` to
  `Option<String>`.** It now carries the same string
  `StreamOutputMapping::mapping_id`/`StreamInfo::mapping_id` use, not a
  stringified PipeWire node ID. `PointerRegion` also gained a `scale: f32`
  field and lost its `Copy`/`Eq` derives (kept `Clone`/`PartialEq`), since
  a `String` field can't be `Copy` and `f32` isn't `Eq`. `PointerRegion`
  is public because `EisSession::new` takes a `Vec<PointerRegion>`
  directly; callers going through the `InputBackend` trait object (which
  computes the list internally via `WlrInputBackend::pointer_regions`) are
  unaffected. `lamco-rdp-server-dev` uses only the trait-object path and
  needs no changes.
- **`StreamOutputMapping` gained `mapping_id: Option<String>` and
  `scale: i32` fields.** `StreamInfo` and `SourceInfo` each gained a
  `scale: i32` field. All three structs have public fields with no
  `#[non_exhaustive]`, so any external code constructing one via struct
  literal (rather than receiving one from this crate's own APIs) needs to
  add the new fields.

## [0.8.0] - 2026-09-09

### Fixed

- **The EIS bridge's `PointerAbsolute` device never advertised any region,
  and multi-monitor absolute pointer targeting was silently broken as a
  result.** `eis_backend.rs` created the device with the absolute-pointer
  capability but never called `ei_device.region()` on it — a libei
  implementation bug in its own right (the protocol says advertising the
  capability without a region is one) — and `eis_bridge.rs` then treated
  every incoming `ei_pointer_absolute` request as already-normalized
  `[0, 1]` coordinates with a hardcoded, meaningless target stream. On any
  multi-monitor layout, an absolute motion intended for any monitor other
  than whichever one happened to be registered first got mapped against
  the wrong monitor's geometry (or, for real compositor-pixel-scale
  coordinates, clamped to the edge of whatever the fallback interpreted
  as "normalized"). Dates to `678d074c` (2026-05-22), a documented but
  never-tracked punt; found by reading `xdg-desktop-portal-hyprland#426`
  in full, which independently landed the same class of fix. Full
  root-cause writeup:
  `lamco-admin/projects/xdg-desktop-portal-generic/EIS-ABSOLUTE-POINTER-MULTI-MONITOR-GAP-2026-09-09.md`.
- **The layout bounding-box computation assumed the layout's own origin
  was always `(0, 0)`.** A monitor placed left of or above the primary
  (a real, supported layout) has a negative `x`/`y` in compositor-global
  coordinates; the old logic only tracked the maximum right/bottom edge,
  so it silently mispositioned this case for the D-Bus
  `NotifyPointerMotionAbsolute` multi-monitor path too. Replaced with an
  origin-aware `layout_bounds` that tracks the true minimum as well.

### Added

- **EIS regions, one per known output, on the `PointerAbsolute` device**,
  each shifted into the layout's own top-left-anchored coordinate space
  and tagged via `ei_device.region_mapping_id` with the corresponding
  PipeWire stream node ID, so a client can correlate a region with its
  matching ScreenCast stream the same way the D-Bus
  `NotifyPointerMotionAbsolute` caller already can explicitly. Falls back
  to a single region covering the default layout size when no outputs are
  known yet (never zero regions, per the libei requirement above).

### Breaking

- **`EisSession::new` gained a required `pointer_regions: Vec<PointerRegion>`
  parameter.** `EisSession` is public and directly constructible, so this
  breaks any external caller that doesn't go through the `InputBackend`
  trait object (which computes the list internally via
  `WlrInputBackend::pointer_regions` and is unaffected).
  `lamco-rdp-server-dev` uses only the trait-object path and needs no
  changes. `PointerRegion` itself is a new public struct.

## [0.7.0] - 2026-09-07

### Breaking

### Breaking

- **`SourceInfo` gained public `x`/`y` fields.** All of its fields are
  public with no `#[non_exhaustive]`, so this is a breaking change for
  any external code constructing `SourceInfo` by struct literal (reading
  its fields, or constructing via the crate's own APIs, is unaffected).
  Bumping the minor version per this project's 0.x SemVer convention
  rather than treating it as a patch.
- **`RawFrame` gained public `damage_regions: Vec<DamageRect>`.** Same
  situation as `SourceInfo` above — public field, no `#[non_exhaustive]`,
  breaks external struct-literal construction only.

### Added

- **`InputCapture` now delivers composed text from a real input method
  during an active capture, not just raw keystrokes.** Built ahead of any
  actual consumer (`lamco-rdp-server-dev` doesn't consume `InputCapture`
  yet) so this side is complete when one exists. When `zwp_text_input_v3`
  is bound, a barrier surface enables it for as long as it holds real
  keyboard focus; a real input method's `commit_string` (applied at
  `done`) is forwarded as an `ei_text.utf8` event to the capturing client,
  chunked on UTF-8 character boundaries under the protocol's 254-byte
  cap. Additive to the existing per-keystroke forwarding, and entirely
  optional — its absence never affects barrier/lock/keyboard-focus
  behavior.
- **`ei_text.utf8` injection requests are now realized**, completing the
  `TextKeysym` fix below: a whole string is decomposed into a
  press+release keypress sequence via the same dynamic keysym pool,
  since the underlying virtual keyboard protocol has no "type this
  string" primitive.
- **`ext-image-copy-capture` damage-region tracking.** The compositor's
  per-frame `damage` events (previously logged and discarded) are now
  accumulated and exposed as `RawFrame::damage_regions` on the direct
  in-process frame channel — an empty list still means "whole frame
  changed" (the `wlr-screencopy` path's own real, unavoidable behavior),
  but the `ext` path now reports real incremental regions when the
  compositor provides them. `PortalHealthEvent::FrameCaptured`'s
  `damage_region_count` reports the real count instead of a hardcoded
  `1`. Publishing the same regions over the PipeWire wire protocol
  (`SPA_META_VideoDamage`, for non-embedded consumers) is a separate,
  not-yet-implemented remainder — see `DAMAGE-REGION-TRACKING-2026-09-07.md`
  in the lamco-admin planning notes for this project.

### Fixed

- **Multi-monitor output enumeration collapsed every output to the first
  one's name, mode, and position.** The startup `wl_output` binding loop
  used `GlobalList::bind()`, which is designed for singleton globals
  (`wl_compositor`, `wl_seat`, ...) and always binds the *first* global
  matching an interface — looped over N outputs, it silently rebound the
  same first-found output N times. Each `OutputInfo` still got the right
  `global_name`, but every Wayland event describing the output (name,
  mode, geometry) came from that one real output, so all sources reported
  identical name/dimensions and every capture stream but the first
  allocated the wrong buffer size for its actual target. Fixed by binding
  each `wl_output` global individually by its registry name via
  `WlRegistry::bind()`, matching the pattern the hotplug path already
  used correctly.
- **`SourceInfo` carried no position at all.** Even with the binding fix
  above, every source reported (0, 0) — there was nowhere to put a real
  position. Added `x`/`y` fields to `SourceInfo`, populated from
  `OutputInfo` (which already tracked them from `wl_output.geometry`).
- **Captured pixel data was not normalized to the format it was declared
  as, causing red/blue channel swaps on compositors that don't deliver
  `xrgb8888`.** Both the PipeWire output path (`src/pipewire/stream.rs`,
  which always advertises `BGRx`) and the screenshot PNG encoder
  (`src/dbus/screenshot.rs`) copied captured buffers through unconditionally,
  ignoring the actual `wl_shm` format the compositor delivered. On
  `wlroots + virtio-gpu` (and any other compositor emitting `xbgr8888`/
  `abgr8888`), the true in-memory byte order is RGBx/RGBA, not BGRx/BGRA —
  e.g. Breeze attention-blue `#3daee9` rendered as `#e9ae3d` (golden brown).
  Added `wl_shm_format_needs_rb_swap`/`swap_rb_channels_in_place` (`src/types.rs`)
  and wired both paths to normalize red/blue when the source format needs it.
  Also fixed `RawFrame::format_raw`'s doc comment, which claimed it was an
  SPA format when it's actually the raw `wl_shm::Format` value.
- **systemd user unit installed to a path `systemctl --user` never searches.**
  The Makefile installed to `$(LIBEXECDIR)/systemd/user`
  (`/usr/libexec/systemd/user`), which is not one of the search paths
  `systemd.unit(5)` documents — the unit was silently invisible to
  `systemctl --user`. D-Bus activation (the separately-installed `.service`
  file) worked regardless, which is why this went unnoticed. Now resolves
  the path via `pkg-config --variable=systemduserunitdir systemd`, falling
  back to the standard `$(PREFIX)/lib/systemd/user` if pkg-config or
  `systemd.pc` aren't available.
- **`ei_text.keysym` injection requests were silently dropped, and the
  capability was never advertised in the first place.** `lamco-rdp-server`
  already sends `ei_text.keysym()` for every RDP-side Unicode keyboard
  character that has no direct evdev keycode (CJK, accented Latin, and
  other non-ASCII input) — but on any wlroots-family compositor going
  through this bridge, that request went nowhere: the `ei_text` device
  capability was never negotiated, so the sending side's own guard silently
  no-op'd. Net effect: typing or pasting non-ASCII Unicode through
  `lamco-rdp-server` on Sway, Hyprland, or any other compositor answering
  `ConnectToEIS` via this crate was a no-op. Now advertises
  `DeviceCapability::Text` alongside `DeviceCapability::Keyboard`, and
  `EisRequest::TextKeysym` resolves to a real keypress: `keysym_to_keycode`
  (used by both the EIS path and `NotifyKeyboardKeysym`) now falls back to
  a small LRU pool of dynamically-bound keycodes, layered on top of the
  self-generated "us" XKB keymap via on-the-fly keymap text splicing and
  re-upload, when a keysym has no keycode in the static base layout.
  `EisRequest::TextUtf8` is realized too now (see Added, above).
- **MSRV (Rust 1.87) build broken by a let-chain.** The keymap re-upload
  loop added above used `if let ... && let ...`, a Rust 1.88 feature — one
  minor version past this crate's declared MSRV. Passed every local check
  because local verification only built against the ambient toolchain
  (newer than MSRV); only caught by CI's separate `msrv` job, which stayed
  red across two pushes before being noticed. Un-chained into nested
  `if let`.
- **`cargo doc` broken by a private intra-doc link.** `queue_frame`'s doc
  comment (from the color-format fix above) linked to
  `Self::build_video_format_pod`, a private method — rejected under
  `rustdoc::private_intra_doc_links` with `-D warnings`, which CI's `doc`
  job sets. Same root cause as the MSRV break above: local verification
  didn't run `cargo doc` either. Dropped the link, kept the method name as
  plain text. Local verification now runs all 7 of this crate's CI jobs
  directly (fmt, clippy, test, doc, msrv, deny, package), not a subset.

## [0.6.1] - 2026-08-26

### Fixed

- **EIS frame-boundary loss**: events staged by a client between two
  `ei_device.frame()` calls were forwarded to the wlr backend one at a
  time instead of committed together, so a client that correctly
  batched a coordinated group (e.g. move immediately followed by a
  click) still had it split into separate compositor-visible events
  here. `EisBridgeBackend` now stages converted events per session and
  forwards them as one atomic batch when the frame boundary arrives,
  via a new `InputBackend::inject_event_batch` method (default:
  forwards to `inject_event` per event, so other implementors are
  unaffected).
- **Missing value-range validation** on incoming button codes and
  keycodes: reis's own request converter doesn't bounds-check these
  fields, so an out-of-range value from the wire reached the wlr
  backend unfiltered. Added a check against the evdev `KEY_CNT` bound
  (768); out-of-range values are logged and dropped.
- **`ei_device.resumed()` sent before the client acknowledged
  readiness**: a protocol v3+ device is supposed to withhold `resumed`
  until the client's `ei_device.ready()` request arrives, but it was
  being sent unconditionally right after device creation. Now gated on
  the negotiated device version.
- **Simultaneous diagonal scroll silently dropped one axis**: an
  `ei_scroll.scroll_discrete` request carrying both X and Y in one
  event only produced a single `ScrollDiscrete` `InputEvent`. Now
  emits one event per nonzero axis.

### Added

- New unit tests for the value-range validation and diagonal-scroll
  splitting logic.

## [0.6.0] - 2026-08-24

### Added

- **`org.freedesktop.impl.portal.InputCapture`**, implemented across four
  phases:
  - **Phase 1**: fully spec-shaped D-Bus interface (all 9 methods, 4
    signals, 2 properties), real session state, live monitor geometry for
    `GetZones` (wraparound-safe `zone_set` versioning on hotplug/resize),
    and full structural validation for `SetPointerBarriers`
    (axis-aligned, non-degenerate, non-zero id, stale-`zone_set`
    rejection). `ConnectToEIS` reuses the existing EIS bridge directly.
    New additive types `InputCaptureZone`/`PointerBarrier`.
  - **Phase 2a**: real, invisible `wlr-layer-shell-v1` barrier surfaces
    created on `Enable()`, one per accepted barrier, positioned by a
    pure barrier-to-geometry function. `Disable()`/`Release()`/session
    close tear them down. `SupportedCapabilities` now gates on the
    protocols that actually place and enforce barriers.
  - **Phase 2b**: the pointer is locked on barrier entry
    (`zwp_pointer_constraints_v1`), relative motion
    (`zwp_relative_pointer_v1`) is delivered to the connected EIS client
    in receiver context (the reverse direction from RemoteDesktop's
    existing sender-context EIS use). `Activated`/`Deactivated` now carry
    the spec's `activation_id` correlation. `Release()` ends only the
    current activation, leaving barriers armed to re-trigger.
  - **Phase 2c**: keyboard focus is grabbed for a captured session (a
    real `wl_keyboard` bound in parallel to `wl_pointer`, toggling
    `keyboard_interactivity` on the barrier surface), and
    `cursor_position` (spec-optional on `Activated`/`Deactivated`/
    `Release`) is computed from real barrier/zone geometry instead of
    left unset. `InputBackend` gained three new trait methods
    (`forward_captured_key`, `forward_captured_modifiers`,
    `set_shared_wayland_state`) with default loud-error implementations,
    so existing `InputBackend` implementors are not broken.

### Fixed

- **Pace `wlr-screencopy`/`ext-image-copy-capture` requests to avoid
  wasted frames.** Both capture paths re-requested the next frame the
  instant the previous one was delivered, with no rate limit. On
  compositors that don't throttle fulfillment to their own repaint cycle
  (observed: wayfire), this served requests as fast as asked, so most
  captured frames were discarded by the downstream bounded channel before
  reaching a consumer — real render + SHM-copy work wasted every time.
  Both paths now support an opt-in `min_frame_interval`.
- Suppress a clippy pedantic false positive
  (`unused_async_trait_impl`) on `#[zbus::interface]` property getters —
  the zbus macro requires literal `async fn` syntax and rejects the
  lint's own suggested rewrite.
- Clear the `anyhow` RUSTSEC-2026-0190 advisory (1.0.102 → 1.0.103).
  `quick-xml` RUSTSEC-2026-0194/0195 is ignored in `deny.toml` with
  rationale: it's a build-time-only proc-macro dependency of
  `wayland-scanner` parsing trusted first-party protocol XML, absent
  from the runtime binary, and a lock fix is blocked on
  `wayland-scanner` bumping past its `quick-xml` < 0.41 pin upstream.

## [0.5.0] - 2026-06-18

### Breaking

- `PipeWireManager::create_stream` now returns `StreamIds` (the PipeWire node
  id plus the optional `object.serial`) instead of `u32`; callers read
  `.node_id` (and the new `.serial`).
- `StreamInfo` gained a `serial: Option<u64>` field and is now
  `#[non_exhaustive]`.
- `PipeWireCommand::CreateStream`'s reply channel now carries `StreamIds`.

### Added

- **ScreenCast v6**: the backend advertises `ScreenCast` interface version 6
  and emits the `pipewire-serial` stream property (the PipeWire node's
  `object.serial`, D-Bus type `t`) alongside the v5 `mapping_id`. Clients use
  it to re-follow a stream across output reconfiguration without relying on
  the deprecated node id. Emitted only when PipeWire supplies a non-zero
  serial (`libpipewire` >= 0.3.64); older PipeWire degrades cleanly to v5.

### Changed

- **Dependencies modernized**: PipeWire / libspa 0.9 -> 0.10 (the loop
  `iterate()` timeout argument is now a `Timeout` enum), reis 0.6 -> 0.7,
  nix 0.30 -> 0.31, png 0.17 -> 0.18, plus a compatible refresh of the rest
  of the tree (tokio 1.52, zbus 5.16, zvariant 5.12, wayland-client 0.31.14,
  wayland-protocols 0.32.12, and others). MSRV remains 1.87.
- **Publishing metadata**: `homepage` now points to the product page
  (`https://lamco.ai/open-source/xdg-desktop-portal-generic/`) and
  `documentation` to docs.rs; the README carries Website / Documentation /
  Source links, per the website-link publishing standard. CI gained a
  `cargo package` verification job.

### Fixed

- **Standalone D-Bus service path now works end-to-end** (it had only been
  exercised via the embedded library API). Three latent defects were fixed,
  verified against a live `xdg-desktop-portal` ScreenCast session on COSMIC:
  - Introspection XML is valid again. Doc comments are no longer emitted into
    introspection (`introspection_docs = false` on every interface); a `--`
    inside a generated XML comment produced malformed introspection that broke
    property reads for strict clients (sd-bus/`busctl`, expat).
  - Each interface's `version` property is exposed under its spec name
    `version` (lowercase) rather than the auto-PascalCased `Version`, so the
    portal frontend's version negotiation can read it.
  - `ScreenCast.Start` and `Session.Close` no longer panic ("cannot start a
    runtime from within a runtime"); the synchronous capture create/destroy
    calls bridge to the async PipeWire manager via `block_in_place`.
- EIS bridge: a client device `Release` (surfaced by reis 0.7 as the new
  `DeviceClosed` request) now completes teardown via `Device::remove()`,
  emitting the protocol `destroyed` events that reis 0.6 dropped silently.

## [0.4.0] - 2026-06-02

### Added

- **ext-image-copy-capture direct frame channel**: a `frame_tx` sender on the
  ext-capture state mirrors the screencopy backend, so captured frames are
  delivered in-process to the active consumer regardless of which capture
  protocol the compositor selected for the session.
- Unit tests for the health module (`CaptureMetrics` moving-average, failure
  counting, FPS floor; health-channel ordered delivery and buffering within
  capacity).
- `THIRD_PARTY_NOTICES.md` aggregating dependency license texts for binary
  distribution (generated by `cargo-about`), and a `ROADMAP.md`.

### Changed

- Copyright holder is now **Lamco Development LLC** (`LICENSE-MIT`,
  `LICENSE-APACHE`).
- **MSRV raised to 1.87** (required by `zbus` 5.14 / `zvariant` 5.10).
- CI raised to the full gate: fmt, clippy `-D warnings` across all targets and
  features, test, doc `-D warnings`, an MSRV 1.87 build, and `cargo-deny`.
- Dropped the deprecated `authors` field and the redundant top-level `LICENSE`
  file (the dual `LICENSE-MIT` + `LICENSE-APACHE` remain canonical).

### Fixed

- Clippy: `assigning_clones` in the capture wiring; replaced a tautological
  capture-detection test assertion with real default-value checks.

## [0.3.0] - 2026-03-15

### Added

- **Health monitoring module** (`health.rs`): `PortalHealthEvent` enum with
  capture latency, input counters, EIS serial tracking, clipboard metrics.
  `HealthSender`/`HealthReceiver` channel for downstream consumers.
- **Capture health instrumentation**: screencopy and ext-capture backends
  measure capture latency (time from `copy()` to `ready` event) and emit
  `FrameCaptured`/`FrameFailed` health events.
- **Input health instrumentation**: wlr backend emits periodic `InputBatch`
  events with forwarded/failed counts. EIS bridge harvests Frame serial
  numbers, device lifecycle events, and typed disconnect reasons.
- **Clipboard health instrumentation**: `ClipboardTransferResult` events on
  `set_clipboard` operations.
- **`uinput` feature** (optional): Kernel-level pointer injection via
  `/dev/uinput` for compositors without `wlr-virtual-pointer` (e.g., COSMIC).
  Uses `evdev` 0.13 `VirtualDeviceBuilder` with ABS_X/ABS_Y absolute
  positioning. Requires `input` group membership.
- `set_health_sender()` method on `InputBackend` and `ClipboardBackend` traits.
- `WaylandConnection::set_health_sender()` to wire health channel to capture
  backends before event loop spawn.
- `InputProtocolType::Uinput` variant for health event reporting.
- `EisFrameReceived` and `EisDeviceStateChanged` health event variants.

### Changed

- **Edition upgraded to 2024** (Rust 1.85 minimum).
- Replaced manual `Default` impl for `ScreencopyState` with derive.
- Fixed pre-existing clippy pedantic warnings: needless borrow, derivable
  impls, expect_used annotations, type complexity, missing docs.

### Fixed

- Pre-existing `set_stream_mappings` missing documentation warning.

## [0.2.1] - 2026-03-04

### Fixed

- Handle `WouldBlock` in Wayland event loop dispatch.

## [0.2.0] - 2026-03-01

### Added

- **EIS bridge backend**: Accept EIS connections from portal clients, parse
  input events using reis 0.6 high-level API, forward to compositor through
  wlr virtual keyboard/pointer protocols.
- Clipboard MIME charset fallback in `read_selection` and source sends.
- `update_source_data` API for post-announcement clipboard data provision.
- `event_created_child` for data control device dispatchers.

### Changed

- Upgraded nix to 0.30, xkbcommon to 0.9.
- Removed unsafe pipe workarounds (replaced by nix safe APIs).

## [0.1.0] - 2026-02-24

### Added

- ScreenCast v5 portal with ext-image-copy-capture-v1 and wlr-screencopy-v1 fallback.
- RemoteDesktop v2 portal with EIS bridge mode and wlr virtual input fallback.
- Clipboard v1 portal with ext-data-control-v1 and wlr-data-control-v1 fallback.
- Settings v2 portal with environment variable configuration and GTK_THEME detection.
- Screenshot v2 portal with single-frame capture to PNG and external color picker support.
- PipeWire integration for screen capture frame delivery.
- Session management with stale session cleanup.
- Output hotplug detection and propagation.
- External source picker and color picker tool support.

### Note

docs.rs builds will fail for this crate because it requires system libraries
(`libpipewire-0.3`, `libwayland-client`, `libxkbcommon`) not available in the
docs.rs build environment. Build documentation locally with `cargo doc --no-deps`.
