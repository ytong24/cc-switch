//! The app half: sends commands to the server and brings replies, events and terminals back.
//!
//! One rule matters more than the rest: while remote mode is on, a command meant for the server
//! never runs on this machine, and a command that may already have run is never sent again.

use super::protocol::{Frame, FrameReader, Head};
use super::routes::{route, Route};
use crate::sync_utils::MutexExt;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tauri::async_runtime::{spawn, spawn_blocking, JoinHandle};
use tauri::ipc::{
    Channel, Invoke, InvokeBody, InvokeError, InvokeResponseBody, JavaScriptChannelId,
};
use tauri::{AppHandle, Emitter, Runtime, Webview};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::time::{sleep, timeout, timeout_at, Instant};

pub const STATUS_EVENT: &str = "remote-bridge-status";
const HELLO_TIMEOUT: Duration = Duration::from_secs(20);
/// A connection that ends sooner than this counts as a failed attempt.
const STABLE: Duration = Duration::from_secs(5);
const MAX_RETRY: Duration = Duration::from_secs(30);
/// Streams can outlive the command that started them, and their end is not announced.
const CHANNEL_LIFETIME: Duration = Duration::from_secs(600);

// ─── Connecting ──────────────────────────────────────────────────────────────

pub struct Stream {
    pub reader: Box<dyn AsyncRead + Send + Unpin>,
    pub writer: Box<dyn AsyncWrite + Send + Unpin>,
    /// Exit status and error output, once the connection has ended. Dropping it closes the
    /// connection.
    pub ended: BoxFuture<'static, (Option<i32>, String)>,
}

#[derive(Debug, Clone)]
pub enum Failure {
    /// Likely to pass (network, sleeping server): keep trying.
    Unreachable(String),
    /// Another app has put its version in the place of ours. If each app took it back unasked,
    /// they would do so forever.
    Replaced,
    /// Needs the user: trying again unasked would not help.
    Stopped {
        message: String,
        log: Option<String>,
        can_use_current: bool,
    },
}

#[derive(Debug, Clone)]
pub enum Progress {
    Step {
        text: String,
        fraction: Option<f32>,
        can_use_current: bool,
    },
    NeedsPackages {
        command: String,
    },
}

/// How to reach a server; SSH in the app, an in-memory pipe in tests.
pub trait Connector: Send + Sync + 'static {
    /// The server build that belongs to this app, or `None` to accept any.
    fn expected_build(&self) -> Option<String>;
    fn open(&self, host: &str) -> BoxFuture<'static, Result<Stream, Failure>>;
    /// Install, update or start the server. `replace`: even if another app has replaced our version.
    fn provision(
        &self,
        host: &str,
        replace: bool,
        report: Arc<dyn Fn(Progress) + Send + Sync>,
    ) -> BoxFuture<'static, Result<(), Failure>>;
}

/// Exit status of `ssh` itself, as opposed to the command it ran.
const SSH_FAILED: i32 = 255;

// ─── What the page sees ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    /// Remote mode is off.
    Local,
    Connecting,
    Installing,
    NeedsPackages,
    /// The server has another app's version, and the user decides which one to use.
    Replaced,
    Connected,
    /// Was connected and will be again; the page stays usable.
    Reconnecting,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub phase: Phase,
    pub host: String,
    pub message: Option<String>,
    pub log: Option<String>,
    pub progress: Option<f32>,
    /// An older server is running and could be used as it is.
    pub can_use_current: bool,
    /// Set while a command waits for a folder on the server; the value is where to start.
    pub asking_for_folder: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Saved {
    host: String,
    auto_connect: bool,
}

type OpenTerminal = dyn Fn(&str, &str) -> Result<(), String> + Send + Sync;
type OnEvent<R> = dyn Fn(&AppHandle<R>, &str) + Send + Sync;

