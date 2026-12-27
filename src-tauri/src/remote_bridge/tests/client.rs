use super::server::{host, Host};
use crate::remote_bridge::client::{Client, Connector, Failure, Hooks, Phase, Progress, Stream};
use futures::future::{BoxFuture, FutureExt};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::ipc::{CallbackFn, InvokeBody, InvokeResponse, InvokeResponseBody};
use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};
use tauri::webview::InvokeRequest;
use tauri::{App, Emitter, Listener, Webview};
use tokio::io::AsyncWriteExt;

// Same command names as on the server, so a test sees where a call really ran. Private, because
// Tauri would otherwise export a macro per name, next to those of the real commands.

#[tauri::command]
fn add(a: i64, b: i64) -> String {
    format!("ran on this machine: {a} {b}")
}

#[tauri::command]
fn open_external() -> &'static str {
    "opened here"
}

#[tauri::command]
fn install_update_and_restart() -> &'static str {
    "must never run"
}

type LinkTask = tokio::task::JoinHandle<()>;

/// Stands in for SSH: connects to an in-process server.
struct Wire {
    server: Mutex<Option<Arc<crate::remote_bridge::server::Server<MockRuntime>>>>,
    links: Mutex<Vec<LinkTask>>,
    expected: Option<String>,
    provisioned: AtomicU32,
    opened: AtomicU32,
    /// SSH works, but nothing is listening on the server.
    hangs_up: Mutex<bool>,
    /// Another app has installed its version: `provision` refuses unless told to replace it.
    replaced: AtomicBool,
    /// What `provision` installs; `None` never finishes.
    upgrade: Mutex<Option<Arc<crate::remote_bridge::server::Server<MockRuntime>>>>,
    runtime: tokio::runtime::Handle,
}

impl Connector for Wire {
    fn expected_build(&self) -> Option<String> {
        self.expected.clone()
    }

    fn open(&self, _host: &str) -> BoxFuture<'static, Result<Stream, Failure>> {
        self.opened.fetch_add(1, Ordering::SeqCst);
        if *self.hangs_up.lock().unwrap() {
            return async {
                Ok(Stream {
                    reader: Box::new(tokio::io::empty()),
                    writer: Box::new(tokio::io::sink()),
                    ended: async { (Some(3), "cc-switch is not running here".into()) }.boxed(),
                })
            }
            .boxed();
        }
        let Some(server) = self.server.lock().unwrap().clone() else {
            return async { Err(Failure::Unreachable("ssh: no route to host".into())) }.boxed();
        };
        // A relay in the middle, like the ssh process: stopping it cuts both directions.
        let (ours, mut near) = tokio::io::duplex(1 << 20);
        let (mut far, theirs) = tokio::io::duplex(1 << 20);
        self.runtime.spawn(server.connection(theirs));
        let task = self.runtime.spawn(async move {
            near.write_all(b"motd without newline ").await.unwrap();
            let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
        });
        self.links.lock().unwrap().push(task);
        let (reader, writer) = tokio::io::split(ours);
        let ended = async { (Some(0), String::new()) }.boxed();
        async {
            Ok(Stream {
                reader: Box::new(reader),
                writer: Box::new(writer),
                ended,
            })
        }
        .boxed()
    }

    fn provision(
        &self,
        _host: &str,
        replace: bool,
        report: Arc<dyn Fn(Progress) + Send + Sync>,
    ) -> BoxFuture<'static, Result<(), Failure>> {
        self.provisioned.fetch_add(1, Ordering::SeqCst);
        if self.replaced.load(Ordering::SeqCst) && !replace {
            return async { Err(Failure::Replaced) }.boxed();
        }
        report(Progress::Step {
            text: "Building".into(),
            fraction: Some(0.5),
            can_use_current: true,
        });
        match self.upgrade.lock().unwrap().take() {
            Some(server) => {
                *self.server.lock().unwrap() = Some(server);
                async { Ok(()) }.boxed()
            }
            None => futures::future::pending().boxed(),
        }
    }
}

