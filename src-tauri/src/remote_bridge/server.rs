//! The server half: replays commands from connected apps through Tauri's own dispatcher.
//! Process concerns (socket, signals, service) are in `daemon.rs`.

use super::protocol::{Frame, FrameReader, Head};
use super::routes::{route, Route, FORWARDED_EVENTS};
use crate::sync_utils::MutexExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::ipc::{CallbackFn, InvokeBody, InvokeResponse, InvokeResponseBody};
use tauri::webview::InvokeRequest;
use tauri::{AppHandle, Listener, Runtime, Webview};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

const CHANNEL_PREFIX: &str = "__CHANNEL__:";

type Outbox = UnboundedSender<Frame>;

pub struct Server<R: Runtime> {
    app: AppHandle<R>,
    /// Commands need a webview to be dispatched through; this one is hidden and blank.
    webview: Webview<R>,
    build: String,
    /// Files on their way up or down. Exports contain API keys, so this folder is private and
    /// files leave it as soon as they have been used.
    transfers: PathBuf,
    peers: Mutex<HashMap<u64, Outbox>>,
    next_peer: AtomicU64,
    last_active: AtomicU64,
    /// Our channel id → the app that passed it and the id it knows it by.
    channels: Mutex<HashMap<u32, (u64, u32)>>,
    next_channel: AtomicU32,
}

impl<R: Runtime> Server<R> {
    pub fn new(
        app: AppHandle<R>,
        webview: Webview<R>,
        build: &str,
        transfers: PathBuf,
    ) -> Arc<Self> {
        let server = Arc::new(Self {
            app,
            webview,
            build: build.to_string(),
            transfers,
            peers: Mutex::default(),
            next_peer: AtomicU64::new(1),
            last_active: AtomicU64::new(0),
            channels: Mutex::default(),
            next_channel: AtomicU32::new(1),
        });
        for name in FORWARDED_EVENTS.iter().copied() {
            let weak = Arc::downgrade(&server);
            server.app.listen_any(name, move |event| {
                let Some(server) = weak.upgrade() else { return };
                let frame = Frame::new(
                    Head::Event {
                        name: name.to_string(),
                    },
                    event.payload(),
                );
                for outbox in server.peers.lock_recover().values() {
                    let _ = outbox.send(frame.clone());
                }
            });
        }
        server
    }

    /// Serve one app until it disconnects.
    pub async fn connection<S>(self: Arc<Self>, stream: S)
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (reader, mut writer) = tokio::io::split(stream);
        let (outbox, mut inbox) = unbounded_channel::<Frame>();
        let peer = self.next_peer.fetch_add(1, Ordering::Relaxed);
        let home = dirs::home_dir().unwrap_or_default().display().to_string();
        let version = env!("CARGO_PKG_VERSION").to_string();
        let _ = outbox.send(Frame::new(
            Head::Hello {
                build: self.build.clone(),
                version,
                home,
            },
            "",
        ));
        self.peers.lock_recover().insert(peer, outbox.clone());

