// SPDX-License-Identifier: GPL-3.0-or-later
use anyhow::{Result, bail};
use std::{collections::HashMap, io};

pub(super) fn use_x11(filename: &str, entry_backend: Option<&str>) -> Result<bool> {
    let policies: HashMap<String, String> =
        serde_json::from_str(include_str!("../application-backends.json"))?;
    match entry_backend.or_else(|| policies.get(filename).map(String::as_str)) {
        Some("x11") => Ok(true),
        None | Some("wayland") => Ok(false),
        Some(value) => bail!("unsupported application backend: {value}"),
    }
}

/// Runs only in the child between fork and exec; use raw, allocation-free calls.
pub(super) fn clear_capabilities() -> io::Result<()> {
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    // Linux capability ABI v3 uses two 32-bit effective/permitted/inheritable
    // words. Clearing all sets also removes ambient capabilities. The bounding
    // set and privilege acquisition through ordinary system helpers are intact.
    let header = Header {
        version: 0x2008_0522,
        pid: 0,
    };
    let data = [[0u32; 3]; 2];
    let result = unsafe { libc::syscall(libc::SYS_capset, &header, data.as_ptr()) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn in_launch_group(leader: u32, pid: u32) -> bool {
    pid == leader || unsafe { libc::getpgid(pid as i32) } == leader as i32
}

/// Exact desktop/app IDs and namespace suffixes cover single-instance activation.
pub(super) fn same_app(desktop: &str, app: &str) -> bool {
    let desktop = desktop.trim_end_matches(".desktop").to_lowercase();
    if desktop == "org.openkylin.zhiwei" && app == "xr-zhiwei" {
        return true;
    }
    let app = app.to_lowercase();
    !app.is_empty() && (desktop == app || desktop.rsplit('.').next() == Some(app.as_str()))
}

/// Only the XR session's own preferences. No host desktop autostart entries.
#[derive(Default, serde::Deserialize)]
#[serde(default)]
pub(crate) struct DesktopPreferences {
    pub size: Option<String>,
    pub startup: Vec<String>,
}

pub(crate) fn desktop_preferences() -> DesktopPreferences {
    use std::{env, fs::File, io::Read, path::PathBuf};
    let Some(config) = env::var_os("XDG_CONFIG_HOME").filter(|p| !p.is_empty()).map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
    else { return DesktopPreferences::default() };
    let read = || -> Result<DesktopPreferences> {
        let file = match File::open(config.join("xr/desktop.json")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(DesktopPreferences::default()),
            other => other?,
        };
        Ok(serde_json::from_reader(file.take(16384))?)
    };
    read().unwrap_or_else(|error| {
        eprintln!("XR desktop preferences unavailable: {error}");
        DesktopPreferences::default()
    })
}

/// Apply the current user's regional and accessibility choices to a new process.
/// Never pass arbitrary environment keys or TZ file names from the preference file.
pub(super) fn configure_application(command: &mut std::process::Command) -> Result<()> {
    use std::{env, fs::File, io::Read, path::PathBuf};
    let Some(config) = env::var_os("XDG_CONFIG_HOME").filter(|p| !p.is_empty()).map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
    else { return Ok(()) };
    let file = match File::open(config.join("xr/experience.json")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    let prefs: serde_json::Value = serde_json::from_reader(file.take(4096))?;
    if let Some(language @ ("zh_CN" | "en_US")) = prefs["language"].as_str() {
        command.env("LANGUAGE", language);
    }
    if let Some(zone @ ("Asia/Shanghai" | "UTC" | "Asia/Tokyo" | "Europe/London" | "America/New_York")) =
        prefs["zone"].as_str()
    {
        command.env("TZ", zone);
    }
    if let Some(scale) = match prefs["font"].as_str() {
        Some("large") => Some("1.15"),
        Some("small") => Some("0.9"),
        _ => None,
    } {
        command.env("QT_SCALE_FACTOR", scale);
    }
    Ok(())
}
