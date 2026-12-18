# xr-wayland

Private Smithay-based Wayland application window service for UKUI XR. The
`xr-window-server` executable owns Wayland surfaces, configure serials and seat
input. It forwards negotiated DMA-BUF images and explicit timeline points to xr-shell, and packs software clients' SHM damage into sealed snapshots. The compositor selects the render node.

## Build and launch

Build with Rust 2024, libxkbcommon development files, the checked-in Cargo.lock
and the fixed sibling `xr-protocols` SDK source. Prepare the patched Smithay input once per workspace from the upstream crate archive. Keep Cargo outputs in the shared NVMe build directory.

```sh
tools/prepare-smithay "$SMITHAY_CRATE" ../smithay-0.7.0
export CARGO_TARGET_DIR="${LUMEN_BUILD_ROOT:?}/target"
cargo build --release --locked --offline
xr-window-server --shell-socket "$XDG_RUNTIME_DIR/xr-desktop/shell.sock" \
  --socket-name xr-wayland-0 --launch qterminal
```

`--launch` selects an installed `.desktop` basename. The desktop Exec is parsed
into argv, never evaluated by a shell. Per-application environment selects the
private Wayland display and requests software rendering when the compositor has no negotiated GPU path.
Applications may also be started externally with the advertised WAYLAND_DISPLAY.
Use a private session bus when an application has a DBus single-instance path.
Application children drop the XR owner's effective, permitted, inheritable and
ambient capabilities before exec, so GTK image-loader sandboxes can run normally.
Terminal entries run inside an independent MATE Terminal window. Native Qt
clients and private bus activations select the standard `xdg-shell` integration.
Launch results are returned only after an application maps a window; a failed
process or a 20-second window timeout returns an error to the requesting Dock.

Peony, WPS and applications requiring X11 select the private Xwayland display through
`src/application-backends.json`; other applications default to native Wayland.
A desktop entry may override its backend with `X-XR-Backend=x11` or `wayland`.
These policies select transport; target application acceptance is recorded separately.
The screenshot entry starts its private bus service in the selected Xwayland
context before requesting its selector. Its helper and service remain in an
owned child process group for session cleanup. This verifies window startup;
XR-wide capture and hardware functions require their own acceptance.
Package installation must not start this server or change the existing desktop.

Current implementation has private Wayland, xdg toplevel/popup state,
configure/ack/resize/close, pointer/keyboard seat, SHM snapshots, standard data
selection and text-input-v3/input-method-v2 globals. Actual application, popup,
clipboard and IME behaviour must be checked in the target system; compilation
alone does not establish those acceptance results.

For an independently owned Xwayland instance and a real X11 application:

```sh
xr-window-server --xwayland --launch-x11 qterminal \
  --shell-socket "$XDG_RUNTIME_DIR/xr-desktop/shell.sock"
```

With `--xwayland` the service enables Xwayland glamor when the compositor supplies DMA-BUF feedback.
The MIX profile selects `--xwayland=shm` for its packaged Xwayland 24.1.12. That
producer submits implicitly synchronized desktop pixmaps on Turnip. Its X11
windows use SHM damage and DRI3 is disabled for that X server. Native Wayland
clients continue to negotiate explicit DMA-BUF and OpenXR clients use their runtime swapchains.
The service prints its private
DISPLAY only after the XWM is ready. Native and X11 launch arguments may be
combined. X11 map/configure/close and title/class changes use the real XWM. X11
clipboard and primary selections use the XWM selection FD protocol and the real
Wayland seat selection. Text payloads are bounded to 60 kB; unfinished transfers
expire after 3 seconds. Input-method-v2 keyboard grabs are paired with the
virtual-keyboard-v1 protocol for unconsumed keys. Rejected client input is reported to its origin. The service exits on a component protocol failure. Service exit
terminates and reaps only the child process groups it launched; externally
started clients are disconnected when the private display closes.

## Ownership

The compositor returns the render device and individually import-tested fourcc, modifier and memory-plane tuples. The service exposes DMA-BUF feedback and DRM syncobj globals together, and resolves Wayland buffer creation after a compositor import reply. Each GPU commit carries indexed memory planes, distinct and shared FD slots, and two opaque timeline descriptors. The acquire eventfd waits for fence submission. The renderer waits for completion before sampling. The release eventfd returns the client buffer after GPU use.

Software windows submit clipped, packed rows through `shm.damage.v1`. The service snapshots the damaged bytes before releasing client storage. Empty damage produces no SHM snapshot. The bounded bridge retains the union of unsent damage.

The dependency patch applies to Smithay 0.7.0, upstream Git `a166cf4c94b5aedc332a65aa1dd753e8148829c3`. The preparation script checks the crate archive SHA-256. In the original DMA-BUF params handler, sending plane 1 before plane 0 causes each descriptor to be assigned the other index in the import callback. The patch preserves the submitted indices and rejects gaps, exposes the flags and opaque timeline point to the external renderer, and retires the per-timeline DRM handle. The separate Xwayland child-reaping patch handles repeated disconnect notifications. [Xwayland trace and package qualification](upstream/xwayland-explicit-sync.md). All other sources remain locked by Cargo. The added APIs use Rust types and existing Linux DRM ioctls.