/// What the client needs from the rest of the app.
pub struct Hooks<R: Runtime> {
    /// Open a terminal on this machine: (terminal chosen in settings, command line).
    pub open_terminal: Box<OpenTerminal>,
    /// A backend event arrived from the server.
    pub event: Box<OnEvent<R>>,
    /// Navigation requested by this machine's tray.
    pub navigation: Box<dyn Fn() -> Option<Value> + Send + Sync>,
}

// ─── One connection ──────────────────────────────────────────────────────────

struct Reply {
    ok: bool,
    raw: bool,
    body: Vec<u8>,
}

enum Lost {
    /// Never left this machine, so it is safe to send again.
    NotSent,
    /// The server may have run it.
    Unknown,
}

struct Link {
    outbox: mpsc::UnboundedSender<Frame>,
    /// `None` once the connection has ended.
    pending: Mutex<Option<HashMap<u64, oneshot::Sender<Reply>>>>,
    channels: Mutex<HashMap<u32, Channel<InvokeResponseBody>>>,
    next_id: AtomicU64,
}

impl Link {
    async fn send(
        &self,
        head: impl FnOnce(u64) -> Head,
        body: impl Into<Vec<u8>>,
    ) -> Result<Reply, Lost> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock_recover()
            .as_mut()
            .ok_or(Lost::NotSent)?
            .insert(id, tx);
        if self.outbox.send(Frame::new(head(id), body)).is_err() {
            return Err(Lost::NotSent);
        }
        rx.await.map_err(|_| Lost::Unknown)
    }

    fn close(&self) {
        self.pending.lock_recover().take();
        self.channels.lock_recover().clear();
    }
}

// ─── Client ──────────────────────────────────────────────────────────────────

pub struct Client<R: Runtime> {
    app: OnceLock<AppHandle<R>>,
    connector: Arc<dyn Connector>,
    hooks: Hooks<R>,
    settings: PathBuf,
    status: watch::Sender<Status>,
    link: Mutex<Option<Arc<Link>>>,
    runner: Mutex<Option<JoinHandle<()>>>,
    retry: Notify,
    use_current: AtomicBool,
    use_current_chosen: Notify,
    replace: AtomicBool,
    folder: Mutex<Option<oneshot::Sender<Option<String>>>>,
    /// How long commands wait for a dropped connection to come back.
    pub reconnect_wait: Duration,
    pub first_retry: Duration,
}

type CommandResult = Result<InvokeResponseBody, Value>;

impl<R: Runtime> Client<R> {
    /// Decides local or remote before the page loads, so no early command runs on the wrong side.
    pub fn load(settings: PathBuf, connector: Arc<dyn Connector>, hooks: Hooks<R>) -> Self {
        let saved: Saved = std::fs::read(&settings)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let remote = saved.auto_connect && check_host(&saved.host).is_ok();
        let phase = if remote {
            Phase::Connecting
        } else {
            Phase::Local
        };
        Self {
            app: OnceLock::new(),
            connector,
            hooks,
            settings,
            status: watch::Sender::new(blank(phase, saved.host)),
            link: Mutex::default(),
            runner: Mutex::default(),
            retry: Notify::new(),
            use_current: AtomicBool::new(false),
            use_current_chosen: Notify::new(),
            replace: AtomicBool::new(false),
            folder: Mutex::default(),
            reconnect_wait: Duration::from_secs(10),
            first_retry: Duration::from_secs(1),
        }
    }

    pub fn start(self: &Arc<Self>, app: AppHandle<R>) {
        let _ = self.app.set(app);
        let status = self.status();
        if status.phase != Phase::Local {
            self.run_in_background(status.host);
        }
    }

    pub fn status(&self) -> Status {
        self.status.borrow().clone()
    }

    fn update(&self, change: impl FnOnce(&mut Status)) {
        self.status.send_modify(change);
        if let Some(app) = self.app.get() {
            let _ = app.emit(STATUS_EVENT, self.status());
        }
    }

