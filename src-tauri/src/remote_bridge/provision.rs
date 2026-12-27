//! Reaches the server over the system's `ssh` and keeps the daemon there installed and current.

use super::client::{stopped, Connector, Failure, Progress, Stream};
use futures::future::{BoxFuture, FutureExt};
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

const BOOTSTRAP: &str = include_str!("bootstrap.sh");

/// Relative to the server's home folder; every login shell understands `"$HOME"`.
macro_rules! on_server {
    ($rest:expr) => {
        concat!("\"$HOME/.cc-switch-server/", $rest)
    };
}

/// Files `build-mac.sh` puts into the app.
#[derive(Clone)]
struct Bundle {
    build: String,
    source: PathBuf,
}

#[derive(Clone)]
pub struct Ssh {
    program: OsString,
    bundle: Arc<OnceLock<Bundle>>,
    pub packages_poll: Duration,
}

impl Default for Ssh {
    fn default() -> Self {
        // Overridable to try remote mode without a second machine (see docs/remote-bridge.md).
        Self::with_program(std::env::var_os("CC_SWITCH_REMOTE_SSH").unwrap_or("ssh".into()))
    }
}

impl Connector for Ssh {
    fn expected_build(&self) -> Option<String> {
        self.bundle.get().map(|bundle| bundle.build.clone())
    }

    fn open(&self, host: &str) -> BoxFuture<'static, Result<Stream, Failure>> {
        let child = self.spawn(
            host,
            on_server!("current/cc-switch-remote\" --remote-stdio"),
        );
        async move {
            let mut child = child?;
            let reader = Box::new(child.stdout.take().expect("piped"));
            let writer = Box::new(child.stdin.take().expect("piped"));
            Ok(Stream {
                reader,
                writer,
                ended: ended(child).boxed(),
            })
        }
        .boxed()
    }

    fn provision(
        &self,
        host: &str,
        replace: bool,
        report: Arc<dyn Fn(Progress) + Send + Sync>,
    ) -> BoxFuture<'static, Result<(), Failure>> {
        let (ssh, host) = (self.clone(), host.to_string());
        async move { ssh.install(&host, replace, &*report).await }.boxed()
    }
}

/// What `bootstrap.sh probe` found.
#[derive(Default)]
struct Probe {
    ok: bool,
    error: Option<String>,
    /// Another app has put its version in the place of ours.
    replaced: bool,
    packages: Option<String>,
    running: bool,
    source: bool,
}

impl Ssh {
    pub fn with_program(program: impl Into<OsString>) -> Self {
        let packages_poll = Duration::from_secs(4);
        Self {
            program: program.into(),
            bundle: Arc::default(),
            packages_poll,
        }
    }

    /// Without a bundle (`tauri dev`) the app connects to whatever server is running.
    pub fn use_bundle(&self, dir: PathBuf) {
        let dir = std::env::var_os("CC_SWITCH_REMOTE_BUNDLE").map_or(dir, PathBuf::from);
        let source = dir.join("server.tar.gz");
        let build = std::fs::read_to_string(dir.join("build-id")).unwrap_or_default();
        let build = build.trim().to_string();
        // It becomes part of file names and commands on the server.
        let valid = !build.is_empty() && build.chars().all(|c| c.is_ascii_alphanumeric());
        if valid && source.is_file() {
            let _ = self.bundle.set(Bundle { build, source });
        }
    }

    async fn install(
        &self,
        host: &str,
        replace: bool,
        report: &(dyn Fn(Progress) + Send + Sync),
    ) -> Result<(), Failure> {
        let bundle = self
            .bundle
            .get()
            .ok_or_else(|| stopped("No server files".to_string()))?;
        let build = &bundle.build;
        let probe = loop {
            let probe = self.probe(host, build, replace).await?;
            if let Some(error) = probe.error {
                return Err(stopped(error));
            }
            if probe.replaced {
                return Err(Failure::Replaced);
            }
            let Some(command) = probe.packages else {
                break probe;
            };
            report(Progress::NeedsPackages { command });
            tokio::time::sleep(self.packages_poll).await;
        };
        if !probe.ok {
            return Err(stopped(format!("{host} gave no usable answer")));
        }
        let can_use_current = probe.running;
        let step = |text: &str, fraction| {
            report(Progress::Step {
                text: text.to_string(),
                fraction,
                can_use_current,
            });
        };

        if !probe.source {
            step("Sending cc-switch to the server", None);
            let source = std::fs::read(&bundle.source)
                .map_err(|e| stopped(format!("Could not read {}: {e}", bundle.source.display())))?;
            let sum: String = Sha256::digest(&source)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            self.order(host, &format!("receive {build} {sum}"), source)
                .await?;
        }
        step("Starting the installation", None);
        self.order(host, &format!("start {build}"), Vec::new())
            .await?;

        let (mut done, mut failed, mut log) = (false, None, Vec::new());
        self.bootstrap(
            host,
            &format!("follow {build}"),
            Vec::new(),
            &mut |key, rest| match key {
                "step" => {
                    let (text, count) = rest.split_once('|').unwrap_or((rest, ""));
                    step(text, fraction(count));
                }
                "done" => done = true,
                "failed" => failed = Some(rest.to_string()),
                "log" => log.push(rest.to_string()),
                _ => {}
            },
        )
        .await?;
        match failed {
            None if done => Ok(()),
            failed => Err(Failure::Stopped {
                message: failed.unwrap_or_else(|| format!("{host} stopped answering")),
                log: (!log.is_empty()).then(|| log.join("\n")),
                can_use_current,
            }),
        }
    }

