// SPDX-License-Identifier: GPL-3.0-or-later
use super::{Outgoing, State};
use anyhow::{Context, Result, bail, ensure};
use nix::poll::{PollFd, PollFlags};
use serde_json::{Value, json};
use smithay::{
    backend::{
        allocator::{Buffer, Format, Fourcc, Modifier, dmabuf::Dmabuf},
        drm::DrmDeviceFd,
    },
    reexports::wayland_server::{
        Client, DisplayHandle, Resource,
        protocol::{wl_buffer::WlBuffer, wl_surface::WlSurface},
    },
    wayland::{
        compositor::{
            Barrier, BufferAssignment, CompositorHandler, SurfaceAttributes, add_blocker,
            with_states,
        },
        dmabuf::{
            DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier,
            get_dmabuf,
        },
        drm_syncobj::{
            DrmSyncPoint, DrmSyncobjCachedState, DrmSyncobjHandler, DrmSyncobjState,
            supports_syncobj_eventfd,
        },
    },
};
use std::{
    collections::HashMap,
    fs::{self, File},
    os::{
        fd::{AsFd, OwnedFd},
        unix::fs::MetadataExt,
    },
    sync::Arc,
};
use xr_component_ipc::{DmabufFeedback, DmabufPlane, TimelinePoint};

pub(super) struct Buffers {
    dmabuf: DmabufState,
    syncobj: Option<DrmSyncobjState>,
    imports: HashMap<u64, PendingImport>,
    events: Vec<(Arc<OwnedFd>, Completion)>,
}
struct PendingImport {
    notifier: ImportNotifier,
    buffer: Dmabuf,
    waiters: Vec<(Barrier, Client)>,
}
enum Completion {
    Submitted(Barrier, Client, WlSurface, DrmSyncPoint),
    Finished(WlBuffer),
}

/// Convert the committed logical region into a conservative buffer-space mask.
fn opaque_cells(
    region: Option<&smithay::wayland::compositor::RegionAttributes>,
    width: i32,
    height: i32,
    scale: i32,
) -> [u32; 2] {
    use smithay::wayland::compositor::RectangleKind;
    let Some(region) = region else { return [0; 2] };
    let (w, h, factor) = (i64::from(width), i64::from(height), i64::from(scale));
    let mut mask = 0u64;
    for (kind, rect) in &region.rects {
        let x0 = i64::from(rect.loc.x) * factor;
        let y0 = i64::from(rect.loc.y) * factor;
        let x1 = x0 + i64::from(rect.size.w) * factor;
        let y1 = y0 + i64::from(rect.size.h) * factor;
        for row in 0..8 {
            let top = (row * h + 7) / 8;
            let bottom = ((row + 1) * h + 7) / 8;
            for col in 0..8 {
                let left = (col * w + 7) / 8;
                let right = ((col + 1) * w + 7) / 8;
                if left == right || top == bottom {
                    continue;
                }
                let bit = 1u64 << (row * 8 + col);
                match kind {
                    RectangleKind::Add
                        if x0 <= left && right <= x1 && y0 <= top && bottom <= y1 =>
                    {
                        mask |= bit
                    }
                    RectangleKind::Subtract
                        if x0 < right && left < x1 && y0 < bottom && top < y1 =>
                    {
                        mask &= !bit
                    }
                    _ => {}
                }
            }
        }
    }
    [mask as u32, (mask >> 32) as u32]
}

#[cfg(test)]
mod opaque_tests {
    use super::opaque_cells;
    use smithay::utils::Rectangle;
    use smithay::wayland::compositor::{RectangleKind, RegionAttributes};

