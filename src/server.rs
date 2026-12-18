// SPDX-License-Identifier: GPL-3.0-or-later
use crate::bridge::{Bridge, Incoming, Outgoing};
mod application;
mod dmabuf;
mod keyboard_focus;
mod shm_damage;
mod xwayland;
use anyhow::{Context, Result, bail, ensure};
use keyboard_focus::KeyboardFocus;
use serde_json::{Value, json};
use smithay::wayland::seat::WaylandFocus;
use smithay::{
    backend::input::{Axis, AxisSource, ButtonState, KeyState},
    delegate_compositor, delegate_data_device, delegate_input_method_manager,
    delegate_kde_decoration, delegate_output, delegate_primary_selection, delegate_seat,
    delegate_shm, delegate_text_input_manager, delegate_virtual_keyboard_manager,
    delegate_xdg_decoration, delegate_xdg_shell,
    desktop::{PopupKeyboardGrab, PopupKind, PopupManager, PopupPointerGrab},
    input::{
        Seat, SeatHandler, SeatState,
        keyboard::{FilterResult, XkbConfig},
        pointer::{AxisFrame, ButtonEvent, Focus, MotionEvent},
    },
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::{
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
            shell::server::xdg_toplevel,
        },
        wayland_protocols_misc::server_decoration::server::{
            org_kde_kwin_server_decoration::{Mode as KdeMode, OrgKdeKwinServerDecoration},
            org_kde_kwin_server_decoration_manager::Mode as KdeDefaultMode,
        },
        wayland_server::{
            Client, DisplayHandle, Resource,
            backend::{ClientData, ClientId, DisconnectReason},
            protocol::{
                wl_buffer::WlBuffer, wl_output, wl_seat::WlSeat, wl_shm, wl_surface::WlSurface,
            },
        },
    },
    utils::{Logical, Rectangle, SERIAL_COUNTER, Serial, Transform},
    wayland::{
        buffer::BufferHandler,
        compositor::{
            BufferAssignment, CompositorClientState, CompositorHandler, CompositorState, Damage,
            SubsurfaceCachedState, SurfaceAttributes, TraversalAction, get_parent,
            is_sync_subsurface, with_states, with_surface_tree_downward,
        },
        input_method::{InputMethodHandler, InputMethodManagerState, PopupSurface as ImePopup},
        output::OutputHandler,
        selection::{
            SelectionHandler, SelectionSource, SelectionTarget,
            data_device::{
                ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
                current_data_device_selection_userdata, request_data_device_client_selection,
                set_data_device_focus, set_data_device_selection,
            },
            primary_selection::{
                PrimarySelectionHandler, PrimarySelectionState, current_primary_selection_userdata,
                request_primary_client_selection, set_primary_focus, set_primary_selection,
            },
        },
        shell::kde::decoration::{KdeDecorationHandler, KdeDecorationState},
        shell::xdg::{
            Configure, PopupSurface, PositionerState, SurfaceCachedState, ToplevelSurface,
            XdgShellHandler, XdgShellState, XdgToplevelSurfaceData,
            decoration::{XdgDecorationHandler, XdgDecorationState},
        },
        shm::{ShmHandler, ShmState, with_buffer_contents},
        text_input::{TextInputManagerState, TextInputSeat},
        virtual_keyboard::VirtualKeyboardManagerState,
    },
};
use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Write},
    os::{
        fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Instant,
};

#[derive(Default)]
pub struct ClientState {
    compositor: CompositorClientState,
}
impl ClientData for ClientState {
    fn initialized(&self, _: ClientId) {}
    fn disconnected(&self, _: ClientId, reason: DisconnectReason) {
        println!("XR_WAYLAND_CLIENT_DISCONNECTED={reason:?}");
    }
}
#[derive(Clone)]
struct Surface {
    initial_size: Option<String>,
    id: u64,
    surface: WlSurface,
    buffer: Option<WlBuffer>,
    content_shape: Option<ShmShape>,
    top: Option<ToplevelSurface>,
    x11: Option<smithay::xwayland::X11Surface>,
    popup: Option<PopupSurface>,
    parent: Option<u64>,
    width: i32,
    height: i32,
    configured: (i32, i32),
    ack: u32,
    commit: u64,
    frame: u64,
    role: &'static str,
    app_id: String,
    title: String,
    popup_position: (i32, i32),
    mapped: bool,
    hidden: bool,
    video: bool,
    fullscreen: bool,
}
#[derive(PartialEq, Eq)]
enum WindowResult {
    Applied,
    ImmersiveLaunch,
    SurfaceRemoved,
}

struct LaunchRequest {
    origin: Value,
    app_id: String,
    pid: Option<u32>,
    started: Instant,
    exit: Option<String>,
    immersive: bool,
}
#[derive(Clone, Copy, PartialEq, Eq)]
struct ShmShape {
    width: i32,
    height: i32,
    scale: i32,
    transform: wl_output::Transform,
    format: wl_shm::Format,
}
struct Snapshot {
    command: Outgoing,
    damage: Vec<[i32; 4]>,
    shape: ShmShape,
}
struct ClipboardRead {
    bytes: Vec<u8>,
    fd: std::fs::File,
    mime: String,
    started: Instant,
    target: SelectionTarget,
    origin: &'static str,
}