The teardown regression uses the real window service and the upstream Wayland `simple_window` client. Run `python3 tests/focus-retirement.py "$WINDOW_SERVER" "$SIMPLE_WINDOW"` to exercise both the removed target and an obsolete epoch after a new focus acknowledgement.

Run `dbus-run-session -- python3 tests/firefox-input.py "$WINDOW_SERVER" "$FIREFOX"`
with a Wayland Firefox build that draws into a subsurface. The test uses a
temporary profile and a local page to check clicks, typing and scrolling.
Shell keeps the focused plane's ID and epoch. Keyboard focus goes to the
owning window. Pointer hits outside a subsurface's input region walk up the
subsurface tree with offsets applied, stopping at popups and toplevels.

Pointer coordinates and popup offsets are parent wl_surface logical pixels,
without Shell decoration. Key input is Linux evdev; this owner adds 8 for xkb.
Spatial focus is acknowledged using Shell's focus_epoch. Window position in
metres and workspaces belong to Shell. The service does not hard-code a workspace
on repeated metadata updates.

Artwork and renderer/runtime code remain in their owning repositories. Cross-
component architecture and acceptance records are maintained by the integration
project. No physical-device support is inferred from this application service.

Control messages carrying `origin_component_id` and `origin_request_id` receive
`RequestResult` only after the Wayland owner handles them. A rejected focus,
missing surface or inactive text-input-v3 object produces `success:false` with
a reason. A successful result confirms protocol delivery, not that a client
rendered the resulting text; target acceptance must inspect the actual client.
`FocusChanged` keeps its separate `FocusApplied` acknowledgement.

## Debian package

The independent `xr-window-server` package depends on xr-desktop-protocol-2
and the library versions detected by dpkg-shlibdeps. Xwayland is recommended
for the optional X11 path. No package script enables services or opens displays.

`tools/build.py` selects the exact xr-protocols 1.0.0 and xr-component-ipc 1.0.0 SDK from
`XR_PROTOCOLS_DIR` and `XR_COMPONENT_IPC_DIR`, the sibling `xr-protocols` checkout or the installed source SDK in
`/usr/share/cargo/registry`. Cargo.lock pins Smithay 0.7.0 and the complete
transitive dependency set. Populate the Cargo cache before an offline build.
Build with `dpkg-buildpackage -b -us -uc` after installing Build-Depends.
The package includes original third-party license texts and an SPDX index.

Shell `SessionEnding` is consumed before another write or EOF read and exits
through the normal cleanup path with status zero. An unannounced transport
failure remains an error. This does not change the SIGINT/SIGTERM or timer paths.

## Spatial window decoration policy

The private display advertises zxdg_decoration_manager_v1. New decorations,
client mode requests and mode resets are configured as ServerSide, transferring
traditional decoration responsibility to the compositor. This service draws no
traditional titlebar or rectangle frame; Shell owns external spatial grab/orb
controls. The entire client texture and its input coordinate system are retained.

Only applications launched by this service receive GTK_CSD=0. This environment
setting cannot remove a custom application GtkHeaderBar. Applications that do
not use xdg-decoration or paint their own chrome require a real application or
toolkit adaptation; negotiation is not proof their texture is decoration-free.
The existing desktop and global GTK/Qt settings are not changed.

GTK 3.24's Wayland backend specifically checks the legacy KDE decoration
manager's default Server mode, so that compatibility global is also advertised.
See [actual toolkit paths and capability boundaries](docs/decoration-policy.md).

X11 application children explicitly use `GTK_IM_MODULE=xim` and
`QT_IM_MODULE=compose` together with the private Xwayland DISPLAY. This avoids
inheriting a Wayland-only input module from the XR profile. Native Wayland
children retain the profile's input-method environment. XIM requires a reachable
input-method server for language conversion; selecting the context alone does
not establish CJK preedit or committed-text acceptance.

`WindowState.window_controls` identifies windows eligible for Shell companion
controls independently of transport. Native toplevels and managed independent
X11 normal/dialog/utility windows qualify; X11 override-redirect, transient,
menu, tooltip and splash surfaces do not. X11 type and client-decoration
metadata are included for inspection. Application toolbars remain application
content, and the service does not add a conventional server titlebar.

Peony and WPS desktop launches preload the private Qt decoration adapter only
for that application process. It resolves the application's own Qt namespace
and hides identified system window buttons, retaining document tabs, tab-close
buttons and application menus/toolbars. It neither crops pixels nor changes
the system desktop theme. Development builds may set
`XR_QT_DECORATION_LIBRARY` to the built library path.

New launcher processes read the current user's xr/experience.json from the
XDG configuration directory. Language, time zone and Qt scaling are selected
from fixed choices before exec. Existing processes keep their environment.
