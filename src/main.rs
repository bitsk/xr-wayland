// SPDX-License-Identifier: GPL-3.0-or-later
mod bridge;
mod server;
use anyhow::{Context, Result, bail};
use smithay::reexports::wayland_server::{Display, ListeningSocket};
use std::{
    env,
    os::fd::AsFd,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy)]
enum XwaylandMode {
    Auto,
    Shm,
}

struct Options {
    socket_name: String,
    shell_socket: PathBuf,
    seconds: u64,
    launch: Vec<String>,
    launch_x11: Vec<String>,
    xwayland: Option<XwaylandMode>,
}
fn options() -> Result<Options> {
    let runtime = env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is required")?;
    let mut o = Options {
        socket_name: "xr-wayland-0".into(),
        shell_socket: PathBuf::from(runtime).join("xr-desktop/shell.sock"),
        seconds: 0,
        launch: Vec::new(),
        launch_x11: Vec::new(),
        xwayland: None,
    };
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket-name" => o.socket_name = args.next().context("missing socket name")?,
            "--shell-socket" => {
                o.shell_socket = args.next().context("missing Shell socket")?.into()
            }
            "--seconds" => o.seconds = args.next().context("missing duration")?.parse()?,
            "--launch" => o
                .launch
                .push(args.next().context("missing desktop app ID")?),
            "--xwayland" => o.xwayland = Some(XwaylandMode::Auto),
            "--xwayland=shm" => o.xwayland = Some(XwaylandMode::Shm),
            "--launch-x11" => o
                .launch_x11
                .push(args.next().context("missing X11 desktop ID")?),
            "--help" | "-h" => {
                println!(
                    "xr-window-server [--socket-name NAME] [--shell-socket PATH] [--seconds N] [--launch DESKTOP_ID] [--xwayland[=shm]] [--launch-x11 DESKTOP_ID]"
                );
                std::process::exit(0);
            }
            _ => bail!("unknown option {arg}"),
        }
    }
    anyhow::ensure!(
        !o.socket_name.contains('/') && !o.socket_name.is_empty(),
        "socket name must be a basename"
    );
    Ok(o)
}
fn main() {
    if let Err(error) = run() {
        eprintln!("XR_WAYLAND_ERROR={error:#}");
        std::process::exit(1);
    }
}
fn run() -> Result<()> {
    let o = options()?;
    let bridge = bridge::Bridge::connect(&o.shell_socket)?;
    let mut display = Display::<server::State>::new()?;
    let listener = ListeningSocket::bind(&o.socket_name)?;
    let mut state = server::State::new(display.handle(), bridge, o.socket_name.clone())?;
    let quit = Arc::new(AtomicBool::new(false));
    let signal = quit.clone();
    ctrlc::set_handler(move || signal.store(true, Ordering::Relaxed))?;
    println!(
        "XR_WAYLAND_DISPLAY={} GENERATION={}",
        o.socket_name, state.bridge.generation
    );
    if let Some(mode) = o.xwayland {
        state.start_xwayland(mode)?;
    }
    state.launch_startup();
    for app in o.launch {
        state.launch(&app, false)?;
    }
    for app in o.launch_x11 {
        state.launch(&app, true)?;
    }
    let start = Instant::now();
    // The session broker and Shell keep this marker for the lifetime of the
    // immersive handoff, including while the desktop has no OpenXR session.
    let released = env::var_os("XR_SCENE_APPLICATION_SOCKET")
        .map(PathBuf::from)
        .and_then(|socket| socket.parent().map(|parent| parent.join("released")));
    const FRAME_PERIOD: Duration = Duration::from_millis(16);
    const BACKGROUND_PERIOD: Duration = Duration::from_nanos(33_333_334);
    let mut last_frame = Instant::now();
    let mut last_background = last_frame;
    while !quit.load(Ordering::Relaxed)
        && (o.seconds == 0 || start.elapsed() < Duration::from_secs(o.seconds))
    {
        while let Some(stream) = listener.accept()? {
            display
                .handle()
                .insert_client(stream, Arc::new(server::ClientState::default()))?;
        }
        state.dispatch_bridge()?;
        if state.quit_requested {
            break;
        }
        state.dispatch_xwayland()?;
        display.dispatch_clients(&mut state)?;
        state.flush_bridge()?;
        let now = Instant::now();
        let foreground_tick = now - last_frame >= FRAME_PERIOD;
        let background_tick = now - last_background >= BACKGROUND_PERIOD;
        if foreground_tick || background_tick {
            let visible = !released.as_ref().is_some_and(|marker| marker.is_file());
            state.set_desktop_visible(visible);
            if visible {
                state.send_frames(foreground_tick, background_tick);
            }
            if foreground_tick { last_frame = now; }
            if background_tick { last_background = now; }
        }
        state.refresh();
        display.flush_clients()?;
        state.wait_for_activity(
            listener.as_fd(),
            display.as_fd(),
            FRAME_PERIOD.saturating_sub(last_frame.elapsed()).min(BACKGROUND_PERIOD.saturating_sub(last_background.elapsed())),
        )?;
    }
    state.shutdown();
    drop(listener);
    drop(display);
    drop(state);
    println!("XR_WAYLAND_CLEANUP=1");
    Ok(())
}
