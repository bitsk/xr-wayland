# Xwayland producer and explicit DRM synchronization

The host Intel Mesa test used the distribution Xwayland package `2:24.1.10-1`, glamor, `glxgears -geometry 320x240` and an isolated Smithay display with compositor-validated feedback. Both linux-dmabuf and linux-drm-syncobj globals were bound. Xwayland created a 320 × 240 XRGB8888 LINEAR buffer with pitch 1280, attached it and committed the surface. It sent neither a per-surface sync object request nor acquire and release points. The window service rejected this commit with `DMA-BUF requires explicit acquire timeline`. The X11 client exited 1. A separate native Wayland application then opened and closed normally. The provider reported one native SHM snapshot and one release, and exited zero.

The unpatched Smithay 0.7.0 disconnected callback panicked at `src/xwayland/xserver.rs:378` on its second attempt to take the already reaped child. The patch delegates wait to the first callback. Empty ownership on a subsequent disconnect is an ordinary lifecycle event. The negative case still produces the explicit Wayland protocol error.

## Upstream package qualification

The upstream Xwayland 24.1.10 archive SHA-256 is `459762be8ea046c94386687d77a87add6073868bee14f02913eafebb945b7aa0`, matching the distribution source control file. In `xwayland-glamor-gbm.c`, glamor classifies non-NVIDIA EGL implementations as supporting implicit sync. `xwl_window_handle_pixmap_sync` in `xwayland-window-buffers.c` only creates explicit points when implicit sync is unavailable. The separate `xwl_present_flip` path in `xwayland-present.c` passes points through when the X client supplies both DRI3 sync objects. Other flips use implicit synchronization. These choices are valid under the general Wayland DMA-BUF protocol; a desktop requiring explicit points for every GPU commit needs a qualified Xwayland producer. [X.Org source archive](https://xorg.freedesktop.org/archive/individual/xserver/xwayland-24.1.10.tar.xz).

For an XROS package, pin this source and test two upstream changes in a separate Xwayland package branch:

1. Prefer the negotiated syncobj protocol for Xwayland-owned glamor pixmaps. Attach the real EGL producer fence and hold pixmap reuse until compositor release.
2. For client pixmap flips, pass through DRI3 explicit points. Handle an X client using implicit sync only when its actual DMA-BUF reservation fence can be exported, and attach the compositor's completion fence to the client buffer's reuse path. A missing fence must fail the explicit path.

Qualification includes the initial damage upload, subsequent GLX Present flips, resize and close, plus a native xdg client after an X11 disconnect. Build against the target distribution sysroot, check generated ELF NEEDED and versioned GLIBC symbols against target packages, and run with the target Turnip ICD. The observed host distribution used glibc 2.43. The target Xwayland package and ABI still require independent verification before publishing an APT override.
