//! The server process around [`Server`]: command line, socket, signals and terminal stand-ins.
//!
//! `bootstrap.sh` runs this as a systemd user service on a virtual display.

use super::protocol::{Frame, FrameReader, Head};
use super::server::{create_private_dir, Server};
use crate::store::AppState;
use std::future::Future;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tauri::{
    plugin::TauriPlugin, AppHandle, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder, Wry,
};

/// Identifies the source this was compiled from; the app compares it with its own bundle.
const BUILD: &str = match option_env!("CC_SWITCH_REMOTE_BUILD") {
    Some(build) => build,
    None => "dev",
};

/// How long a restart waits for requests that are passing through the local proxy.
const DRAIN: Duration = Duration::from_secs(30);

/// Upstream starts a terminal by one of these names (`linux_terminal_candidates`). Ours come
/// first on `PATH` and hand the command to the app instead of opening an invisible window.
const SHIMS: &[&str] = &[
    "gnome-terminal",
    "konsole",
    "xfce4-terminal",
    "mate-terminal",
    "lxterminal",
    "alacritty",
    "kitty",
    "ghostty",
    "ptyxis",
    "kgx",
    "terminator",
    "wezterm",
    "foot",
    "x-terminal-emulator",
    "xdg-terminal-exec",
];

static SERVING: AtomicBool = AtomicBool::new(false);
static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);

pub type Slot = Arc<OnceLock<Arc<Server<Wry>>>>;

pub fn serving() -> bool {
    SERVING.load(Ordering::Relaxed)
}

fn root() -> PathBuf {
    std::env::var_os("CC_SWITCH_REMOTE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_default()
                .join(".cc-switch-server")
        })
}

fn socket() -> PathBuf {
    root().join("daemon.sock")
}

/// Handle our own command-line options. Returns `true` if there is nothing left to do.
pub fn run_cli() -> bool {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("--remote-build-id") => println!("{BUILD}"),
        Some("--remote-ping") => ping(),
        Some("--remote-stdio") => stdio(),
        Some("--remote-terminal") => terminal(&args.collect::<Vec<_>>()),
        Some("--remote-serve") => {
            if let Err(error) = prepare() {
                fail(&format!("Could not prepare {}: {error}", root().display()));
            }
            SERVING.store(true, Ordering::Relaxed);
            return false;
        }
        _ => return false,
    }
    true
}

pub fn fail(message: &str) -> ! {
    eprintln!("{message}");
    std::process::exit(3)
}

fn dial() -> UnixStream {
    UnixStream::connect(socket())
        .unwrap_or_else(|error| fail(&format!("cc-switch is not running here: {error}")))
}

/// Connects the app's SSH session to the running daemon.
fn stdio() {
    let down = dial();
    let up = down
        .try_clone()
        .unwrap_or_else(|error| fail(&error.to_string()));
    std::thread::spawn(move || {
        relay(std::io::stdin().lock(), up);
        std::process::exit(0);
    });
    // Not `std::io::stdout()`: that holds data back until the next newline.
    let stdout = std::io::stdout().as_fd().try_clone_to_owned();
    let stdout = std::fs::File::from(stdout.unwrap_or_else(|error| fail(&error.to_string())));
    relay(down, stdout);
}

/// Pass data on as it comes, until either side is gone. Not `std::io::copy`: that splices, and the
/// kernel keeps a pipe locked, unreadable, while a splice into it waits for the next data.
pub(super) fn relay(mut from: impl Read, mut to: impl Write) {
    let mut buffer = vec![0; 64 * 1024];
    loop {
        match from.read(&mut buffer) {
            Ok(0) => return,
            Ok(read) if to.write_all(&buffer[..read]).is_ok() => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            _ => return,
        }
    }
}

/// Prints the build of the daemon that is really answering.
fn ping() {
    let stream = dial();
    let hello = tauri::async_runtime::block_on(async move {
        stream.set_nonblocking(true).ok()?;
        let stream = tokio::net::UnixStream::from_std(stream).ok()?;
        let mut reader = FrameReader::new(tokio::io::BufReader::new(stream));
        tokio::time::timeout(Duration::from_secs(5), reader.next())
            .await
            .ok()?
            .ok()?
    });
    match hello {
        Some(Frame {
            head: Head::Hello { build, .. },
            ..
        }) => println!("{build}"),
        _ => fail("cc-switch is running here but does not answer"),
    }
}

/// Run as `<terminal> <its options> sh <script>`: pass on everything from `sh`.
fn terminal(args: &[String]) {
    let start = args.iter().position(|arg| arg == "sh").unwrap_or(0);
    let argv = serde_json::to_string(&args[start..]).expect("strings serialize");
    if let Err(error) = dial().write_all(&Frame::new(Head::Term, argv).encode()) {
        fail(&error.to_string());
    }
}

/// Runs before any thread exists, so changing the environment is safe.
fn prepare() -> std::io::Result<()> {
    let root = root();
    create_private_dir(&root)?;
    let _ = std::fs::remove_dir_all(root.join("transfers"));
    create_private_dir(&root.join("transfers"))?;

    let shims = root.join("shims");
    create_private_dir(&shims)?;
    let script = format!(
        "#!/bin/sh\nCC_SWITCH_REMOTE_ROOT={} exec {} --remote-terminal \"$@\"\n",
        super::client::quote(&root.display().to_string()),
        super::client::quote(&std::env::current_exe()?.display().to_string()),
    );
    for name in SHIMS {
        let shim = shims.join(name);
        std::fs::write(&shim, &script)?;
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o700))?;
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::iter::once(shims).chain(std::env::split_paths(&path));
    std::env::set_var(
        "PATH",
        std::env::join_paths(dirs).map_err(std::io::Error::other)?,
    );

    #[cfg(target_os = "linux")]
    use_separate_bus_for_gtk();

    let mut pipe = [0; 2];
    // SAFETY: `pipe` is a valid array of two descriptors, and the handler only calls `write`,
    // which is async-signal-safe.
    unsafe {
        if libc::pipe(pipe.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        SIGNAL_PIPE.store(pipe[1], Ordering::Relaxed);
        let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
    }
    SIGNAL_READ.store(pipe[0], Ordering::Relaxed);
    Ok(())
}

