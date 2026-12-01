//! The desktop session environment used to deliver alerts.
//!
//! Hooks run inside agent processes, which inherit the environment their tmux
//! pane had when it was created. That is often not the current desktop
//! session: the tmux server may have been started from a TTY, over SSH, by a
//! systemd unit, or restored before the graphical login. On GNOME, KDE Plasma
//! and most other desktops `notify-send` then cannot reach the notification
//! service on D-Bus, and sound players cannot reach PipeWire or PulseAudio.
//!
//! tmux refreshes a session's environment from the client each time a client
//! attaches (for the variables in `update-environment`), so that copy is the
//! freshest. This module resolves each variable from the pane's session
//! first, then this process, then the tmux global environment, and finally
//! derives the D-Bus address from the systemd user runtime directory.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::tmux;

/// Variables that locate the desktop session. They are also added to tmux's
/// `update-environment` by `agent-sidebar.conf` so attaching refreshes them.
pub const VARS: [&str; 5] = [
    "DBUS_SESSION_BUS_ADDRESS",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "XAUTHORITY",
];

/// Value of one variable in `tmux show-environment` output: `Some(value)`
/// when set, `None` when tmux marks it removed (`-NAME`).
type TmuxEnv = HashMap<String, Option<String>>;

/// Resolved desktop variables: `Some(value)` to set, `None` to remove from
/// the child so a stale inherited value cannot point at the wrong session.
pub type DesktopEnv = Vec<(String, Option<String>)>;