pub struct State {
    dh: DisplayHandle,
    compositor: CompositorState,
    xdg: XdgShellState,
    _decoration: XdgDecorationState,
    kde_decoration: KdeDecorationState,
    kde_mode_requests: HashMap<smithay::reexports::wayland_server::backend::ObjectId, u32>,
    shm: ShmState,
    gpu_buffers: dmabuf::Buffers,
    seat_state: SeatState<Self>,
    seat: Seat<Self>,
    data_device: DataDeviceState,
    primary: PrimarySelectionState,
    _text_input: TextInputManagerState,
    _input_method: InputMethodManagerState,
    _virtual_keyboard: VirtualKeyboardManagerState,
    output: Output,
    xwayland_shell: smithay::wayland::xwayland_shell::XWaylandShellState,
    xwayland_loop: Option<smithay::reexports::calloop::EventLoop<'static, State>>,
    xwm: Option<smithay::xwayland::X11Wm>,
    xwayland_handle: Option<smithay::reexports::calloop::LoopHandle<'static, State>>,
    x11_selections: Vec<(SelectionTarget, String)>,
    x11_display: Option<String>,
    x11_windows: Vec<smithay::xwayland::X11Surface>,
    pending_x11_launches: Vec<String>,
    popups: PopupManager,
    surfaces: HashMap<u64, Surface>,
    next_surface: u64,
    next_buffer: u64,
    focus_epoch: u64,
    retired_focus: Option<(u64, u64)>,
    focus: Option<u64>,
    pointer_at: (f64, f64),
    started: Instant,
    metadata: VecDeque<Outgoing>,
    snapshots: HashMap<u64, Snapshot>,
    desktop_visible: bool,
    deferred: HashMap<u64, (WlBuffer, i32, wl_output::Transform)>,
    clipboard_reads: Vec<ClipboardRead>,
    clipboard_requests: Vec<(SelectionTarget, String)>,
    children: Vec<Child>,
    launches: Vec<LaunchRequest>,
    socket_name: String,
    pub bridge: Bridge,
    snapshots_sent: u64,
    releases: u64,
    stopped: bool,
    pub quit_requested: bool,
}
impl State {
    pub fn new(dh: DisplayHandle, bridge: Bridge, socket_name: String) -> Result<Self> {
        let compositor = CompositorState::new::<Self>(&dh);
        smithay::wayland::content_type::ContentTypeState::new::<Self>(&dh);
        let xdg = XdgShellState::new::<Self>(&dh);
        let shm = ShmState::new::<Self>(&dh, []);
        let gpu_buffers = dmabuf::Buffers::new(&dh, bridge.dmabuf_feedback.as_ref())?;
        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(&dh, "xr-seat");
        seat.add_keyboard(XkbConfig::default(), 250, 30)?;
        seat.add_pointer();
        let output = Output::new(
            "XR-VIRTUAL-0".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "openKylin".into(),
                model: "XR private display".into(),
            },
        );
        output.create_global::<Self>(&dh);
        let mode = Mode {
            size: (bridge.window_size[0], bridge.window_size[1]).into(),
            refresh: 60000,
        };
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            None,
            Some((0, 0).into()),
        );
        output.set_preferred(mode);
        Ok(Self {
            compositor,
            xdg,
            _decoration: XdgDecorationState::new::<Self>(&dh),
            kde_decoration: KdeDecorationState::new::<Self>(&dh, KdeDefaultMode::Server),
            kde_mode_requests: HashMap::new(),
            shm,
            gpu_buffers,
            seat_state,
            seat,
            data_device: DataDeviceState::new::<Self>(&dh),
            primary: PrimarySelectionState::new::<Self>(&dh),
            _text_input: TextInputManagerState::new::<Self>(&dh),
            _input_method: InputMethodManagerState::new::<Self, _>(&dh, |_| true),
            _virtual_keyboard: VirtualKeyboardManagerState::new::<Self, _>(&dh, |_| true),
            dh: dh.clone(),
            output,
            xwayland_shell: smithay::wayland::xwayland_shell::XWaylandShellState::new::<Self>(&dh),
            xwayland_loop: None,
            xwm: None,
            xwayland_handle: None,
            x11_selections: Vec::new(),
            x11_display: None,
            x11_windows: Vec::new(),
            pending_x11_launches: Vec::new(),
            popups: PopupManager::default(),
            surfaces: HashMap::new(),
            next_surface: 1,
            next_buffer: 1,
            focus_epoch: 0,
            retired_focus: None,
            focus: None,
            pointer_at: (0.0, 0.0),
            started: Instant::now(),
            metadata: VecDeque::new(),
            snapshots: HashMap::new(),
            desktop_visible: true,
            deferred: HashMap::new(),
            clipboard_reads: Vec::new(),
            clipboard_requests: Vec::new(),
            children: Vec::new(),
            launches: Vec::new(),
            socket_name,
            bridge,
            snapshots_sent: 0,
            releases: 0,
            stopped: false,
            quit_requested: false,
        })
    }
    fn emit(&mut self, kind: &'static str, payload: Value) {
        if kind == "WindowState" {
            if let Some(existing) =
                self.metadata.iter_mut().rev().find(|old| {
                    old.kind == kind && old.payload["surface_id"] == payload["surface_id"]
                })
            {
                existing.payload = payload;
                return;
            }
        }
        self.metadata.push_back(Outgoing {
            kind,
            payload,
            fds: Vec::new(),
        });
    }
    fn id_for(&self, wl: &WlSurface) -> Option<u64> {
        self.surfaces
            .values()
            .find(|s| &s.surface == wl)
            .map(|s| s.id)
    }
    fn register(&mut self, wl: WlSurface, role: &'static str, parent: Option<u64>) -> u64 {
        if let Some(id) = self.id_for(&wl) {
            return id;
        }
        let id = self.next_surface;
        self.next_surface += 1;
        self.output.enter(&wl);
        self.surfaces.insert(
            id,
            Surface {
                initial_size: if parent.is_none() && matches!(role, "toplevel" | "xwayland") {
                    application::desktop_preferences().size.filter(|s| matches!(s.as_str(), "small" | "large"))
                } else { None },
                id,
                surface: wl,
                buffer: None,
                content_shape: None,
                top: None,
                x11: None,
                popup: None,
                parent,
                width: 800,
                height: 600,
                configured: (800, 600),
                ack: 0,
                commit: 0,
                frame: 0,
                role,
                app_id: String::new(),
                title: String::new(),
                popup_position: (0, 0),
                mapped: false,
                hidden: false,
                video: false,
                fullscreen: false,
            },
        );
        id
    }
    fn window_state(&mut self, id: u64) {
        let Some(s) = self.surfaces.get(&id) else {
            return;
        };
        // Transport (Xwayland) is not a window role. Only managed, independent
        // application windows get Shell's companion controls; menus, tooltips,
        // splash windows and transient children remain parent-owned surfaces.
        let window_controls = if let Some(x11) = &s.x11 {
            use smithay::xwayland::xwm::WmWindowType;
            !x11.is_override_redirect()
                && x11.is_transient_for().is_none()
                && matches!(
                    x11.window_type(),
                    None | Some(
                        WmWindowType::Normal | WmWindowType::Dialog | WmWindowType::Utility
                    )
                )
        } else {
            s.role == "toplevel" && s.parent.is_none()
        };
        // XWM can report the child before the owner's wl_surface association.
        // Keep global dialogs (WM_TRANSIENT_FOR = root) usable.
        let waiting_for_parent = s.parent.is_none()
            && s.x11.as_ref().and_then(|x| x.is_transient_for()).is_some_and(|id| {
                self.x11_windows.iter().any(|w| w.window_id() == id)
            });
        let fullscreen = s.x11.as_ref().map_or(s.fullscreen, |x11| x11.is_fullscreen());
        self.emit("WindowState", json!({"surface_id":id.to_string(),"app_id":s.app_id,"title":s.title,
            "width":s.width,"height":s.height,"configured_width":s.configured.0,"configured_height":s.configured.1,
            "acked_configure":s.ack.to_string(),"parent_surface_id":s.parent.map(|v|v.to_string()),
            "role":s.role,"initial_size":s.initial_size,"window_controls":window_controls,"fullscreen":fullscreen,
            "x11_override_redirect":s.x11.as_ref().map(|x|x.is_override_redirect()),
            "x11_window_type":s.x11.as_ref().map(|x|format!("{:?}",x.window_type())),
            "client_side_decorated":s.x11.as_ref().map(|x|x.is_decorated()),
            "popup_x":s.popup_position.0,"popup_y":s.popup_position.1,
            "mapped":s.mapped && !waiting_for_parent,"commit_serial":s.commit.to_string()}));
    }
    fn remove(&mut self, id: u64) {
        if self.surfaces.remove(&id).is_some() {
            self.release_deferred(id, None);
            self.snapshots.remove(&id);
            self.emit("WindowRemoved", json!({"surface_id":id.to_string()}));
            if self.focus == Some(id) {
                self.retired_focus = Some((self.focus_epoch, id));
                self.apply_focus(None);
                self.focus = None;
            }
        }
    }
    fn update_toplevel(&mut self, top: &ToplevelSurface) {
        let Some(id) = self.id_for(top.wl_surface()) else {
            return;
        };
        let (title, app, parent) = with_states(top.wl_surface(), |st| {
            let d = st
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .unwrap()
                .lock()
                .unwrap();
            (
                d.title.clone().unwrap_or_default(),
                d.app_id.clone().unwrap_or_default(),
                d.parent.clone(),
            )
        });
        let parent = parent.as_ref().and_then(|wl| self.id_for(wl));
        let s = self.surfaces.get_mut(&id).unwrap();
        s.title = title;
        s.app_id = app;
        if s.parent.is_none() && parent.is_some() && !s.mapped {
            // A dialog chooses its natural size instead of inheriting the
            // desktop's initial maximized canvas. Do not resize live clients.
            top.with_pending_state(|state| state.size = None);
            top.send_pending_configure();
            s.configured = (0, 0);
        }
        s.parent = parent;
        self.window_state(id);
    }
    fn capture_surface(&mut self, wl: &WlSurface) {
        let parent = get_parent(wl).as_ref().and_then(|p| self.id_for(p));
        // Cursor and otherwise unassociated surfaces must not become desktop windows.
        if self.id_for(wl).is_none() && parent.is_none() {
            return;
        }
        let id = self
            .id_for(wl)
            .unwrap_or_else(|| self.register(wl.clone(), "subsurface", parent));
        if parent.is_some() {
            let offset = with_states(wl, |st| {
                st.cached_state
                    .get::<SubsurfaceCachedState>()
                    .current()
                    .location
            });
            let s = self.surfaces.get_mut(&id).unwrap();
            if s.popup_position != (offset.x, offset.y) {
                s.popup_position = (offset.x, offset.y);
                self.window_state(id);
            }
        }
        self.surfaces.get_mut(&id).unwrap().video = with_states(wl, |states| {
            use smithay::wayland::content_type::ContentTypeSurfaceCachedState;
            use smithay::reexports::wayland_protocols::wp::content_type::v1::server::wp_content_type_v1::Type;
            *states.cached_state.get::<ContentTypeSurfaceCachedState>().current().content_type() == Type::Video
        });
        let (assignment, damage, scale, transform) = with_states(wl, |s| {
            let mut attr = s.cached_state.get::<SurfaceAttributes>();
            let a = attr.current();
            let damage = std::mem::take(&mut a.damage);
            (a.buffer.take(), damage, a.buffer_scale, a.buffer_transform)
        });
        if matches!(assignment, Some(BufferAssignment::Removed)) {
            self.release_deferred(id, None);
            self.snapshots.remove(&id);
            if let Some(s) = self.surfaces.get_mut(&id) {
                s.mapped = false;
                s.buffer = None;
                s.content_shape = None;
                s.fullscreen = false;
            }
            self.window_state(id);
            return;
        }
        let attached = matches!(assignment, Some(BufferAssignment::NewBuffer(_)));
        if let Some(BufferAssignment::NewBuffer(buffer)) = assignment {
            self.release_deferred(id, Some(&buffer));
            self.surfaces.get_mut(&id).unwrap().buffer = Some(buffer);
        } else if damage.is_empty()
            && self.surfaces[&id]
                .content_shape
                .is_some_and(|shape| shape.scale == scale && shape.transform == transform)
        {
            return;
        }
        // A damage-only commit updates the currently attached buffer. Releasing
        // our copied snapshot does not detach that buffer from the wl_surface.
        let Some(buffer) = self.surfaces[&id].buffer.clone() else {
            return;
        };
        if let Ok(image) = smithay::wayland::dmabuf::get_dmabuf(&buffer) {
            if attached {
                let result = if transform != wl_output::Transform::Normal {
                    Err(anyhow::anyhow!(
                        "unsupported DMA-BUF transform {transform:?}"
                    ))
                } else {
                    self.publish_gpu_buffer(id, wl, &buffer, image, scale)
                };
                if let Err(error) = result {
                    buffer.post_error(0u32, format!("DMA-BUF submission: {error:#}"));
                }
            }
            return;
        }
        // Keep the last attachment owned until display resumes. A damage-only
        // commit on an already released buffer still needs an immediate copy.
        if !self.desktop_visible
            && self.surfaces[&id].mapped
            && (attached || self.deferred.contains_key(&id))
        {
            self.deferred.insert(id, (buffer, scale, transform));
            return;
        }
        self.publish_buffer(id, buffer, scale, transform, attached, damage, false);
    }

    fn release_deferred(&mut self, id: u64, replacement: Option<&WlBuffer>) {
        if self
            .deferred
            .get(&id)
            .is_some_and(|(held, _, _)| Some(held) != replacement)
            && let Some((held, _, _)) = self.deferred.remove(&id)
            && held.is_alive()
        {
            held.release();
        }
    }

    pub fn set_desktop_visible(&mut self, visible: bool) {
        if self.desktop_visible == visible {
            return;
        }
        self.desktop_visible = visible;
        if visible {
            for (id, (buffer, scale, transform)) in std::mem::take(&mut self.deferred) {
                self.publish_buffer(id, buffer, scale, transform, true, Vec::new(), true);
            }
        }
    }

    fn publish_buffer(
        &mut self,
        id: u64,
        buffer: WlBuffer,
        scale: i32,
        transform: wl_output::Transform,
        attached: bool,
        damage: Vec<Damage>,
        force_full: bool,
    ) {
        let snapshot = with_buffer_contents(
            &buffer,
            |ptr, len, b| -> Result<Option<(OwnedFd, ShmShape, &'static str, Vec<[i32; 4]>)>> {
                ensure!(
                    b.width > 0
                        && b.height > 0
                        && b.width <= 8192
                        && b.height <= 8192
                        && b.stride >= b.width * 4
                        && b.offset >= 0,
                    "invalid shm geometry"
                );
                ensure!(transform==smithay::reexports::wayland_server::protocol::wl_output::Transform::Normal,"unsupported buffer transform");
                let last = b.offset as usize
                    + (b.height as usize - 1) * b.stride as usize
                    + b.width as usize * 4;
                ensure!(
                    last <= len && b.width as usize * b.height as usize * 4 <= 134217728,
                    "shm extends beyond pool"
                );
                let format = match b.format {
                    wl_shm::Format::Argb8888 => "argb8888",
                    wl_shm::Format::Xrgb8888 => "xrgb8888",
                    _ => bail!("unsupported shm format"),
                };
                let shape = ShmShape {
                    width: b.width,
                    height: b.height,
                    scale,
                    transform,
                    format: b.format,
                };
                let mut rectangles = shm_damage::rectangles(
                    &damage,
                    b.width,
                    b.height,
                    scale,
                    force_full || self.surfaces[&id].content_shape != Some(shape),
                )?;
                if rectangles.is_empty() {
                    return Ok(None);
                }
                // Preserve changes coalesced out of the bounded bridge queue.
                let full = [0, 0, b.width, b.height];
                if let Some(pending) = self.snapshots.get(&id)
                    && pending.shape == shape
                    && !rectangles.contains(&full)
                {
                    if pending.damage.contains(&full) {
                        rectangles.clear();
                        rectangles.push(full);
                    } else {
                        for rect in &pending.damage {
                            if !rectangles.contains(rect) {
                                rectangles.push(*rect);
                            }
                        }
                    }
                }
                let rectangles = shm_damage::bounded(rectangles, b.width, b.height);
                // The bounds check covers the last visible byte of the last row.
                // Seal the private copy while Smithay still owns the mapping.
                let fd = unsafe {
                    xr_component_ipc::sealed_snapshot(
                        ptr.add(b.offset as usize),
                        b.stride as usize,
                        &rectangles,
                    )
                }?;
                Ok(Some((fd, shape, format, rectangles)))
            },
        );
        // The snapshot owns the copied bytes before the application reuses its buffer.
        if attached && buffer.is_alive() {
            buffer.release();
        }
        match snapshot {
            Ok(Ok(None)) => {}
            Ok(Ok(Some((fd, shape, format, rectangles)))) => {
                let ShmShape { width, height, .. } = shape;
                let s = self.surfaces.get_mut(&id).unwrap();
                s.content_shape = Some(shape);
                s.width = width / scale;
                s.height = height / scale;
                s.frame += 1;
                s.commit += 1;
                s.mapped = true;
                let frame = s.frame;
                let commit = s.commit;
                self.window_state(id);
                let buffer_id = self.next_buffer;
                self.next_buffer += 1;
                let payload = json!({"window_server_generation":self.bridge.generation,"surface_id":id.to_string(),
                    "buffer_id":buffer_id.to_string(),"frame_id":frame.to_string(),"commit_serial":commit.to_string(),
                    "width_px":width,"height_px":height,"length_bytes":rectangles.iter().map(|r|i64::from(r[2])*i64::from(r[3])*4).sum::<i64>(),
                    "fd_index":0,"format":format,"alpha_mode":if format=="argb8888"{"premultiplied"}else{"opaque"},
                    "colour_space":"srgb","damage_rects":rectangles});
                self.snapshots.insert(
                    id,
                    Snapshot {
                        command: Outgoing {
                            kind: "ShmBufferCommit",
                            payload,
                            fds: vec![fd],
                        },
                        damage: rectangles,
                        shape,
                    },
                );
            }
            Ok(Err(e)) => {
                // A short backing file faults inside writev rather than in
                // Smithay's userspace SIGBUS guard.
                if e.downcast_ref::<std::io::Error>()
                    .and_then(|err| err.raw_os_error())
                    == Some(libc::EFAULT)
                {
                    buffer.post_error(wl_shm::Error::InvalidFd, "Bad pool size.");
                } else {
                    buffer.post_error(
                        wl_shm::Error::InvalidStride,
                        format!("SHM buffer rejected: {e:#}"),
                    );
                }
            }
            Err(e) => buffer.post_error(
                wl_shm::Error::InvalidFd,
                format!("SHM buffer access failed: {e:?}"),
            ),
        }
    }
    pub fn flush_bridge(&mut self) -> Result<()> {
        while let Some(command) = self.metadata.pop_front() {
            match self.bridge.try_send(command) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(command)) => {
                    self.metadata.push_front(command);
                    return Ok(());
                }
                Err(mpsc::TrySendError::Disconnected(_)) => bail!("Shell transport stopped"),
            }
        }
        let ids: Vec<_> = self.snapshots.keys().copied().collect();
        for id in ids {
            let snapshot = self.snapshots.remove(&id).unwrap();
            match self.bridge.try_send(snapshot.command) {
                Ok(()) => {
                    self.snapshots_sent += 1;
                }
                Err(mpsc::TrySendError::Full(command)) => {
                    self.snapshots.insert(
                        id,
                        Snapshot {
                            command,
                            ..snapshot
                        },
                    );
                    break;
                }
                Err(mpsc::TrySendError::Disconnected(_)) => bail!("Shell transport stopped"),
            }
        }
        Ok(())
    }
    pub fn wait_for_activity(
        &mut self,
        listener: BorrowedFd<'_>,
        display: BorrowedFd<'_>,
        until_frame: std::time::Duration,
    ) -> Result<()> {
        use nix::errno::Errno;
        use nix::poll::{PollFd, PollFlags, poll};

        // Retry a full outgoing queue promptly. Otherwise the next frame
        // callback is the deadline for maintenance without an event source.
        let timeout = if self.metadata.is_empty() && self.snapshots.is_empty() {
            until_frame
        } else {
            until_frame.min(std::time::Duration::from_millis(2))
        };
        let mut sources = vec![
            PollFd::new(self.bridge.incoming_ready.as_fd(), PollFlags::POLLIN),
            PollFd::new(listener, PollFlags::POLLIN),
            PollFd::new(display, PollFlags::POLLIN),
        ];
        if let Some(x11) = &self.xwayland_loop {
            sources.push(PollFd::new(x11.as_fd(), PollFlags::POLLIN));
        }
        sources.extend(
            self.clipboard_reads
                .iter()
                .map(|r| PollFd::new(r.fd.as_fd(), PollFlags::POLLIN)),
        );
        let gpu_start = sources.len();
        sources.extend(self.gpu_buffers.poll_fds());
        // Round up so the sub-millisecond remainder never becomes a busy loop.
        let millis = timeout.as_nanos().div_ceil(1_000_000) as u16;
        match poll(&mut sources, millis) {
            Err(Errno::EINTR) => return Ok(()),
            result => result?,
        };
        if sources[0].any() == Some(true) {
            // The queue was filled before the worker signalled. Only this
            // thread consumes the counter; a later packet will signal again.
            match self.bridge.incoming_ready.read() {
                Ok(_) | Err(Errno::EINTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let mut ready = Vec::new();
        for (i, fd) in sources[gpu_start..].iter().enumerate() {
            let events = fd.revents().context("unknown GPU eventfd poll flags")?;
            ensure!(
                !events.intersects(PollFlags::POLLNVAL | PollFlags::POLLERR | PollFlags::POLLHUP),
                "GPU sync eventfd failed: {events:?}"
            );
            if events.contains(PollFlags::POLLIN) {
                ready.push(i);
            }
        }
        drop(sources);
        self.pump_gpu_events(ready)
    }
    pub fn dispatch_bridge(&mut self) -> Result<()> {
        while let Ok(event) = self.bridge.incoming.try_recv() {
            match event {
                Incoming::Disconnected(error) => bail!("Shell disconnected: {error}"),
                Incoming::Packet(message) => {
                    let p = &message["payload"];
                    match message["type"].as_str().unwrap_or("") {
                        "SessionEnding" => {
                            println!(
                                "XR_WAYLAND_SESSION_ENDING reason={}",
                                p["reason"].as_str().unwrap_or("session ending")
                            );
                            self.quit_requested = true;
                            return Ok(());
                        }
                        "StateChanged" => {
                            if let Some(windows) = p["windows"].as_array() {
                                for window in windows {
                                    if window["window_server_generation"] != self.bridge.generation { continue; }
                                    let id = window["surface_id"].as_str().and_then(|s| s.parse::<u64>().ok());
                                    if let Some(surface) = id.and_then(|id| self.surfaces.get_mut(&id)) {
                                        surface.hidden = window["minimized"] == true ||
                                            window["workspace"] != p["active_workspace"];
                                    }
                                }
                            }
                        }
                        "AppletMapped" => {
                            let pid = u32::try_from(p["pid"].as_u64().context("missing applet PID")?)?;
                            let app = p["app_id"].as_str().context("missing applet ID")?;
                            if let Some(index) = self.launches.iter().position(|launch| {
                                launch.pid.is_some_and(|leader| application::in_launch_group(leader, pid))
                                    && application::same_app(&launch.app_id, app)
                            }) {
                                let launch = self.launches.remove(index);
                                let mut response = launch.origin;
                                response["app_id"] = launch.app_id.into();
                                self.emit("RequestResult", response);
                            }
                        }
                        "DmabufImportResult" => self.import_complete(p)?,
                        "BufferRelease" => self.releases += 1,
                        "FocusChanged" | "SurfaceInput" | "WindowIntent" => {
                            let kind = message["type"].as_str().unwrap();
                            let child_count = self.children.len();
                            let result =
                                if let Some(generation) = p["window_server_generation"].as_str() {
                                    if generation != self.bridge.generation {
                                        Err(anyhow::anyhow!("stale window server generation"))
                                    } else {
                                        self.handle_window_message(kind, p)
                                    }
                                } else {
                                    self.handle_window_message(kind, p)
                                };
                            if kind != "FocusChanged" {
                                if let (Some(origin_component), Some(origin_request)) = (
                                    p["origin_component_id"].as_str(),
                                    p["origin_request_id"].as_str(),
                                ) {
                                    let cancelled =
                                        matches!(result, Ok(WindowResult::SurfaceRemoved));
                                    let mut response = json!({"origin_component_id":origin_component,"origin_request_id":origin_request,"operation":kind,"success":result.is_ok() && !cancelled});
                                    if cancelled {
                                        response["message"] = "surface_removed".into();
                                    }
                                    if let Err(error) = &result {
                                        response["message"] = format!("{error:#}").into();
                                    }
                                    if kind == "WindowIntent"
                                        && p["intent"] == "launch"
                                        && result.is_ok()
                                    {
                                        self.launches.push(LaunchRequest {
                                            origin: response,
                                            app_id: p["app_id"].as_str().unwrap_or_default().into(),
                                            pid: (self.children.len() > child_count)
                                                .then(|| self.children.last().unwrap().id()),
                                            started: Instant::now(),
                                            exit: None,
                                            immersive: matches!(
                                                result,
                                                Ok(WindowResult::ImmersiveLaunch)
                                            ),
                                        });
                                    } else {
                                        self.emit("RequestResult", response);
                                    }
                                }
                            }
                            if let Err(error) = result {
                                eprintln!(
                                    "XR_WAYLAND_REQUEST_REJECTED type={kind} error={error:#}"
                                );
                                self.emit("Error", json!({"code":"invalid_request","message":format!("{error:#}"),"request_id":message["request_id"]}));
                            }
                        }
                        "ClipboardSet" => {
                            let text = p["text"].as_str().unwrap_or("");
                            ensure!(text.len() <= 60000, "clipboard exceeds protocol limit");
                            set_data_device_selection(
                                &self.dh,
                                &self.seat,
                                vec!["text/plain;charset=utf-8".into(), "text/plain".into()],
                                text.to_owned(),
                            );
                            if let Some(wm) = &mut self.xwm {
                                let _ = wm.new_selection(
                                    SelectionTarget::Clipboard,
                                    Some(vec![
                                        "text/plain;charset=utf-8".into(),
                                        "text/plain".into(),
                                    ]),
                                );
                            }
                            self.emit("ClipboardChanged",json!({"mime_type":"text/plain;charset=utf-8","text":text,"origin":"shell"}));
                        }
                        "Error" => bail!("shell rejected window-service request: {p}"),
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    }
    fn handle_window_message(&mut self, kind: &str, p: &Value) -> Result<WindowResult> {
        match kind {
            "FocusChanged" => self
                .focus_changed_message(p)
                .map(|()| WindowResult::Applied),
            "SurfaceInput" => self.surface_input(p),
            "WindowIntent" => self.window_intent(p).map(|immersive| {
                if immersive {
                    WindowResult::ImmersiveLaunch
                } else {
                    WindowResult::Applied
                }
            }),
            _ => unreachable!(),
        }
    }
    fn focus_changed_message(&mut self, p: &Value) -> Result<()> {
        let epoch = p["focus_epoch"]
            .as_str()
            .context("missing focus epoch")?
            .parse::<u64>()?;
        ensure!(epoch >= self.focus_epoch, "stale focus epoch");
        let requested = p["surface_id"]
            .as_str()
            .map(str::parse::<u64>)
            .transpose()?;
        let valid = requested.is_none_or(|id| self.surfaces.contains_key(&id));
        self.focus_epoch = epoch;
        if valid {
            self.retired_focus = None;
            self.apply_focus(requested);
            self.focus = requested;
        }
        self.emit("FocusApplied",json!({"focus_epoch":epoch.to_string(),"surface_id":requested.map(|v|v.to_string()),"success":valid}));
        Ok(())
    }

    // Shell identifies the visible plane, which can be a render-only
    // wl_subsurface. Keep its focus epoch but activate the owning client.
    fn keyboard_owner(&self, mut id: u64) -> Option<u64> {
        for _ in 0..self.surfaces.len() {
            let s = self.surfaces.get(&id)?;
            if s.role != "subsurface" {
                return Some(id);
            }
            id = s.parent?;
        }
        None
    }

    fn pointer_target(
        &self,
        mut id: u64,
        mut x: f64,
        mut y: f64,
    ) -> Option<(WlSurface, (f64, f64))> {
        for _ in 0..self.surfaces.len() {
            let s = self.surfaces.get(&id)?;
            if !s.mapped {
                return None;
            }
            let accepts = with_states(&s.surface, |st| {
                st.cached_state
                    .get::<SurfaceAttributes>()
                    .current()
                    .input_region
                    .as_ref()
                    .is_none_or(|region| region.contains((x.floor() as i32, y.floor() as i32)))
            });
            if accepts && x >= 0. && y >= 0. && x < s.width as f64 && y < s.height as f64 {
                return Some((s.surface.clone(), (x, y)));
            }
            // Never fall through an xdg popup, dialog or X11 transient.
            if s.role != "subsurface" {
                return None;
            }
            x += s.popup_position.0 as f64;
            y += s.popup_position.1 as f64;
            id = s.parent?;
        }
        None
    }

    fn apply_focus(&mut self, id: Option<u64>) {
        let id = id.and_then(|id| self.keyboard_owner(id));
        for s in self.surfaces.values() {
            if let Some(x11) = &s.x11 {
                let _ = x11.set_activated(Some(s.id) == id);
            }
            if let Some(top) = &s.top {
                top.with_pending_state(|pending| {
                    if Some(s.id) == id {
                        pending.states.set(xdg_toplevel::State::Activated);
                    } else {
                        pending.states.unset(xdg_toplevel::State::Activated);
                    }
                });
                top.send_pending_configure();
            }
        }
        let surface = id.and_then(|id| {
            self.surfaces.get(&id).map(|s| KeyboardFocus {
                surface: s.surface.clone(),
                x11: s.x11.clone(),
            })
        });
        let keyboard = self.seat.get_keyboard().unwrap();
        keyboard.set_focus(self, surface, SERIAL_COUNTER.next_serial());
    }
    fn surface_input(&mut self, p: &Value) -> Result<WindowResult> {
        let epoch = p["focus_epoch"]
            .as_str()
            .context("missing input focus epoch")?
            .parse::<u64>()?;
        let id = p["surface_id"]
            .as_str()
            .context("missing input surface")?
            .parse::<u64>()?;
        if self.retired_focus == Some((epoch, id)) {
            self.emit("SurfaceInputCancelled",json!({"surface_id":id.to_string(),"focus_epoch":epoch.to_string(),"reason":"surface_removed"}));
            return Ok(WindowResult::SurfaceRemoved);
        }
        ensure!(
            epoch == self.focus_epoch && self.focus == Some(id),
            "stale input focus"
        );
        ensure!(self.surfaces.contains_key(&id), "input surface is gone");
        let time = self.started.elapsed().as_millis() as u32;
        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.seat.get_pointer().unwrap();
        match p["kind"].as_str().context("missing input kind")? {
            "pointer_motion" => {
                let x = p["x"].as_f64().context("missing x")?;
                let y = p["y"].as_f64().context("missing y")?;
                ensure!(x.is_finite() && y.is_finite(), "non-finite pointer");
                let target = self.pointer_target(id, x, y);
                let (x, y) = target.as_ref().map_or((x, y), |(_, point)| *point);
                self.pointer_at = (x, y);
                pointer.motion(
                    self,
                    target.map(|(wl, _)| (wl, (0.0, 0.0).into())),
                    &MotionEvent {
                        location: (x, y).into(),
                        serial,
                        time,
                    },
                );
                pointer.frame(self);
            }
            "pointer_button" => {
                let button = p["button"].as_u64().context("missing Linux button")? as u32;
                let state = if p["pressed"].as_bool().unwrap_or(false) {
                    ButtonState::Pressed
                } else {
                    ButtonState::Released
                };
                pointer.button(
                    self,
                    &ButtonEvent {
                        serial,
                        time,
                        button,
                        state,
                    },
                );
                pointer.frame(self);
            }
            "key" => {
                let key = p["keycode"].as_u64().context("missing evdev keycode")?;
                ensure!(key <= 767, "invalid evdev keycode");
                let state = if p["pressed"].as_bool().unwrap_or(false) {
                    KeyState::Pressed
                } else {
                    KeyState::Released
                };
                let keyboard = self.seat.get_keyboard().unwrap();
                keyboard.input::<(), _>(
                    self,
                    ((key as u32) + 8).into(),
                    state,
                    serial,
                    time,
                    |_, _, _| FilterResult::Forward,
                );
            }
            "text" => {
                let text = p["text"].as_str().context("missing text")?;
                let mut active = false;
                self.seat.text_input().with_active_text_input(|ti, _| {
                    ti.commit_string(Some(text.into()));
                    active = true;
                });
                self.seat.text_input().done(false);
                ensure!(
                    active,
                    "focused application has no active text-input-v3 object"
                );
            }
            "scroll" => {
                // GTK needs wheel ticks as well as logical distances. A detent
                // spans ten logical units and 120 high-resolution wheel units.
                const V120_PER_UNIT: f64 = 120.0 / 10.0;
                let x = p["dx"].as_f64().unwrap_or(0.0);
                let y = p["dy"].as_f64().unwrap_or(0.0);
                pointer.axis(
                    self,
                    AxisFrame::new(time)
                        .source(AxisSource::Wheel)
                        .v120(Axis::Horizontal, (x * V120_PER_UNIT).round() as i32)
                        .v120(Axis::Vertical, (y * V120_PER_UNIT).round() as i32)
                        .value(Axis::Horizontal, x)
                        .value(Axis::Vertical, y),
                );
                pointer.frame(self);
            }
            _ => bail!("unsupported surface input"),
        }
        Ok(WindowResult::Applied)
    }
    fn window_intent(&mut self, p: &Value) -> Result<bool> {
        let intent = p["intent"].as_str().context("missing intent")?;
        if intent == "launch" {
            return self.launch(
                p["app_id"].as_str().context("missing app ID")?,
                p["x11"].as_bool().unwrap_or(false),
            );
        }
        let id = p["surface_id"]
            .as_str()
            .context("missing window surface")?
            .parse::<u64>()?;
        let s = self.surfaces.get(&id).context("window is gone")?.clone();
        match intent {
            "close" => {
                if let Some(top) = s.top {
                    top.send_close();
                } else if let Some(x11) = s.x11 {
                    x11.close()?;
                } else if let Some(popup) = s.popup {
                    popup.send_popup_done();
                }
            }
            "resize" => {
                let width = p["width"]
                    .as_i64()
                    .context("missing width")?
                    .clamp(64, 8192) as i32;
                let height = p["height"]
                    .as_i64()
                    .context("missing height")?
                    .clamp(64, 8192) as i32;
                if let Some(top) = s.top {
                    top.with_pending_state(|state| state.size = Some((width, height).into()));
                    top.send_configure();
                    self.surfaces.get_mut(&id).unwrap().configured = (width, height);
                    self.window_state(id);
                } else if let Some(x11) = s.x11 {
                    x11.configure(Some(Rectangle::new((0, 0).into(), (width, height).into())))?;
                    self.surfaces.get_mut(&id).unwrap().configured = (width, height);
                    self.window_state(id);
                }
            }
            "focus" => {} // Spatial focus is changed only by FocusChanged/FocusApplied.
            "move" => {}  // World-space movement belongs to Shell.
            _ => bail!("unsupported window intent"),
        }
        Ok(false)
    }
    pub fn launch_startup(&mut self) {
        let mut seen = std::collections::HashSet::new();
        for key in application::desktop_preferences().startup.into_iter().take(32) {
            if !key.ends_with(".desktop") || key.starts_with("xr-synapse-")
                || !seen.insert(key.clone()) {
                continue;
            }
            if let Err(error) = self.launch(&key, false) {
                eprintln!("XR startup application unavailable: {error}");
            }
        }
    }

    pub fn launch(&mut self, id: &str, x11: bool) -> Result<bool> {
        ensure!(
            !id.contains('/') && !id.contains(".."),
            "application ID must be a desktop basename"
        );
        let filename = if id.ends_with(".desktop") {
            id.to_owned()
        } else {
            format!("{id}.desktop")
        };
        let mut paths = Vec::new();
        if let Some(home) = std::env::var_os("XDG_DATA_HOME") {
            paths.push(std::path::PathBuf::from(home).join("applications"));
        } else if let Some(home) = std::env::var_os("HOME") {
            paths.push(std::path::PathBuf::from(home).join(".local/share/applications"));
        }
        paths.extend(
            std::env::var("XDG_DATA_DIRS")
                .unwrap_or_else(|_| "/usr/local/share:/usr/share".into())
                .split(':')
                .map(|p| std::path::PathBuf::from(p).join("applications")),
        );
        // Remote launch IDs resolve through one installed handler. The handler
        // checks the active private catalogue before opening an Android session.
        let remote = filename.strip_prefix("xr-synapse-").and_then(|id| id.strip_suffix(".desktop"));
        let path = if remote.is_some_and(|id| id.len() <= 180 && id.contains('.')
            && id.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))) {
            std::path::PathBuf::from("/usr/share/xr/synapse/android-window.desktop")
        } else { paths
            .into_iter()
            .map(|p| p.join(&filename))
            .find(|p| p.is_file())
            .context("desktop application is not installed")? };
        let text = std::fs::read_to_string(&path)?;
        let mut group = false;
        let mut exec = None;
        let mut backend = None;
        let mut terminal = false;
        let mut immersive = false;
        let mut name = filename.clone();
        let mut directory = None;
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                group = line == "[Desktop Entry]";
            } else if group {
                if let Some(value) = line.strip_prefix("Exec=") {
                    exec = Some(value.to_owned());
                }
                if let Some(value) = line.strip_prefix("X-XR-Backend=") {
                    backend = Some(value.to_owned());
                }
                if line == "X-XR-Immersive=true" {
                    immersive = true;
                }
                if line == "Terminal=true" {
                    terminal = true;
                }
                if let Some(value) = line.strip_prefix("Name=") {
                    name = value.into();
                }
                if let Some(value) = line.strip_prefix("Name[zh_CN]=") {
                    name = value.into();
                }
                if let Some(value) = line.strip_prefix("Path=").filter(|s| !s.is_empty()) {
                    directory = Some(value.to_owned());
                }
                if line == "Hidden=true" {
                    bail!("desktop application is hidden");
                }
            }
        }
        let x11 = !immersive && (x11 || application::use_x11(&filename, backend.as_deref())?);
        if x11 && self.x11_display.is_none() {
            ensure!(self.xwayland_loop.is_some(), "Xwayland was not enabled");
            self.pending_x11_launches.push(id.to_owned());
            return Ok(false);
        }
        let words = shlex::split(&exec.context("desktop entry has no Exec")?)
            .context("invalid desktop Exec quoting")?;
        let words: Vec<String> = words
            .into_iter()
            .filter_map(|w| {
                if ["%f", "%F", "%u", "%U", "%i"].contains(&w.as_str()) {
                    None
                } else {
                    Some(
                        w.replace("%%", "%")
                            .replace("%k", &path.to_string_lossy())
                            .replace("%c", id),
                    )
                }
            })
            .collect();
        let (program, args) = words.split_first().context("desktop Exec is empty")?;
        let mut command = if terminal {
            let mut terminal = Command::new("mate-terminal");
            terminal.args(["--disable-factory", "--execute", program]);
            terminal
        } else if filename == "kylin-screenshot.desktop" {
            let mut service = Command::new("/usr/lib/xr/wayland/xr-application-service");
            service.args(["org.dharkael.kylinscreenshot", program]);
            service
        } else {
            Command::new(program)
        };
        if let Err(error) = application::configure_application(&mut command) {
            eprintln!("Cannot read XR application preferences: {error}");
        }
        if let Some(directory) = directory {
            command.current_dir(directory);
        }
        command
            .args(args)
            .env("WAYLAND_DISPLAY", &self.socket_name)
            .env("QT_QPA_PLATFORM", "wayland;xcb")
            .env("QT_WAYLAND_SHELL_INTEGRATION", "xdg-shell")
            .env("GDK_BACKEND", "wayland,x11")
            .env("GTK_CSD", "0")
            .stdin(Stdio::null());
        if self.bridge.dmabuf_feedback.is_none() {
            command
                .env("QT_QUICK_BACKEND", "software")
                .env("GSK_RENDERER", "cairo");
        }
        // Some Wayland clients also query X11 desktop services. Keep that display
        // available without changing their explicitly selected QPA/GDK backend.
        if let Some(display) = &self.x11_display {
            command.env("DISPLAY", display);
        }
        if x11 {
            command
                .env("DISPLAY", self.x11_display.as_ref().unwrap())
                .env("QT_QPA_PLATFORM", "xcb")
                .env("GDK_BACKEND", "x11")
                // The profile's Wayland input modules require a Wayland GDK/
                // QPA display. X11 children need their own platform context.
                .env("GTK_IM_MODULE", "xim")
                .env("QT_IM_MODULE", "compose");
            let decoration = if filename.starts_with("peony") {
                Some("peony")
            } else if filename.starts_with("wps-office-") {
                Some("wps")
            } else {
                None
            };
            if let Some(policy) = decoration {
                let library = std::env::var_os("XR_QT_DECORATION_LIBRARY")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| "/usr/lib/xr/wayland/libxr-qt-decoration.so".into());
                ensure!(
                    library.is_file(),
                    "XR Qt decoration adapter is not installed"
                );
                let mut preload = library.into_os_string();
                if let Some(existing) = std::env::var_os("LD_PRELOAD").filter(|v| !v.is_empty()) {
                    preload.push(" ");
                    preload.push(existing);
                }
                command
                    .env("XR_QT_EXTERNAL_CONTROLS", policy)
                    .env("LD_PRELOAD", preload);
            }
        }
        if filename == "kylin-screenshot.desktop" {
            command.env("XDG_SESSION_TYPE", "x11");
        }
        command.process_group(0);
        // Desktop applications must not inherit the XR display owner's ambient
        // capabilities: bubblewrap rejects them when GTK starts image loaders.
        unsafe {
            command.pre_exec(application::clear_capabilities);
        }
        let child = command
            .spawn()
            .with_context(|| format!("启动 {name} 失败"))?;
        println!(
            "XR_WAYLAND_APP_START id={id} pid={} backend={}",
            child.id(),
            if x11 { "x11" } else { "wayland" }
        );
        self.children.push(child);
        Ok(immersive)
    }
    pub fn send_frames(&self, foreground_tick: bool, background_tick: bool) {
        let time = self.started.elapsed().as_millis() as u32;
        for surface in self.surfaces.values() {
            let mut hidden = false;
            let mut unrestricted = false;
            let mut ancestor = Some(surface);
            // Parents include X11 transients, XDG popups and wl_subsurfaces.
            for _ in 0..=self.surfaces.len() {
                let Some(s) = ancestor else { break };
                hidden |= s.hidden || !s.mapped;
                unrestricted |= self.focus == Some(s.id) || s.video || s.buffer.as_ref()
                    .is_some_and(|b| smithay::wayland::dmabuf::get_dmabuf(b).is_ok());
                ancestor = s.parent.and_then(|id| self.surfaces.get(&id));
                hidden |= s.parent.is_some() && ancestor.is_none();
            }
            if ancestor.is_some() || !frame_due(hidden, unrestricted, foreground_tick, background_tick) {
                continue;
            }
            with_states(&surface.surface, |st| {
                for cb in st.cached_state.get::<SurfaceAttributes>().current().frame_callbacks.drain(..) {
                    cb.done(time);
                }
            });
        }
    }
    pub fn refresh(&mut self) {
        self.popups.cleanup();
        self.poll_clipboard();
        if self.x11_display.is_some() {
            for app in std::mem::take(&mut self.pending_x11_launches) {
                match self.launch(&app, true) {
                    Ok(immersive) => {
                        let pid = self.children.last().map(Child::id);
                        for request in &mut self.launches {
                            if request.app_id == app && request.pid.is_none() {
                                request.pid = pid;
                                request.immersive = immersive;
                            }
                        }
                    }
                    Err(error) => {
                        for request in &mut self.launches {
                            if request.app_id == app {
                                request.exit = Some(format!("{error:#}"));
                            }
                        }
                    }
                }
            }
        }
        let dead: Vec<_> = self
            .surfaces
            .values()
            .filter(|s| !s.surface.is_alive())
            .map(|s| s.id)
            .collect();
        for id in dead {
            self.remove(id);
        }
        self.children.retain_mut(|child| match child.try_wait() {
            Ok(Some(status)) => {
                println!("XR_WAYLAND_APP_EXIT pid={} status={status}", child.id());
                for request in &mut self.launches {
                    if request.pid == Some(child.id()) {
                        request.exit = Some(status.to_string());
                    }
                }
                false
            }
            _ => true,
        });
        self.poll_launches();
    }
    fn poll_launches(&mut self) {
        let mut pending = Vec::new();
        for request in std::mem::take(&mut self.launches) {
            let mapped = self.surfaces.values().any(|surface| {
                if !surface.mapped || surface.parent.is_some() {
                    return false;
                }
                let pid = surface.x11.as_ref().and_then(|x| x.pid()).or_else(|| {
                    surface
                        .surface
                        .client()?
                        .get_credentials(&self.dh)
                        .ok()
                        .map(|c| c.pid as u32)
                });
                let same_process = request.pid.is_some_and(|leader| {
                    pid.is_some_and(|pid| {
                        pid == leader || unsafe { libc::getpgid(pid as i32) } == leader as i32
                    })
                });
                same_process || application::same_app(&request.app_id, &surface.app_id)
            });
            // A Direct OpenXR client stays alive and submits projection layers
            // to the display owner. A 2D surface is only expected from 2D apps.
            let survived_startup = request.started.elapsed().as_secs() >= 2;
            let launched = if request.immersive {
                request.exit.as_deref() == Some("exit status: 0")
                    || (request.pid.is_some() && request.exit.is_none() && survived_startup)
            } else {
                mapped
            };
            let expired = request.started.elapsed().as_secs() >= 20;
            let failed_exit = survived_startup
                && request.exit.as_ref().is_some_and(|s| s != "exit status: 0");
            if launched || expired || failed_exit {
                let mut response = request.origin;
                response["success"] = launched.into();
                response["app_id"] = request.app_id.clone().into();
                if launched && request.immersive {
                    response["message"] = "已派发 OpenXR 应用".into();
                } else if !launched {
                    response["message"] = format!(
                        "启动失败：{}（{}）",
                        request.app_id,
                        if expired && request.immersive {
                            "XR 应用启动超时"
                        } else if expired {
                            "20 秒内未出现应用窗口"
                        } else {
                            request.exit.as_deref().unwrap_or("应用服务未能启动")
                        }
                    )
                    .into();
                }
                println!("XR_WAYLAND_LAUNCH_RESULT={response}");
                self.emit("RequestResult", response);
            } else {
                pending.push(request);
            }
        }
        self.launches = pending;
    }
    fn poll_clipboard(&mut self) {
        let mut requests: Vec<_> = std::mem::take(&mut self.clipboard_requests)
            .into_iter()
            .map(|(ty, mime)| (ty, mime, "wayland"))
            .collect();
        requests.extend(
            std::mem::take(&mut self.x11_selections)
                .into_iter()
                .map(|(ty, mime)| (ty, mime, "x11")),
        );
        for (ty, mime, origin) in requests {
            let mut fds = [-1; 2];
            if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
                continue;
            }
            let reader = unsafe { OwnedFd::from_raw_fd(fds[0]) };
            let writer = unsafe { OwnedFd::from_raw_fd(fds[1]) };
            unsafe {
                libc::fcntl(fds[0], libc::F_SETFL, libc::O_NONBLOCK);
            }
            let request = if origin == "x11" {
                match (&mut self.xwm, &self.xwayland_handle) {
                    (Some(wm), Some(handle)) => wm
                        .send_selection(ty, mime.clone(), writer, handle.clone())
                        .is_ok(),
                    _ => false,
                }
            } else {
                match ty {
                    SelectionTarget::Clipboard => {
                        request_data_device_client_selection(&self.seat, mime.clone(), writer)
                            .is_ok()
                    }
                    SelectionTarget::Primary => {
                        request_primary_client_selection(&self.seat, mime.clone(), writer).is_ok()
                    }
                }
            };
            if request {
                self.clipboard_reads.push(ClipboardRead {
                    bytes: Vec::new(),
                    fd: std::fs::File::from(reader),
                    mime,
                    started: Instant::now(),
                    target: ty,
                    origin,
                });
            }
        }
        let mut completed = Vec::new();
        self.clipboard_reads.retain_mut(|read| {
            let mut chunk = [0u8; 4096];
            loop {
                match read.fd.read(&mut chunk) {
                    Ok(0) => {
                        if let Ok(text) = String::from_utf8(read.bytes.clone()) {
                            completed.push((read.target, read.mime.clone(), text, read.origin));
                        }
                        return false;
                    }
                    Ok(n) => {
                        read.bytes.extend_from_slice(&chunk[..n]);
                        if read.bytes.len() > 60000 {
                            return false;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        return read.started.elapsed() < std::time::Duration::from_secs(3);
                    }
                    Err(_) => return false,
                }
            }
        });
        for (target, mime, text, origin) in completed {
            if origin == "x11" {
                let types = vec!["text/plain;charset=utf-8".into(), "text/plain".into()];
                // Keep the original X11 owner; the Wayland side gets an immutable
                // copy and must not claim CLIPBOARD back through XWM here.
                match target {
                    SelectionTarget::Clipboard => {
                        set_data_device_selection(&self.dh, &self.seat, types, text.clone())
                    }
                    SelectionTarget::Primary => {
                        set_primary_selection(&self.dh, &self.seat, types, text.clone())
                    }
                }
            }
            if target == SelectionTarget::Clipboard {
                self.emit(
                    "ClipboardChanged",
                    json!({"mime_type":mime,"text":text,"origin":origin}),
                );
            }
        }
    }
    pub fn shutdown(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        // Only process groups created by this service are signalled. Child handles
        // are retained until wait, preventing their PID from being reused here.
        for child in &mut self.children {
            if matches!(child.try_wait(), Ok(None)) {
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGTERM);
                }
            }
        }
        let deadline = Instant::now() + std::time::Duration::from_millis(500);
        while Instant::now() < deadline
            && self
                .children
                .iter_mut()
                .any(|c| matches!(c.try_wait(), Ok(None)))
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        for child in &mut self.children {
            if matches!(child.try_wait(), Ok(None)) {
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
            }
            let _ = child.wait();
        }
        self.children.clear();
        let ids: Vec<_> = self.surfaces.keys().copied().collect();
        for id in ids {
            self.remove(id);
        }
        if !self.quit_requested {
            let _ = self.flush_bridge();
        }
        println!(
            "XR_WAYLAND_SUMMARY snapshots={} releases={}",
            self.snapshots_sent, self.releases
        );
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _: &WlBuffer) {}
}
impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }
    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        if let Some(data) = client.get_data::<ClientState>() {
            &data.compositor
        } else {
            &client
                .get_data::<smithay::xwayland::XWaylandClientData>()
                .unwrap()
                .compositor_state
        }
    }
    fn new_surface(&mut self, surface: &WlSurface) {
        if self.bridge.dmabuf_feedback.is_none() {
            return;
        }
        smithay::wayland::compositor::add_pre_commit_hook::<Self, _>(surface, |state, _, wl| {
            if let Err(error) = state.before_gpu_commit(wl) {
                wl.post_error(0u32, format!("DMA-BUF acquire: {error:#}"));
            }
        });
    }
    fn commit(&mut self, surface: &WlSurface) {
        self.popups.commit(surface);
        if is_sync_subsurface(surface) {
            return;
        }
        let mut all = Vec::new();
        with_surface_tree_downward(
            surface,
            (),
            |_, _, &()| TraversalAction::DoChildren(()),
            |wl, _, &()| all.push(wl.clone()),
            |_, _, &()| true,
        );
        for wl in all {
            self.capture_surface(&wl);
        }
    }
}
impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.shm
    }
}
impl OutputHandler for State {}
impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg
    }
    fn new_toplevel(&mut self, top: ToplevelSurface) {
        let id = self.register(top.wl_surface().clone(), "toplevel", None);
        self.surfaces.get_mut(&id).unwrap().top = Some(top.clone());
        let [width, height] = self.bridge.window_size;
        self.surfaces.get_mut(&id).unwrap().configured = (width, height);
        top.with_pending_state(|s| {
            s.size = Some((width, height).into());
            s.states.set(xdg_toplevel::State::Activated);
        });
        top.send_configure();
        self.update_toplevel(&top);
    }
    fn new_popup(&mut self, popup: PopupSurface, positioner: PositionerState) {
        let parent = popup
            .get_parent_surface()
            .as_ref()
            .and_then(|p| self.id_for(p));
        let id = self.register(popup.wl_surface().clone(), "popup", parent);
        let geometry = positioner.get_geometry();
        popup.with_pending_state(|s| s.geometry = geometry);
        if let Err(error) = popup.send_configure() {
            eprintln!("XR_WAYLAND_POPUP_CONFIGURE={error}");
        }
        let _ = self.popups.track_popup(PopupKind::Xdg(popup.clone()));
        let origin = popup
            .get_parent_surface()
            .map(|parent| {
                with_states(&parent, |st| {
                    st.cached_state
                        .get::<SurfaceCachedState>()
                        .current()
                        .geometry
                        .map(|r| r.loc)
                        .unwrap_or_default()
                })
            })
            .unwrap_or_default();
        let s = self.surfaces.get_mut(&id).unwrap();
        s.popup = Some(popup);
        s.width = geometry.size.w;
        s.height = geometry.size.h;
        s.popup_position = (geometry.loc.x + origin.x, geometry.loc.y + origin.y);
        self.window_state(id);
    }
    fn grab(&mut self, popup: PopupSurface, _: WlSeat, serial: Serial) {
        let Some(mut root) = popup.get_parent_surface() else {
            return;
        };
        // A dialog is the seat's toplevel for its own popup grab. Its
        // spatial parent must not receive that popup's key or button events.
        for depth in 0..=16 {
            let Some(s) = self.id_for(&root).and_then(|id| self.surfaces.get(&id)) else {
                return;
            };
            if s.role != "popup" {
                break;
            }
            if depth == 16 {
                return;
            }
            let Some(parent) = s.parent.and_then(|id| self.surfaces.get(&id)) else {
                return;
            };
            root = parent.surface.clone();
        }
        let seat = self.seat.clone();
        match self
            .popups
            .grab_popup(root.into(), PopupKind::Xdg(popup), &seat, serial)
        {
            Ok(grab) => {
                if let Some(keyboard) = seat.get_keyboard() {
                    keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
                }
                if let Some(pointer) = seat.get_pointer() {
                    pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
                }
            }
            Err(error) => eprintln!("XR_WAYLAND_POPUP_GRAB={error:?}"),
        }
    }
    fn reposition_request(&mut self, popup: PopupSurface, positioner: PositionerState, token: u32) {
        let geometry = positioner.get_geometry();
        popup.with_pending_state(|s| s.geometry = geometry);
        popup.send_repositioned(token);
        let origin = popup
            .get_parent_surface()
            .map(|parent| {
                with_states(&parent, |st| {
                    st.cached_state
                        .get::<SurfaceCachedState>()
                        .current()
                        .geometry
                        .map(|r| r.loc)
                        .unwrap_or_default()
                })
            })
            .unwrap_or_default();
        if let Some(id) = self.id_for(popup.wl_surface()) {
            let s = self.surfaces.get_mut(&id).unwrap();
            s.popup_position = (geometry.loc.x + origin.x, geometry.loc.y + origin.y);
            self.window_state(id);
        }
    }
    fn ack_configure(&mut self, wl: WlSurface, configure: Configure) {
        if let Some(id) = self.id_for(&wl) {
            let surface = self.surfaces.get_mut(&id).unwrap();
            let serial = match configure {
                Configure::Toplevel(c) => {
                    surface.fullscreen = c.state.states.contains(xdg_toplevel::State::Fullscreen);
                    c.serial
                }
                Configure::Popup(c) => c.serial,
            };
            surface.ack = serial.into();
            self.window_state(id);
        }
    }
    fn fullscreen_request(&mut self, top: ToplevelSurface, _: Option<wl_output::WlOutput>) {
        // The XR window keeps the dimensions assigned by HyperSpace.
        top.with_pending_state(|state| state.states.set(xdg_toplevel::State::Fullscreen));
        top.send_configure();
    }
    fn unfullscreen_request(&mut self, top: ToplevelSurface) {
        top.with_pending_state(|state| state.states.unset(xdg_toplevel::State::Fullscreen));
        top.send_configure();
    }
    fn toplevel_destroyed(&mut self, top: ToplevelSurface) {
        if let Some(id) = self.id_for(top.wl_surface()) {
            self.remove(id);
        }
    }
    fn popup_destroyed(&mut self, popup: PopupSurface) {
        if let Some(id) = self.id_for(popup.wl_surface()) {
            self.remove(id);
        }
    }
    fn app_id_changed(&mut self, top: ToplevelSurface) {
        self.update_toplevel(&top);
    }
    fn title_changed(&mut self, top: ToplevelSurface) {
        self.update_toplevel(&top);
    }
    fn parent_changed(&mut self, top: ToplevelSurface) {
        self.update_toplevel(&top);
    }
}
impl SeatHandler for State {
    type KeyboardFocus = KeyboardFocus;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;
    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }
    fn focus_changed(&mut self, seat: &Seat<Self>, focus: Option<&KeyboardFocus>) {
        let surface = focus.and_then(WaylandFocus::wl_surface);
        let focus = surface.as_deref();
        set_data_device_focus(&self.dh, seat, focus.and_then(|s| s.client()));
        set_primary_focus(&self.dh, seat, focus.and_then(|s| s.client()));
        seat.text_input().leave();
        seat.text_input().set_focus(focus.cloned());
        seat.text_input().enter();
    }
    fn cursor_image(&mut self, _: &Seat<Self>, _: smithay::input::pointer::CursorImageStatus) {}
}
impl SelectionHandler for State {
    type SelectionUserData = String;
    fn new_selection(
        &mut self,
        ty: SelectionTarget,
        source: Option<SelectionSource>,
        _: Seat<Self>,
    ) {
        if let Some(source) = source {
            let types = source.mime_types();
            if let Some(wm) = &mut self.xwm {
                let _ = wm.new_selection(ty, Some(types.clone()));
            }
            if let Some(mime) = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"]
                .iter()
                .find(|m| types.iter().any(|t| t == **m))
            {
                self.clipboard_requests.push((ty, (*mime).into()));
            }
        } else if let Some(wm) = &mut self.xwm {
            let _ = wm.new_selection(ty, None);
        }
    }
    fn send_selection(
        &mut self,
        _: SelectionTarget,
        _: String,
        fd: OwnedFd,
        _: Seat<Self>,
        data: &String,
    ) {
        let bytes = data.clone().into_bytes();
        std::thread::spawn(move || {
            let _ = std::fs::File::from(fd).write_all(&bytes);
        });
    }
}
impl DataDeviceHandler for State {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device
    }
}
impl ClientDndGrabHandler for State {}
impl ServerDndGrabHandler for State {
    fn send(&mut self, _: String, _: OwnedFd, _: Seat<Self>) {}
}
impl PrimarySelectionHandler for State {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        &self.primary
    }
}
impl InputMethodHandler for State {
    fn new_popup(&mut self, popup: ImePopup) {
        let parent = popup.get_parent().and_then(|p| self.id_for(&p.surface));
        let id = self.register(popup.wl_surface().clone(), "ime_popup", parent);
        let s = self.surfaces.get_mut(&id).unwrap();
        s.popup_position = popup.location().into();
        self.window_state(id);
    }
    fn dismiss_popup(&mut self, popup: ImePopup) {
        if let Some(id) = self.id_for(popup.wl_surface()) {
            self.remove(id);
        }
    }
    fn popup_repositioned(&mut self, popup: ImePopup) {
        if let Some(id) = self.id_for(popup.wl_surface()) {
            self.surfaces.get_mut(&id).unwrap().popup_position = popup.location().into();
            self.window_state(id);
        }
    }
    fn parent_geometry(&self, parent: &WlSurface) -> Rectangle<i32, Logical> {
        self.id_for(parent)
            .and_then(|id| self.surfaces.get(&id))
            .map(|s| Rectangle::from_size((s.width, s.height).into()))
            .unwrap_or_default()
    }
}
delegate_compositor!(State);
delegate_shm!(State);
delegate_xdg_shell!(State);
delegate_seat!(State);
delegate_output!(State);
delegate_data_device!(State);
delegate_primary_selection!(State);
delegate_text_input_manager!(State);
delegate_input_method_manager!(State);

