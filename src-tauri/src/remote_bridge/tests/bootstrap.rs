//! Runs the real `bootstrap.sh` in a temporary home folder. The script looks for programs in
//! `~/.cargo/bin` first, which is where the stand-ins for systemd, cargo and the others go.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

/// (name, script). Files in `$HOME/state` control them, `$HOME/calls` records what was called.
const STUBS: &[(&str, &str)] = &[
    (
        "systemctl",
        r#"echo "systemctl $*" >>"$HOME/calls"
        build=$(basename "$(readlink "$HOME/.cc-switch-server/current")")
        case "$*" in
        *is-active*) [ -e "$HOME/state/job-active" ] ;;
        *-install*) rm -f "$HOME/state/job-active" ;;
        *" restart "* | *" start "*)
            [ ! -e "$HOME/state/on-start-$build" ] || . "$HOME/state/on-start-$build"
            [ -e "$HOME/state/broken-$build" ] || echo "$build" >"$HOME/state/serving" ;;
        *" stop "*) rm -f "$HOME/state/serving" ;;
        esac"#,
    ),
    // Like systemd, it does not hand its own environment on.
    (
        "systemd-run",
        r#"set -- "$@" --
        while [ "$1" != -- ]; do
            case $1 in
            --setenv=*) set -- "$@" "${1#--setenv=}" ;;
            --*) ;;
            *) command="$command '$1'" ;;
            esac
            shift
        done
        shift
        eval "env -i 'HOME=$HOME' PATH=/usr/bin:/bin \"\$@\" $command" >/dev/null 2>&1
        exit 0"#,
    ),
    (
        "loginctl",
        r#"case "$*" in
        *enable-linger*) [ ! -e "$HOME/state/no-linger" ] && echo yes >"$HOME/state/linger" ;;
        *show-user*) cat "$HOME/state/linger" 2>/dev/null || echo no ;;
        esac"#,
    ),
    // The process that owns the name of cc-switch's single instance.
    (
        "busctl",
        r#"[ -e "$HOME/state/desktop" ] && echo "u $(cat "$HOME/state/desktop")""#,
    ),
    ("journalctl", "echo from the journal"),
    ("ldconfig", "echo libayatana-appindicator3.so.1"),
    ("pkg-config", "exit 0"),
    ("cc", "exit 0"),
    ("dbus-daemon", "echo unix:path=/the/bus"),
    (
        "Xvfb",
        r#"echo "Xvfb $*" >>"$HOME/calls"; echo "${1#:}" >&3"#,
    ),
    (
        "cp",
        r#"case "$*" in *db-backup*) [ ! -e "$HOME/state/disk-full" ] || exit 1 ;; esac
        exec /bin/cp "$@""#,
    ),
];

/// Builds a "daemon" that answers like the real one.
const CARGO: &str = r#"env >"$HOME/state/cargo-env"
mkdir -p "$CARGO_TARGET_DIR/release"
cat >"$CARGO_TARGET_DIR/release/cc-switch" <<END
#!/bin/sh
case \$1 in
--remote-build-id) echo $CC_SWITCH_REMOTE_BUILD ;;
--remote-ping) [ "\$(cat "\$HOME/state/serving" 2>/dev/null)" = $CC_SWITCH_REMOTE_BUILD ] && echo $CC_SWITCH_REMOTE_BUILD ;;
--remote-serve) env >"\$HOME/state/serve-env" ;;
esac
END
chmod +x "$CARGO_TARGET_DIR/release/cc-switch""#;

const SCHEMA: &str = "31";

struct Server {
    home: tempfile::TempDir,
}

