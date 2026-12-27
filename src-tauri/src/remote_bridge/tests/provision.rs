use crate::remote_bridge::client::{Connector, Failure, Progress};
use crate::remote_bridge::provision::Ssh;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// An `ssh` that logs each call and answers from `script`, a shell `case` on the remote command.
struct FakeSsh {
    dir: tempfile::TempDir,
    ssh: Ssh,
}

fn fake(script: &str) -> FakeSsh {
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("bundle");
    std::fs::create_dir(&bundle).unwrap();
    std::fs::write(bundle.join("build-id"), "abc123\n").unwrap();
    std::fs::write(bundle.join("server.tar.gz"), "the source").unwrap();
    let program = dir.path().join("ssh");
    let here = dir.path().display();
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\nfor last; do :; done\ncd '{here}'\necho \"$*\" >>calls\n\
             case $last in *probe*) cat >sent-script ;; *receive*) cat >sent-bundle ;; esac\n\
             echo 'Welcome to the server'\ncase $last in\n{script}\nesac\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut ssh = Ssh::with_program(program);
    ssh.packages_poll = Duration::from_millis(50);
    ssh.use_bundle(bundle);
    FakeSsh { dir, ssh }
}

impl FakeSsh {
    async fn provision(&self) -> (Result<(), Failure>, Vec<String>) {
        self.provision_with(false).await
    }

    async fn provision_with(&self, replace: bool) -> (Result<(), Failure>, Vec<String>) {
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = seen.clone();
        let report = Arc::new(move |progress: Progress| {
            sink.lock().unwrap().push(match progress {
                Progress::Step {
                    text,
                    fraction,
                    can_use_current,
                } => {
                    format!("{text} {fraction:?} {can_use_current}")
                }
                Progress::NeedsPackages { command } => format!("needs {command}"),
            });
        });
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            self.ssh.provision("home", replace, report),
        )
        .await
        .expect("provisioning hangs");
        let seen = seen.lock().unwrap().clone();
        (result, seen)
    }

    fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
    }

    fn steps(&self) -> Vec<&'static str> {
        self.file("calls")
            .lines()
            .filter_map(|line| {
                ["probe", "receive", "start", "follow"]
                    .into_iter()
                    .find(|step| line.contains(&format!("bootstrap.sh\" {step} abc123")))
            })
            .collect()
    }
}

#[tokio::test]
async fn a_new_server_gets_the_source_and_builds_it() {
    let fake = fake(
        "*probe*) echo 'CCS ok' ;;
         *receive*|*start*) echo 'CCS ok' ;;
         *follow*) echo 'CCS step Building|1/4'; echo 'CCS step Building|3/4'; echo 'CCS done' ;;",
    );
    let (result, seen) = fake.provision().await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(fake.steps(), ["probe", "receive", "start", "follow"]);
    assert_eq!(fake.file("sent-script"), include_str!("../bootstrap.sh"));
    assert_eq!(fake.file("sent-bundle"), "the source");
    let sum = "b608089734879cfb06c974d592537dd3e28086592f7f5556b82c836c8f7edb17";
    assert!(fake
        .file("calls")
        .contains(&format!("receive abc123 {sum}")));
    assert!(
        seen.contains(&"Building Some(0.75) false".to_string()),
        "{seen:?}"
    );
    let calls = fake.file("calls");
    assert!(calls
        .lines()
        .all(|call| call.contains("BatchMode=yes") && call.contains("-- home ")));
}

#[tokio::test]
async fn the_source_is_not_sent_again_and_the_running_server_can_be_offered() {
    let fake = fake(
        "*probe*) echo 'CCS running old1'; echo 'CCS source'; echo 'CCS ok' ;;
         *start*) echo 'CCS ok' ;;
         *follow*) echo 'CCS step Building'; echo 'CCS done' ;;",
    );
    let (result, seen) = fake.provision().await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(fake.steps(), ["probe", "start", "follow"]);
    assert!(seen.contains(&"Building None true".to_string()), "{seen:?}");
}

