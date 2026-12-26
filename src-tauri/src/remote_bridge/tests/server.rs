use crate::remote_bridge::protocol::{Frame, FrameReader, Head};
use crate::remote_bridge::server::Server;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tauri::ipc::{Channel, Response};
use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};
use tauri::{App, Emitter};
use tokio::io::{AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};

#[tauri::command]
fn add(a: i64, b: i64) -> Result<i64, String> {
    a.checked_add(b).ok_or_else(|| "overflow".to_string())
}

#[tauri::command]
fn image() -> Response {
    Response::new(vec![0u8, 10, 255])
}

/// Sends after returning, as the MCP connectivity check does.
#[tauri::command]
fn count(name: String, on_tick: Channel<String>) {
    std::thread::spawn(move || {
        for i in 0..2 {
            on_tick.send(format!("{name}{i}")).unwrap();
        }
    });
}

#[tauri::command]
fn read_text(#[allow(non_snake_case)] filePath: String) -> Result<String, String> {
    std::fs::read_to_string(filePath).map_err(|e| e.to_string())
}

#[tauri::command]
fn restart_app() -> &'static str {
    "must never run"
}

/// Slow enough to cut the connection while it runs.
pub(super) static SLOW_RUNS: AtomicU32 = AtomicU32::new(0);

#[tauri::command]
async fn slow() {
    SLOW_RUNS.fetch_add(1, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(4)).await;
}

#[tauri::command]
fn import_config_from_file(#[allow(non_snake_case)] filePath: String) -> Value {
    json!({ "content": std::fs::read_to_string(&filePath).unwrap(), "path": filePath })
}

#[tauri::command]
fn export_config_to_file(#[allow(non_snake_case)] filePath: String) -> Value {
    std::fs::write(&filePath, "exported\0").unwrap();
    json!({ "success": true, "filePath": filePath })
}

#[tauri::command]
fn get_settings() -> Value {
    json!({ "preferredTerminal": "ghostty" })
}

pub(super) struct Host {
    pub app: App<MockRuntime>,
    pub server: Arc<Server<MockRuntime>>,
    _transfers: tempfile::TempDir,
}

pub(super) fn host(build: &str) -> Host {
    let slot: Arc<OnceLock<Arc<Server<MockRuntime>>>> = Arc::default();
    let for_channels = slot.clone();
    let app = mock_builder()
        .invoke_handler(tauri::generate_handler![
            add,
            image,
            count,
            read_text,
            restart_app,
            slow,
            import_config_from_file,
            export_config_to_file,
            get_settings
        ])
        .channel_interceptor(move |_, id, _, body| {
            for_channels
                .get()
                .is_some_and(|server| server.channel_message(id.0, body))
        })
        .build(mock_context(noop_assets()))
        .unwrap();
    let window = tauri::WebviewWindowBuilder::new(&app, "host", Default::default())
        .build()
        .unwrap();
    let transfers = tempfile::tempdir().unwrap();
    let server = Server::new(
        app.handle().clone(),
        window.as_ref().clone(),
        build,
        transfers.path().into(),
    );
    let _ = slot.set(server.clone());
    Host {
        app,
        server,
        _transfers: transfers,
    }
}

struct Peer {
    reader: FrameReader<BufReader<ReadHalf<DuplexStream>>>,
    writer: WriteHalf<DuplexStream>,
}

impl Peer {
    async fn connect(host: &Host) -> Self {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        tokio::spawn(host.server.clone().connection(theirs));
        let (reader, writer) = tokio::io::split(ours);
        let mut peer = Self {
            reader: FrameReader::new(BufReader::new(reader)),
            writer,
        };
        assert!(matches!(peer.next().await.head, Head::Hello { build, .. } if build == "b1"));
        peer
    }

    async fn send(&mut self, head: Head, body: impl Into<Vec<u8>>) {
        self.writer
            .write_all(&Frame::new(head, body).encode())
            .await
            .unwrap();
    }

    async fn next(&mut self) -> Frame {
        tokio::time::timeout(Duration::from_secs(5), self.reader.next())
            .await
            .expect("no frame arrived")
            .unwrap()
            .expect("the server hung up")
    }

    async fn call(&mut self, cmd: &str, args: Value) -> (bool, Value) {
        self.send(
            Head::Req {
                id: 1,
                cmd: cmd.into(),
            },
            args.to_string(),
        )
        .await;
        let frame = self.next().await;
        let Head::Res {
            id: 1,
            ok,
            raw: false,
        } = frame.head
        else {
            panic!("{frame:?}")
        };
        (ok, serde_json::from_slice(&frame.body).unwrap())
    }
}

#[tokio::test]
async fn commands_reply_with_values_errors_and_bytes() {
    let host = host("b1");
    let mut peer = Peer::connect(&host).await;
    assert_eq!(
        peer.call("add", json!({"a": 2, "b": 3})).await,
        (true, json!(5))
    );
    assert_eq!(
        peer.call("add", json!({"a": i64::MAX, "b": 1})).await,
        (false, json!("overflow"))
    );
    let (ok, message) = peer.call("no_such_command", json!({})).await;
    assert!(
        !ok && message.as_str().unwrap().contains("not found"),
        "{message}"
    );

    peer.send(
        Head::Req {
            id: 9,
            cmd: "image".into(),
        },
        "{}",
    )
    .await;
    let frame = peer.next().await;
    assert_eq!(
        frame,
        Frame::new(
            Head::Res {
                id: 9,
                ok: true,
                raw: true
            },
            vec![0, 10, 255]
        )
    );
}

