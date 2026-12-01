use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::process::Stdio;
use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::sound;
use crate::time::now_epoch_secs;
use crate::tmux;

pub(crate) const DESKTOP_NOTIFICATION_COOLDOWN_SECS: u64 = 120;
const DESKTOP_NOTIFICATION_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(target_os = "macos")]
const DESKTOP_NOTIFICATION_PROBE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DesktopNotificationKind {
    TaskCompleted,
    TaskFailed,
    PermissionRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DesktopNotificationEvent {
    Stop,
    Notification,
    TaskCompleted,
    StopFailure,
    PermissionDenied,
}

impl DesktopNotificationEvent {
    pub const ALL: [Self; 5] = [
        Self::Stop,
        Self::Notification,
        Self::TaskCompleted,
        Self::StopFailure,
        Self::PermissionDenied,
    ];

    pub const DEFAULT: [Self; 4] = [
        Self::Stop,
        Self::Notification,
        Self::StopFailure,
        Self::PermissionDenied,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Notification => "notification",
            Self::TaskCompleted => "task_completed",
            Self::StopFailure => "stop_failure",
            Self::PermissionDenied => "permission_denied",
        }
    }

    fn from_token(token: &str) -> Option<Self> {
        match token.trim().to_ascii_lowercase().as_str() {
            "stop" => Some(Self::Stop),
            "notification" => Some(Self::Notification),
            "task_completed" => Some(Self::TaskCompleted),
            "stop_failure" => Some(Self::StopFailure),
            "permission_denied" => Some(Self::PermissionDenied),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopNotificationSettings {
    pub enabled: bool,
    pub events: HashSet<DesktopNotificationEvent>,
}

impl Default for DesktopNotificationSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            events: DesktopNotificationEvent::DEFAULT.iter().copied().collect(),
        }
    }
}

impl DesktopNotificationSettings {
    pub fn from_tmux_options(opts: &HashMap<String, String>) -> Self {
        Self::from_tmux_options_with_backend(opts, notification_backend_available())
    }

    fn from_tmux_options_with_backend(
        opts: &HashMap<String, String>,
        backend_available: bool,
    ) -> Self {
        let enabled = read_bool(opts, tmux::SIDEBAR_NOTIFICATIONS).unwrap_or(true);
        let enabled = enabled && backend_available;
        let events = opts
            .get(tmux::SIDEBAR_NOTIFICATIONS_EVENTS)
            .map_or_else(|| Self::default().events, |raw| parse_events(raw));

        Self { enabled, events }
    }

    pub fn from_tmux() -> Self {
        Self::from_tmux_options(&tmux::get_all_global_options())
    }

    pub fn event_enabled(&self, event: DesktopNotificationEvent) -> bool {
        self.events.contains(&event)
    }
}

fn parse_events(raw: &str) -> HashSet<DesktopNotificationEvent> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return HashSet::new();
    }
    if trimmed.eq_ignore_ascii_case("all") {
        return DesktopNotificationEvent::ALL.iter().copied().collect();
    }
    trimmed
        .split(',')
        .filter_map(DesktopNotificationEvent::from_token)
        .collect()
}

pub fn format_title(repo: Option<&str>, branch: Option<&str>, agent: &str) -> String {
    let repo = repo.map(str::trim).filter(|s| !s.is_empty());
    let branch = branch.map(str::trim).filter(|s| !s.is_empty());
    match (repo, branch) {
        (Some(repo), Some(branch)) => format!("{repo} ({branch}) / {agent}"),
        (Some(repo), None) => format!("{repo} / {agent}"),
        _ => agent.to_string(),
    }
}

pub fn run_scoped_fingerprint(started_at: Option<u64>, fingerprint: &str) -> String {
    match started_at {
        Some(started_at) => format!("{started_at}:{fingerprint}"),
        None => fingerprint.to_string(),
    }
}