    /// Change phase and clear what described the previous one.
    fn enter(&self, phase: Phase, message: Option<String>) {
        if self.status.borrow().phase != phase {
            log::info!(
                "[RemoteBridge] {phase:?} {}",
                message.as_deref().unwrap_or_default()
            );
        }
        self.update(|status| {
            let asking_for_folder = status.asking_for_folder.take();
            *status = Status {
                message,
                asking_for_folder,
                ..blank(phase, status.host.clone())
            };
        });
    }

    fn run_in_background(self: &Arc<Self>, host: String) {
        *self.runner.lock_recover() = Some(spawn(self.clone().run(host)));
    }

    /// Waits until it has really stopped: it might be about to report a new connection.
    async fn stop(&self) {
        let runner = self.runner.lock_recover().take();
        if let Some(runner) = runner {
            runner.abort();
            let _ = runner.await;
        }
        self.drop_link();
    }

    fn drop_link(&self) {
        if let Some(link) = self.link.lock_recover().take() {
            link.close();
        }
    }

    async fn run(self: Arc<Self>, host: String) {
        let mut was_connected = false;
        let mut delay = self.first_retry;
        loop {
            if !was_connected {
                self.enter(Phase::Connecting, None);
            }
            let wait = match self.connect(&host).await {
                Ok((mut reader, link, stream_guard)) => {
                    was_connected = true;
                    let since = Instant::now();
                    *self.link.lock_recover() = Some(link.clone());
                    self.enter(Phase::Connected, None);
                    self.receive(&mut reader, &link).await;
                    drop(stream_guard);
                    self.drop_link();
                    self.enter(Phase::Reconnecting, None);
                    if since.elapsed() < STABLE {
                        Some(delay)
                    } else {
                        delay = self.first_retry;
                        Some(Duration::ZERO)
                    }
                }
                Err(Failure::Unreachable(message)) => {
                    let phase = if was_connected {
                        Phase::Reconnecting
                    } else {
                        Phase::Failed
                    };
                    self.enter(phase, Some(message));
                    Some(delay)
                }
                Err(Failure::Replaced) => {
                    self.enter(Phase::Replaced, None);
                    None
                }
                Err(Failure::Stopped {
                    message,
                    log,
                    can_use_current,
                }) => {
                    self.enter(Phase::Failed, Some(message));
                    self.update(|status| {
                        status.log = log;
                        status.can_use_current = can_use_current;
                    });
                    None
                }
            };
            match wait {
                Some(wait) if wait.is_zero() => {}
                Some(wait) => {
                    tokio::select! {
                        () = sleep(wait) => delay = (delay * 2).min(MAX_RETRY),
                        () = self.retry.notified() => {}
                    }
                }
                None => {
                    self.retry.notified().await;
                    was_connected = false;
                }
            }
        }
    }