#[tokio::test]
async fn commands_meant_for_the_other_machine_are_refused() {
    let host = host("b1");
    let mut peer = Peer::connect(&host).await;
    for cmd in ["restart_app", "save_file_dialog", "plugin:process|exit"] {
        let (ok, message) = peer.call(cmd, json!({})).await;
        assert!(
            !ok && message.as_str().unwrap().contains("not available"),
            "{cmd}: {message}"
        );
    }
}

#[tokio::test]
async fn streams_reach_the_caller_even_when_two_apps_use_the_same_channel_id() {
    let host = host("b1");
    let mut peers = [Peer::connect(&host).await, Peer::connect(&host).await];
    for (peer, name) in peers.iter_mut().zip(["a", "b"]) {
        let args = json!({"name": name, "onTick": "__CHANNEL__:77"}).to_string();
        peer.send(
            Head::Req {
                id: 1,
                cmd: "count".into(),
            },
            args,
        )
        .await;
    }
    for (peer, name) in peers.iter_mut().zip(["a", "b"]) {
        let mut ticks = Vec::new();
        while ticks.len() < 2 {
            let frame = peer.next().await;
            if let Head::Chan { id, raw } = frame.head {
                assert_eq!((id, raw), (77, false));
                ticks.push(serde_json::from_slice::<String>(&frame.body).unwrap());
            }
        }
        assert_eq!(ticks, [format!("{name}0"), format!("{name}1")]);
    }
}

#[tokio::test]
async fn listed_backend_events_reach_every_app() {
    let host = host("b1");
    let mut peers = [Peer::connect(&host).await, Peer::connect(&host).await];
    host.app.emit("main-window-visibility-changed", ()).unwrap();
    host.app
        .emit("provider-switched", json!({"appType": "claude"}))
        .unwrap();
    for peer in &mut peers {
        let frame = peer.next().await;
        assert_eq!(
            frame.head,
            Head::Event {
                name: "provider-switched".into()
            }
        );
        assert_eq!(frame.body, br#"{"appType":"claude"}"#);
    }
}

#[tokio::test]
async fn uploaded_files_are_usable_private_and_removed() {
    use std::os::unix::fs::PermissionsExt;
    let host = host("b1");
    let mut peer = Peer::connect(&host).await;
    peer.send(
        Head::Put {
            id: 1,
            name: "../../evil/backup.sql".into(),
        },
        "select 1",
    )
    .await;
    let path: String = serde_json::from_slice(&peer.next().await.body).unwrap();
    assert!(
        path.ends_with("/backup.sql") && !path.contains(".."),
        "{path}"
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o077,
        0
    );
    assert_eq!(
        peer.call("read_text", json!({"filePath": path})).await,
        (true, json!("select 1"))
    );
    assert!(
        peer.call("remote_bridge_forget", json!({"path": path}))
            .await
            .0
    );
    assert!(!std::path::Path::new(&path).parent().unwrap().exists());
}

#[tokio::test]
async fn downloads_come_only_from_the_transfer_folder_and_happen_once() {
    let host = host("b1");
    let mut peer = Peer::connect(&host).await;
    let (_, path) = peer
        .call("remote_bridge_temp_path", json!({"name": "x.sql"}))
        .await;
    let path = path.as_str().unwrap().to_string();
    std::fs::write(&path, [1u8, 0, 2]).unwrap();
    peer.send(
        Head::Get {
            id: 1,
            path: path.clone(),
        },
        "",
    )
    .await;
    let frame = peer.next().await;
    assert_eq!(
        frame,
        Frame::new(
            Head::Res {
                id: 1,
                ok: true,
                raw: true
            },
            vec![1, 0, 2]
        )
    );
    assert!(!std::path::Path::new(&path).parent().unwrap().exists());

    let outside = tempfile::NamedTempFile::new().unwrap();
    let sneaky = format!("{path}/../../../..{}", outside.path().display());
    for target in [outside.path().display().to_string(), sneaky] {
        peer.send(
            Head::Get {
                id: 1,
                path: target,
            },
            "",
        )
        .await;
        assert!(matches!(
            peer.next().await.head,
            Head::Res { ok: false, .. }
        ));
    }
    assert!(outside.path().exists());
}

#[tokio::test]
async fn folder_answers_are_checked_on_the_server() {
    let host = host("b1");
    let mut peer = Peer::connect(&host).await;
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().canonicalize().unwrap().display().to_string();
    assert_eq!(
        peer.call("remote_bridge_check_dir", json!({"path": real}))
            .await,
        (true, json!(real))
    );
    let home = dirs::home_dir()
        .unwrap()
        .canonicalize()
        .unwrap()
        .display()
        .to_string();
    assert_eq!(
        peer.call("remote_bridge_check_dir", json!({"path": " ~ "}))
            .await,
        (true, json!(home))
    );
    assert!(
        !peer
            .call(
                "remote_bridge_check_dir",
                json!({"path": format!("{real}/nope")})
            )
            .await
            .0
    );
}

#[tokio::test]
async fn a_terminal_request_goes_to_the_app_used_last() {
    let host = host("b1");
    let mut idle = Peer::connect(&host).await;
    let mut active = Peer::connect(&host).await;
    idle.call("add", json!({"a": 1, "b": 1})).await;
    active.call("add", json!({"a": 1, "b": 1})).await;
    let mut shim = Peer::connect(&host).await;
    shim.send(Head::Term, r#"["sh","/tmp/x.sh"]"#).await;
    assert_eq!(
        active.next().await,
        Frame::new(Head::Term, r#"["sh","/tmp/x.sh"]"#)
    );
}