delegate_virtual_keyboard_manager!(State);

// Negotiation transfers traditional decoration responsibility away from clients.
// Shell supplies external spatial controls instead of drawing a titlebar/frame.
impl XdgDecorationHandler for State {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        self.server_side_decoration(toplevel);
    }
    fn request_mode(&mut self, toplevel: ToplevelSurface, _: DecorationMode) {
        self.server_side_decoration(toplevel);
    }
    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        self.server_side_decoration(toplevel);
    }
}
impl State {
    fn server_side_decoration(&mut self, toplevel: ToplevelSurface) {
        toplevel
            .with_pending_state(|state| state.decoration_mode = Some(DecorationMode::ServerSide));
        toplevel.send_configure();
        println!(
            "XR_WAYLAND_DECORATION surface={} mode=server_side traditional_frame=false",
            self.id_for(toplevel.wl_surface())
                .map(|id| id.to_string())
                .unwrap_or_else(|| "unregistered".into())
        );
    }
}
delegate_xdg_decoration!(State);

// GTK 3.24's Wayland backend checks this legacy manager's default mode,
// not xdg-decoration or GTK_CSD, before creating its fallback headerbar.
impl KdeDecorationHandler for State {
    fn kde_decoration_state(&self) -> &KdeDecorationState {
        &self.kde_decoration
    }
    fn new_decoration(&mut self, surface: &WlSurface, decoration: &OrgKdeKwinServerDecoration) {
        self.kde_mode_requests
            .insert(decoration.id(), KdeMode::Server as u32);
        decoration.mode(KdeMode::Server);
        println!(
            "XR_WAYLAND_DECORATION surface={} protocol=kde mode=server_side traditional_frame=false",
            self.id_for(surface)
                .map(|id| id.to_string())
                .unwrap_or_else(|| "unregistered".into())
        );
    }
    fn request_mode(
        &mut self,
        _: &WlSurface,
        decoration: &OrgKdeKwinServerDecoration,
        mode: smithay::reexports::wayland_server::WEnum<KdeMode>,
    ) {
        let requested = match mode {
            smithay::reexports::wayland_server::WEnum::Value(mode) => mode as u32,
            smithay::reexports::wayland_server::WEnum::Unknown(value) => value,
        };
        // A client may acknowledge by repeating a request. Do not produce an
        // endless request/event loop if it insists on the same preferred mode.
        if self.kde_mode_requests.insert(decoration.id(), requested) != Some(requested) {
            decoration.mode(KdeMode::Server);
        }
    }
    fn release(&mut self, decoration: &OrgKdeKwinServerDecoration, _: &WlSurface) {
        self.kde_mode_requests.remove(&decoration.id());
    }
}
delegate_kde_decoration!(State);

smithay::delegate_content_type!(State);

fn frame_due(hidden: bool, unrestricted: bool, foreground_tick: bool, background_tick: bool) -> bool {
    !hidden && if unrestricted { foreground_tick } else { background_tick }
}

#[test]
fn hidden_and_background_frame_callbacks_respect_independent_clocks() {
    for unrestricted in [false, true] {
        assert!(!frame_due(true, unrestricted, true, true));
    }
    assert!(!frame_due(false, false, true, false));
    assert!(frame_due(false, false, false, true));
    assert!(frame_due(false, true, true, false));
    assert!(!frame_due(false, true, false, true));
}