    async fn connect(
        self: &Arc<Self>,
        host: &str,
    ) -> Result<
        (
            FrameReader<BufReader<Box<dyn AsyncRead + Send + Unpin>>>,
            Arc<Link>,
            BoxFuture<'static, (Option<i32>, String)>,
        ),
        Failure,
    > {
        let expected = self.connector.expected_build();
        if expected.is_none() {
            log::warn!("[RemoteBridge] built without server files: cannot update {host}");
        }
        let mut provisioned = false;
        loop {
            let Stream {
                reader,
                mut writer,
                ended,
            } = self.connector.open(host).await?;
            let mut reader = FrameReader::new(BufReader::new(reader));
            match timeout(HELLO_TIMEOUT, reader.next()).await {
                Err(_) => {
                    return Err(Failure::Unreachable(format!(
                        "{host} did not answer in time"
                    )));
                }
                Ok(Ok(Some(Frame {
                    head: Head::Hello { build, .. },
                    ..
                }))) => {
                    let matches = expected.as_ref().is_none_or(|expected| *expected == build);
                    if matches || self.use_current.load(Ordering::Relaxed) {
                        let (outbox, mut inbox) = mpsc::unbounded_channel::<Frame>();
                        spawn(async move {
                            while let Some(frame) = inbox.recv().await {
                                let sent = writer.write_all(&frame.encode()).await;
                                if sent.is_err() || writer.flush().await.is_err() {
                                    break;
                                }
                            }
                        });
                        let link = Arc::new(Link {
                            outbox,
                            pending: Mutex::new(Some(HashMap::new())),
                            channels: Mutex::default(),
                            next_id: AtomicU64::new(1),
                        });
                        return Ok((reader, link, ended));
                    }
                }
                Ok(_) => {
                    let (code, error) = timeout(Duration::from_secs(5), ended)
                        .await
                        .unwrap_or_default();
                    if code == Some(SSH_FAILED) {
                        return Err(Failure::Unreachable(error));
                    }
                    if expected.is_none() {
                        return Err(stopped(format!(
                            "cc-switch is not running on {host}, and this app was built without \
                             the files to install it. Build it with \
                             scripts/remote-bridge/build-mac.sh. {error}"
                        )));
                    }
                }
            }
            if provisioned {
                return Err(stopped(format!(
                    "cc-switch on {host} was installed but does not answer"
                )));
            }
            self.enter(Phase::Installing, Some("Checking the server".to_string()));
            let client = self.clone();
            let report = Arc::new(move |progress| match progress {
                Progress::Step {
                    text,
                    fraction,
                    can_use_current,
                } => {
                    client.enter(Phase::Installing, Some(text));
                    client.update(|status| {
                        status.progress = fraction;
                        status.can_use_current = can_use_current;
                    });
                }
                Progress::NeedsPackages { command } => {
                    client.enter(Phase::NeedsPackages, Some(command));
                }
            });
            let replace = self.replace.load(Ordering::Relaxed);
            tokio::select! {
                result = self.connector.provision(host, replace, report) => {
                    match result {
                        // Already decided: their version is only restarting.
                        Err(Failure::Replaced) if self.use_current.load(Ordering::Relaxed) => {
                            return Err(Failure::Unreachable(format!(
                                "cc-switch on {host} is not running at the moment"
                            )));
                        }
                        result => result?,
                    }
                    provisioned = true;
                    self.replace.store(false, Ordering::Relaxed);
                }
                // Installing continues on the server; its restart will reconnect us.
                () = self.use_current_chosen.notified() => {}
            }
        }
    }

    async fn receive(
        self: &Arc<Self>,
        reader: &mut FrameReader<BufReader<Box<dyn AsyncRead + Send + Unpin>>>,
        link: &Link,
    ) {
        let app = self.app.get().expect("started");
        loop {
            let frame = match reader.next().await {
                Ok(Some(frame)) => frame,
                Ok(None) => return,
                Err(error) => return log::warn!("[RemoteBridge] connection failed: {error}"),
            };
            match frame.head {
                Head::Res { id, ok, raw } => {
                    let waiting = link
                        .pending
                        .lock_recover()
                        .as_mut()
                        .and_then(|pending| pending.remove(&id));
                    if let Some(waiting) = waiting {
                        let _ = waiting.send(Reply {
                            ok,
                            raw,
                            body: frame.body,
                        });
                    }
                }
                Head::Event { name } => {
                    let payload: Value = serde_json::from_slice(&frame.body).unwrap_or_default();
                    let _ = app.emit(&name, payload);
                    (self.hooks.event)(app, &name);
                }
                Head::Chan { id, raw } => {
                    let channel = link.channels.lock_recover().get(&id).cloned();
                    if let Some(channel) = channel {
                        let _ = channel.send(to_body(raw, frame.body));
                    }
                }
                Head::Term => {
                    let argv: Vec<String> = serde_json::from_slice(&frame.body).unwrap_or_default();
                    let command = argv
                        .iter()
                        .map(|arg| quote(arg))
                        .collect::<Vec<_>>()
                        .join(" ");
                    let client = self.clone();
                    spawn(async move {
                        if let Err(error) = client.terminal(&command).await {
                            client.update(|status| status.message = Some(error));
                        }
                    });
                }
                other => log::warn!("[RemoteBridge] unexpected frame: {other:?}"),
            }
        }
    }