impl Wire {
    fn cut(&self) {
        self.links
            .lock()
            .unwrap()
            .drain(..)
            .for_each(|link| link.abort());
    }
}

struct Desk {
    app: App<MockRuntime>,
    webview: Webview<MockRuntime>,
    client: Arc<Client<MockRuntime>>,
    wire: Arc<Wire>,
    terminals: Arc<Mutex<Vec<(String, String)>>>,
    streamed: Arc<Mutex<Vec<String>>>,
    dir: tempfile::TempDir,
}

fn desk(server: Option<&Host>, expected: Option<&str>) -> Desk {
    let wire = Arc::new(Wire {
        server: Mutex::new(server.map(|host| host.server.clone())),
        links: Mutex::default(),
        expected: expected.map(str::to_string),
        provisioned: AtomicU32::new(0),
        opened: AtomicU32::new(0),
        hangs_up: Mutex::default(),
        replaced: AtomicBool::new(false),
        upgrade: Mutex::default(),
        runtime: tokio::runtime::Handle::current(),
    });
    let terminals: Arc<Mutex<Vec<_>>> = Arc::default();
    let opened = terminals.clone();
    let hooks = Hooks {
        open_terminal: Box::new(move |target, command| {
            opened
                .lock()
                .unwrap()
                .push((target.to_string(), command.to_string()));
            Ok(())
        }),
        event: Box::new(|_, _| {}),
        navigation: Box::new(|| None),
    };
    let dir = tempfile::tempdir().unwrap();
    let mut client = Client::load(dir.path().join("remote-bridge.json"), wire.clone(), hooks);
    client.reconnect_wait = Duration::from_millis(1500);
    client.first_retry = Duration::from_millis(100);
    let client = Arc::new(client);

    let (intercept, streamed) = (client.clone(), Arc::<Mutex<Vec<String>>>::default());
    let sink = streamed.clone();
    let handler: Box<dyn Fn(tauri::ipc::Invoke<MockRuntime>) -> bool + Send + Sync> =
        Box::new(tauri::generate_handler![
            add,
            open_external,
            install_update_and_restart
        ]);
    let app = mock_builder()
        .invoke_handler(move |invoke| intercept.intercept(invoke, &handler))
        .channel_interceptor(move |_, id, _, body| {
            if let InvokeResponseBody::Json(json) = body {
                sink.lock().unwrap().push(format!("{}:{json}", id.0));
            }
            true
        })
        .build(mock_context(noop_assets()))
        .unwrap();
    let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .unwrap();
    client.start(app.handle().clone());
    Desk {
        webview: window.as_ref().clone(),
        app,
        client,
        wire,
        terminals,
        streamed,
        dir,
    }
}

impl Desk {
    /// Send a command the way the page does; the reply can be awaited later.
    fn send(&self, cmd: &str, args: Value) -> tokio::sync::oneshot::Receiver<Result<Value, Value>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.webview.clone().on_message(
            InvokeRequest {
                cmd: cmd.into(),
                callback: CallbackFn(0),
                error: CallbackFn(1),
                url: "tauri://localhost".parse().unwrap(),
                body: InvokeBody::Json(args),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.into(),
            },
            Box::new(move |_, _, response, _, _| {
                let _ = tx.send(match response {
                    InvokeResponse::Ok(InvokeResponseBody::Json(json)) => {
                        Ok(serde_json::from_str(&json).unwrap())
                    }
                    InvokeResponse::Ok(InvokeResponseBody::Raw(bytes)) => {
                        Ok(json!({ "raw": bytes }))
                    }
                    InvokeResponse::Err(error) => Err(error.0),
                });
            }),
        );
        rx
    }

    async fn call(&self, cmd: &str, args: Value) -> Result<Value, Value> {
        tokio::time::timeout(Duration::from_secs(5), self.send(cmd, args))
            .await
            .unwrap_or_else(|_| panic!("{cmd} got no reply"))
            .unwrap()
    }

    async fn connect(&self) {
        self.call("remote_bridge_connect", json!({"host": "home"}))
            .await
            .unwrap();
    }

    async fn phase(&self, phase: Phase) {
        until(
            || self.client.status().phase == phase,
            &format!("{phase:?}"),
        )
        .await;
    }
}

