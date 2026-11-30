//! Sidebar width resolution and enforcement.
//!
//! tmux rescales split panes proportionally when a window grows. A sidebar
//! created while a window was still 80 columns wide (a detached session, or
//! a window restored before the client attached) therefore balloons to a
//! large fraction of the screen once the real terminal size arrives. The
//! sidebar process re-applies its configured width whenever the window width
//! changes.

use super::{SIDEBAR_WIDTH, display_message, run_tmux};

pub const DEFAULT_WIDTH: &str = "32";
const MIN_COLUMNS: u32 = 10;

/// Resolve `@sidebar_width` (columns such as `32`, or a percentage such as
/// `15%`) into a column count for a window `window_width` columns wide.
pub fn resolve_columns(setting: &str, window_width: u32) -> u32 {
    let setting = setting.trim();
    let setting = if setting.is_empty() {
        DEFAULT_WIDTH
    } else {
        setting
    };
    if let Some(percent) = setting.strip_suffix('%') {
        let percent: u32 = percent.trim().parse().unwrap_or(15);
        if window_width > 0 && percent > 0 {
            return (window_width * percent / 100).max(MIN_COLUMNS);
        }
        return DEFAULT_WIDTH.parse().unwrap_or(32);
    }
    setting
        .parse::<u32>()
        .ok()
        .filter(|columns| *columns > 0)
        .unwrap_or_else(|| DEFAULT_WIDTH.parse().unwrap_or(32))
}

/// Pane option on the sidebar recording the window width it was last fitted
/// to. Shared by the `window-resized` hook and the sidebar process so either
/// can act first without fighting the other.
const FITTED_WINDOW_WIDTH: &str = "@sidebar_fitted_window_width";

/// Decide the width to apply, if any. `None` leaves the pane alone: the
/// window width is unchanged since the last fit (so a width the user dragged
/// to by hand is respected), the window is zoomed, the window is too narrow
/// to hold the sidebar plus a usable content pane, or the pane already fits.
pub fn width_to_apply(
    window: u32,
    current: u32,
    zoomed: bool,
    setting: &str,
    fitted_window: Option<u32>,
) -> Option<u32> {
    if fitted_window == Some(window) || zoomed {
        return None;
    }
    let wanted = resolve_columns(setting, window);
    if wanted + 20 > window || current.abs_diff(wanted) <= 1 {
        return None;
    }
    Some(wanted)
}

/// Fit sidebar `pane` to the configured width if its window changed width
/// since the last fit. Cheap enough to call from a tmux hook and once per
/// sidebar refresh.
pub fn fit(pane: &str) {
    let info = display_message(
        pane,
        &format!(
            "#{{window_width}} #{{pane_width}} #{{window_zoomed_flag}} #{{{FITTED_WINDOW_WIDTH}}} #{{{SIDEBAR_WIDTH}}}"
        ),
    );
    let mut parts = info.splitn(5, ' ');
    let (Some(window), Some(current), Some(zoomed), Some(fitted)) = (
        parts.next().and_then(|v| v.parse::<u32>().ok()),
        parts.next().and_then(|v| v.parse::<u32>().ok()),
        parts.next(),
        parts.next(),
    ) else {
        return;
    };
    let setting = parts.next().unwrap_or("");
    let fitted = fitted.parse::<u32>().ok();
    if fitted == Some(window) {
        return;
    }
    if let Some(wanted) = width_to_apply(window, current, zoomed == "1", setting, fitted) {
        let _ = run_tmux(&["resize-pane", "-t", pane, "-x", &wanted.to_string()]);
    }
    if zoomed != "1" {
        let _ = run_tmux(&[
            "set-option",
            "-p",
            "-t",
            pane,
            FITTED_WINDOW_WIDTH,
            &window.to_string(),
        ]);
    }
}

/// Fit the sidebar in `window_id`, if the window has one. Entry point for
/// the `window-resized` hook, which fires the moment tmux resizes a window
/// (a client attaching at a new size, a terminal resize, a session switch).
pub fn fit_window(window_id: &str) {
    let Some(panes) = run_tmux(&[
        "list-panes",
        "-t",
        window_id,
        "-F",
        "#{pane_id}|#{@pane_role}",
    ]) else {
        return;
    };
    for line in panes.lines() {
        if let Some((pane, "sidebar")) = line.split_once('|') {
            fit(pane);
        }
    }
}

/// `agents-tmux fit-width <window_id>`.
pub fn cmd_fit_width(args: &[String]) -> i32 {
    match args.first() {
        Some(window_id) => {
            fit_window(window_id);
            0
        }
        None => {
            eprintln!("usage: agents-tmux fit-width <window_id>");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_are_used_as_is() {
        assert_eq!(resolve_columns("40", 230), 40);
        assert_eq!(resolve_columns(" 28 ", 80), 28);
    }

    #[test]
    fn percentages_scale_with_the_window_and_keep_a_minimum() {
        assert_eq!(resolve_columns("15%", 200), 30);
        assert_eq!(resolve_columns("50%", 200), 100);
        assert_eq!(resolve_columns("1%", 200), MIN_COLUMNS);
    }

    #[test]
    fn grown_window_restores_configured_width() {
        // Created at 32 columns in an 80-wide detached window, tmux scaled
        // the sidebar to 92 when the client attached at 230.
        assert_eq!(width_to_apply(230, 92, false, "32", Some(80)), Some(32));
        assert_eq!(width_to_apply(230, 92, false, "32", None), Some(32));
    }

    #[test]
    fn unchanged_window_keeps_a_hand_dragged_width() {
        assert_eq!(width_to_apply(230, 50, false, "32", Some(230)), None);
    }

    #[test]
    fn zoomed_narrow_or_already_fitted_windows_are_left_alone() {
        assert_eq!(width_to_apply(230, 230, true, "32", Some(80)), None);
        assert_eq!(width_to_apply(40, 30, false, "32", Some(80)), None);
        assert_eq!(width_to_apply(230, 33, false, "32", Some(80)), None);
    }

    #[test]
    fn unset_or_invalid_falls_back_to_the_default() {
        assert_eq!(resolve_columns("", 230), 32);
        assert_eq!(resolve_columns("wide", 230), 32);
        assert_eq!(resolve_columns("0", 230), 32);
        assert_eq!(resolve_columns("15%", 0), 32);
    }
}
