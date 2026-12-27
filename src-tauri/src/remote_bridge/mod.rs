//! Remote mode (fork-only): the UI runs here, everything else runs on another machine.
//!
//! Every UI action goes through one Tauri invoke handler. In the app we wrap that handler and
//! forward calls over SSH; the daemon on the server replays them through Tauri's own dispatcher.
//! Upstream commands therefore need no changes. See `docs/remote-bridge.md`.
//!
//! Upstream files touch this module in six lines of `lib.rs` and one of `src/main.tsx`.

#![cfg_attr(not(unix), allow(dead_code))]

#[cfg(unix)]
mod client;
#[cfg(unix)]
mod daemon;
mod protocol;
#[cfg(unix)]
mod provision;
mod routes;
#[cfg(unix)]
mod server;
#[cfg(all(test, unix))]
mod tests;

use tauri::ipc::Invoke;
use tauri::{Builder, Context, Wry};

/// The daemon has no main window: without it upstream's setup shows nothing and loads no page.
pub fn context(mut context: Context<Wry>) -> Context<Wry> {
    #[cfg(unix)]
    if daemon::serving() {
        context.config_mut().app.windows.clear();
    }
    let _ = &mut context;
    context
}

/// Upstream asks the user what to do when it cannot open its data. On the server nobody sees the
/// question. Exiting instead lets systemd try again, and the installer go back to the previous
/// version.
pub fn exit_if_serving(error: &str) {
    #[cfg(unix)]
    if daemon::serving() {
        daemon::fail(&format!("cc-switch could not open its data: {error}"));
    }
    let _ = error;
}

pub trait BuilderExt {
    /// Takes the place of `invoke_handler`, so that `lib.rs` differs from upstream in one word.
    fn remote_bridge_handler<F>(self, handler: F) -> Self
    where
        F: Fn(Invoke<Wry>) -> bool + Send + Sync + 'static;
}

impl BuilderExt for Builder<Wry> {
    fn remote_bridge_handler<F>(self, handler: F) -> Self
    where
        F: Fn(Invoke<Wry>) -> bool + Send + Sync + 'static,
    {
        #[cfg(unix)]
        return unix::install(self, handler);
        #[cfg(not(unix))]
        self.invoke_handler(handler)
    }
}

#[cfg(unix)]
mod unix {
    use super::{client, daemon, provision};
    use serde_json::json;
    use std::sync::Arc;
    use tauri::ipc::Invoke;
    use tauri::{Builder, Manager, Wry};

    pub fn install<F>(builder: Builder<Wry>, handler: F) -> Builder<Wry>
    where
        F: Fn(Invoke<Wry>) -> bool + Send + Sync + 'static,
    {
        // Upstream has not started the window system yet, so this is early enough for our own
        // command-line options, and `run()` needs no change of its own.
        if daemon::run_cli() {
            std::process::exit(0);
        }
        if daemon::serving() {
            let slot = daemon::Slot::default();
            let server = slot.clone();
            return builder
                .channel_interceptor(move |_, id, _, body| {
                    server
                        .get()
                        .is_some_and(|server| server.channel_message(id.0, body))
                })
                .invoke_handler(handler)
                .plugin(daemon::plugin(slot));
        }

        let ssh = Arc::new(provision::Ssh::default());
        let settings = crate::config::get_default_app_config_dir().join("remote-bridge.json");
        let client = Arc::new(client::Client::load(settings, ssh.clone(), hooks()));
        let starting = client.clone();
        builder
            .invoke_handler(move |invoke| client.intercept(invoke, &handler))
            .plugin(
                tauri::plugin::Builder::<Wry>::new("remote-bridge")
                    .setup(move |app, _| {
                        if let Ok(resources) = app.path().resource_dir() {
                            ssh.use_bundle(resources.join("remote-bridge"));
                        }
                        starting.start(app.clone());
                        Ok(())
                    })
                    .build(),
            )
    }

    fn hooks() -> client::Hooks<Wry> {
        client::Hooks {
            open_terminal: Box::new(|target, command| {
                crate::session_manager::terminal::launch_terminal(target, command, None, None)
            }),
            event: Box::new(|app, name| match name {
                // The server asks for a page, e.g. because a provider clicked in the tray panel
                // needs routing first. The page fetches the details itself.
                "tray-navigate" => crate::tray::show_main_window(app),
                "provider-switched"
                | "profile-applied"
                | "proxy-flags-changed"
                | "usage-cache-updated"
                | "official-account-cards-updated" => {
                    crate::tray_panel::notify_changed(app);
                }
                _ => {}
            }),
            navigation: Box::new(|| crate::tray::take_tray_navigation().map(|to| json!(to))),
        }
    }
}