    async fn probe(&self, host: &str, build: &str, replace: bool) -> Result<Probe, Failure> {
        // Replaced in one step: an installation in progress may still be reading the old copy.
        let command = format!(
            "mkdir -p -m 700 {folder} && cat >{script}.new\" && mv -f {script}.new\" {script}\" \
             && sh {script}\" probe {build} {schema}{replace}",
            folder = on_server!("\""),
            script = on_server!("bootstrap.sh"),
            schema = crate::database::SCHEMA_VERSION,
            replace = if replace { " replace" } else { "" },
        );
        let mut probe = Probe::default();
        self.run(
            host,
            &command,
            BOOTSTRAP.into(),
            &mut |key, rest| match key {
                "ok" => probe.ok = true,
                "error" => probe.error = Some(rest.to_string()),
                "replaced" => probe.replaced = true,
                "packages" => probe.packages = Some(rest.to_string()),
                "running" => probe.running = true,
                "source" => probe.source = true,
                _ => {}
            },
        )
        .await?;
        Ok(probe)
    }

    /// Run one step of `bootstrap.sh` that must succeed.
    async fn order(&self, host: &str, step: &str, input: Vec<u8>) -> Result<(), Failure> {
        let (mut ok, mut error) = (false, None);
        self.bootstrap(host, step, input, &mut |key, rest| match key {
            "ok" => ok = true,
            "error" => error = Some(rest.to_string()),
            _ => {}
        })
        .await?;
        match error {
            None if ok => Ok(()),
            error => Err(stopped(
                error.unwrap_or_else(|| format!("{host} gave no usable answer")),
            )),
        }
    }

    async fn bootstrap(
        &self,
        host: &str,
        step: &str,
        input: Vec<u8>,
        line: &mut (dyn FnMut(&str, &str) + Send),
    ) -> Result<(), Failure> {
        self.run(
            host,
            &format!("sh {}\" {step}", on_server!("bootstrap.sh")),
            input,
            line,
        )
        .await
    }

    /// Run a command on the server and hand over its `CCS <key> <rest>` lines as they come.
    async fn run(
        &self,
        host: &str,
        command: &str,
        input: Vec<u8>,
        line: &mut (dyn FnMut(&str, &str) + Send),
    ) -> Result<(), Failure> {
        let mut child = self.spawn(host, command)?;
        let mut stdin = child.stdin.take().expect("piped");
        tauri::async_runtime::spawn(async move {
            let _ = stdin.write_all(&input).await;
        });
        let mut lines = BufReader::new(child.stdout.take().expect("piped")).split(b'\n');
        let ended = ended(child);
        while let Ok(Some(bytes)) = lines.next_segment().await {
            let text = String::from_utf8_lossy(&bytes);
            if let Some(message) = text.strip_prefix("CCS ") {
                let (key, rest) = message.split_once(' ').unwrap_or((message, ""));
                line(key, rest);
            }
        }
        match ended.await {
            (Some(0), _) => Ok(()),
            (Some(255) | None, error) => Err(Failure::Unreachable(error)),
            (_, error) => Err(stopped(error)),
        }
    }

    fn spawn(&self, host: &str, command: &str) -> Result<Child, Failure> {
        Command::new(&self.program)
            .args(["-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=15"])
            .args([
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "--",
                host,
            ])
            .arg(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                stopped(format!(
                    "Could not run {}: {e}",
                    Path::new(&self.program).display()
                ))
            })
    }
}

/// Waits for the process and keeps the end of its error output, read as it comes so that a
/// chatty server cannot block.
fn ended(mut child: Child) -> impl std::future::Future<Output = (Option<i32>, String)> + Send {
    let mut stderr = child.stderr.take().expect("piped");
    let errors = tauri::async_runtime::spawn(async move {
        let (mut kept, mut chunk) = (Vec::new(), [0; 4096]);
        while let Ok(read @ 1..) = stderr.read(&mut chunk).await {
            kept.extend_from_slice(&chunk[..read]);
            let excess = kept.len().saturating_sub(16 * 1024);
            kept.drain(..excess);
        }
        String::from_utf8_lossy(&kept).trim().to_string()
    });
    async move {
        let code = child.wait().await.ok().and_then(|status| status.code());
        let errors = errors.await.unwrap_or_default();
        let errors = if errors.is_empty() {
            "The connection ended".to_string()
        } else {
            errors
        };
        (code, errors)
    }
}

fn fraction(count: &str) -> Option<f32> {
    let (done, total) = count.split_once('/')?;
    let (done, total): (f32, f32) = (done.parse().ok()?, total.parse().ok()?);
    (total > 0.0).then(|| done / total)
}