#[tokio::test]
async fn missing_packages_are_waited_for() {
    let fake = fake(
        "*probe*) if [ -f second ]; then echo 'CCS source'; else
             echo 'CCS packages sudo apt-get install xvfb'; touch second; fi; echo 'CCS ok' ;;
         *start*) echo 'CCS ok' ;;
         *follow*) echo 'CCS done' ;;",
    );
    let (result, seen) = fake.provision().await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(fake.steps(), ["probe", "probe", "start", "follow"]);
    assert!(
        seen.contains(&"needs sudo apt-get install xvfb".to_string()),
        "{seen:?}"
    );
}

#[tokio::test]
async fn a_failed_build_reports_why_and_offers_the_running_server() {
    let fake = fake(
        "*probe*) echo 'CCS running old1'; echo 'CCS source'; echo 'CCS ok' ;;
         *start*) echo 'CCS ok' ;;
         *follow*) echo 'CCS failed Building failed.'; echo 'CCS log error[E0425]'; echo 'CCS log here' ;;",
    );
    let Err(Failure::Stopped {
        message,
        log,
        can_use_current,
    }) = fake.provision().await.0
    else {
        panic!("must stop")
    };
    assert_eq!(
        (message.as_str(), can_use_current),
        ("Building failed.", true)
    );
    assert_eq!(log.as_deref(), Some("error[E0425]\nhere"));
}

#[tokio::test]
async fn a_version_from_another_app_is_only_replaced_on_request() {
    let fake = fake(
        "*probe*' replace') echo 'CCS source'; echo 'CCS ok' ;;
         *probe*) echo 'CCS replaced' ;;
         *start*) echo 'CCS ok' ;;
         *follow*) echo 'CCS done' ;;",
    );
    let refused = fake.provision().await.0;
    assert!(matches!(refused, Err(Failure::Replaced)), "{refused:?}");
    assert_eq!(fake.steps(), ["probe"]);
    let replaced = fake.provision_with(true).await.0;
    assert!(replaced.is_ok(), "{replaced:?}");
    assert_eq!(fake.steps(), ["probe", "probe", "start", "follow"]);
}

#[tokio::test]
async fn problems_that_need_the_user_stop_and_network_problems_are_retried() {
    let refused = fake("*) echo 'CCS error Rust is not installed.' ;;")
        .provision()
        .await
        .0;
    assert!(
        matches!(&refused, Err(Failure::Stopped { message, .. }) if message.contains("Rust")),
        "{refused:?}"
    );
    // The connection drops while the build goes on in the background.
    let dropped = fake(
        "*probe*) echo 'CCS source'; echo 'CCS ok' ;; *start*) echo 'CCS ok' ;;
         *follow*) echo 'CCS step Building'; echo 'client_loop: Broken pipe' >&2; exit 255 ;;",
    );
    let dropped = dropped.provision().await.0;
    assert!(
        matches!(&dropped, Err(Failure::Unreachable(message)) if message.contains("Broken pipe")),
        "{dropped:?}"
    );
    let silent = fake("*) ;;").provision().await.0;
    assert!(matches!(silent, Err(Failure::Stopped { .. })), "{silent:?}");
}

#[tokio::test]
async fn the_daemon_is_reached_through_ssh_and_its_errors_are_kept() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let echo = fake("*--remote-stdio*) cat ;;");
    let mut stream = echo.ssh.open("home").await.unwrap();
    stream.writer.write_all(b"ping").await.unwrap();
    let mut heard = vec![0; "Welcome to the server\nping".len()];
    stream.reader.read_exact(&mut heard).await.unwrap();
    assert!(heard.ends_with(b"ping"));

    let broken = fake("*) echo 'ssh: no route to host' >&2; exit 255 ;;");
    let stream = broken.ssh.open("home").await.unwrap();
    assert_eq!(
        stream.ended.await,
        (Some(255), "ssh: no route to host".to_string())
    );
}