/// Apply a resolved environment to `command`.
pub fn apply(env: &DesktopEnv, command: &mut std::process::Command) {
    for (name, value) in env {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
}

/// The desktop session environment for commands alerting about `pane_id`.
pub fn for_pane(pane_id: &str) -> DesktopEnv {
    let session = if pane_id.is_empty() {
        String::new()
    } else {
        tmux::display_message(pane_id, "#{session_id}")
    };
    let session_env = if session.is_empty() {
        TmuxEnv::new()
    } else {
        tmux_env(&["show-environment", "-t", &session])
    };
    let global_env = tmux_env(&["show-environment", "-g"]);
    resolve(
        &session_env,
        |name| std::env::var(name).ok(),
        &global_env,
        current_uid(),
        |path| path.exists(),
    )
}

fn tmux_env(args: &[&str]) -> TmuxEnv {
    tmux::run_tmux(args)
        .map(|out| parse_show_environment(&out))
        .unwrap_or_default()
}

fn current_uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

pub(crate) fn parse_show_environment(output: &str) -> TmuxEnv {
    output
        .lines()
        .filter_map(|line| {
            if let Some(name) = line.strip_prefix('-') {
                return Some((name.trim().to_string(), None));
            }
            let (name, value) = line.split_once('=')?;
            Some((name.to_string(), Some(value.to_string())))
        })
        .collect()
}

/// Pure resolution, separated from tmux and the filesystem for tests.
pub(crate) fn resolve(
    session: &TmuxEnv,
    process: impl Fn(&str) -> Option<String>,
    global: &TmuxEnv,
    uid: u32,
    exists: impl Fn(&Path) -> bool,
) -> DesktopEnv {
    let lookup = |name: &str| -> Option<String> {
        // A session that explicitly removed a variable (the attaching client
        // lacks it) must not fall back to a stale copy for display servers.
        match session.get(name) {
            Some(Some(value)) if !value.is_empty() => return Some(value.clone()),
            Some(None) if name != "DBUS_SESSION_BUS_ADDRESS" && name != "XDG_RUNTIME_DIR" => {
                return None;
            }
            _ => {}
        }
        process(name).filter(|v| !v.is_empty()).or_else(|| {
            global
                .get(name)
                .cloned()
                .flatten()
                .filter(|v| !v.is_empty())
        })
    };

    let mut env: Vec<(String, String)> = Vec::new();
    for name in VARS {
        if let Some(value) = lookup(name) {
            env.push((name.to_string(), value));
        }
    }

    let runtime_dir = env
        .iter()
        .find(|(k, _)| k == "XDG_RUNTIME_DIR")
        .map(|(_, v)| PathBuf::from(v))
        .filter(|dir| exists(dir))
        .or_else(|| Some(PathBuf::from(format!("/run/user/{uid}"))).filter(|dir| exists(dir)));
    if let Some(dir) = &runtime_dir {
        set(&mut env, "XDG_RUNTIME_DIR", &dir.to_string_lossy());
    }

    // The systemd user bus (Debian, Ubuntu, Fedora, Arch, openSUSE, ...)
    // lives at $XDG_RUNTIME_DIR/bus. Use it when the inherited address is
    // missing or points at a socket that no longer exists.
    let address_usable = env
        .iter()
        .find(|(k, _)| k == "DBUS_SESSION_BUS_ADDRESS")
        .is_some_and(|(_, address)| bus_address_usable(address, &exists));
    if !address_usable && let Some(dir) = &runtime_dir {
        let bus = dir.join("bus");
        if exists(&bus) {
            set(
                &mut env,
                "DBUS_SESSION_BUS_ADDRESS",
                &format!("unix:path={}", bus.to_string_lossy()),
            );
        }
    }
    VARS.iter()
        .map(|name| {
            let value = env.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
            (name.to_string(), value)
        })
        .collect()
}

/// Only `unix:path=` addresses can be checked; abstract sockets and other
/// transports are trusted as given.
fn bus_address_usable(address: &str, exists: &impl Fn(&Path) -> bool) -> bool {
    address.split(';').any(|entry| {
        let Some(params) = entry.strip_prefix("unix:") else {
            return !entry.is_empty();
        };
        match params
            .split(',')
            .find_map(|param| param.strip_prefix("path="))
        {
            Some(path) => exists(Path::new(path)),
            None => true,
        }
    })
}

fn set(env: &mut Vec<(String, String)>, name: &str, value: &str) {
    match env.iter_mut().find(|(k, _)| k == name) {
        Some(entry) => entry.1 = value.to_string(),
        None => env.push((name.to_string(), value.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn get<'a>(env: &'a DesktopEnv, name: &str) -> Option<&'a str> {
        env.iter()
            .find(|(k, _)| k == name)
            .and_then(|(_, v)| v.as_deref())
    }

    fn existing(paths: &[&str]) -> impl Fn(&Path) -> bool {
        let paths: HashSet<PathBuf> = paths.iter().map(PathBuf::from).collect();
        move |path| paths.contains(path)
    }

    #[test]
    fn show_environment_output_marks_removed_variables() {
        let env = parse_show_environment("DISPLAY=:0\n-WAYLAND_DISPLAY\nA=b=c\n");
        assert_eq!(env.get("DISPLAY"), Some(&Some(":0".to_string())));
        assert_eq!(env.get("WAYLAND_DISPLAY"), Some(&None));
        assert_eq!(env.get("A"), Some(&Some("b=c".to_string())));
    }

    #[test]
    fn session_values_from_the_last_attach_win() {
        let session = parse_show_environment("WAYLAND_DISPLAY=wayland-1\nDISPLAY=:1\n");
        let env = resolve(
            &session,
            |name| (name == "DISPLAY").then(|| ":0".to_string()),
            &TmuxEnv::new(),
            1000,
            existing(&[]),
        );
        assert_eq!(get(&env, "DISPLAY"), Some(":1"));
        assert_eq!(get(&env, "WAYLAND_DISPLAY"), Some("wayland-1"));
    }

    #[test]
    fn missing_bus_address_falls_back_to_the_systemd_user_bus() {
        // A tmux server started from a TTY or SSH has no D-Bus address.
        let env = resolve(
            &TmuxEnv::new(),
            |_| None,
            &TmuxEnv::new(),
            1000,
            existing(&["/run/user/1000", "/run/user/1000/bus"]),
        );
        assert_eq!(
            get(&env, "DBUS_SESSION_BUS_ADDRESS"),
            Some("unix:path=/run/user/1000/bus")
        );
        assert_eq!(get(&env, "XDG_RUNTIME_DIR"), Some("/run/user/1000"));
    }

    #[test]
    fn stale_bus_socket_is_replaced() {
        let env = resolve(
            &TmuxEnv::new(),
            |name| {
                (name == "DBUS_SESSION_BUS_ADDRESS")
                    .then(|| "unix:path=/tmp/dbus-old,guid=1".to_string())
            },
            &TmuxEnv::new(),
            1000,
            existing(&["/run/user/1000", "/run/user/1000/bus"]),
        );
        assert_eq!(
            get(&env, "DBUS_SESSION_BUS_ADDRESS"),
            Some("unix:path=/run/user/1000/bus")
        );
    }

    #[test]
    fn working_and_abstract_addresses_are_kept() {
        for address in ["unix:path=/tmp/live", "unix:abstract=/tmp/dbus-x,guid=1"] {
            let env = resolve(
                &TmuxEnv::new(),
                |name| (name == "DBUS_SESSION_BUS_ADDRESS").then(|| address.to_string()),
                &TmuxEnv::new(),
                1000,
                existing(&["/tmp/live", "/run/user/1000", "/run/user/1000/bus"]),
            );
            assert_eq!(get(&env, "DBUS_SESSION_BUS_ADDRESS"), Some(address));
        }
    }

    #[test]
    fn display_removed_by_the_session_is_not_revived() {
        // Attaching from a Wayland-only terminal removes DISPLAY; a stale X
        // display from the pane would point at the wrong server.
        let session = parse_show_environment("-DISPLAY\n");
        let env = resolve(
            &session,
            |name| (name == "DISPLAY").then(|| ":0".to_string()),
            &TmuxEnv::new(),
            1000,
            existing(&[]),
        );
        assert_eq!(get(&env, "DISPLAY"), None);
    }
}
