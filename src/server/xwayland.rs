// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use smithay::{
    delegate_xwayland_shell,
    reexports::calloop::EventLoop,
    wayland::xwayland_shell::{XWaylandShellHandler, XWaylandShellState},
    xwayland::{
        X11Surface, X11Wm, XWayland, XWaylandEvent,
        xwm::{Reorder, ResizeEdge, WmWindowProperty, XwmHandler, XwmId},
    },
};

/// A newly-created private X server has no session resource database yet.
fn set_xresources(display: &str, path: &std::path::Path) -> Result<()> {
    use smithay::reexports::x11rb::{connect, connection::Connection,
        protocol::xproto::{AtomEnum, PropMode}, wrapper::ConnectionExt};
    let contents = std::fs::read(path)?;
    let (connection, screen) = connect(Some(display))?;
    connection.change_property8(PropMode::APPEND, connection.setup().roots[screen].root,
        AtomEnum::RESOURCE_MANAGER, AtomEnum::STRING, &contents)?.check()?;
    Ok(())
}

impl State {
    fn set_x11_fullscreen(&mut self, window: &X11Surface, fullscreen: bool) {
        if let Err(error) = window.set_fullscreen(fullscreen) {
            eprintln!("XR_XWM_FULLSCREEN={error}");
            return;
        }
        if let Some(id) = window.wl_surface().and_then(|surface| self.id_for(&surface)) {
            self.window_state(id);
        }
    }

    pub(crate) fn start_xwayland(&mut self, mode: crate::XwaylandMode) -> Result<()> {
        let event_loop = EventLoop::<Self>::try_new()?;
        let handle = event_loop.handle();
        let shm = matches!(mode, crate::XwaylandMode::Shm) || self.bridge.dmabuf_feedback.is_none();
        let (xwayland, client) = XWayland::spawn(
            &self.dh,
            None,
            shm.then_some(("XWAYLAND_NO_GLAMOR", "1")),
            false,
            Stdio::null(),
            Stdio::inherit(),
            |_| (),
        )?;
        let wm_handle = handle.clone();
        handle
            .insert_source(xwayland, move |event, _, state| match event {
                XWaylandEvent::Ready {
                    x11_socket,
                    display_number,
                } => match X11Wm::start_wm(wm_handle.clone(), x11_socket, client.clone()) {
                    Ok(wm) => {
                        if let Some(resources) = std::env::var_os("XR_XRESOURCES") {
                            let display = format!(":{display_number}");
                            if let Err(error) = set_xresources(&display, resources.as_ref()) {
                                eprintln!("XR_XWAYLAND_RESOURCE_ERROR={error:#}");
                                return;
                            }
                        }
                        state.xwm = Some(wm);
                        state.x11_display = Some(format!(":{display_number}"));
                        println!("XR_XWAYLAND_DISPLAY=:{display_number}");
                        println!("XR_XWAYLAND_RENDERER={}", if shm { "shm" } else { "auto" });
                    }
                    Err(error) => eprintln!("XR_XWAYLAND_WM_ERROR={error}"),
                },
                XWaylandEvent::Error => eprintln!("XR_XWAYLAND_START_FAILED=1"),
            })
            .map_err(|e| anyhow::anyhow!("insert Xwayland source: {e}"))?;
        self.xwayland_handle = Some(handle);
        self.xwayland_loop = Some(event_loop);
        Ok(())
    }
    pub fn dispatch_xwayland(&mut self) -> Result<()> {
        if let Some(mut event_loop) = self.xwayland_loop.take() {
            let result = event_loop.dispatch(Some(std::time::Duration::ZERO), self);
            self.xwayland_loop = Some(event_loop);
            result?;
        }
        Ok(())
    }
    fn associate_x11(&mut self, wl: WlSurface, window: X11Surface) {
        let geometry = window.geometry();
        let id = self.register(wl.clone(), "xwayland", None);
        let s = self.surfaces.get_mut(&id).unwrap();
        s.width = geometry.size.w.max(1);
        s.height = geometry.size.h.max(1);
        s.x11 = Some(window.clone());
        self.refresh_x11_tree(id, &window, geometry);
        self.capture_surface(&wl);
    }
}
impl State {
    // WM_TRANSIENT_FOR may be supplied after map, or before the parent's
    // Wayland surface arrives. X coordinates are global on this private server.
    fn refresh_x11_tree(
        &mut self,
        id: u64,
        window: &X11Surface,
        geometry: Rectangle<i32, Logical>,
    ) {
        let parent = window.is_transient_for().and_then(|xid| {
            self.surfaces
                .values()
                .find(|s| s.id != id && s.x11.as_ref().is_some_and(|x| x.window_id() == xid))
        });
        let origin = parent
            .and_then(|s| s.x11.as_ref())
            .map(|x| x.geometry().loc);
        let parent_id = parent.map(|s| s.id);
        let child = self.surfaces.get_mut(&id).unwrap();
        child.title = window.title();
        child.app_id = window.class();
        child.parent = parent_id;
        child.popup_position =
            origin.map_or((0, 0), |p| (geometry.loc.x - p.x, geometry.loc.y - p.y));
        self.window_state(id);
        let mut changed = Vec::new();
        for s in self.surfaces.values_mut() {
            let Some(x) = &s.x11 else { continue };
            if s.id == id || x.is_transient_for() != Some(window.window_id()) {
                continue;
            }
            let loc = x.geometry().loc;
            let offset = (loc.x - geometry.loc.x, loc.y - geometry.loc.y);
            if s.parent != Some(id) || s.popup_position != offset {
                s.parent = Some(id);
                s.popup_position = offset;
                changed.push(s.id);
            }
        }
        for child in changed {
            self.window_state(child);
        }
    }