/// Returns true if a notification of `kind` has already fired for the
/// current `run_id` on this pane. Use to dedupe events that share a kind
/// but use distinct fingerprints (e.g. `Stop` vs explicit `TaskCompleted`
/// in the same run).
pub fn has_run_scoped_stamp(
    pane_id: &str,
    kind: DesktopNotificationKind,
    run_id: Option<u64>,
) -> bool {
    let Some(run_id) = run_id else { return false };
    if pane_id.is_empty() {
        return false;
    }
    let raw = tmux::get_pane_option_value(pane_id, stamp_option_key(kind));
    let Some(stamp) = parse_stamp(&raw) else {
        return false;
    };
    stamp.fingerprint.starts_with(&format!("{run_id}:"))
}

pub fn notify_if_allowed(
    settings: &DesktopNotificationSettings,
    pane_id: &str,
    kind: DesktopNotificationKind,
    event: DesktopNotificationEvent,
    fingerprint: &str,
    title: &str,
    body: &str,
) -> bool {
    if pane_id.is_empty() || !settings.event_enabled(event) {
        return false;
    }
    // A bridge may synchronize an existing session without replaying alerts.
    let quiet = std::env::var("AGENTSTMUX_QUIET").as_deref() == Ok("1");
    let options = tmux::get_all_global_options();
    let sound_on = !quiet && !cfg!(test) && sound::enabled_in(&options);
    if !settings.enabled && !sound_on {
        return false;
    }
    // An alert is useful only when its source pane is out of view.
    if source_pane_is_visible(pane_id) {
        return false;
    }

    let key = stamp_option_key(kind);
    let normalized_fingerprint = normalize_fingerprint(fingerprint);
    let now = now_epoch_secs();
    let current = tmux::get_pane_option_value(pane_id, key);
    if let Some(stamp) = parse_stamp(&current)
        && stamp.fingerprint == normalized_fingerprint
        && now.saturating_sub(stamp.timestamp) < DESKTOP_NOTIFICATION_COOLDOWN_SECS
    {
        return false;
    }

    let env = crate::desktop_env::for_pane(pane_id);
    let mut delivered = false;
    if settings.enabled {
        match send_desktop_notification(kind, title, body, &env) {
            Ok(_) => delivered = true,
            Err(err) => eprintln!("desktop notification failed: {err}"),
        }
    }
    if sound_on {
        sound::play(sound_for(kind), &options, &env);
        delivered = true;
    }
    if delivered {
        tmux::set_pane_option(pane_id, key, &encode_stamp(now, &normalized_fingerprint));
    }
    delivered
}

fn sound_for(kind: DesktopNotificationKind) -> sound::Sound {
    match kind {
        DesktopNotificationKind::TaskCompleted => sound::Sound::Done,
        DesktopNotificationKind::TaskFailed | DesktopNotificationKind::PermissionRequired => {
            sound::Sound::Request
        }
    }
}

