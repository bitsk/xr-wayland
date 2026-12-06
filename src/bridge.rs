// SPDX-License-Identifier: GPL-3.0-or-later
use anyhow::{Context, Result};
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::eventfd::{EfdFlags, EventFd},
};
use serde_json::Value;
use std::{
    os::fd::{AsFd, OwnedFd},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
};
use xr_component_ipc::Client;

const QUEUE_DEPTH: usize = 8;

pub struct Outgoing {
    pub kind: &'static str,
    pub payload: Value,
    pub fds: Vec<OwnedFd>,
}
pub enum Incoming {
    Packet(Value),
    Disconnected(String),
}
pub struct Bridge {
    outgoing: SyncSender<Outgoing>,
    pub incoming: Receiver<Incoming>,
    pub generation: String,
    pub window_size: [i32; 2],
    pub dmabuf_feedback: Option<xr_component_ipc::DmabufFeedback>,
    stop: Arc<AtomicBool>,
    wake: Arc<EventFd>,
    pub incoming_ready: Arc<EventFd>,
    thread: Option<JoinHandle<()>>,
}
impl Bridge {
    pub fn connect(path: &Path) -> Result<Self> {
        let mut client = Client::connect(
            path,
            "surface_provider",
            xr_protocols::Role::SurfaceProvider,
            &["core.v1", "snapshot.v1", "shm.damage.v1", "focus.v1", "window.v1"],
        )?;
        let generation = client.welcome["component_generation"]
            .as_str()
            .context("missing generation")?
            .to_owned();
        let window_size = serde_json::from_value(client.welcome["default_window_size"].clone())
            .context("invalid desktop window size")?;
        let feedback = client
            .welcome
            .get("dmabuf_feedback")
            .context("missing compositor DMA-BUF feedback")?;
        let dmabuf_feedback = serde::Deserialize::deserialize(feedback)?;
        let (outgoing, commands) = mpsc::sync_channel::<Outgoing>(QUEUE_DEPTH);
        let (events, incoming) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let wake = Arc::new(EventFd::from_flags(EfdFlags::EFD_CLOEXEC)?);
        let incoming_ready = Arc::new(EventFd::from_flags(EfdFlags::EFD_CLOEXEC)?);
        let notify_main = Arc::clone(&incoming_ready);
        let worker_wake = Arc::clone(&wake);
        let thread = thread::spawn(move || {
            let result = (|| -> Result<()> {
                let mut pending = None;
                while !worker_stop.load(Ordering::Relaxed) {
                    if pending.is_none() {
                        pending = commands.try_recv().ok();
                    }
                    let mut interest = PollFlags::POLLIN;
                    if pending.is_some() {
                        interest |= PollFlags::POLLOUT;
                    }
                    let mut sources = [
                        PollFd::new(client.as_fd(), interest),
                        PollFd::new(worker_wake.as_fd(), PollFlags::POLLIN),
                    ];
                    retry_interrupted(|| poll(&mut sources, PollTimeout::NONE))?;
                    if sources[1].any() == Some(true) {
                        retry_interrupted(|| worker_wake.read())?;
                    }
                    let writable = sources[0]
                        .revents()
                        .unwrap_or(PollFlags::empty())
                        .contains(PollFlags::POLLOUT);
                    if worker_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    // SessionEnding is ordered before EOF on SOCK_SEQPACKET.
                    // Deliver it before trying another write or reading EOF.
                    if drain_incoming(&client, &events, &notify_main)? {
                        return Ok(());
                    }
                    if !writable {
                        continue;
                    }
                    for _ in 0..QUEUE_DEPTH {
                        let Some(command) = pending.take().or_else(|| commands.try_recv().ok())
                        else {
                            break;
                        };
                        let fds: Vec<_> = command.fds.iter().map(|fd| fd.as_fd()).collect();
                        if let Err(error) = client.send(command.kind, command.payload.clone(), &fds)
                        {
                            if error.downcast_ref::<std::io::Error>().is_some_and(|e| {
                                matches!(
                                    e.kind(),
                                    std::io::ErrorKind::WouldBlock
                                        | std::io::ErrorKind::Interrupted
                                )
                            }) {
                                // A seqpacket is atomic. Keep its FDs live and retry it
                                // before later packets while still servicing releases.
                                pending = Some(command);
                                break;
                            }
                            // The peer may close between the read above and this
                            // write, while its final SessionEnding is still queued.
                            if drain_incoming(&client, &events, &notify_main)? {
                                return Ok(());
                            }
                            return Err(error);
                        }
                    }
                }
                Ok(())
            })();
            if let Err(error) = result {
                let _ = events.send(Incoming::Disconnected(format!("{error:#}")));
                notify(&notify_main);
            }
        });
        Ok(Self {
            outgoing,
            incoming,
            generation,
            window_size,
            dmabuf_feedback,
            stop,
            wake,
            incoming_ready,
            thread: Some(thread),
        })
    }
    pub fn try_send(&self, command: Outgoing) -> std::result::Result<(), TrySendError<Outgoing>> {
        self.outgoing.try_send(command)?;
        notify(&self.wake);
        Ok(())
    }
}
impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        notify(&self.wake);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn notify(counter: &EventFd) {
    retry_interrupted(|| counter.write(1)).expect("owned bridge eventfd");
}

fn retry_interrupted<T>(mut operation: impl FnMut() -> nix::Result<T>) -> nix::Result<T> {
    loop {
        match operation() {
            Err(Errno::EINTR) => continue,
            result => return result,
        }
    }
}

fn drain_incoming(
    client: &Client,
    events: &mpsc::Sender<Incoming>,
    ready: &EventFd,
) -> Result<bool> {
    while let Some(packet) = client.recv(0)? {
        let ending = packet.message["type"].as_str() == Some("SessionEnding");
        events.send(Incoming::Packet(packet.message))?;
        notify(ready);
        if ending {
            return Ok(true);
        }
    }
    Ok(false)
}
