# xdg-desktop-portal-generic

[![Crates.io](https://img.shields.io/crates/v/xdg-desktop-portal-generic.svg)](https://crates.io/crates/xdg-desktop-portal-generic)
[![Documentation](https://docs.rs/xdg-desktop-portal-generic/badge.svg)](https://docs.rs/xdg-desktop-portal-generic)
[![License](https://img.shields.io/crates/l/xdg-desktop-portal-generic.svg)](https://github.com/lamco-admin/xdg-desktop-portal-generic)

**[Website](https://lamco.ai/open-source/xdg-desktop-portal-generic/)** · **[Documentation](https://docs.rs/xdg-desktop-portal-generic)** · **[Source](https://github.com/lamco-admin/xdg-desktop-portal-generic)**

A generic [XDG Desktop Portal](https://github.com/flatpak/xdg-desktop-portal)
backend for Wayland compositors.

Enables sandboxed applications (Flatpak, Snap) to access screen capture, input
injection, clipboard, screenshots, and desktop settings on any Wayland
compositor that implements standard ext- or wlr- protocols.

Connects as a **standalone Wayland client** -- no compositor-side code changes
or custom traits required.

Developed by [Lamco Development LLC](https://lamco.ai/open-source/xdg-desktop-portal-generic/)
as part of the [lamco-rdp-server](https://lamco.ai/products/lamco-rdp-server/)
ecosystem.

## Supported Portals

| Portal Interface | Version | Primary Protocol | Fallback |
|------------------|---------|------------------|----------|
| `RemoteDesktop` | v2 | EIS (libei) bridge mode | wlr-virtual-pointer + zwp-virtual-keyboard |
| `ScreenCast` | v6 | ext-image-copy-capture-v1 | wlr-screencopy-v1 |
| `Clipboard` | v1 | ext-data-control-v1 | wlr-data-control-v1 |
| `Settings` | v2 | Environment variable config | GTK_THEME detection |
| `Screenshot` | v2 | Single-frame capture to PNG | -- |
| `InputCapture` | v2 | Barrier surfaces (wlr-layer-shell-v1) + pointer lock (zwp-pointer-constraints-v1) + EIS bridge (receiver context) | -- |

Protocols are auto-detected at startup. The best available protocol is selected
automatically with ext- protocols preferred over wlr- equivalents.

### Cursor modes

| Mode | ext-image-copy-capture-v1 | wlr-screencopy-v1 |
|------|---------------------------|-------------------|
| Hidden, Embedded | Yes | Yes |
| Metadata (`SPA_META_Cursor`) | Yes, with cursor capture sessions | No |

Metadata mode needs the compositor to draw the pointer on a hardware cursor
plane (wlroots), isn't offered on Hyprland (its cursor capture draws theme
cursors transparent), and a capture in Embedded mode on the same output makes it use a
software one. A pointer move on a still screen arrives as a corrupted, zero-size
buffer that carries only the cursor, as Mutter sends it.

## Dependencies

Build dependencies:

- Rust >= 1.89
- `libpipewire-0.3-dev`
- `libspa-0.2-dev`
- `libwayland-dev`
- `libxkbcommon-dev`
- `libclang-dev`

Runtime:

- A Wayland compositor with ext- or wlr- protocol support
- PipeWire (for ScreenCast)
- `xdg-desktop-portal` (the frontend daemon)
- `xdg-desktop-portal-gtk`, whose Access dialog asks the user before any
  screen cast or remote desktop session starts

### Distro-Specific Packages

**Debian/Ubuntu:**

```sh
sudo apt install libpipewire-0.3-dev libspa-0.2-dev libwayland-dev \
    libxkbcommon-dev libclang-dev
```

**Fedora:**

```sh
sudo dnf install pipewire-devel wayland-devel libxkbcommon-devel clang-devel
```

**Arch:**

```sh
sudo pacman -S pipewire wayland libxkbcommon clang
```

## Building

```sh
cargo build --release
```

Or use the Makefile:

```sh
make build
```

## Installation

### From a release tarball

The [releases page](https://github.com/lamco-admin/xdg-desktop-portal-generic/releases)
has x86_64 and aarch64 tarballs for 2.0.4 through 3.0.0 and for every release from 4.0.0 on.
3.1.0 and 3.1.1 went to crates.io without them, and their releases there carry the
changelog only. The tarballs need glibc 2.34 or newer (Debian 12, Ubuntu 22.04, Fedora 35, RHEL 9
and later) with PipeWire 0.3 or 1.x. Check the signature, unpack and install:

```sh
curl -fsSL https://apt.lamco.ai/key.gpg | gpg --import
# or: gpg --keyserver keyserver.ubuntu.com --recv-keys CA11F781516743D5D9A1A12F17B95B68A50CD3A7
gpg --verify SHA256SUMS.asc SHA256SUMS
sha256sum --check --ignore-missing SHA256SUMS
tar xzf xdg-desktop-portal-generic-4.1.0-x86_64-linux-gnu.tar.gz
cd xdg-desktop-portal-generic-4.1.0-x86_64-linux-gnu
sudo ./install.sh
```

`sudo ./install.sh --uninstall` removes the same files.

### From source

```sh
sudo make install
```

This installs:

| File | Location |
|------|----------|
| Binary | `/usr/libexec/xdg-desktop-portal-generic` |
| Portal config | `/usr/share/xdg-desktop-portal/portals/generic.portal` |
| D-Bus service | `/usr/share/dbus-1/services/org.freedesktop.impl.portal.desktop.generic.service` |
| Systemd unit | `/usr/lib/systemd/user/xdg-desktop-portal-generic.service` |

To uninstall:

```sh
sudo make uninstall
```

## Running

### Environment Setup

Ensure your compositor exports the required environment variables into D-Bus:

```sh
dbus-update-activation-environment --systemd WAYLAND_DISPLAY XDG_CURRENT_DESKTOP
```

Most compositors do this automatically.

### Portal Configuration

Create a portal configuration file to tell `xdg-desktop-portal` which backend
to use. Create `~/.config/xdg-desktop-portal/portals.conf` (or the appropriate
file for your `XDG_CURRENT_DESKTOP`):

```ini
[preferred]
default=gtk
org.freedesktop.impl.portal.RemoteDesktop=generic
org.freedesktop.impl.portal.ScreenCast=generic
org.freedesktop.impl.portal.Clipboard=generic
org.freedesktop.impl.portal.Settings=generic
org.freedesktop.impl.portal.Screenshot=generic
org.freedesktop.impl.portal.InputCapture=generic
```

See the [portal configuration docs](https://flatpak.github.io/xdg-desktop-portal/docs/portals.conf.html)
for more information on the `portals.conf` format.

### Automatic Activation

When correctly installed, `xdg-desktop-portal` will automatically activate
`xdg-desktop-portal-generic` via D-Bus when an application requests a portal
that is configured to use this backend.

### Manual Startup

For development and testing, you can start it directly:

```sh
RUST_LOG=xdg_desktop_portal_generic=debug xdg-desktop-portal-generic
```

## Configuration

All configuration is via environment variables, set before the service starts
(e.g., in your compositor config or systemd override).

### Appearance Settings

| Variable | Values | Default | Description |
|----------|--------|---------|-------------|
| `XDP_GENERIC_COLOR_SCHEME` | `0` / `1` / `2` | `0` | Color scheme: 0 = detect from GTK_THEME, 1 = dark, 2 = light |
| `XDP_GENERIC_ACCENT_COLOR` | `r,g,b` floats | `0.21,0.52,0.89` | Accent color as comma-separated RGB floats (0.0-1.0) |
| `XDP_GENERIC_CONTRAST` | `0` / `1` | `0` | High contrast mode: 0 = normal, 1 = high |
| `XDP_GENERIC_REDUCED_MOTION` | `0` / `1` | `0` | Reduced motion: 0 = normal, 1 = reduced |

### Input Protocol

| Variable | Values | Default | Description |
|----------|--------|---------|-------------|
| `XDP_GENERIC_INPUT_PROTOCOL` | `eis` / `wlr` | `eis` | Force a specific input injection protocol |
| `XDP_GENERIC_INPUT_NO_FALLBACK` | `1` | unset | Disable automatic fallback to the other input protocol |
| `XDP_GENERIC_EIS_SOCKET` | path | auto | Custom EIS socket path |

### External Tools

| Variable | Value | Description |
|----------|-------|-------------|
| `XDP_GENERIC_SOURCE_PICKER` | path to executable | External tool for ScreenCast source selection UI |
| `XDP_GENERIC_AUTO_SELECT` | `first`, `none` | With no source picker configured: `first` (the default) lets the consent dialog offer every source, the first preselected; `none` cancels the request |
| `XDP_GENERIC_ACCESS_SERVICE` | D-Bus well-known name | Portal backend whose Access dialog asks before a session starts (default: `org.freedesktop.impl.portal.desktop.gtk`) |
| `XDP_GENERIC_CONSENT` | `ask`, `off` | `ask` (the default) shows the Access dialog before a session starts; `off` skips it, for a machine nobody sits at (see below). Any other value keeps asking |
| `XDP_GENERIC_COLOR_PICKER` | path to executable | External tool for Screenshot color picking |

#### Asking Before a Session Starts

Before a ScreenCast or RemoteDesktop session starts, the backend asks the
user through the Access dialog of `xdg-desktop-portal-gtk`. The dialog names
the application, lists what may be shared and which input devices may be
controlled, and offers **Allow** and **Deny**. Nothing is captured and no
input device is created until the user allows it; denying or dismissing the
dialog cancels the request, and closing the session closes the dialog. An
input-only RemoteDesktop session asks as well.

On a desktop whose own portal backend provides the Access dialog, set
`XDP_GENERIC_ACCESS_SERVICE` to that backend's bus name, for example
`org.freedesktop.impl.portal.desktop.cosmic` on COSMIC. If the named service
isn't running and can't be activated, `Start` fails; it never starts without
asking.

**A machine nobody sits at.** A headless desktop, a kiosk or a virtual machine
driven by another program has no one to answer the dialog, and without a
dialog service `Start` fails. For that case only, `XDP_GENERIC_CONSENT=off`
makes the backend start sessions without asking, as 2.0.1 through 3.1.1 did.
Then any program that can reach the portal on the session bus can capture the
screen and send keyboard and pointer input, so use it only where that program
is the one you intend. The backend logs a warning at startup when it's off.
Nothing but the exact word `off` turns it off: a typo, `false`, `0` or an empty
value keeps asking. With no source picker the first output is captured; a
picker's or a restored choice is used as it stands.

#### Choosing What a Screen Cast Captures

A ScreenCast request captures only what the user chose. The backend asks
the source picker. If the picker exits with a non-zero status, can't be
started, or outputs nothing that names a source, the request is cancelled.
The consent dialog then shows the picker's choice for approval; a picker
chooses, but doesn't authorize.

With no source picker configured, the consent dialog offers every source, the
first preselected. Set `XDP_GENERIC_AUTO_SELECT=none` to have such requests
cancelled instead, so that every screen cast needs a picker. A cancelled
picker never falls back to the first source.

An application that asked to persist its cast (`persist_mode` 1 or 2) gets
back restore data it can present on a later request to skip the picker; the
consent dialog is still shown. The
restore data is a token for a selection the backend keeps in memory, bound
to the application's ID and used once; each persisting `Start` issues a new
one. Transient grants last at most a day and persistent ones at most 30
days, and all of them end when the backend exits, after which the user is
asked again. Restore data issued by earlier versions, which named outputs
directly, is ignored.

#### Source Picker Protocol

The source picker tool receives available sources on stdin as tab-separated
lines (`name\tdescription\tWIDTHxHEIGHT`), one per line. It should output
selected source names on stdout, one per line. Exit without output, or with
a non-zero status, to cancel.

Example using `fzf`:

```sh
#!/bin/sh
fzf --multi --with-nth=1 --delimiter='\t' | cut -f1
```

#### Color Picker Protocol

The color picker tool receives a PNG screenshot path on stdin. It should output
`x y` coordinates (space-separated integers) on stdout. The color at those
coordinates will be returned to the requesting application.

## Compatible Compositors

Designed for compositors that do not ship their own portal backend:

- **[COSMIC](https://github.com/pop-os/cosmic-epoch)** -- System76's desktop environment
- **[Niri](https://github.com/YaLTeR/niri)** -- Scrollable-tiling Wayland compositor
- **[Jay](https://github.com/mahkoh/jay)** -- Tiling Wayland compositor
- Any Smithay-based compositor

Works with **any** compositor that implements ext- or wlr- Wayland protocols.
The `UseIn` list in `generic.portal` can be extended for additional compositors.

## Architecture

Three-thread model:

```
+--------------------+     mpsc channels     +----------------------+
| Tokio async runtime| <------------------> | Wayland event loop    |
| (main thread)      |                      | (dedicated thread)    |
|                    |                      |                      |
| - D-Bus service    |  Arc<Mutex<>> state  | - Protocol dispatch   |
| - Session mgmt     | <------------------> | - Frame capture       |
| - Portal logic     |                      | - Clipboard events    |
+--------------------+                      +----------------------+
        |                                            |
        |  PipeWire node IDs                        |  SHM buffers
        v                                            v
+--------------------+
| PipeWire thread    |
| - Stream mgmt     |
| - Buffer delivery  |
+--------------------+
```

1. **Tokio async runtime** (main) -- D-Bus service, session management, portal
   interface logic
2. **Wayland event loop** (dedicated thread) -- Wayland protocol dispatch,
   frame capture, clipboard data control
3. **PipeWire thread** -- Stream creation and management, SHM buffer delivery
   to consuming applications

Communication between threads uses `mpsc` channels for commands and
`Arc<Mutex<>>` for shared state.

## Debugging

Enable debug logging:

```sh
RUST_LOG=xdg_desktop_portal_generic=debug xdg-desktop-portal-generic
```

For trace-level output including protocol messages:

```sh
RUST_LOG=xdg_desktop_portal_generic=trace xdg-desktop-portal-generic
```

### Useful Tools

- **`dbus-monitor`** -- Watch portal D-Bus requests:
  ```sh
  dbus-monitor --session "interface='org.freedesktop.impl.portal.ScreenCast'"
  ```
- **`busctl`** -- Inspect the D-Bus service:
  ```sh
  busctl --user introspect org.freedesktop.impl.portal.desktop.generic /
  ```
- **[portal-test](https://github.com/matthiasclasen/portal-test)** -- Flatpak
  app for testing portal implementations
- **`pw-top`** -- Monitor active PipeWire streams during screen capture
- **`wayland-info`** -- List compositor globals and verify protocol support

### Checking Protocol Support

To verify which protocols your compositor supports:

```sh
wayland-info | grep -E '(ext_image_copy_capture|zwlr_screencopy|ext_data_control|zwlr_data_control|wlr_virtual_pointer|zwp_virtual_keyboard)'
```

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for development setup, testing, and
contribution guidelines.

## License

Licensed under either of:

- MIT License ([LICENSE-MIT](LICENSE-MIT))
- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))

at your option.