fn read_bool(opts: &HashMap<String, String>, key: &str) -> Option<bool> {
    let raw = opts.get(key)?.trim().to_ascii_lowercase();
    match raw.as_str() {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

struct NotificationStamp {
    timestamp: u64,
    fingerprint: String,
}

fn stamp_option_key(kind: DesktopNotificationKind) -> &'static str {
    match kind {
        DesktopNotificationKind::TaskCompleted => tmux::PANE_OS_NOTIFY_TASK_COMPLETED,
        DesktopNotificationKind::TaskFailed => tmux::PANE_OS_NOTIFY_TASK_FAILED,
        DesktopNotificationKind::PermissionRequired => tmux::PANE_OS_NOTIFY_PERMISSION_REQUIRED,
    }
}

fn encode_stamp(timestamp: u64, fingerprint: &str) -> String {
    format!("{}|{}", timestamp, fingerprint)
}

fn parse_stamp(raw: &str) -> Option<NotificationStamp> {
    let (ts, fingerprint) = raw.split_once('|')?;
    Some(NotificationStamp {
        timestamp: ts.parse().ok()?,
        fingerprint: fingerprint.to_string(),
    })
}

fn normalize_fingerprint(value: &str) -> String {
    value.replace(['|', '\n', '\r'], " ")
}

#[cfg(target_os = "linux")]
fn source_pane_is_visible(pane_id: &str) -> bool {
    if cfg!(test) || std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_none() {
        return false;
    }
    let output = |args: &[&str]| -> Option<String> {
        let result = Command::new("timeout")
            .arg("0.5s")
            .args(args)
            .stderr(Stdio::null())
            .output()
            .ok()?;
        result
            .status
            .success()
            .then(|| String::from_utf8_lossy(&result.stdout).into_owned())
    };
    let Some(target) = output(&[
        "tmux",
        "display-message",
        "-p",
        "-t",
        pane_id,
        "#{session_name}|#{window_id}",
    ]) else {
        return false;
    };
    let Some(clients) = output(&[
        "tmux",
        "list-clients",
        "-F",
        "#{client_pid}|#{client_session}|#{window_id}",
    ]) else {
        return false;
    };
    let Some(windows) = output(&["hyprctl", "clients", "-j"])
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
    else {
        return false;
    };
    let Some(monitors) = output(&["hyprctl", "monitors", "-j"])
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
    else {
        return false;
    };
    let visible_workspaces: HashSet<i64> = monitors
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|m| {
            [
                m["activeWorkspace"]["id"].as_i64(),
                m["specialWorkspace"]["id"].as_i64(),
            ]
        })
        .flatten()
        .filter(|id| *id != 0)
        .collect();
    for client in clients.lines() {
        let Some((pid, location)) = client.split_once('|') else {
            continue;
        };
        if location != target.trim() {
            continue;
        }
        let Ok(mut pid) = pid.parse::<u32>() else {
            continue;
        };
        let mut ancestors = HashSet::new();
        for _ in 0..64 {
            if pid <= 1 || !ancestors.insert(pid) {
                break;
            }
            let Some(parent) = std::fs::read_to_string(format!("/proc/{pid}/status"))
                .ok()
                .and_then(|status| {
                    status.lines().find_map(|line| {
                        line.strip_prefix("PPid:")
                            .and_then(|s| s.trim().parse::<u32>().ok())
                    })
                })
            else {
                break;
            };
            pid = parent;
        }
        if windows
            .as_array()
            .into_iter()
            .flatten()
            .any(|window| window_is_visible(window, &ancestors, &visible_workspaces))
        {
            return true;
        }
    }
    false
}

#[cfg(target_os = "linux")]
fn window_is_visible(
    window: &serde_json::Value,
    ancestors: &HashSet<u32>,
    visible_workspaces: &HashSet<i64>,
) -> bool {
    window["mapped"].as_bool() == Some(true)
        && window["hidden"].as_bool() != Some(true)
        && window["pid"]
            .as_u64()
            .is_some_and(|pid| ancestors.contains(&(pid as u32)))
        && window["workspace"]["id"]
            .as_i64()
            .is_some_and(|id| visible_workspaces.contains(&id))
}

#[cfg(not(target_os = "linux"))]
fn source_pane_is_visible(_pane_id: &str) -> bool {
    false
}

// Bound every notification, including error details and long branch names.
fn compact_notification_text(text: &str, max_chars: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    if text.chars().count() <= max_chars {
        text
    } else {
        let mut result: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        result.push('…');
        result
    }
}

fn notification_label(kind: DesktopNotificationKind) -> &'static str {
    match kind {
        DesktopNotificationKind::TaskCompleted => "✓ Done",
        DesktopNotificationKind::TaskFailed => "✕ Failed",
        DesktopNotificationKind::PermissionRequired => "Needs attention",
    }
}

#[cfg(target_os = "linux")]
fn notification_icon(kind: DesktopNotificationKind) -> String {
    let (file, fallback) = match kind {
        // Standard freedesktop names, present in Adwaita (GNOME), Breeze
        // (KDE Plasma), and most other themes.
        DesktopNotificationKind::TaskCompleted => ("emblems/vcs-normal.svg", "dialog-information"),
        DesktopNotificationKind::TaskFailed => ("status/dialog-error.svg", "dialog-error"),
        DesktopNotificationKind::PermissionRequired => {
            ("status/dialog-question.svg", "dialog-question")
        }
    };
    // Papirus-Dark inherits these status icons from Papirus. Absolute paths
    // also work when the notification daemon cannot resolve the icon theme.
    let path = std::path::Path::new("/usr/share/icons/Papirus/48x48").join(file);
    if path.is_file() {
        return path.to_string_lossy().into_owned();
    }
    fallback.to_string()
}

