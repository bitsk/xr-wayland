# Xwayland producer and explicit DRM synchronization

## Host Intel with Xwayland 24.1.10

The host Intel Mesa test used the distribution Xwayland package `2:24.1.10-1`, glamor, `glxgears -geometry 320x240` and an isolated Smithay display with compositor-validated feedback. Both linux-dmabuf and linux-drm-syncobj globals were bound. Xwayland created a 320 × 240 XRGB8888 LINEAR buffer with pitch 1280, attached it and committed the surface. It sent neither a per-surface sync object request nor acquire and release points. The window service rejected this commit with `DMA-BUF requires explicit acquire timeline`. The X11 client exited 1. A separate native Wayland application then opened and closed normally. The provider reported one native SHM snapshot and one release, and exited zero.

The unpatched Smithay 0.7.0 disconnected callback panicked at `src/xwayland/xserver.rs:378` on its second attempt to take the already reaped child. The patch delegates wait to the first callback. Empty ownership on a subsequent disconnect is an ordinary lifecycle event. The negative case still produces the explicit Wayland protocol error.

## VR700 with openKylin Xwayland 24.1.12

The device ran `xwayland 2:24.1.12-1ok1`, `mesa-vulkan-drivers 26.0.3-ok3` and `libdrm2 2.4.131-ok1`. The 512 × 320 test window created a direct GLX context (`GLX_DIRECT=1`) using Zink on Turnip / Adreno 650. It alternated green and red clears, checked a local pixel with `glReadPixels(20, 20, ...)` before each swap and submitted 60 DMA-BUF frames. The compositor imported 60 frames and the window service recorded 60 releases and zero SHM snapshots. The pixel check reads the client back buffer.

Iteration 61 called `XResizeWindow` to 640 × 420 and synchronized with X before its next swap. The window service then received a DMA-BUF commit without an acquire point and rejected it with `DMA-BUF requires explicit acquire timeline`. Xwayland reported a protocol disconnect. Zink reported `VK_ERROR_SURFACE_LOST_KHR` and the GLX client exited on SIGSEGV. No resized frame was accepted. The window service exited cleanly and the shell reported zero remaining windows. The run recorded 21 Vulkan validation errors and zero warnings. Twenty errors concerned shader capabilities and extensions. A semaphore was still live at device destruction. The device trace establishes the failure at resize. Identifying which Xwayland code path sent that commit requires a protocol trace around the resize.

## Upstream package qualification

The host X.Org 24.1.10 archive SHA-256 is `459762be8ea046c94386687d77a87add6073868bee14f02913eafebb945b7aa0`. [X.Org 24.1.10 source](https://xorg.freedesktop.org/archive/individual/xserver/xwayland-24.1.10.tar.xz).

For the ARM64 device package, start with the following checked inputs. The openKylin archive key verified the `huanghe-proposed` InRelease signature, whose `main/source/Sources.gz` entry covers the source package checksums. The X.Org and distribution source tarballs contain identical contents for all 757 regular files. [openKylin signed release](https://archive.openkylin.top/openkylin/dists/huanghe-proposed/InRelease).

| Input | SHA-256 |
| --- | --- |
| [X.Org xwayland-24.1.12.tar.xz](https://xorg.freedesktop.org/archive/individual/xserver/xwayland-24.1.12.tar.xz) | `6df02c511b92c1b9848734d9d1b03a4c24f8375ba3cada44e9684a21b5f78e21` |
| [openKylin 2:24.1.12-1ok1 .dsc](https://archive.openkylin.top/openkylin/pool/main/x/xwayland/xwayland_24.1.12-1ok1.dsc) | `42551b59fdad32ea22d4d31fc4072355f9d45e2d3c57dc4772b655e469a80dc2` |
| [openKylin original source](https://archive.openkylin.top/openkylin/pool/main/x/xwayland/xwayland_24.1.12.orig.tar.xz) | `a60b645473354f49220f68637bb3cfd1b844d0dda2035e3cec5ee4c490261a30` |
| [openKylin packaging](https://archive.openkylin.top/openkylin/pool/main/x/xwayland/xwayland_24.1.12-1ok1.debian.tar.xz) | `a8a21a2992ad44daa6db260e2d2879e04c7ac5133184f4a1b1cd173d4b530c71` |

In 24.1.12, `hw/xwayland/xwayland-glamor-gbm.c:1787` treats non-NVIDIA EGL as supporting implicit sync. `xwayland-window-buffers.c:378` creates explicit points for Xwayland-owned pixmaps when implicit sync is unavailable. `xwayland-present.c:889` passes through acquire and release points supplied by DRI3 clients. These are candidates for tracing when resize replaces a pixmap.

Rebuild from the openKylin source package in a separate Xwayland worktree. Capture the per-surface buffer and syncobj requests at first map, direct Present flips, reallocation and the first post-resize attach. For Xwayland-owned buffers, use the EGL producer completion fence and wait for compositor release before reusing the pixmap. Preserve DRI3 points for client pixmaps. A pixmap carrying implicit synchronization requires a real exportable reservation fence and propagation of compositor completion to its reuse path.

The frozen openKylin 3.0 (huanghe) ARM64 sysroot has `libc6 2.43-ok2`. Its packaged Xwayland is ELF64 AArch64 with interpreter `/lib/ld-linux-aarch64.so.1` and requires symbols through `GLIBC_2.38`. The sysroot libc exports through `GLIBC_2.43`. Build with that distribution's dependencies, compare the candidate's interpreter, NEEDED libraries and required symbol versions against the sysroot, then stage the candidate in an isolated session. Repeat the 120-swap GLX test through resize on Turnip. Check alternating client colors, compositor sampling, release points, Vulkan validation, FD counts at close and successful opening of a native xdg window afterwards.