    // ─── Commands ────────────────────────────────────────────────────────────

    /// The app's invoke handler. `local` is upstream's handler for running a command here.
    pub fn intercept(
        self: &Arc<Self>,
        invoke: Invoke<R>,
        local: &dyn Fn(Invoke<R>) -> bool,
    ) -> bool {
        let cmd = invoke.message.command().to_string();
        let args = match invoke.message.payload() {
            InvokeBody::Json(args) => args.clone(),
            InvokeBody::Raw(_) => Value::Null,
        };
        if matches!(
            cmd.as_str(),
            "install_update_and_restart" | "download_app_update"
        ) {
            invoke.resolver.reject(
                "This is your own build. Merge upstream and run \
                 scripts/remote-bridge/build-mac.sh to update it.",
            );
            return true;
        }
        let client = self.clone();
        let webview = invoke.message.webview();
        if let Some(own) = cmd.strip_prefix("remote_bridge_").map(str::to_string) {
            invoke.resolver.respond_async(async move {
                client
                    .own_command(&own, &args)
                    .await
                    .map_err(|error| InvokeError(error.into()))
            });
            return true;
        }
        let route = route(&cmd, &args);
        if self.status.borrow().phase == Phase::Local || route == Route::Local {
            return local(invoke);
        }
        invoke.resolver.respond_async_serialized(async move {
            client
                .run_remotely(route, &cmd, args, webview)
                .await
                .map_err(InvokeError)
        });
        true
    }

    async fn run_remotely(
        self: &Arc<Self>,
        route: Route,
        cmd: &str,
        mut args: Value,
        webview: Webview<R>,
    ) -> CommandResult {
        match route {
            Route::Forward | Route::Local => self.call(cmd, args, Some(webview)).await,
            Route::TrayNavigation => match (self.hooks.navigation)() {
                Some(navigation) => Ok(json_body(&navigation)),
                None => self.call(cmd, args, None).await,
            },
            Route::Unsupported if cmd == "restart_app" => Err(format!(
                "To restart cc-switch on {}, run there: systemctl --user restart cc-switch-remote",
                self.status().host
            )
            .into()),
            Route::Unsupported => Err(format!(
                "This opens something on {}, so it is not available in remote mode.",
                self.status().host
            )
            .into()),
            Route::UploadFile(key) => {
                let path = path_arg(&args, key)?;
                let name = file_name(&path);
                let shown = path.display().to_string();
                let bytes = blocking(move || std::fs::read(path))
                    .await
                    .map_err(|e| Value::from(format!("Could not read {shown}: {e}")))?;
                let uploaded = self
                    .exchange(
                        "the upload",
                        |id| Head::Put {
                            id,
                            name: name.clone(),
                        },
                        bytes,
                    )
                    .await?;
                let remote: String = from_body(uploaded)?;
                args[key] = json!(remote);
                let result = self.call(cmd, args, Some(webview)).await;
                let _ = self
                    .call("remote_bridge_forget", json!({ "path": remote }), None)
                    .await;
                result
            }
            Route::DownloadFile(key) => {
                let path = path_arg(&args, key)?;
                let name = json!({ "name": file_name(&path) });
                let remote: String =
                    from_body(self.call("remote_bridge_temp_path", name, None).await?)?;
                args[key] = json!(remote);
                let result = self.call(cmd, args, Some(webview)).await?;
                let head = |id| Head::Get {
                    id,
                    path: remote.clone(),
                };
                let InvokeResponseBody::Raw(bytes) =
                    self.exchange("the download", head, Vec::new()).await?
                else {
                    return Err("The server sent no file".into());
                };
                let shown = json!(path);
                blocking(move || {
                    crate::config::atomic_write_private(&path, &bytes)
                        .map_err(|e| std::io::Error::other(e.to_string()))
                })
                .await
                .map_err(|e| Value::from(format!("Could not save the file: {e}")))?;
                let mut reply: Value = from_body(result)?;
                replace(&mut reply, &json!(remote), &shown);
                Ok(json_body(&reply))
            }
            Route::PickDirectory => {
                let start = args
                    .get("defaultPath")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                Ok(json_body(&json!(self.ask_for_folder(start).await)))
            }
            Route::ResumeSession => {
                let arg = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default();
                let command = resume_command(arg("command"), arg("cwd"));
                self.terminal(&command).await?;
                Ok(json_body(&json!(true)))
            }
        }
    }