/// Deliver one alert and return the backend that accepted it.
fn send_desktop_notification(
    kind: DesktopNotificationKind,
    title: &str,
    body: &str,
    env: &crate::desktop_env::DesktopEnv,
) -> Result<&'static str, String> {
    let title = format!(
        "{} · {}",
        notification_label(kind),
        compact_notification_text(title, 64)
    );
    let body = compact_notification_text(body, 120);
    // Unit tests drive the real notification paths; never show those alerts.
    if cfg!(test) {
        return Err("desktop notifications are disabled in unit tests".into());
    }
    #[cfg(target_os = "macos")]
    {
        let _ = env;
        let script = format!(
            "display notification \"{}\" with title \"{}\"",
            escape_applescript(&body),
            escape_applescript(&title)
        );
        let mut command = Command::new("osascript");
        command
            .args(["-e", &script])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        run_notification_command(&mut command, "osascript", DESKTOP_NOTIFICATION_TIMEOUT)
            .map(|()| "osascript")
    }

    #[cfg(target_os = "linux")]
    {
        // GNOME, KDE Plasma, SwayNC, dunst, and mako interpret body markup.
        // Treat agent-supplied details as text.
        let body = body
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let icon = notification_icon(kind);
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut errors = Vec::new();
        for backend in LINUX_BACKENDS {
            if find_in_path(backend, &path).is_none() {
                continue;
            }
            let mut command = linux_notify_command(backend, &icon, &title, &body);
            crate::desktop_env::apply(env, &mut command);
            command.stdout(Stdio::null()).stderr(Stdio::null());
            match run_notification_command(&mut command, backend, DESKTOP_NOTIFICATION_TIMEOUT) {
                Ok(()) => return Ok(backend),
                Err(err) => errors.push(err),
            }
        }
        if errors.is_empty() {
            Err("no notification command found; install notify-send (libnotify-bin on Debian/Ubuntu, libnotify on Fedora/Arch)".into())
        } else {
            Err(errors.join("; "))
        }
    }

    #[cfg(target_os = "windows")]
    {
        let _ = (title, body, env);
        Err("desktop notifications are not supported on Windows yet".into())
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (title, body, env);
        Err("desktop notifications are not supported on this platform".into())
    }
}

/// Commands that can post to the freedesktop notification service, which
/// GNOME Shell, KDE Plasma, Xfce, Cinnamon, MATE, and standalone daemons
/// (dunst, mako, SwayNC) all implement. `notify-send` is preferred; `gdbus`
/// (GLib, present on GNOME) and `busctl` (systemd, present on nearly every
/// distribution) cover systems without libnotify's command-line tool.
#[cfg(target_os = "linux")]
const LINUX_BACKENDS: [&str; 3] = ["notify-send", "gdbus", "busctl"];

#[cfg(target_os = "linux")]
const NOTIFY_EXPIRE_MS: &str = "6000";

#[cfg(target_os = "linux")]
fn linux_notify_command(backend: &str, icon: &str, title: &str, body: &str) -> Command {
    const DEST: &str = "org.freedesktop.Notifications";
    const PATH: &str = "/org/freedesktop/Notifications";
    let mut command = Command::new(backend);
    match backend {
        "notify-send" => {
            command.args([
                "--app-name=agents-tmux",
                "--urgency=normal",
                &format!("--expire-time={NOTIFY_EXPIRE_MS}"),
                "--icon",
                icon,
                "--",
                title,
                body,
            ]);
        }
        "gdbus" => {
            command.args([
                "call",
                "--session",
                "--dest",
                DEST,
                "--object-path",
                PATH,
                "--method",
                "org.freedesktop.Notifications.Notify",
                &gvariant_string("agents-tmux"),
                "0",
                &gvariant_string(icon),
                &gvariant_string(title),
                &gvariant_string(body),
                "[]",
                "{'urgency': <byte 1>}",
                NOTIFY_EXPIRE_MS,
            ]);
        }
        _ => {
            // busctl takes each argument verbatim, so no quoting is needed.
            command.args([
                "--user",
                "call",
                DEST,
                PATH,
                DEST,
                "Notify",
                "susssasa{sv}i",
                "agents-tmux",
                "0",
                icon,
                title,
                body,
                "0",
                "1",
                "urgency",
                "y",
                "1",
                NOTIFY_EXPIRE_MS,
            ]);
        }
    }
    command
}

