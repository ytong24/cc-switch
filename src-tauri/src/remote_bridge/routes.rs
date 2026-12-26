//! Which commands are not simply forwarded to the server. This table is the whole policy: a
//! command that is not listed runs on the server.

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// Run on the server (the default, so new upstream commands work without changes).
    Forward,
    /// Run in this app: it concerns this machine's window, browser, clipboard or files.
    Local,
    /// The named argument is a file here; copy it up before running on the server.
    UploadFile(&'static str),
    /// The named argument is a file to write here; copy it down after running on the server.
    DownloadFile(&'static str),
    /// Ask the user for a folder on the server.
    PickDirectory,
    /// Open a terminal here, logged in to the server.
    ResumeSession,
    /// Pending navigation may come from this machine's tray or from the server.
    TrayNavigation,
    /// Makes no sense from another machine.
    Unsupported,
}

pub fn route(cmd: &str, args: &Value) -> Route {
    match cmd {
        "import_config_from_file" | "install_skills_from_zip" => Route::UploadFile("filePath"),
        "export_config_to_file" => Route::DownloadFile("filePath"),
        "pick_directory" => Route::PickDirectory,
        "launch_session_terminal" => Route::ResumeSession,
        "take_tray_navigation" => Route::TrayNavigation,

        // Switching a provider or project from the tray panel changes the server's config; the
        // other entries (open a page, quit, lightweight mode) are about this app.
        "tray_panel_action" => match args.get("id").and_then(Value::as_str) {
            Some(id) if id.starts_with("prov:") || id.starts_with("profile_") => Route::Forward,
            _ => Route::Local,
        },

        // Browser, clipboard, window, tray, links clicked on this machine
        "open_external"
        | "copy_text_to_clipboard"
        | "set_window_theme"
        | "set_auto_launch"
        | "peek_pending_deeplink"
        | "ack_pending_deeplink"
        | "update_tray_menu"
        | "tray_panel_placement"
        | "tray_panel_layout"
        | "tray_panel_hide"
        // File dialogs; the chosen path is then copied up or down
        | "save_file_dialog"
        | "open_file_dialog"
        | "open_zip_file_dialog"
        | "export_session_markdown"
        // This app's own version
        | "is_portable_mode"
        | "get_auto_update_status"
        | "check_app_update_available"
        | "check_for_updates"
        | "open_portable_update_download"
        | "install_update_and_restart"
        | "download_app_update" => Route::Local,

        // Would open a window on the server's invisible display
        "open_app_config_folder"
        | "reveal_app_log_file"
        | "open_prompt_folder"
        | "open_cc_switch_skills_dir"
        | "open_skill_dir"
        | "open_workspace_directory"
        | "reveal_session_path"
        | "reveal_backup_location"
        | "open_hermes_web_ui"
        | "restart_desktop_app"
        | "agy_account_open_desktop"
        | "workbuddy_account_open_app"
        // The service manager owns the server's process
        | "restart_app" => Route::Unsupported,

        _ => Route::Forward,
    }
}

/// Backend events the server passes on to the app.
pub const FORWARDED_EVENTS: &[&str] = &[
    "provider-switched",
    "proxy-flags-changed",
    "proxy-loopback-hijacked",
    "proxy-official-warning",
    "profile-applied",
    "official-account-cards-updated",
    "universal-provider-synced",
    "usage-cache-updated",
    "usage-log-recorded",
    "session-index-status",
    "tool-lifecycle-progress",
    "codex-unify-migration-finished",
    "webdav-sync-status-updated",
    "s3-sync-status-updated",
    "tray-navigate",
];

/// Events that are about this machine's window, tray panel or app updates.
#[cfg(test)]
pub const LOCAL_EVENTS: &[&str] = &[
    "app-update-ready",
    "update-download-progress",
    "main-window-visibility-changed",
    "deeplink-pending",
    "tray-panel-show",
    "tray-panel-hide",
    "tray-panel-glass",
    "tray-panel-changed",
];

/// Commands whose name sounds machine-specific but that belong on the server. The guard test
/// makes every such name land either here or in [`route`].
#[cfg(test)]
pub const REVIEWED_FORWARD: &[&str] = &[
    // About programs and files on the server
    "is_desktop_app_installed",
    "get_desktop_app_status",
    "restart_codex_app_server_daemon",
    "import_prompt_from_file",
    // The link was opened here (`peek_pending_deeplink`), but imports into the server's config
    "merge_deeplink_config",
    "fetch_deeplink_icon",
    "import_from_deeplink_unified",
    // The tray panel shows the server's providers
    "tray_panel_state",
    "tray_app_page_seen",
    // The server prepares the launch; its terminal is redirected here (see `daemon::SHIMS`)
    "open_provider_terminal",
    "launch_hermes_dashboard",
    "agy_account_open_login_terminal",
    "codebuddy_account_open_login_terminal",
];