async fn until(condition: impl Fn() -> bool, what: &str) {
    for _ in 0..250 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never happened: {what}");
}

#[tokio::test]
async fn commands_run_here_until_connected_and_on_the_server_afterwards() {
    let host = host("b1");
    let desk = desk(Some(&host), Some("b1"));
    let sum = json!({"a": 2, "b": 3});
    assert_eq!(
        desk.call("add", sum.clone()).await,
        Ok(json!("ran on this machine: 2 3"))
    );
    desk.connect().await;
    assert_eq!(desk.call("add", sum.clone()).await, Ok(json!(5)));
    assert_eq!(
        desk.call("add", json!({"a": i64::MAX, "b": 1})).await,
        Err(json!("overflow"))
    );
    assert_eq!(
        desk.call("image", json!({})).await,
        Ok(json!({"raw": [0, 10, 255]}))
    );
    assert_eq!(
        desk.call("open_external", json!({})).await,
        Ok(json!("opened here"))
    );
    let refused = desk
        .call("open_app_config_folder", json!({}))
        .await
        .unwrap_err();
    assert!(refused.as_str().unwrap().contains("home"), "{refused}");
    desk.call("remote_bridge_disconnect", json!({}))
        .await
        .unwrap();
    assert_eq!(
        desk.call("add", sum).await,
        Ok(json!("ran on this machine: 2 3"))
    );
}

#[tokio::test]
async fn calls_made_while_the_server_is_unreachable_wait_and_never_run_here() {
    let host = host("b1");
    let desk = desk(None, Some("b1"));
    desk.connect().await;
    let mut waiting = desk.send("add", json!({"a": 1, "b": 1}));
    desk.phase(Phase::Failed).await;
    assert_eq!(
        desk.client.status().message.as_deref(),
        Some("ssh: no route to host")
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(waiting.try_recv().is_err(), "must still be waiting");
    *desk.wire.server.lock().unwrap() = Some(host.server.clone());
    // It retries by itself.
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap(),
        Ok(json!(2))
    );
}

#[tokio::test]
async fn a_call_cut_off_midway_reports_an_unknown_result_and_is_not_repeated() {
    let host = host("b1");
    let desk = desk(Some(&host), Some("b1"));
    desk.connect().await;
    desk.phase(Phase::Connected).await;
    let runs = super::server::SLOW_RUNS.load(Ordering::SeqCst);
    let slow = desk.send("slow", json!({}));
    until(
        || super::server::SLOW_RUNS.load(Ordering::SeqCst) == runs + 1,
        "slow started",
    )
    .await;
    desk.wire.cut();
    let error = slow.await.unwrap().unwrap_err();
    assert!(
        error.as_str().unwrap().contains("may or may not"),
        "{error}"
    );
    desk.phase(Phase::Connected).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(super::server::SLOW_RUNS.load(Ordering::SeqCst), runs + 1);
}

#[tokio::test]
async fn calls_during_an_outage_resume_after_reconnecting_or_give_up() {
    let host = host("b1");
    let desk = desk(Some(&host), Some("b1"));
    desk.connect().await;
    desk.phase(Phase::Connected).await;
    let server = desk.wire.server.lock().unwrap().take();
    desk.wire.cut();
    desk.phase(Phase::Reconnecting).await;
    let resumes = desk.send("add", json!({"a": 1, "b": 2}));
    *desk.wire.server.lock().unwrap() = server;
    assert_eq!(resumes.await.unwrap(), Ok(json!(3)));

    desk.wire.server.lock().unwrap().take();
    desk.wire.cut();
    desk.phase(Phase::Reconnecting).await;
    let error = desk.call("add", json!({"a": 1, "b": 2})).await.unwrap_err();
    assert!(
        error.as_str().unwrap().contains("Not connected to home"),
        "{error}"
    );
}