        let writing = tauri::async_runtime::spawn(async move {
            while let Some(frame) = inbox.recv().await {
                if writer.write_all(&frame.encode()).await.is_err() || writer.flush().await.is_err()
                {
                    break;
                }
            }
        });
        let mut reader = FrameReader::new(BufReader::new(reader));
        loop {
            match reader.next().await {
                Ok(Some(frame)) => self.handle(peer, &outbox, frame).await,
                Ok(None) => break,
                Err(error) => {
                    log::warn!("[RemoteBridge] dropping a connection: {error}");
                    break;
                }
            }
        }
        self.peers.lock_recover().remove(&peer);
        self.channels
            .lock_recover()
            .retain(|_, (owner, _)| *owner != peer);
        writing.abort();
    }

    async fn handle(self: &Arc<Self>, peer: u64, outbox: &Outbox, frame: Frame) {
        match frame.head {
            Head::Req { id, cmd } => {
                self.last_active.store(peer, Ordering::Relaxed);
                self.run(peer, outbox, id, cmd, &frame.body);
            }
            Head::Put { id, name } => {
                let result = self.temp_path(&name).and_then(|path| {
                    write_private(&path, &frame.body)
                        .map(|()| path.display().to_string())
                        .map_err(|e| format!("Could not store the uploaded file: {e}"))
                });
                reply_json(outbox, id, result.map(Value::from));
            }
            Head::Get { id, path } => {
                let result = self.in_transfers(&path).and_then(|path| {
                    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                    discard(&path);
                    Ok(bytes)
                });
                match result {
                    Ok(bytes) => {
                        let _ = outbox.send(Frame::new(
                            Head::Res {
                                id,
                                ok: true,
                                raw: true,
                            },
                            bytes,
                        ));
                    }
                    Err(error) => reply_json(outbox, id, Err(error)),
                }
            }
            Head::Term => self.open_terminal(frame.body),
            other => log::warn!("[RemoteBridge] unexpected frame: {other:?}"),
        }
    }

    fn run(self: &Arc<Self>, peer: u64, outbox: &Outbox, id: u64, cmd: String, body: &[u8]) {
        let mut args = match serde_json::from_slice::<Value>(body) {
            Ok(args) => args,
            Err(error) => {
                return reply_json(outbox, id, Err(format!("Malformed arguments: {error}")))
            }
        };
        if let Some(builtin) = cmd.strip_prefix("remote_bridge_") {
            return reply_json(outbox, id, self.builtin(builtin, &args));
        }
        // The app applies this table too. Checking again keeps an out-of-date app from opening a
        // dialog on the invisible display, which would never return.
        let runs_here = matches!(
            route(&cmd, &args),
            Route::Forward | Route::UploadFile(_) | Route::DownloadFile(_) | Route::TrayNavigation
        );
        if !runs_here || cmd.starts_with("plugin:") {
            return reply_json(
                outbox,
                id,
                Err(format!("{cmd} is not available on the server")),
            );
        }
        self.adopt_channels(peer, &mut args);

        let request = InvokeRequest {
            cmd,
            callback: CallbackFn(0),
            error: CallbackFn(1),
            url: "tauri://localhost".parse().expect("constant URL"),
            body: InvokeBody::Json(args),
            headers: Default::default(),
            invoke_key: self.app.invoke_key().to_string(),
        };
        let reply = outbox.clone();
        let webview = self.webview.clone();
        // Synchronous commands expect the main thread, as in the normal app.
        let dispatched = self.app.run_on_main_thread(move || {
            webview.on_message(
                request,
                Box::new(move |_, _, response, _, _| {
                    let (ok, raw, body) = match response {
                        InvokeResponse::Ok(InvokeResponseBody::Json(json)) => {
                            (true, false, json.into())
                        }
                        InvokeResponse::Ok(InvokeResponseBody::Raw(bytes)) => (true, true, bytes),
                        InvokeResponse::Err(error) => (false, false, error.0.to_string().into()),
                    };
                    let _ = reply.send(Frame::new(Head::Res { id, ok, raw }, body));
                }),
            );
        });
        if let Err(error) = dispatched {
            reply_json(
                outbox,
                id,
                Err(format!("The server is shutting down: {error}")),
            );
        }
    }

    /// Something here wants a terminal window: open it in the app used last.
    pub fn open_terminal(&self, argv: Vec<u8>) {
        let active = self.last_active.load(Ordering::Relaxed);
        match self.peers.lock_recover().get(&active) {
            Some(app) => {
                let _ = app.send(Frame::new(Head::Term, argv));
            }
            None => log::warn!("[RemoteBridge] no app is connected to open a terminal"),
        }
    }

    fn builtin(&self, name: &str, args: &Value) -> Result<Value, String> {
        let arg = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default();
        match name {
            "check_dir" => check_dir(arg("path")).map(Value::from),
            "temp_path" => Ok(json!(self.temp_path(arg("name"))?.display().to_string())),
            "forget" => {
                discard(&self.in_transfers(arg("path"))?);
                Ok(Value::Null)
            }
            other => Err(format!("Unknown request: {other}")),
        }
    }

    /// Give channels ids of our own: two apps may pick the same one.
    fn adopt_channels(&self, peer: u64, args: &mut Value) {
        match args {
            Value::String(text) => {
                let Some(theirs) = text
                    .strip_prefix(CHANNEL_PREFIX)
                    .and_then(|id| id.parse().ok())
                else {
                    return;
                };
                let ours = self.next_channel.fetch_add(1, Ordering::Relaxed);
                self.channels.lock_recover().insert(ours, (peer, theirs));
                *text = format!("{CHANNEL_PREFIX}{ours}");
            }
            Value::Array(items) => items
                .iter_mut()
                .for_each(|item| self.adopt_channels(peer, item)),
            Value::Object(map) => map
                .values_mut()
                .for_each(|item| self.adopt_channels(peer, item)),
            _ => {}
        }
    }

    /// Called for every channel message; `true` means it was sent to the app that is listening.
    pub fn channel_message(&self, id: u32, body: &InvokeResponseBody) -> bool {
        let Some((peer, theirs)) = self.channels.lock_recover().get(&id).copied() else {
            return false;
        };
        let (raw, body) = match body {
            InvokeResponseBody::Json(json) => (false, json.clone().into_bytes()),
            InvokeResponseBody::Raw(bytes) => (true, bytes.clone()),
        };
        if let Some(outbox) = self.peers.lock_recover().get(&peer) {
            let _ = outbox.send(Frame::new(Head::Chan { id: theirs, raw }, body));
        }
        true
    }

    fn temp_path(&self, name: &str) -> Result<PathBuf, String> {
        let name = Path::new(name).file_name().ok_or("The file has no name")?;
        let dir = self.transfers.join(uuid::Uuid::new_v4().to_string());
        create_private_dir(&dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
        Ok(dir.join(name))
    }

    fn in_transfers(&self, path: &str) -> Result<PathBuf, String> {
        let real = |path: &Path| {
            path.canonicalize()
                .map_err(|e| format!("{}: {e}", path.display()))
        };
        let path = real(Path::new(path))?;
        if path.starts_with(real(&self.transfers)?) {
            Ok(path)
        } else {
            Err(format!("{} is not a transferred file", path.display()))
        }
    }
}

/// Remove a transferred file and the folder made for it.
fn discard(path: &Path) {
    let _ = std::fs::remove_file(path);
    let _ = path.parent().map(std::fs::remove_dir);
}

fn reply_json(outbox: &Outbox, id: u64, result: Result<Value, String>) {
    let (ok, body) = match result {
        Ok(value) => (true, value),
        Err(error) => (false, Value::from(error)),
    };
    let _ = outbox.send(Frame::new(
        Head::Res { id, ok, raw: false },
        body.to_string(),
    ));
}

fn check_dir(input: &str) -> Result<String, String> {
    let input = input.trim();
    let path = match input.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => dirs::home_dir()
            .ok_or("The server has no home folder")?
            .join(rest.trim_start_matches('/')),
        _ => PathBuf::from(input),
    };
    if !path.is_absolute() {
        return Err("Enter a full path, starting with / or ~".to_string());
    }
    match path.canonicalize() {
        Ok(path) if path.is_dir() => Ok(path.display().to_string()),
        Ok(path) => Err(format!("{} is not a folder", path.display())),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

pub(super) fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(bytes)
}
