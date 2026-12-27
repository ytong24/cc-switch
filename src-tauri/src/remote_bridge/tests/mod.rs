#[cfg(target_os = "linux")]
mod bootstrap;
mod client;
mod daemon;
mod guards;
mod provision;
mod server;

use super::protocol::{Frame, FrameReader, Head};
use super::routes::{route, Route};
use serde_json::json;

// ─── Wire format ─────────────────────────────────────────────────────────────

async fn read_all(bytes: &[u8]) -> std::io::Result<Vec<Frame>> {
    let mut reader = FrameReader::new(bytes);
    let mut frames = Vec::new();
    while let Some(frame) = reader.next().await? {
        frames.push(frame);
    }
    Ok(frames)
}

#[tokio::test]
async fn frames_survive_the_wire_including_binary_and_newlines() {
    let frames = vec![
        Frame::new(
            Head::Req {
                id: 7,
                cmd: "get_providers".into(),
            },
            r#"{"app":"claude"}"#,
        ),
        Frame::new(
            Head::Res {
                id: 7,
                ok: true,
                raw: true,
            },
            vec![0, 10, 255, 10, b'C'],
        ),
        Frame::new(
            Head::Event {
                name: "provider-switched".into(),
            },
            "{\"a\":\"\\n\"}\n",
        ),
        Frame::new(Head::Term, ""),
    ];
    let wire: Vec<u8> = frames.iter().flat_map(Frame::encode).collect();
    assert_eq!(read_all(&wire).await.unwrap(), frames);
}

#[tokio::test]
async fn login_shell_output_before_the_first_frame_is_skipped() {
    let hello = Frame::new(
        Head::Hello {
            build: "b".into(),
            version: "v".into(),
            home: "/home/me".into(),
        },
        "",
    );
    // The last line of the banner has no newline, so the frame starts mid-line.
    let mut wire = b"Welcome!\n\xff\xfe noise\nlast login: now".to_vec();
    wire.extend(hello.encode());
    assert_eq!(read_all(&wire).await.unwrap(), vec![hello]);
}

#[tokio::test]
async fn garbage_or_truncation_after_the_first_frame_is_an_error() {
    let ok = Frame::new(Head::Term, "x").encode();
    let garbage = [ok.clone(), b"oops\n".to_vec()].concat();
    assert!(read_all(&garbage).await.is_err());
    let cut = [ok.clone(), ok[..ok.len() - 1].to_vec()].concat();
    assert!(read_all(&cut).await.is_err());
}

#[tokio::test]
async fn an_absurd_length_is_refused_before_allocating() {
    let err = read_all(b"CCSB1 99999999999999 {\"t\":\"term\"}\n")
        .await
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
}

// ─── Routing ─────────────────────────────────────────────────────────────────

#[test]
fn unknown_commands_go_to_the_server() {
    assert_eq!(route("switch_provider", &json!({})), Route::Forward);
    assert_eq!(
        route("some_future_upstream_command", &json!({})),
        Route::Forward
    );
}

#[test]
fn machine_specific_commands_are_classified() {
    let cases = [
        ("open_external", Route::Local),
        ("copy_text_to_clipboard", Route::Local),
        ("save_file_dialog", Route::Local),
        ("import_config_from_file", Route::UploadFile("filePath")),
        ("install_skills_from_zip", Route::UploadFile("filePath")),
        ("export_config_to_file", Route::DownloadFile("filePath")),
        ("pick_directory", Route::PickDirectory),
        ("launch_session_terminal", Route::ResumeSession),
        ("take_tray_navigation", Route::TrayNavigation),
        ("open_app_config_folder", Route::Unsupported),
        ("restart_app", Route::Unsupported),
        // The server's own launch code runs; its terminal is redirected to this machine.
        ("open_provider_terminal", Route::Forward),
    ];
    for (cmd, expected) in cases {
        assert_eq!(route(cmd, &json!({})), expected, "{cmd}");
    }
}

#[test]
fn tray_clicks_that_change_config_go_to_the_server_and_the_rest_stay_here() {
    let action = |id: &str| route("tray_panel_action", &json!({ "id": id }));
    assert_eq!(action("prov:claude:abc"), Route::Forward);
    assert_eq!(action("profile_claude_abc"), Route::Forward);
    assert_eq!(action("quit"), Route::Local);
    assert_eq!(action("nav:app:claude"), Route::Local);
    assert_eq!(route("tray_panel_state", &json!({})), Route::Forward);
    assert_eq!(route("tray_panel_layout", &json!({})), Route::Local);
}