    fn remove_x11_window(&mut self, window: &X11Surface) {
        // The XWM may detach wl_surface before UnmapNotify or DestroyNotify.
        // Match our own records by the stable XID instead.
        let ids: Vec<_> = self
            .surfaces
            .values()
            .filter(|s| {
                s.x11
                    .as_ref()
                    .is_some_and(|x| x.window_id() == window.window_id())
            })
            .map(|s| s.id)
            .collect();
        for id in ids {
            self.remove(id);
        }
    }
}
impl XWaylandShellHandler for State {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell
    }
    fn surface_associated(&mut self, _: XwmId, wl: WlSurface, window: X11Surface) {
        self.associate_x11(wl, window);
    }
}
impl XwmHandler for State {
    fn xwm_state(&mut self, _: XwmId) -> &mut X11Wm {
        self.xwm.as_mut().expect("active XWM")
    }
    fn new_window(&mut self, _: XwmId, window: X11Surface) {
        self.x11_windows.push(window);
    }
    fn new_override_redirect_window(&mut self, _: XwmId, window: X11Surface) {
        self.x11_windows.push(window);
    }
    fn map_window_request(&mut self, _: XwmId, window: X11Surface) {
        let mut geometry = window.geometry();
        if geometry.size.w < 64 {
            geometry.size.w = self.bridge.window_size[0];
        }
        if geometry.size.h < 64 {
            geometry.size.h = self.bridge.window_size[1];
        }
        if let Err(error) = window.configure(Some(geometry)) {
            eprintln!("XR_XWM_CONFIGURE={error}");
        }
        if let Err(error) = window.set_mapped(true) {
            eprintln!("XR_XWM_MAP={error}");
        }
        if let Some(wl) = window.wl_surface() {
            self.associate_x11(wl, window);
        }
    }
    fn mapped_override_redirect_window(&mut self, _: XwmId, window: X11Surface) {
        if let Some(wl) = window.wl_surface() {
            self.associate_x11(wl, window);
        }
    }
    fn unmapped_window(&mut self, _: XwmId, window: X11Surface) {
        self.remove_x11_window(&window);
    }
    fn destroyed_window(&mut self, _: XwmId, window: X11Surface) {
        self.x11_windows.retain(|w| w != &window);
        self.remove_x11_window(&window);
    }
    fn configure_request(
        &mut self,
        _: XwmId,
        window: X11Surface,
        x: Option<i32>,
        y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        _: Option<Reorder>,
    ) {
        let mut geometry = window.geometry();
        if let Some(x) = x {
            geometry.loc.x = x;
        }
        if let Some(y) = y {
            geometry.loc.y = y;
        }
        if let Some(w) = w {
            geometry.size.w = w.clamp(1, 8192) as i32;
        }
        if let Some(h) = h {
            geometry.size.h = h.clamp(1, 8192) as i32;
        }
        if let Err(error) = window.configure(Some(geometry)) {
            eprintln!("XR_XWM_CONFIGURE={error}");
        }
    }
    fn configure_notify(
        &mut self,
        _: XwmId,
        window: X11Surface,
        geometry: Rectangle<i32, Logical>,
        _: Option<u32>,
    ) {
        if let Some(wl) = window.wl_surface() {
            if let Some(id) = self.id_for(&wl) {
                let s = self.surfaces.get_mut(&id).unwrap();
                s.configured = (geometry.size.w, geometry.size.h);
                self.refresh_x11_tree(id, &window, geometry);
            }
        }
    }
    fn property_notify(&mut self, _: XwmId, window: X11Surface, _: WmWindowProperty) {
        if let Some(wl) = window.wl_surface() {
            if let Some(id) = self.id_for(&wl) {
                self.refresh_x11_tree(id, &window, window.geometry());
            }
        }
    }
    fn fullscreen_request(&mut self, _: XwmId, window: X11Surface) {
        self.set_x11_fullscreen(&window, true);
    }
    fn unfullscreen_request(&mut self, _: XwmId, window: X11Surface) {
        self.set_x11_fullscreen(&window, false);
    }
    fn allow_selection_access(&mut self, _: XwmId, _: SelectionTarget) -> bool {
        true
    }
    fn send_selection(&mut self, _: XwmId, target: SelectionTarget, mime: String, fd: OwnedFd) {
        let text = match target {
            SelectionTarget::Clipboard => {
                current_data_device_selection_userdata(&self.seat).map(|s| s.clone())
            }
            SelectionTarget::Primary => {
                current_primary_selection_userdata(&self.seat).map(|s| s.clone())
            }
        };
        if let Some(text) = text {
            std::thread::spawn(move || {
                let _ = std::fs::File::from(fd).write_all(text.as_bytes());
            });
        } else {
            let result = match target {
                SelectionTarget::Clipboard => {
                    request_data_device_client_selection(&self.seat, mime, fd)
                        .map_err(|e| e.to_string())
                }
                SelectionTarget::Primary => request_primary_client_selection(&self.seat, mime, fd)
                    .map_err(|e| e.to_string()),
            };
            if let Err(error) = result {
                eprintln!("XR_XWM_SELECTION_ERROR={error}");
            }
        }
    }
    fn new_selection(&mut self, _: XwmId, target: SelectionTarget, types: Vec<String>) {
        if let Some(mime) = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"]
            .iter()
            .find(|m| types.iter().any(|t| t == **m))
        {
            self.x11_selections.push((target, (*mime).into()));
        }
    }
    fn cleared_selection(&mut self, _: XwmId, target: SelectionTarget) {
        // The next real owner drives the corresponding seat selection update.
        self.x11_selections.retain(|(ty, _)| *ty != target);
    }
    fn resize_request(&mut self, _: XwmId, _: X11Surface, _: u32, _: ResizeEdge) {}
    fn move_request(&mut self, _: XwmId, _: X11Surface, _: u32) {}
}
delegate_xwayland_shell!(State);