#[tokio::test]
async fn streams_and_events_arrive_in_the_page() {
    let host = host("b1");
    let desk = desk(Some(&host), Some("b1"));
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = seen.clone();
    desk.app.listen_any("provider-switched", move |event| {
        sink.lock().unwrap().push(event.payload().to_string());
    });
    desk.connect().await;
    desk.call("count", json!({"name": "t", "onTick": "__CHANNEL__:5"}))
        .await
        .unwrap();
    until(|| desk.streamed.lock().unwrap().len() == 2, "two ticks").await;
    assert_eq!(*desk.streamed.lock().unwrap(), ["5:\"t0\"", "5:\"t1\""]);
    host.app
        .emit("provider-switched", json!({"appType": "claude"}))
        .unwrap();
    until(|| !seen.lock().unwrap().is_empty(), "event").await;
    assert_eq!(*seen.lock().unwrap(), [r#"{"appType":"claude"}"#]);
}

#[tokio::test]
async fn files_are_copied_up_before_an_import_and_down_after_an_export() {
    let host = host("b1");
    let desk = desk(Some(&host), Some("b1"));
    desk.connect().await;
    let import = desk.dir.path().join("in.sql");
    std::fs::write(&import, "select 1").unwrap();
    let reply = desk
        .call("import_config_from_file", json!({"filePath": import}))
        .await
        .unwrap();
    assert_eq!(reply["content"], "select 1");
    assert_ne!(
        reply["path"],
        json!(import),
        "the server must read its own copy"
    );
    assert!(!std::path::Path::new(reply["path"].as_str().unwrap()).exists());

    let export = desk.dir.path().join("out.sql");
    let reply = desk
        .call("export_config_to_file", json!({"filePath": export}))
        .await
        .unwrap();
    assert_eq!(
        reply["filePath"],
        json!(export),
        "the page shows the path on this machine"
    );
    assert_eq!(std::fs::read(&export).unwrap(), b"exported\0");

    let missing = desk
        .call("import_config_from_file", json!({"filePath": "/nope.sql"}))
        .await;
    assert!(missing.unwrap_err().as_str().unwrap().contains("/nope.sql"));
}

#[tokio::test]
async fn another_server_build_is_replaced_before_connecting() {
    let (old, new) = (host("b0"), host("b1"));
    let desk = desk(Some(&old), Some("b1"));
    *desk.wire.upgrade.lock().unwrap() = Some(new.server.clone());
    desk.connect().await;
    assert_eq!(
        desk.call("add", json!({"a": 1, "b": 1})).await,
        Ok(json!(2))
    );
    assert_eq!(desk.wire.provisioned.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn the_current_server_can_be_used_while_the_new_one_builds() {
    let old = host("b0");
    let desk = desk(Some(&old), Some("b1"));
    desk.connect().await;
    desk.phase(Phase::Installing).await;
    let status = desk.client.status();
    assert_eq!((status.progress, status.can_use_current), (Some(0.5), true));
    desk.call("remote_bridge_use_current", json!({}))
        .await
        .unwrap();
    assert_eq!(
        desk.call("add", json!({"a": 1, "b": 1})).await,
        Ok(json!(2))
    );
}

#[tokio::test]
async fn a_version_from_another_app_can_be_used_as_it_is() {
    let other = host("b2");
    let desk = desk(Some(&other), Some("b1"));
    desk.wire.replaced.store(true, Ordering::SeqCst);
    desk.connect().await;
    desk.phase(Phase::Replaced).await;
    let waiting = desk.send("add", json!({"a": 1, "b": 1}));
    // It does not try by itself.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(desk.wire.provisioned.load(Ordering::SeqCst), 1);
    desk.call("remote_bridge_use_current", json!({}))
        .await
        .unwrap();
    assert_eq!(waiting.await.unwrap(), Ok(json!(2)));

    // The other app updates its version: wait for that instead of asking again.
    let server = desk.wire.server.lock().unwrap().take();
    *desk.wire.hangs_up.lock().unwrap() = true;
    desk.wire.cut();
    until(
        || desk.wire.provisioned.load(Ordering::SeqCst) >= 2,
        "looked at the server",
    )
    .await;
    desk.phase(Phase::Reconnecting).await;
    *desk.wire.hangs_up.lock().unwrap() = false;
    *desk.wire.server.lock().unwrap() = server;
    desk.phase(Phase::Connected).await;
}

#[tokio::test]
async fn a_version_from_another_app_is_replaced_once_per_request() {
    let (other, own) = (host("b2"), host("b1"));
    let desk = desk(Some(&other), Some("b1"));
    desk.wire.replaced.store(true, Ordering::SeqCst);
    desk.connect().await;
    desk.phase(Phase::Replaced).await;
    *desk.wire.upgrade.lock().unwrap() = Some(own.server.clone());
    desk.call("remote_bridge_replace", json!({})).await.unwrap();
    desk.phase(Phase::Connected).await;
    assert_eq!(desk.wire.provisioned.load(Ordering::SeqCst), 2);

    // The other app does the same.
    *desk.wire.server.lock().unwrap() = Some(other.server.clone());
    desk.wire.cut();
    desk.phase(Phase::Replaced).await;
}

#[tokio::test]
async fn folders_are_asked_for_and_checked_on_the_server() {
    let host = host("b1");
    let desk = desk(Some(&host), Some("b1"));
    desk.connect().await;
    desk.phase(Phase::Connected).await;
    let picked = desk.send("pick_directory", json!({"defaultPath": "/tmp"}));
    until(
        || desk.client.status().asking_for_folder.as_deref() == Some("/tmp"),
        "prompt",
    )
    .await;
    let bad = desk
        .call("remote_bridge_answer_path", json!({"path": "/no/such/dir"}))
        .await;
    assert!(bad.unwrap_err().as_str().unwrap().contains("/no/such/dir"));
    desk.call("remote_bridge_answer_path", json!({"path": "/"}))
        .await
        .unwrap();
    assert_eq!(picked.await.unwrap(), Ok(json!("/")));
    assert_eq!(desk.client.status().asking_for_folder, None);

    let cancelled = desk.send("pick_directory", json!({}));
    until(
        || desk.client.status().asking_for_folder.is_some(),
        "prompt",
    )
    .await;
    desk.call("remote_bridge_answer_path", json!({"path": null}))
        .await
        .unwrap();
    assert_eq!(cancelled.await.unwrap(), Ok(Value::Null));
}

#[tokio::test]
async fn sessions_and_provider_terminals_open_here_logged_in_to_the_server() {
    let host = host("b1");
    let desk = desk(Some(&host), Some("b1"));
    desk.connect().await;
    let args = json!({"command": "claude --resume 'x y'", "cwd": "/srv/it's here"});
    assert_eq!(
        desk.call("launch_session_terminal", args).await,
        Ok(json!(true))
    );
    let (target, command) = desk.terminals.lock().unwrap().remove(0);
    assert_eq!(target, "ghostty", "uses the terminal chosen in settings");
    // Unwrap the two layers of quoting with real shells instead of comparing strings.
    let ssh = "ssh() { [ \"$1 $2 $3\" = '-t home --' ] && shift 3 && printf %s \"$*\"; }; ";
    let remote = sh(&format!("{ssh}{command}"));
    let stub = "SHELL=stub; stub() { echo \"$PWD|$*\"; }; exec() { :; }; ";
    let ran = sh(&format!(
        "{stub}{}",
        remote.replace("cd '/srv/it'\\''s here'", "cd /tmp")
    ));
    assert_eq!(
        ran.trim(),
        "/tmp|-lic claude --resume 'x y'",
        "remote command: {remote}"
    );

    host.server
        .clone()
        .open_terminal(br#"["sh","/tmp/a b.sh"]"#.to_vec());
    until(|| !desk.terminals.lock().unwrap().is_empty(), "terminal").await;
    let (_, command) = desk.terminals.lock().unwrap().remove(0);
    assert_eq!(sh(&format!("{ssh}{command}")), "'sh' '/tmp/a b.sh'");
}

#[tokio::test]
async fn the_host_is_quoted_in_terminal_commands() {
    let host = host("b1");
    let desk = desk(Some(&host), Some("b1"));
    // zsh, the default on macOS, treats unquoted brackets as a file pattern.
    desk.call("remote_bridge_connect", json!({"host": "me@[::1]"}))
        .await
        .unwrap();
    desk.call("launch_session_terminal", json!({"command": "claude"}))
        .await
        .unwrap();
    let command = desk.terminals.lock().unwrap().remove(0).1;
    assert!(command.starts_with("ssh -t 'me@[::1]' -- "), "{command}");
}

fn sh(script: &str) -> String {
    let output = std::process::Command::new("bash")
        .args(["-c", script])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{script}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test]
async fn the_official_updater_cannot_replace_this_build() {
    let desk = desk(None, None);
    let error = desk
        .call("install_update_and_restart", json!({}))
        .await
        .unwrap_err();
    assert!(error.as_str().unwrap().contains("build-mac.sh"), "{error}");
}

#[tokio::test]
async fn the_host_is_remembered_until_disconnected_and_cannot_be_an_ssh_option() {
    let host = host("b1");
    let desk = desk(Some(&host), Some("b1"));
    for bad in ["", " ", "-oProxyCommand=evil", "a b", "a\nb"] {
        assert!(
            desk.call("remote_bridge_connect", json!({"host": bad}))
                .await
                .is_err(),
            "{bad:?}"
        );
    }
    desk.connect().await;
    let reopened = || {
        let hooks = Hooks {
            open_terminal: Box::new(|_, _| Ok(())),
            event: Box::new(|_, _| {}),
            navigation: Box::new(|| None),
        };
        let path = desk.dir.path().join("remote-bridge.json");
        Client::<MockRuntime>::load(path, desk.wire.clone(), hooks).status()
    };
    assert_eq!(
        (reopened().phase, reopened().host.as_str()),
        (Phase::Connecting, "home")
    );
    desk.call("remote_bridge_disconnect", json!({}))
        .await
        .unwrap();
    assert_eq!(
        (reopened().phase, reopened().host.as_str()),
        (Phase::Local, "home")
    );
}

#[tokio::test]
async fn a_server_that_keeps_hanging_up_is_not_hammered() {
    let host = host("b1");
    let desk = desk(Some(&host), Some("b1"));
    desk.connect().await;
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(1) {
        if desk.client.status().phase == Phase::Connected {
            desk.wire.cut();
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    // Waits of 100, 200, 400 and 800 ms.
    let opened = desk.wire.opened.load(Ordering::SeqCst);
    assert!(
        (2..=6).contains(&opened),
        "{opened} connections in one second"
    );
}

#[tokio::test]
async fn restarting_explains_how_to_do_it_on_the_server() {
    let host = host("b1");
    let desk = desk(Some(&host), Some("b1"));
    desk.connect().await;
    let error = desk.call("restart_app", json!({})).await.unwrap_err();
    assert!(
        error
            .as_str()
            .unwrap()
            .contains("systemctl --user restart cc-switch-remote"),
        "{error}"
    );
}
