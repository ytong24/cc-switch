//! These fail after an upstream merge that needs a decision, and name what to decide.

use crate::remote_bridge::routes::{
    route, Route, FORWARDED_EVENTS, LOCAL_EVENTS, REVIEWED_FORWARD,
};
use regex::Regex;
use serde_json::json;
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn files_under(dir: &Path, extensions: &[&str], out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path
                .file_name()
                .is_some_and(|name| name != "remote_bridge" && name != "remote-bridge")
            {
                files_under(&path, extensions, out);
            }
        } else if path
            .extension()
            .is_some_and(|ext| extensions.iter().any(|e| ext == *e))
        {
            out.push(path);
        }
    }
}

fn captures(dir: &Path, extensions: &[&str], pattern: &str) -> BTreeSet<(PathBuf, String)> {
    let regex = Regex::new(pattern).unwrap();
    let mut files = Vec::new();
    files_under(dir, extensions, &mut files);
    files
        .into_iter()
        .flat_map(|file| {
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            regex
                .captures_iter(&text)
                .map(|c| (file.clone(), c[1].to_string()))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn registered_commands() -> Vec<String> {
    let lib = include_str!("../../lib.rs");
    let list = lib
        .split("generate_handler![")
        .nth(1)
        .unwrap()
        .split("])")
        .next()
        .unwrap();
    list.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("//"))
        .map(|line| {
            line.trim_end_matches(',')
                .rsplit("::")
                .next()
                .unwrap()
                .to_string()
        })
        .collect()
}

#[test]
fn every_machine_specific_looking_command_has_been_reviewed() {
    let commands = registered_commands();
    assert!(
        commands.len() > 300,
        "the command list was not parsed: {}",
        commands.len()
    );
    let suspicious = Regex::new(
        "open_|reveal|pick_|dialog|launch|terminal|window|tray|clipboard|restart|app_update|for_updates|portable|deeplink|to_file|from_file|from_zip|desktop_app",
    )
    .unwrap();
    let unreviewed: Vec<_> = commands
        .iter()
        .filter(|cmd| suspicious.is_match(cmd))
        .filter(|cmd| route(cmd, &json!({})) == Route::Forward)
        .filter(|cmd| !REVIEWED_FORWARD.contains(&cmd.as_str()))
        .collect();
    assert!(
        unreviewed.is_empty(),
        "New upstream commands that may concern this machine. Add each to `route` or \
         `REVIEWED_FORWARD` in remote_bridge/routes.rs: {unreviewed:?}"
    );
}

#[test]
fn the_tables_name_only_commands_that_still_exist() {
    let commands = registered_commands();
    let stale: Vec<_> = REVIEWED_FORWARD
        .iter()
        .filter(|cmd| !commands.iter().any(|c| c == *cmd))
        .collect();
    assert!(
        stale.is_empty(),
        "Gone upstream, remove from REVIEWED_FORWARD: {stale:?}"
    );
}

#[test]
fn every_backend_event_is_forwarded_or_known_to_be_local() {
    let src = crate_root().join("src");
    let ui = crate_root().join("../src");
    let mut events = captures(
        &src,
        &["rs"],
        r#"\.emit(?:_to)?\(\s*(?:[A-Z_]+,\s*)?"([a-z0-9-]+)""#,
    );
    events.extend(captures(
        &src,
        &["rs"],
        r#"const \w*EVENT\w*:\s*&(?:'static )?str\s*=\s*"([a-z0-9-]+)""#,
    ));
    events.extend(captures(
        &ui,
        &["ts", "tsx"],
        r#"(?:\blisten|useTauriEvent)(?:<[^(]*>)?\(\s*"([a-z0-9-]+)""#,
    ));
    assert!(
        events.len() > 15,
        "the event scan found too little: {events:?}"
    );
    let unknown: BTreeSet<_> = events
        .iter()
        .map(|(_, name)| name.as_str())
        .filter(|name| !FORWARDED_EVENTS.contains(name) && !LOCAL_EVENTS.contains(name))
        .collect();
    assert!(
        unknown.is_empty(),
        "New upstream events. Add each to FORWARDED_EVENTS or LOCAL_EVENTS in \
         remote_bridge/routes.rs: {unknown:?}"
    );
}

/// On the server nobody sees a dialog, and waiting for an answer would keep the service from ever
/// starting or being restarted.
#[test]
fn dialogs_during_startup_do_not_wait_for_an_answer_on_the_server() {
    let lib = include_str!("../../lib.rs");
    let unguarded: Vec<_> = lib
        .split("\nfn ")
        .skip(1)
        .filter(|function| function.contains(".blocking_show()"))
        .filter(|function| !function.contains("remote_bridge::exit_if_serving("))
        .map(|function| function.split('(').next().unwrap())
        .collect();
    assert!(
        lib.contains(".blocking_show()"),
        "upstream shows its dialogs in another way"
    );
    assert!(
        unguarded.is_empty(),
        "Start these with `remote_bridge::exit_if_serving(error);`: {unguarded:?}"
    );
}

/// `bootstrap.sh` has to find the database without the app's help.
#[test]
fn the_installer_looks_for_the_data_folder_where_the_app_stores_it() {
    let script = include_str!("../bootstrap.sh");
    let config: serde_json::Value =
        serde_json::from_str(include_str!("../../../tauri.conf.json")).unwrap();
    let identifier = config["identifier"].as_str().unwrap();
    for name in [
        format!("/{identifier}/app_paths.json"),
        format!("{identifier}.SingleInstance"),
    ] {
        assert!(script.contains(&name), "{name}");
    }
    let store = include_str!("../../app_store.rs");
    for name in ["app_paths.json", "app_config_dir_override"] {
        assert!(store.contains(&format!("\"{name}\"")), "{name}");
        assert!(script.contains(name), "{name}");
    }
}

/// The server compiles only the files listed in `scripts/remote-bridge/payload-paths.txt`.
#[test]
fn files_compiled_in_from_outside_the_crate_are_in_the_server_bundle() {
    let repo = crate_root().parent().unwrap().to_path_buf();
    let listed = std::fs::read_to_string(repo.join("scripts/remote-bridge/payload-paths.txt"))
        .expect("payload-paths.txt");
    let included = captures(
        &crate_root().join("src"),
        &["rs"],
        r#"include_(?:str|bytes)!\(\s*"([^"]+)""#,
    );
    assert!(!included.is_empty());
    let missing: BTreeSet<_> = included
        .into_iter()
        .map(|(file, target)| normalize(&file.parent().unwrap().join(target)))
        .filter(|target| !target.starts_with(crate_root()))
        .map(|target| target.strip_prefix(&repo).unwrap().display().to_string())
        // Test fixtures: the server does not compile tests.
        .filter(|target| !target.starts_with("tests/"))
        .filter(|target| !listed.lines().any(|line| line == target))
        .collect();
    assert!(
        missing.is_empty(),
        "Add to scripts/remote-bridge/payload-paths.txt: {missing:?}"
    );
}

fn normalize(path: &Path) -> PathBuf {
    path.components().fold(PathBuf::new(), |mut out, part| {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
        out
    })
}