/// GTK takes the process-wide GLib connection, so opening that one first decides which bus GTK
/// gets (see `serve` in `bootstrap.sh`). Everything else, such as the single-instance lock and
/// the keyring, still uses the real session bus.
#[cfg(target_os = "linux")]
fn use_separate_bus_for_gtk() {
    use gtk::gio::{bus_get_sync, BusType, Cancellable};
    const SESSION_BUS: &str = "DBUS_SESSION_BUS_ADDRESS";
    let Some(bus) = std::env::var_os("CC_SWITCH_REMOTE_GTK_BUS") else {
        return;
    };
    let real = std::env::var_os(SESSION_BUS);
    std::env::set_var(SESSION_BUS, bus);
    match bus_get_sync(BusType::Session, Cancellable::NONE) {
        // GLib shares the connection only while somebody holds it.
        Ok(connection) => std::mem::forget(connection),
        Err(error) => eprintln!("Could not open the separate bus for GTK: {error}"),
    }
    match real {
        Some(real) => std::env::set_var(SESSION_BUS, real),
        None => std::env::remove_var(SESSION_BUS),
    }
}

static SIGNAL_READ: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(_: libc::c_int) {
    // SAFETY: writes one byte from a static to a descriptor that stays open.
    unsafe {
        libc::write(SIGNAL_PIPE.load(Ordering::Relaxed), b"x".as_ptr().cast(), 1);
    }
}

pub fn plugin(slot: Slot) -> TauriPlugin<Wry> {
    tauri::plugin::Builder::new("remote-bridge")
        .on_event(move |app, event| {
            if let RunEvent::Ready = event {
                // Tauri holds its plugin lock during this callback, and creating a window needs
                // that lock: continue from a fresh main-thread task.
                let (app, slot) = (app.clone(), slot.clone());
                tauri::async_runtime::spawn(async move {
                    let handle = app.clone();
                    if let Err(error) = app.run_on_main_thread(move || start(&handle, &slot)) {
                        fail(&format!("Could not start the remote service: {error}"));
                    }
                });
            }
        })
        .build()
}

fn start(app: &AppHandle, slot: &Slot) {
    // Upstream shows these to the user in its window. Here the installer must notice instead, so
    // that it goes back to the previous version.
    if let Some(problem) = crate::init_status::get_init_error() {
        fail(&format!(
            "cc-switch could not open its data: {}",
            problem.error
        ));
    }
    let blank = WebviewUrl::External("about:blank".parse().expect("constant URL"));
    let window = WebviewWindowBuilder::new(app, "remote-bridge", blank)
        .visible(false)
        .build();
    let window = window
        .unwrap_or_else(|error| fail(&format!("Could not create the hidden window: {error}")));

    let server = Server::new(
        app.clone(),
        window.as_ref().clone(),
        BUILD,
        root().join("transfers"),
    );
    let _ = slot.set(server.clone());
    tauri::async_runtime::spawn(async move {
        if let Err(error) = listen(server, &socket()).await {
            fail(&format!(
                "Could not listen on {}: {error}",
                socket().display()
            ));
        }
    });

    exit_on_signal(app.clone());
}

async fn listen(server: Arc<Server<Wry>>, path: &Path) -> std::io::Result<()> {
    let _ = std::fs::remove_file(path);
    let listener = tokio::net::UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    log::info!(
        "[RemoteBridge] build {BUILD} is listening on {}",
        path.display()
    );
    loop {
        let (stream, _) = next_connection(|| listener.accept()).await;
        tauri::async_runtime::spawn(server.clone().connection(stream));
    }
}

/// Like the proxy's own loop, survive a failed `accept`: running out of file descriptors passes,
/// and giving up would cut off every request in the proxy.
pub(super) async fn next_connection<T, F>(mut accept: impl FnMut() -> F) -> T
where
    F: Future<Output = std::io::Result<T>>,
{
    loop {
        match accept().await {
            Ok(connection) => return connection,
            Err(error) => {
                log::error!("[RemoteBridge] could not accept a connection: {error}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

/// Leave the way the app's own Quit does: upstream then points the command-line tools away from
/// the proxy that is about to stop.
fn exit_on_signal(app: AppHandle) {
    std::thread::spawn(move || {
        let mut byte = 0u8;
        // SAFETY: reads one byte into a valid buffer from a descriptor that stays open.
        while unsafe {
            libc::read(
                SIGNAL_READ.load(Ordering::Relaxed),
                std::ptr::from_mut(&mut byte).cast(),
                1,
            )
        } != 1
        {
            if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                return;
            }
        }
        tauri::async_runtime::block_on(async {
            let Some(state) = app.try_state::<AppState>() else {
                return;
            };
            let deadline = Instant::now() + DRAIN;
            while Instant::now() < deadline {
                match state.proxy_service.get_status().await {
                    Ok(status) if status.active_connections > 0 => {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                    _ => break,
                }
            }
        });
        app.exit(0);
    });
}