    /// Run a command on the server. Waits for a connection, but never sends anything twice.
    async fn call(&self, cmd: &str, args: Value, webview: Option<Webview<R>>) -> CommandResult {
        let mut channels = Vec::new();
        if let Some(webview) = webview {
            find_channels(&args, &mut |id, js| {
                channels.push((id, js.channel_on(webview.clone())))
            });
        }
        let body = args.to_string();
        loop {
            let link = self.connected().await?;
            if !channels.is_empty() {
                link.channels
                    .lock_recover()
                    .extend(channels.iter().cloned());
            }
            let head = |id| Head::Req {
                id,
                cmd: cmd.to_string(),
            };
            match link.send(head, body.clone()).await {
                Err(Lost::NotSent) => sleep(Duration::from_millis(20)).await,
                sent => {
                    if !channels.is_empty() {
                        let ids: Vec<u32> = channels.iter().map(|(id, _)| *id).collect();
                        spawn(async move {
                            sleep(CHANNEL_LIFETIME).await;
                            link.channels
                                .lock_recover()
                                .retain(|id, _| !ids.contains(id));
                        });
                    }
                    return self.reply(cmd, sent);
                }
            }
        }
    }

    async fn exchange(
        &self,
        what: &str,
        head: impl Fn(u64) -> Head,
        body: Vec<u8>,
    ) -> CommandResult {
        loop {
            match self.connected().await?.send(&head, body.clone()).await {
                Err(Lost::NotSent) => sleep(Duration::from_millis(20)).await,
                sent => return self.reply(what, sent),
            }
        }
    }

    fn reply(&self, what: &str, sent: Result<Reply, Lost>) -> CommandResult {
        match sent {
            Ok(Reply {
                ok: true,
                raw,
                body,
            }) => Ok(to_body(raw, body)),
            Ok(Reply { body, .. }) => Err(serde_json::from_slice(&body).unwrap_or_default()),
            Err(_) => Err(format!(
                "The connection to {} was lost during {what}. It may or may not have finished.",
                self.status().host
            )
            .into()),
        }
    }

    async fn connected(&self) -> Result<Arc<Link>, Value> {
        let mut status = self.status.subscribe();
        let mut deadline = None;
        loop {
            let phase = status.borrow_and_update().phase;
            match phase {
                Phase::Local => return Err("Remote mode was turned off".into()),
                Phase::Connected => {
                    if let Some(link) = self.link.lock_recover().clone() {
                        return Ok(link);
                    }
                }
                Phase::Reconnecting => {
                    deadline.get_or_insert_with(|| Instant::now() + self.reconnect_wait);
                }
                // The page shows what is going on and offers a way out.
                _ => deadline = None,
            }
            let changed = status.changed();
            match deadline {
                None => drop(changed.await),
                Some(deadline) => {
                    if timeout_at(deadline, changed).await.is_err() {
                        return Err(format!("Not connected to {}", self.status().host).into());
                    }
                }
            }
        }
    }