impl Server {
    fn new() -> Self {
        let server = Self {
            home: tempfile::tempdir().unwrap(),
        };
        let script = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/remote_bridge/bootstrap.sh"
        );
        let script = std::fs::read_to_string(script).unwrap();
        server.write(".cc-switch-server/bootstrap.sh", &script);
        server.write(".cc-switch-server/env", "KEEP_WAITING=1\n");
        server.write("state/.keep", "");
        for (name, stub) in STUBS {
            server.program(&format!(".cargo/bin/{name}"), stub);
        }
        server.program(".cargo/bin/cargo", CARGO);
        server
    }

    fn path(&self, name: &str) -> PathBuf {
        self.home.path().join(name)
    }

    fn write(&self, name: &str, content: &str) {
        let path = self.path(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn program(&self, name: &str, script: &str) {
        self.write(name, &format!("#!/bin/sh\n{script}\n"));
        let mode = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(self.path(name), mode).unwrap();
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    /// Run a command line the way `sshd` does, with the user's shell and little environment.
    fn shell(&self, line: &str) -> Output {
        Command::new("sh")
            .args(["-c", line])
            .env_clear()
            .env("HOME", self.home.path())
            .env("XDG_RUNTIME_DIR", self.home.path())
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap()
    }

    /// The `CCS` lines a step answers with, as the app reads them.
    fn step(&self, step: &str) -> Vec<String> {
        self.step_after("", step)
    }

    fn step_after(&self, before: &str, step: &str) -> Vec<String> {
        let line = format!(r#"{before} sh "$HOME/.cc-switch-server/bootstrap.sh" {step}"#);
        String::from_utf8_lossy(&self.shell(&line).stdout)
            .lines()
            .filter_map(|line| line.strip_prefix("CCS ").map(str::to_string))
            .collect()
    }

    fn probe(&self, build: &str) -> Vec<String> {
        self.step(&format!("probe {build} {SCHEMA}"))
    }

    /// What `receive` stores.
    fn bundle(&self, build: &str) {
        let packed = self.shell(&format!(
            r#"cd "$HOME" && mkdir -p bundle/src-tauri .cc-switch-server/incoming &&
               tar -czf .cc-switch-server/incoming/{build}.tar.gz -C bundle ."#
        ));
        assert!(packed.status.success());
    }

    /// Send, build and start a version; the last answer tells how it went.
    fn install(&self, build: &str) -> String {
        self.bundle(build);
        assert_eq!(self.step(&format!("start {build}")), ["ok"]);
        let answers = self.step(&format!("follow {build}"));
        let end = answers
            .into_iter()
            .find(|line| line == "done" || line.starts_with("failed"));
        end.expect("the job must end")
    }

    fn current(&self) -> String {
        let link = std::fs::read_link(self.path(".cc-switch-server/current"));
        link.map(|to| to.display().to_string()).unwrap_or_default()
    }

    fn serving(&self) -> String {
        self.read("state/serving").trim().to_string()
    }

    /// What systemd does when it starts one of the units.
    fn unit(&self, name: &str) -> Output {
        self.shell(&format!(
            r#"sh "$HOME/.cc-switch-server/bootstrap.sh" {name}"#
        ))
    }
}

fn only_error(answers: &[String]) -> &str {
    let error = answers.iter().find_map(|line| line.strip_prefix("error "));
    error.unwrap_or_else(|| panic!("no error in {answers:?}"))
}

/// Something with the length of a real database's header, which holds the version of the data.
fn db(content: &str) -> String {
    format!("{content:\0<64}")
}

const DB: &str = ".cc-switch/cc-switch.db";
const BACKUP: &str = ".cc-switch-server/db-backup/latest/db";

#[test]
fn a_version_is_built_started_and_replaced_by_the_next() {
    let server = Server::new();
    assert_eq!(server.probe("aaa"), ["ok"]);
    assert_eq!(server.install("aaa"), "done");
    assert_eq!(server.probe("aaa"), ["running aaa", "source", "ok"]);
    server.write(DB, &db("data"));
    assert_eq!(server.install("bbb"), "done");
    assert_eq!(
        (server.current(), server.serving()),
        ("bin/bbb".into(), "bbb".into())
    );
    assert_eq!(server.read(BACKUP), db("data"));
}

#[test]
fn a_version_that_does_not_start_is_undone_with_its_changes_to_the_database() {
    let server = Server::new();
    server.write(DB, &db("data"));
    assert_eq!(server.install("aaa"), "done");
    server.write("state/broken-bbb", "");
    server.write(
        "state/on-start-bbb",
        r#"echo converted >"$HOME/.cc-switch/cc-switch.db""#,
    );
    let end = server.install("bbb");
    assert!(end.contains("previous one is running again"), "{end}");
    assert_eq!(server.serving(), "aaa");
    assert_eq!(server.read(DB), db("data"));
    assert!(!server.path(".cc-switch-server/bin/bbb").exists());
}

// ─── Another program uses the data ───────────────────────────────────────────

#[test]
fn nothing_starts_while_cc_switch_is_open_on_the_desktop() {
    let server = Server::new();
    server.write("state/desktop", &std::process::id().to_string());
    let answers = server.probe("aaa");
    assert!(
        only_error(&answers).contains("open on the server's desktop"),
        "{answers:?}"
    );
}

#[test]
fn nothing_starts_while_another_program_has_the_database_open() {
    let server = Server::new();
    server.write(DB, &db("data"));
    assert_eq!(server.probe("aaa"), ["ok"]);
    let open = std::fs::File::open(server.path(DB)).unwrap();
    let answers = server.probe("aaa");
    assert!(
        only_error(&answers).contains("using cc-switch's data"),
        "{answers:?}"
    );
    // It may also be opened during the build, after the check above.
    let end = server.install("aaa");
    assert!(end.contains("using cc-switch's data"), "{end}");
    assert_eq!(server.current(), "");
    drop(open);
    assert_eq!(server.install("aaa"), "done");
}

#[test]
fn a_database_that_another_program_has_open_is_never_overwritten() {
    let server = Server::new();
    server.write(DB, &db("data"));
    assert_eq!(server.install("aaa"), "done");
    // The desktop app opens in the moment between the two versions and keeps the new one out.
    server.write("state/broken-bbb", "");
    server.write(
        "state/on-start-bbb",
        r#"echo "new work" >"$HOME/.cc-switch/cc-switch.db"
           sleep 6 >/dev/null 2>&1 9<"$HOME/.cc-switch/cc-switch.db" &"#,
    );
    let end = server.install("bbb");
    assert!(end.contains("using cc-switch's data"), "{end}");
    assert_eq!(server.read(DB), "new work\n");
    assert_eq!(server.current(), "bin/aaa");
    assert!(
        server.path(".cc-switch-server/bin/bbb").exists(),
        "nothing is wrong with the new version, so it need not be built again"
    );
}

// ─── The database ────────────────────────────────────────────────────────────

#[test]
fn the_old_version_goes_on_when_the_database_cannot_be_backed_up() {
    let server = Server::new();
    server.write(DB, &db("data"));
    assert_eq!(server.install("aaa"), "done");
    assert_eq!(server.read(BACKUP), db("data"));
    server.write("state/disk-full", "");
    let end = server.install("bbb");
    assert!(end.contains("Could not back up the database"), "{end}");
    assert_eq!(
        (server.current(), server.serving()),
        ("bin/aaa".into(), "aaa".into())
    );
    assert_eq!(
        server.read(BACKUP),
        db("data"),
        "the last good backup survives"
    );
}

#[test]
fn the_folder_chosen_in_the_desktop_app_is_checked_and_backed_up() {
    let server = Server::new();
    let chosen = |folder: &str| {
        let paths = serde_json::json!({ "app_config_dir_override": folder });
        let paths = serde_json::to_string_pretty(&paths).unwrap();
        server.write(
            ".local/share/com.ccswitch.desktop/app_paths.json",
            &format!("{paths}\n"),
        );
    };
    let newer = ["\0"; 63].concat() + "\u{63}"; // version 99

    server.write(DB, &db("default"));
    chosen("~/not there");
    assert_eq!(
        server.probe("aaa"),
        ["ok"],
        "a folder that is gone is ignored"
    );
    server.write(r#"my "synced" data/cc-switch.db"#, &newer);
    for folder in [
        r#"~/my "synced" data"#,
        &server.path(r#"my "synced" data"#).display().to_string(),
    ] {
        chosen(folder);
        let answers = server.probe("aaa");
        assert!(only_error(&answers).contains("99"), "{answers:?}");
    }
    server.write(r#"my "synced" data/cc-switch.db"#, &db("synced"));
    assert_eq!(server.install("aaa"), "done");
    assert_eq!(server.read(BACKUP), db("synced"));
}

// ─── Two apps ────────────────────────────────────────────────────────────────

#[test]
fn an_app_whose_version_was_replaced_has_to_ask() {
    let server = Server::new();
    server.install("aaa");
    server.install("bbb");
    assert_eq!(server.probe("aaa"), ["replaced"]);
    assert_eq!(server.probe("bbb"), ["running bbb", "source", "ok"]);
    assert_eq!(
        server.probe("ccc"),
        ["running bbb", "ok"],
        "a version that is new here installs itself"
    );
    // Even one that knows less than the current database.
    server.write(DB, &(["\0"; 63].concat() + "\u{63}")); // version 99
    assert_eq!(server.probe("aaa"), ["replaced"]);
    std::fs::remove_file(server.path(DB)).unwrap();

    let anyway = server.step(&format!("probe aaa {SCHEMA} replace"));
    assert_eq!(anyway.last().unwrap(), "ok");
    assert_eq!(server.install("aaa"), "done");
    assert_eq!(server.probe("aaa"), ["running aaa", "source", "ok"]);
    assert_eq!(server.probe("bbb"), ["replaced"]);
}

#[test]
fn a_version_being_replaced_right_now_counts_as_replaced() {
    let server = Server::new();
    server.install("aaa");
    // The other app's installation has stopped the service and not switched over yet.
    server.write(".cc-switch-server/job/id", "bbb\n");
    server.write("state/job-active", "");
    std::fs::remove_file(server.path("state/serving")).unwrap();
    assert_eq!(server.probe("aaa"), ["replaced"]);
    server.write(".cc-switch-server/job/id", "aaa\n");
    assert_eq!(server.probe("aaa"), ["source", "ok"]);
}

#[test]
fn a_version_that_never_started_is_tried_again_without_asking() {
    let server = Server::new();
    server.install("aaa");
    server.write("state/broken-bbb", "");
    assert!(server.install("bbb").starts_with("failed"));
    assert_eq!(server.probe("bbb"), ["running aaa", "source", "ok"]);
}

// ─── The display ─────────────────────────────────────────────────────────────

#[test]
fn the_display_takes_a_free_number_and_is_closed_to_other_users() {
    let server = Server::new();
    server.install("aaa");
    server.write(".cc-switch-server/env", "DISPLAY_NUMBER=43210\n");
    let taken = PathBuf::from("/tmp/.X43210-lock");
    std::fs::write(&taken, "").unwrap();
    server.unit("display");
    std::fs::remove_file(&taken).unwrap();

    let root = server.path(".cc-switch-server");
    let cookie = root.join("xauth");
    let calls = server.read("calls");
    let xvfb = calls.lines().find(|line| line.starts_with("Xvfb")).unwrap();
    assert!(xvfb.starts_with("Xvfb :43211 "), "{xvfb}");
    assert!(
        xvfb.contains(&format!("-auth {}", cookie.display())),
        "{xvfb}"
    );
    let mode = std::fs::metadata(&cookie).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let written = std::fs::read(&cookie).unwrap();
    assert_eq!(written.len(), 44, "header, name and 16 random bytes");
    server.unit("display");
    assert_ne!(std::fs::read(&cookie).unwrap(), written);

    server.write(".cc-switch-server/display", "43211\n");
    server.unit("serve");
    let env = server.read("state/serve-env");
    for expected in [
        "DISPLAY=:43211".to_string(),
        format!("XAUTHORITY={}", cookie.display()),
    ] {
        assert!(env.lines().any(|line| line == expected), "{expected}");
    }
}

#[test]
fn the_service_does_not_start_without_its_own_display() {
    let server = Server::new();
    server.install("aaa");
    server.write(
        ".cc-switch-server/env",
        "DISPLAY_NUMBER=43220\nDISPLAY_WAIT=1\n",
    );
    let _ = std::fs::remove_file(server.path(".cc-switch-server/display"));
    let output = server.unit("serve");
    assert!(!output.status.success());
    assert_eq!(server.read("state/serve-env"), "");
}

// ─── Preparing the server ────────────────────────────────────────────────────

#[test]
fn the_build_is_kept_alive_after_logout_from_the_start() {
    let server = Server::new();
    assert_eq!(server.probe("aaa"), ["ok"]);
    assert_eq!(server.read("state/linger"), "yes\n");
}

#[test]
fn the_user_is_asked_to_allow_it_where_only_root_may() {
    let server = Server::new();
    server.write("state/no-linger", "");
    let answers = server.probe("aaa");
    let user = String::from_utf8(server.shell("id -un").stdout).unwrap();
    let enable = format!("sudo loginctl enable-linger {}", user.trim());
    assert_eq!(answers, [format!("packages {enable}"), "ok".to_string()]);

    server.program(".cargo/bin/ldconfig", "exit 0");
    let answers = server.probe("aaa");
    let command = answers[0].strip_prefix("packages ").unwrap();
    assert!(
        command.starts_with("sudo apt-get install ")
            && command.contains(" libayatana-appindicator3-1 && ")
            && command.ends_with(&enable),
        "{command}"
    );
}

#[test]
fn the_build_runs_in_the_environment_that_was_checked() {
    let server = Server::new();
    std::fs::remove_file(server.path(".cargo/bin/cargo")).unwrap();
    server.program("tools with space/cargo", CARGO);
    server.bundle("aaa");
    // Only the shell that `sshd` starts knows where cargo is.
    let profile = r#"export PATH="$HOME/tools with space:$PATH" RUSTUP_HOME=/opt/rustup;"#;
    assert_eq!(
        server
            .step_after(profile, &format!("probe aaa {SCHEMA}"))
            .last()
            .unwrap(),
        "ok"
    );
    assert_eq!(server.step_after(profile, "start aaa"), ["ok"]);
    assert_eq!(server.step("follow aaa").last().unwrap(), "done");
    let env = server.read("state/cargo-env");
    assert!(env.contains("\nRUSTUP_HOME=/opt/rustup\n"), "{env}");
}

#[test]
fn answers_start_on_a_line_of_their_own() {
    let server = Server::new();
    let title = r"printf '\033]0;server\a';";
    let probe = server.step_after(title, &format!("probe aaa {SCHEMA}"));
    assert_eq!(probe, ["ok"]);
    let sum = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    assert_eq!(
        server.step_after(title, &format!("receive aaa {sum} </dev/null")),
        ["ok"]
    );
    assert_eq!(server.install("aaa"), "done");
    assert_eq!(server.step_after(title, "start aaa"), ["ok"]);
    assert_eq!(server.step_after(title, "follow aaa"), ["done"]);
}

#[test]
fn uninstalling_leaves_only_what_belongs_to_the_user() {
    let server = Server::new();
    server.install("aaa");
    server.unit("display");
    server.unit("serve");
    server.write(DB, &db("data"));
    server.step("uninstall");
    let kept: Vec<_> = std::fs::read_dir(server.path(".cc-switch-server"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(kept, ["env"]);
    assert_eq!(server.read(DB), db("data"));
}