    #[test]
    fn scaled_regions_only_certify_whole_cells_and_ordered_add_restores_them() {
        let mut r = RegionAttributes::default();
        r.rects.push((
            RectangleKind::Add,
            Rectangle::new((0, 0).into(), (32, 32).into()),
        ));
        assert_eq!(opaque_cells(Some(&r), 64, 64, 2), [u32::MAX; 2]);
        let cell = Rectangle::new((7, 11).into(), (1, 1).into());
        r.rects.push((RectangleKind::Subtract, cell));
        let partial = [u32::MAX ^ (1 << 17), u32::MAX];
        assert_eq!(opaque_cells(Some(&r), 64, 64, 2), partial);
        r.rects.push((RectangleKind::Add, cell));
        assert_eq!(opaque_cells(Some(&r), 64, 64, 2), partial);
        r.rects.push((
            RectangleKind::Add,
            Rectangle::new((4, 8).into(), (4, 4).into()),
        ));
        assert_eq!(opaque_cells(Some(&r), 64, 64, 2), [u32::MAX; 2]);
        assert_eq!(opaque_cells(None, 64, 64, 2), [0; 2]);
    }
}

impl Buffers {
    pub fn new(dh: &DisplayHandle, feedback: Option<&DmabufFeedback>) -> Result<Self> {
        let mut dmabuf = DmabufState::new();
        let syncobj = if let Some(feedback) = feedback {
            let drm = open_render_node(feedback.render_device)?;
            ensure!(
                supports_syncobj_eventfd(&drm),
                "advertised render node lacks DRM syncobj EVENTFD"
            );
            let formats = feedback
                .formats
                .iter()
                .map(|f| {
                    Ok(Format {
                        code: Fourcc::try_from(f.fourcc).map_err(|_| {
                            anyhow::anyhow!("unknown compositor fourcc {:#x}", f.fourcc)
                        })?,
                        modifier: Modifier::from(f.modifier),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            ensure!(!formats.is_empty(), "empty compositor DMA-BUF feedback");
            let table = DmabufFeedbackBuilder::new(feedback.render_device, formats).build()?;
            dmabuf.create_global_with_default_feedback::<State>(dh, &table);
            Some(DrmSyncobjState::new::<State>(dh, drm))
        } else {
            None
        };
        Ok(Self {
            dmabuf,
            syncobj,
            imports: HashMap::new(),
            events: Vec::new(),
        })
    }

    pub fn poll_fds(&self) -> impl Iterator<Item = PollFd<'_>> {
        self.events
            .iter()
            .map(|(fd, _)| PollFd::new(fd.as_fd(), PollFlags::POLLIN))
    }
}

fn open_render_node(device: u64) -> Result<DrmDeviceFd> {
    // Compare the opened character device, as the node number is machine-specific.
    for entry in fs::read_dir("/dev/dri")? {
        let entry = entry?;
        if !entry.file_name().as_encoded_bytes().starts_with(b"renderD")
            || entry.metadata()?.rdev() != device
        {
            continue;
        }
        let file = File::options().read(true).write(true).open(entry.path())?;
        ensure!(
            file.metadata()?.rdev() == device,
            "render node changed during open"
        );
        return Ok(DrmDeviceFd::new(OwnedFd::from(file).into()));
    }
    bail!("compositor render dev_t {device} absent from /dev/dri")
}

fn image_message(buf: &Dmabuf) -> Result<(Value, Vec<OwnedFd>)> {
    let mut files = Vec::new();
    let mut identities = Vec::new();
    let mut planes = Vec::new();
    for (index, ((fd, stride), offset)) in buf
        .handles()
        .zip(buf.strides())
        .zip(buf.offsets())
        .enumerate()
    {
        let stat = nix::sys::stat::fstat(fd)?;
        let id = (stat.st_dev, stat.st_ino);
        let fd_index = match identities.iter().position(|&other| other == id) {
            Some(i) => i,
            None => {
                identities.push(id);
                files.push(fd.try_clone_to_owned()?);
                files.len() - 1
            }
        };
        planes.push(DmabufPlane {
            index: index as u32,
            fd_index,
            stride,
            offset,
        });
    }
    let format = buf.format();
    if format.code == Fourcc::Nv12 {
        ensure!(planes.len()==2 && files.len()==1 && u64::from(format.modifier)==0 &&
                buf.width()>0 && buf.height()>0 && buf.width()%2==0 && buf.height()%2==0,
                "NV12 requires an even-sized linear image with one allocation");
        let bytes = nix::sys::stat::fstat(&files[0])?.st_size;
        for (i,p) in planes.iter().enumerate() {
            let rows = u64::from(buf.height() as u32) >> i;
            let width = buf.width() as u32;
            ensure!(p.stride>=width && u64::from(p.offset)+(rows-1)*u64::from(p.stride)+u64::from(width)
                <= u64::try_from(bytes)?, "NV12 plane exceeds allocation");
        }
    }
    Ok((
        json!({"width_px":buf.width(),"height_px":buf.height(),"fourcc":format.code as u32,
        "modifier":u64::from(format.modifier),"planes":planes}),
        files,
    ))
}

fn append_point(fds: &mut Vec<OwnedFd>, point: &DrmSyncPoint) -> Result<TimelinePoint> {
    let (timeline, value) = point.timeline_point();
    let fd_index = fds.len();
    fds.push(timeline.try_clone_to_owned()?);
    Ok(TimelinePoint {
        fd_index,
        point: value,
    })
}

impl DmabufHandler for State {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.gpu_buffers.dmabuf
    }
    fn dmabuf_imported(&mut self, _: &DmabufGlobal, buffer: Dmabuf, notifier: ImportNotifier) {
        if !buffer.flags().is_empty() {
            eprintln!(
                "DMA-BUF import rejected: unsupported layout flags {:?}",
                buffer.flags()
            );
            notifier.failed();
            return;
        }
        let id = self.next_buffer;
        self.next_buffer += 1;
        let (mut payload, fds) = match image_message(&buffer) {
            Ok(image) => image,
            Err(e) => {
                eprintln!("DMA-BUF {id} descriptor export: {e:#}");
                notifier.failed();
                return;
            }
        };
        payload["import_id"] = id.to_string().into();
        self.gpu_buffers.imports.insert(
            id,
            PendingImport {
                buffer,
                notifier,
                waiters: Vec::new(),
            },
        );
        self.metadata.push_back(Outgoing {
            kind: "DmabufImport",
            payload,
            fds,
        });
    }
}
impl DrmSyncobjHandler for State {
    fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState> {
        self.gpu_buffers.syncobj.as_mut()
    }
}

impl State {
    pub(super) fn import_complete(&mut self, payload: &Value) -> Result<()> {
        let id = payload["import_id"]
            .as_str()
            .context("missing DMA-BUF import ID")?
            .parse()?;
        let pending = self
            .gpu_buffers
            .imports
            .remove(&id)
            .context("unknown DMA-BUF import reply")?;
        if payload["success"]
            .as_bool()
            .context("missing DMA-BUF import result")?
        {
            if pending.notifier.client().is_some() {
                if let Err(error) = pending.notifier.successful::<Self>() {
                    eprintln!("DMA-BUF {id}: client disappeared before import reply: {error}");
                }
            } else {
                pending.notifier.failed();
            }
        } else {
            eprintln!(
                "DMA-BUF {id} rejected by compositor: {}",
                payload["message"]
                    .as_str()
                    .context("missing DMA-BUF rejection reason")?
            );
            pending.notifier.failed();
            return Ok(());
        }
        for (barrier, client) in pending.waiters {
            self.unblock(barrier, &client);
        }
        Ok(())
    }
    fn unblock(&mut self, barrier: Barrier, client: &Client) {
        barrier.signal();
        let dh = self.dh.clone();
        self.client_compositor_state(client)
            .blocker_cleared(self, &dh);
    }
    pub(super) fn before_gpu_commit(&mut self, wl: &WlSurface) -> Result<()> {
        let input = with_states(wl, |s| -> Result<_> {
            let mut attr = s.cached_state.get::<SurfaceAttributes>();
            let Some(BufferAssignment::NewBuffer(buf)) = &attr.pending().buffer else {
                return Ok(None);
            };
            let Ok(dmabuf) = get_dmabuf(buf) else {
                return Ok(None);
            };
            let mut sync = s.cached_state.get::<DrmSyncobjCachedState>();
            let points = sync.pending();
            let acquire = points
                .acquire_point
                .as_ref()
                .context("DMA-BUF requires explicit acquire timeline")?;
            let release = points
                .release_point
                .as_ref()
                .context("DMA-BUF requires explicit release timeline")?;
            Ok(Some((
                dmabuf.clone(),
                acquire.submitted_eventfd()?,
                release.clone(),
            )))
        })?;
        if let Some((buf, event, release)) = input {
            let client = wl
                .client()
                .context("committing DMA-BUF client disconnected")?;
            if let Some((_, import)) = self
                .gpu_buffers
                .imports
                .iter_mut()
                .find(|(_, i)| i.buffer == buf)
            {
                let gate = Barrier::new(false);
                add_blocker(wl, gate.clone());
                import.waiters.push((gate, client.clone()));
            }
            let gate = Barrier::new(false);
            add_blocker(wl, gate.clone());
            self.gpu_buffers.events.push((
                Arc::new(event),
                Completion::Submitted(gate, client, wl.clone(), release),
            ));
        }
        Ok(())
    }
    pub(super) fn pump_gpu_events(&mut self, ready: Vec<usize>) -> Result<()> {
        let mut completed = Vec::new();
        for index in (0..self.gpu_buffers.events.len()).rev() {
            let dead = match &self.gpu_buffers.events[index].1 {
                Completion::Submitted(_, _, surface, _) => !surface.is_alive(),
                Completion::Finished(buffer) => !buffer.is_alive(),
            };
            if dead || ready.binary_search(&index).is_ok() {
                completed.push(self.gpu_buffers.events.swap_remove(index).1);
            }
        }
        while let Some(event) = completed.pop() {
            match event {
                Completion::Submitted(gate, client, surface, release) => {
                    // A destroyed surface cannot sample this blocked transaction.
                    if !surface.is_alive() {
                        release
                            .signal()
                            .context("release discarded DMA-BUF commit")?;
                    }
                    self.unblock(gate, &client);
                }
                Completion::Finished(buffer) => {
                    let in_use = completed
                        .iter()
                        .chain(self.gpu_buffers.events.iter().map(|(_, e)| e))
                        .any(|event| matches!(event,Completion::Finished(other) if other==&buffer));
                    if !in_use && buffer.is_alive() {
                        buffer.release();
                    }
                    self.releases += 1;
                }
            }
        }
        Ok(())
    }
    pub(super) fn publish_gpu_buffer(
        &mut self,
        id: u64,
        wl: &WlSurface,
        buf: &WlBuffer,
        image: &Dmabuf,
        scale: i32,
    ) -> Result<()> {
        let points = with_states(wl, |st| {
            std::mem::take(st.cached_state.get::<DrmSyncobjCachedState>().current())
        });
        let acquire = points
            .acquire_point
            .context("DMA-BUF commit missing acquire point")?;
        let release = points
            .release_point
            .context("DMA-BUF commit missing release point")?;
        let done = release.eventfd()?;
        let (mut payload, mut fds) = image_message(image)?;
        payload["opaque_cells"] = with_states(wl, |st| {
            let mut state = st.cached_state.get::<SurfaceAttributes>();
            let mask = opaque_cells(
                state.current().opaque_region.as_ref(),
                image.size().w,
                image.size().h,
                scale,
            );
            serde_json::json!(mask)
        });
        payload["acquire"] = serde_json::to_value(append_point(&mut fds, &acquire)?)?;
        payload["release"] = serde_json::to_value(append_point(&mut fds, &release)?)?;
        let surface = self.surfaces.get_mut(&id).unwrap();
        surface.content_shape = None;
        surface.width = image.size().w / scale;
        surface.height = image.size().h / scale;
        surface.mapped = true;
        surface.frame += 1;
        surface.commit += 1;
        let buffer_id = self.next_buffer;
        self.next_buffer += 1;
        payload["window_server_generation"] = Value::from(self.bridge.generation.as_str());
        payload["surface_id"] = id.to_string().into();
        payload["buffer_id"] = buffer_id.to_string().into();
        payload["frame_id"] = surface.frame.to_string().into();
        self.snapshots.remove(&id);
        self.window_state(id);
        self.metadata.push_back(Outgoing {
            kind: "DmabufBufferCommit",
            payload,
            fds,
        });
        self.gpu_buffers
            .events
            .push((done, Completion::Finished(buf.clone())));
        Ok(())
    }
}

smithay::delegate_dmabuf!(State);
smithay::delegate_drm_syncobj!(State);