    // ─── Commands of our own ─────────────────────────────────────────────────

    async fn own_command(self: &Arc<Self>, name: &str, args: &Value) -> Result<Value, String> {
        match name {
            "status" => return Ok(json!(self.status())),
            "hosts" => return Ok(json!(ssh_hosts())),
            "connect" => {
                let host = args
                    .get("host")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim();
                check_host(host)?;
                self.save(host, true)?;
                self.stop().await;
                self.use_current.store(false, Ordering::Relaxed);
                self.replace.store(false, Ordering::Relaxed);
                self.update(|status| *status = blank(Phase::Connecting, host.to_string()));
                self.run_in_background(host.to_string());
            }
            "disconnect" => {
                let host = self.status().host;
                self.save(&host, false)?;
                self.stop().await;
                self.answer_folder(None);
                self.update(|status| *status = blank(Phase::Local, host));
            }
            "retry" => self.retry.notify_one(),
            "use_current" => {
                self.use_current.store(true, Ordering::Relaxed);
                self.replace.store(false, Ordering::Relaxed);
                match self.status().phase {
                    Phase::Failed | Phase::Replaced => self.retry.notify_one(),
                    _ => self.use_current_chosen.notify_one(),
                }
            }
            "replace" => {
                if self.status().phase == Phase::Replaced {
                    self.use_current.store(false, Ordering::Relaxed);
                    self.replace.store(true, Ordering::Relaxed);
                    self.retry.notify_one();
                }
            }
            "install_packages" => {
                let status = self.status();
                let Some(command) = status
                    .message
                    .filter(|_| status.phase == Phase::NeedsPackages)
                else {
                    return Err("Nothing needs to be installed".to_string());
                };
                self.open_terminal("terminal", &command).await?;
            }
            "answer_path" => {
                let path = args.get("path").and_then(Value::as_str);
                let checked = match path {
                    None => None,
                    Some(path) => {
                        let reply = self
                            .call("remote_bridge_check_dir", json!({ "path": path }), None)
                            .await;
                        let reply = reply.and_then(from_body::<String>);
                        Some(reply.map_err(|e| e.as_str().unwrap_or("Not a folder").to_string())?)
                    }
                };
                self.answer_folder(checked);
            }
            other => return Err(format!("Unknown remote command: {other}")),
        }
        Ok(Value::Null)
    }

    fn save(&self, host: &str, auto_connect: bool) -> Result<(), String> {
        let saved = json!(Saved {
            host: host.to_string(),
            auto_connect
        })
        .to_string();
        let written = self
            .settings
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&self.settings, saved));
        written.map_err(|e| format!("Could not save {}: {e}", self.settings.display()))
    }

    async fn ask_for_folder(&self, start: &str) -> Option<String> {
        let (tx, rx) = oneshot::channel();
        // Replacing an unanswered question cancels it.
        *self.folder.lock_recover() = Some(tx);
        self.update(|status| status.asking_for_folder = Some(start.to_string()));
        rx.await.ok().flatten()
    }

    fn answer_folder(&self, path: Option<String>) {
        let waiting = self.folder.lock_recover().take();
        if let Some(waiting) = waiting {
            let _ = waiting.send(path);
            self.update(|status| status.asking_for_folder = None);
        }
    }

    /// Open a terminal here that runs `command` on the server.
    async fn terminal(self: &Arc<Self>, command: &str) -> Result<(), String> {
        let settings = self.call("get_settings", json!({}), None).await;
        let settings: Value = settings.and_then(from_body).unwrap_or_default();
        let target = match settings["preferredTerminal"].as_str() {
            Some("iterm2") => "iterm",
            Some(target) => target,
            None => "terminal",
        };
        self.open_terminal(target, command).await
    }

    async fn open_terminal(self: &Arc<Self>, target: &str, command: &str) -> Result<(), String> {
        let line = format!(
            "ssh -t {} -- {}",
            quote(&self.status().host),
            quote(command)
        );
        let (client, target) = (self.clone(), target.to_string());
        spawn_blocking(move || (client.hooks.open_terminal)(&target, &line))
            .await
            .map_err(|e| e.to_string())?
    }
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