/// Quote `value` as a GVariant text-format string for `gdbus call`.
#[cfg(any(target_os = "linux", test))]
fn gvariant_string(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

#[cfg(target_os = "linux")]
fn find_in_path(program: &str, path: &std::ffi::OsStr) -> Option<std::path::PathBuf> {
    std::env::split_paths(path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

/// `agents-tmux test-notification`: send a sample alert and report which
/// backend delivered it, to check notifications on this desktop.
pub fn cmd_test_notification(_args: &[String]) -> i32 {
    let pane = std::env::var("TMUX_PANE").unwrap_or_default();
    let env = crate::desktop_env::for_pane(&pane);
    for (name, value) in &env {
        println!("{name}={}", value.as_deref().unwrap_or("(unset)"));
    }
    match send_desktop_notification(
        DesktopNotificationKind::TaskCompleted,
        "agents-tmux",
        "Test notification: alerts reach this desktop.",
        &env,
    ) {
        Ok(backend) => {
            println!("sent with {backend}");
            0
        }
        Err(err) => {
            eprintln!("test-notification failed: {err}");
            1
        }
    }
}

fn notification_backend_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        let mut command = Command::new("osascript");
        command
            .args(["-e", "return 0"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        run_notification_command(
            &mut command,
            "osascript",
            DESKTOP_NOTIFICATION_PROBE_TIMEOUT,
        )
        .is_ok()
    }

    #[cfg(target_os = "linux")]
    {
        // A PATH lookup rather than running `notify-send --version`: it costs
        // nothing, does not depend on which flags a libnotify build accepts,
        // and also counts the gdbus and busctl fallbacks.
        let path = std::env::var_os("PATH").unwrap_or_default();
        LINUX_BACKENDS
            .iter()
            .any(|backend| find_in_path(backend, &path).is_some())
    }

    #[cfg(target_os = "windows")]
    {
        false
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

#[cfg(target_os = "macos")]
fn escape_applescript(value: &str) -> String {
    value
        .replace(['\n', '\r'], " ")
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

fn run_notification_command(
    command: &mut Command,
    command_name: &str,
    timeout: Duration,
) -> Result<(), String> {
    let mut child = command
        .spawn()
        .map_err(|err| format!("failed to spawn {command_name}: {err}"))?;
    let start = Instant::now();

    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                return Err(format!("{command_name} exited with status {status}"));
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "{command_name} timed out after {}s",
                        timeout.as_secs()
                    ));
                }
                sleep(Duration::from_millis(25));
            }
            Err(err) => return Err(format!("failed to wait on {command_name}: {err}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn notifications_are_silent_only_for_a_visible_source_terminal() {
        let ancestors = HashSet::from([42, 100]);
        let workspaces = HashSet::from([1, 6]);
        let mut window =
            serde_json::json!({"pid":42,"mapped":true,"hidden":false,"workspace":{"id":1}});
        assert!(window_is_visible(&window, &ancestors, &workspaces));
        window["workspace"]["id"] = 3.into();
        assert!(!window_is_visible(&window, &ancestors, &workspaces));
        window["workspace"]["id"] = 1.into();
        window["pid"] = 777.into();
        assert!(!window_is_visible(&window, &ancestors, &workspaces));
        window["pid"] = 42.into();
        window["hidden"] = true.into();
        assert!(!window_is_visible(&window, &ancestors, &workspaces));
    }

    #[test]
    fn gvariant_strings_escape_quotes_and_backslashes() {
        assert_eq!(gvariant_string("it's"), r"'it\'s'");
        assert_eq!(gvariant_string(r"a\b"), r"'a\\b'");
        assert_eq!(gvariant_string("日本 ✓"), "'日本 ✓'");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn busctl_notify_call_matches_the_freedesktop_signature() {
        let command = linux_notify_command("busctl", "dialog-error", "T", "B");
        let args: Vec<_> = command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "--user",
                "call",
                "org.freedesktop.Notifications",
                "/org/freedesktop/Notifications",
                "org.freedesktop.Notifications",
                "Notify",
                "susssasa{sv}i",
                "agents-tmux",
                "0",
                "dialog-error",
                "T",
                "B",
                "0",
                "1",
                "urgency",
                "y",
                "1",
                "6000"
            ]
        );
    }

    #[test]
    fn notification_text_is_short_single_line_and_unicode_safe() {
        assert_eq!(
            compact_notification_text("  hello\n\tworld\r\n", 20),
            "hello world"
        );
        assert_eq!(compact_notification_text("é日本語abcdef", 5), "é日本語…");
        assert_eq!(
            compact_notification_text(&"x".repeat(10_000), 120)
                .chars()
                .count(),
            120
        );
        assert_eq!(compact_notification_text("hi\0there", 20), "hithere");
    }

    #[test]
    fn notification_kinds_have_distinct_labels() {
        assert_eq!(
            notification_label(DesktopNotificationKind::TaskCompleted),
            "✓ Done"
        );
        assert_eq!(
            notification_label(DesktopNotificationKind::TaskFailed),
            "✕ Failed"
        );
        assert_eq!(
            notification_label(DesktopNotificationKind::PermissionRequired),
            "Needs attention"
        );
    }

    #[test]
    fn settings_parse_bool_and_numbers() {
        let mut opts = HashMap::new();
        opts.insert(tmux::SIDEBAR_NOTIFICATIONS.into(), "on".into());

        let settings = DesktopNotificationSettings::from_tmux_options_with_backend(&opts, true);
        assert!(settings.enabled);
    }

    #[test]
    fn settings_default_when_invalid() {
        let mut opts = HashMap::new();
        opts.insert(tmux::SIDEBAR_NOTIFICATIONS.into(), "maybe".into());

        let settings = DesktopNotificationSettings::from_tmux_options_with_backend(&opts, true);
        assert!(settings.enabled);
    }

    #[test]
    fn settings_disable_when_off() {
        let mut opts = HashMap::new();
        opts.insert(tmux::SIDEBAR_NOTIFICATIONS.into(), "off".into());

        let settings = DesktopNotificationSettings::from_tmux_options_with_backend(&opts, true);
        assert!(!settings.enabled);
    }

    #[test]
    fn settings_disable_when_backend_missing() {
        let opts = HashMap::new();
        let settings = DesktopNotificationSettings::from_tmux_options_with_backend(&opts, false);
        assert!(!settings.enabled);
    }

    #[test]
    fn format_title_variants() {
        assert_eq!(
            format_title(Some("repo"), Some("feat/xyz"), "claude"),
            "repo (feat/xyz) / claude"
        );
        assert_eq!(format_title(Some("repo"), None, "claude"), "repo / claude");
        assert_eq!(
            format_title(Some("repo"), Some(""), "claude"),
            "repo / claude"
        );
        assert_eq!(format_title(None, Some("feat"), "claude"), "claude");
        assert_eq!(format_title(None, None, "claude"), "claude");
    }

    #[test]
    fn stamp_round_trip() {
        let stamp = encode_stamp(123, "foo bar");
        let parsed = parse_stamp(&stamp).unwrap();
        assert_eq!(parsed.timestamp, 123);
        assert_eq!(parsed.fingerprint, "foo bar");
    }

    #[test]
    fn fingerprint_is_normalized() {
        assert_eq!(
            normalize_fingerprint("foo|bar\nbaz\rqux"),
            "foo bar baz qux"
        );
    }

    #[test]
    fn events_default_to_default_set_when_unset() {
        let opts = HashMap::new();
        let settings = DesktopNotificationSettings::from_tmux_options_with_backend(&opts, true);
        for event in DesktopNotificationEvent::DEFAULT {
            assert!(settings.event_enabled(event), "expected {event:?} enabled");
        }
        assert!(
            !settings.event_enabled(DesktopNotificationEvent::TaskCompleted),
            "task_completed should be opt-in"
        );
    }

    #[test]
    fn events_parse_explicit_subset() {
        let mut opts = HashMap::new();
        opts.insert(
            tmux::SIDEBAR_NOTIFICATIONS_EVENTS.into(),
            "stop, permission_denied".into(),
        );
        let settings = DesktopNotificationSettings::from_tmux_options_with_backend(&opts, true);
        assert!(settings.event_enabled(DesktopNotificationEvent::Stop));
        assert!(settings.event_enabled(DesktopNotificationEvent::PermissionDenied));
        assert!(!settings.event_enabled(DesktopNotificationEvent::Notification));
        assert!(!settings.event_enabled(DesktopNotificationEvent::TaskCompleted));
        assert!(!settings.event_enabled(DesktopNotificationEvent::StopFailure));
    }

    #[test]
    fn events_all_keyword_enables_every_event() {
        let mut opts = HashMap::new();
        opts.insert(tmux::SIDEBAR_NOTIFICATIONS_EVENTS.into(), "all".into());
        let settings = DesktopNotificationSettings::from_tmux_options_with_backend(&opts, true);
        for event in DesktopNotificationEvent::ALL {
            assert!(settings.event_enabled(event));
        }
    }

    #[test]
    fn events_empty_value_disables_every_event() {
        let mut opts = HashMap::new();
        opts.insert(tmux::SIDEBAR_NOTIFICATIONS_EVENTS.into(), "".into());
        let settings = DesktopNotificationSettings::from_tmux_options_with_backend(&opts, true);
        for event in DesktopNotificationEvent::ALL {
            assert!(!settings.event_enabled(event));
        }
    }

    #[test]
    fn events_unknown_tokens_are_ignored() {
        let mut opts = HashMap::new();
        opts.insert(
            tmux::SIDEBAR_NOTIFICATIONS_EVENTS.into(),
            "stop,bogus, task_completed".into(),
        );
        let settings = DesktopNotificationSettings::from_tmux_options_with_backend(&opts, true);
        assert!(settings.event_enabled(DesktopNotificationEvent::Stop));
        assert!(settings.event_enabled(DesktopNotificationEvent::TaskCompleted));
        assert!(!settings.event_enabled(DesktopNotificationEvent::Notification));
    }

    #[test]
    fn has_run_scoped_stamp_returns_false_without_stamp() {
        let _guard = tmux::test_mock::install();
        let pane = "%PANE_NO_STAMP";
        assert!(!has_run_scoped_stamp(
            pane,
            DesktopNotificationKind::TaskCompleted,
            Some(1_700_000_000_000),
        ));
    }

    #[test]
    fn has_run_scoped_stamp_matches_current_run() {
        let _guard = tmux::test_mock::install();
        let pane = "%PANE_CURRENT_RUN";
        let run_id = 1_700_000_000_000_u64;
        let stamp = encode_stamp(42, &format!("{run_id}:task-xyz"));
        tmux::test_mock::set(
            pane,
            stamp_option_key(DesktopNotificationKind::TaskCompleted),
            &stamp,
        );
        assert!(has_run_scoped_stamp(
            pane,
            DesktopNotificationKind::TaskCompleted,
            Some(run_id),
        ));
    }

    #[test]
    fn has_run_scoped_stamp_rejects_stale_run() {
        let _guard = tmux::test_mock::install();
        let pane = "%PANE_STALE_RUN";
        let old_run = 1_600_000_000_000_u64;
        let new_run = 1_700_000_000_000_u64;
        let stamp = encode_stamp(42, &format!("{old_run}:task-xyz"));
        tmux::test_mock::set(
            pane,
            stamp_option_key(DesktopNotificationKind::TaskCompleted),
            &stamp,
        );
        assert!(!has_run_scoped_stamp(
            pane,
            DesktopNotificationKind::TaskCompleted,
            Some(new_run),
        ));
    }

    #[test]
    fn has_run_scoped_stamp_requires_run_id() {
        let _guard = tmux::test_mock::install();
        let pane = "%PANE_NO_RUN_ID";
        let stamp = encode_stamp(42, "1700000000000:task-xyz");
        tmux::test_mock::set(
            pane,
            stamp_option_key(DesktopNotificationKind::TaskCompleted),
            &stamp,
        );
        assert!(!has_run_scoped_stamp(
            pane,
            DesktopNotificationKind::TaskCompleted,
            None,
        ));
    }
}