fn blank(phase: Phase, host: String) -> Status {
    Status {
        phase,
        host,
        message: None,
        log: None,
        progress: None,
        can_use_current: false,
        asking_for_folder: None,
    }
}

pub fn stopped(message: String) -> Failure {
    Failure::Stopped {
        message,
        log: None,
        can_use_current: false,
    }
}

/// The host becomes an argument of `ssh` and part of a command line typed into a terminal.
fn check_host(host: &str) -> Result<(), String> {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_.@:[]%".contains(c);
    if host.is_empty() || host.starts_with('-') || !host.chars().all(plain) {
        return Err("Enter a host name from ~/.ssh/config, or user@address".to_string());
    }
    Ok(())
}

/// Names from `~/.ssh/config`, to choose from.
fn ssh_hosts() -> Vec<String> {
    let config = dirs::home_dir().unwrap_or_default().join(".ssh/config");
    parse_ssh_hosts(&std::fs::read_to_string(config).unwrap_or_default())
}

pub(super) fn parse_ssh_hosts(config: &str) -> Vec<String> {
    let mut hosts = Vec::new();
    for line in config.lines() {
        let mut words = line.split_whitespace();
        if words
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("host"))
        {
            for host in words.filter(|host| check_host(host).is_ok()) {
                if !hosts.iter().any(|known| known == host) {
                    hosts.push(host.to_string());
                }
            }
        }
    }
    hosts
}

pub(super) fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// An interactive login shell, so that aliases and version managers (nvm) are loaded; afterwards
/// the terminal stays open in the project folder.
fn resume_command(command: &str, cwd: &str) -> String {
    let enter = if cwd.is_empty() {
        String::new()
    } else {
        format!("cd {} && ", quote(cwd))
    };
    format!(
        "{enter}\"$SHELL\" -lic {}; exec \"$SHELL\" -l",
        quote(command)
    )
}

fn find_channels(args: &Value, found: &mut impl FnMut(u32, JavaScriptChannelId)) {
    match args {
        Value::String(text) => {
            let id = text
                .strip_prefix("__CHANNEL__:")
                .and_then(|id| id.parse().ok());
            if let (Some(id), Ok(js)) = (id, text.parse()) {
                found(id, js);
            }
        }
        Value::Array(items) => items.iter().for_each(|item| find_channels(item, found)),
        Value::Object(map) => map.values().for_each(|item| find_channels(item, found)),
        _ => {}
    }
}

fn replace(value: &mut Value, from: &Value, to: &Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(|item| replace(item, from, to)),
        Value::Object(map) => map.values_mut().for_each(|item| replace(item, from, to)),
        same if same == from => *same = to.clone(),
        _ => {}
    }
}

fn path_arg(args: &Value, key: &str) -> Result<PathBuf, Value> {
    args.get(key)
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| Value::from(format!("Missing {key}")))
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    spawn_blocking(work)
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))?
}

fn to_body(raw: bool, body: Vec<u8>) -> InvokeResponseBody {
    if raw {
        InvokeResponseBody::Raw(body)
    } else {
        InvokeResponseBody::Json(String::from_utf8_lossy(&body).into_owned())
    }
}

fn json_body(value: &Value) -> InvokeResponseBody {
    InvokeResponseBody::Json(value.to_string())
}

fn from_body<T: serde::de::DeserializeOwned>(body: InvokeResponseBody) -> Result<T, Value> {
    body.deserialize()
        .map_err(|e| Value::from(format!("Unexpected reply: {e}")))
}
