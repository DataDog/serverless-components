// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Lifecycles. In-process: run the user's app as a child, forward signals to it, and return its
//! exit code. Sidecar: wait for SIGINT or SIGTERM, then exit 0.

use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::process::{ExitStatus, Stdio};

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, error, info};

/// How datadog-init runs, picked from its arguments like Go's `DetectMode`: none means sidecar,
/// anything else (even one blank argument) means in-process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    InProcess,
    Sidecar,
}

impl Mode {
    pub fn from_args(args: &[String]) -> Mode {
        if args.is_empty() {
            Mode::Sidecar
        } else {
            Mode::InProcess
        }
    }

    /// The logger name Go prints in every line.
    pub fn logger_name(self) -> &'static str {
        match self {
            Mode::InProcess => "SERVERLESS_INIT",
            Mode::Sidecar => "SERVERLESS_SIDECAR",
        }
    }
}

/// Sidecar mode: blocks until SIGINT or SIGTERM and returns 0. Unlike in-process mode, Go
/// listens for these two signals only. Must be called inside a tokio runtime.
pub async fn run_sidecar() -> i32 {
    let (Ok(mut term), Ok(mut int)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        error!("datadog-init: cannot listen for SIGINT and SIGTERM");
        return 1;
    };
    // Go prints the signal's name as Go's `syscall.Signal` spells it.
    let name = tokio::select! {
        _ = term.recv() => "terminated",
        _ = int.recv() => "interrupt",
    };
    info!("Received signal '{name}', shutting down...");
    0
}

use crate::logs::{self, Captured};

/// Go's `io.Copy` buffer: one read of the app's output.
const READ_SIZE: usize = 32 * 1024;

/// Listens for every signal it can and sends each one it receives, except SIGCHLD.
///
/// Go serverless-init does the same with `signal.Notify(sigs)` and forwards all but SIGCHLD.
/// datadog-init is PID 1 in the container, so without a handler the kernel would drop SIGTERM
/// and SIGINT. Signals that can't be caught (SIGKILL, SIGSTOP) or that tokio refuses
/// (SIGSEGV, SIGILL, SIGFPE) are skipped. Must be called inside a tokio runtime.
pub fn listen_for_signals() -> mpsc::UnboundedReceiver<i32> {
    let (tx, rx) = mpsc::unbounded_channel();
    for sig in 1..=64 {
        if sig == libc::SIGCHLD {
            continue;
        }
        let Ok(mut stream) = signal(SignalKind::from_raw(sig)) else {
            continue;
        };
        let tx = tx.clone();
        tokio::spawn(async move {
            while stream.recv().await.is_some() {
                if tx.send(sig).is_err() {
                    break;
                }
            }
        });
    }
    rx
}

/// Runs `args` as a child process, sends it each signal from `signals`, and returns the exit
/// code datadog-init should exit with (see [`exit_code`]). With `capture`, the child's stdout
/// and stderr go through pipes: each read is written to our own stdout/stderr first, then
/// queued for the logs pipeline. Like Go's `cmd.Wait`, this returns once the pipes are drained.
#[cfg(test)]
pub async fn run_in_process(
    args: &[String],
    signals: mpsc::UnboundedReceiver<i32>,
    capture: Option<mpsc::Sender<Captured>>,
) -> i32 {
    run_in_process_with_error(args, signals, capture).await.0
}

/// [`run_in_process`], also returning Go's error text (`runErr.Error()`) when the run was not
/// a clean exit 0.
pub async fn run_in_process_with_error(
    args: &[String],
    signals: mpsc::UnboundedReceiver<i32>,
    capture: Option<mpsc::Sender<Captured>>,
) -> (i32, Option<String>) {
    let result = run_child(args, signals, capture).await;
    if let Err(e) = &result {
        // Go logs this for every run that isn't a clean exit 0, not just a failed start.
        error!("ERROR: Failed to execute command: {e}");
    }
    (exit_code(&result), result.err().map(|e| e.to_string()))
}

/// Splits datadog-init's arguments into the program and its args, like Go's
/// `buildCommandParam`: one argument is split on whitespace (no shell, no quotes); several are
/// used as given. `None` when there is nothing to run: no arguments, or one blank argument
/// (where Go panics). The program is looked up on `PATH` when it is spawned.
pub fn split_args(args: &[String]) -> Option<(String, Vec<String>)> {
    let fields: Vec<String> = match args {
        [one] => one.split_whitespace().map(String::from).collect(),
        _ => args.to_vec(),
    };
    let (program, rest) = fields.split_first()?;
    Some((program.clone(), rest.to_vec()))
}

/// Why the child did not exit cleanly with code 0. The text follows Go's `exec` errors.
#[derive(Debug)]
pub enum RunError {
    NoCommand,
    /// One blank argument: Go panics with an index out of range and exits 2.
    BlankCommand,
    Start(String, std::io::Error),
    Wait(std::io::Error),
    Exited(ExitStatus),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::NoCommand => write!(f, "no command to run"),
            RunError::BlankCommand => {
                write!(
                    f,
                    "panic: runtime error: index out of range [0] with length 0"
                )
            }
            RunError::Start(program, e) => write!(f, "fork/exec {program}: {e}"),
            RunError::Wait(e) => write!(f, "wait: {e}"),
            RunError::Exited(status) => write!(f, "{}", go_exit_text(*status)),
        }
    }
}

/// Go's `ExitError` text: `exit status N`, or `signal: <name>` for a signal death.
fn go_exit_text(status: ExitStatus) -> String {
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit status {code}"),
        (None, Some(sig)) => format!("signal: {}", go_signal_name(sig)),
        (None, None) => status.to_string(),
    }
}

/// Go's `syscall.Signal.String()` on Linux for the common signals; others as `signal N`
/// (Go names every Linux signal; the rare ones are not copied).
fn go_signal_name(sig: i32) -> String {
    let name = match sig {
        libc::SIGHUP => "hangup",
        libc::SIGINT => "interrupt",
        libc::SIGQUIT => "quit",
        libc::SIGILL => "illegal instruction",
        libc::SIGABRT => "aborted",
        libc::SIGBUS => "bus error",
        libc::SIGFPE => "floating point exception",
        libc::SIGKILL => "killed",
        libc::SIGUSR1 => "user defined signal 1",
        libc::SIGSEGV => "segmentation fault",
        libc::SIGUSR2 => "user defined signal 2",
        libc::SIGPIPE => "broken pipe",
        libc::SIGALRM => "alarm clock",
        libc::SIGTERM => "terminated",
        _ => return format!("signal {sig}"),
    };
    name.to_string()
}

/// Go's `exitcode.From`: the child's code; -1 for a signal death, which `os.Exit(-1)` turns
/// into 255 (not 128+N); 2 for a blank command (Go's panic exit code); 1 when there is no
/// exit status at all.
pub fn exit_code(result: &Result<(), RunError>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(RunError::Exited(status)) => match status.code() {
            Some(code) => code,
            None if status.signal().is_some() => 255,
            None => 1,
        },
        Err(RunError::BlankCommand) => 2,
        Err(_) => 1,
    }
}

async fn run_child(
    args: &[String],
    mut signals: mpsc::UnboundedReceiver<i32>,
    capture: Option<mpsc::Sender<Captured>>,
) -> Result<(), RunError> {
    let (program, rest) = match split_args(args) {
        Some(split) => split,
        None if args.is_empty() => return Err(RunError::NoCommand),
        None => return Err(RunError::BlankCommand),
    };
    // Like Go: env is inherited, stdin is not connected. stdout/stderr are inherited unless
    // captured for the logs pipeline.
    let tracer_env = crate::env::tracer_env(
        |p| std::path::Path::new(p).exists(),
        |k| std::env::var(k).ok(),
    );
    let mut command = Command::new(&program);
    command.args(&rest).envs(tracer_env).stdin(Stdio::null());
    if capture.is_some() {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    let mut child = command.spawn().map_err(|e| RunError::Start(program, e))?;
    let mut copiers: Vec<JoinHandle<()>> = Vec::new();
    if let Some(tx) = capture {
        if let Some(out) = child.stdout.take() {
            copiers.push(tokio::spawn(copy_output(out, false, tx.clone())));
        }
        if let Some(err) = child.stderr.take() {
            copiers.push(tokio::spawn(copy_output(err, true, tx)));
        }
    }
    let result = wait_forwarding_signals(&mut child, &mut signals).await;
    for copier in copiers {
        let _ = copier.await;
    }
    result
}

/// Copies one of the child's pipes to our stdout (or stderr) and the capture channel: stdout
/// as lines, stderr one log per read.
async fn copy_output(mut from: impl AsyncRead + Unpin, is_error: bool, tx: mpsc::Sender<Captured>) {
    let mut buf = vec![0u8; READ_SIZE];
    let mut pending = Vec::new();
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        let chunk = &buf[..n];
        let written = if is_error {
            std::io::stderr().lock().write_all(chunk)
        } else {
            std::io::stdout().lock().write_all(chunk)
        };
        if written.is_err() {
            return;
        }
        if is_error {
            logs::send(&tx, chunk.to_vec(), true);
        } else {
            for line in logs::split_lines(&mut pending, chunk) {
                logs::send(&tx, line, false);
            }
        }
    }
}

async fn wait_forwarding_signals(
    child: &mut tokio::process::Child,
    signals: &mut mpsc::UnboundedReceiver<i32>,
) -> Result<(), RunError> {
    loop {
        tokio::select! {
            status = child.wait() => {
                let status = status.map_err(RunError::Wait)?;
                return if status.success() { Ok(()) } else { Err(RunError::Exited(status)) };
            }
            Some(sig) = signals.recv() => {
                // Like Go, send to the child PID only, not its process group.
                if let Some(pid) = child.id().and_then(|p| i32::try_from(p).ok()) {
                    debug!("datadog-init: forwarding signal {sig} to {pid}");
                    // SAFETY: kill(2) takes plain integers and touches no memory.
                    let _ = unsafe { libc::kill(pid, sig) };
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    #[test]
    fn mode_from_args() {
        let cases: [(&[&str], Mode); 4] = [
            (&[], Mode::Sidecar),
            (&[""], Mode::InProcess),
            (&["/app"], Mode::InProcess),
            (&["/app", "--flag"], Mode::InProcess),
        ];
        for (args, want) in cases {
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            assert_eq!(Mode::from_args(&args), want, "args {args:?}");
        }
    }

    #[test]
    fn exit_code_follows_go() {
        let io_err = || std::io::Error::from(std::io::ErrorKind::NotFound);
        // A unix wait status: exit code N is N << 8, death by signal N is N.
        let exited = |raw| Err(RunError::Exited(ExitStatus::from_raw(raw)));
        let cases = [
            ("clean exit", Ok(()), 0),
            ("child exit code passes through", exited(3 << 8), 3),
            (
                "killed by SIGKILL is Go's -1, so 255",
                exited(libc::SIGKILL),
                255,
            ),
            ("killed by SIGTERM is also 255", exited(libc::SIGTERM), 255),
            (
                "start failure",
                Err(RunError::Start("/x".into(), io_err())),
                1,
            ),
            ("wait failure", Err(RunError::Wait(io_err())), 1),
            ("no command", Err(RunError::NoCommand), 1),
            (
                "blank command is Go's panic",
                Err(RunError::BlankCommand),
                2,
            ),
        ];
        for (name, result, want) in cases {
            assert_eq!(exit_code(&result), want, "{name}");
        }
    }

    /// Runs the shared cases in `$PARITY_CASES_DIR/lifecycle.command-args.yaml`; skips when the
    /// variable is unset.
    #[test]
    fn split_args_matches_go_cases() {
        #[derive(serde::Deserialize)]
        struct File {
            cases: Vec<Case>,
        }
        #[derive(serde::Deserialize)]
        struct Case {
            name: String,
            input: Input,
            expected: Expected,
        }
        #[derive(serde::Deserialize)]
        struct Input {
            args: Vec<String>,
        }
        #[derive(serde::Deserialize)]
        struct Expected {
            program: Option<String>,
            #[serde(default)]
            args: Vec<String>,
            #[serde(default)]
            panic: bool,
        }
        let Ok(dir) = std::env::var("PARITY_CASES_DIR") else {
            eprintln!("PARITY_CASES_DIR unset, skipping shared cases");
            return;
        };
        let path = std::path::Path::new(&dir).join("lifecycle.command-args.yaml");
        let text = std::fs::read_to_string(&path).unwrap();
        let file: File = serde_yaml::from_str(&text).unwrap();
        assert!(!file.cases.is_empty());
        for case in file.cases {
            let want = if case.expected.panic {
                None
            } else {
                Some((case.expected.program.unwrap(), case.expected.args))
            };
            assert_eq!(split_args(&case.input.args), want, "{}", case.name);
        }
    }

    #[tokio::test]
    async fn returns_child_exit_code() {
        let cases: [(&[&str], i32); 7] = [
            (&["sh", "-c", "exit 0"], 0),
            (&["sh -c exit"], 0),
            (&["  "], 2),
            (&["sh", "-c", "exit 3"], 3),
            (&["sh", "-c", "kill -KILL $$"], 255),
            (&["/does/not/exist"], 1),
            (&[], 1),
        ];
        for (args, want) in cases {
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            let (_tx, rx) = mpsc::unbounded_channel();
            assert_eq!(run_in_process(&args, rx, None).await, want, "args {args:?}");
        }
    }

    #[tokio::test]
    async fn captures_stdout_lines_and_stderr_chunks() {
        let script = "printf 'one\\n\\nlast'; printf 'e1\\ne2\\n' >&2";
        let args: Vec<String> = ["sh", "-c", script].iter().map(|s| s.to_string()).collect();
        let (_tx, rx) = mpsc::unbounded_channel();
        let (capture, mut captured) = mpsc::channel(16);
        assert_eq!(run_in_process(&args, rx, Some(capture)).await, 0);
        let mut got = Vec::new();
        while let Some(c) = captured.recv().await {
            got.push((String::from_utf8(c.content).unwrap(), c.is_error));
        }
        got.sort();
        let want = [
            ("".to_string(), false),
            ("e1\ne2\n".to_string(), true),
            ("one".to_string(), false),
        ];
        assert_eq!(got, want);
    }

    #[tokio::test]
    async fn forwards_signals_to_the_child() {
        let ready = std::env::temp_dir().join(format!("datadog-init-ready-{}", std::process::id()));
        let _ = std::fs::remove_file(&ready);
        let script = format!(
            "trap 'exit 7' TERM; touch {}; while :; do sleep 0.05; done",
            ready.display()
        );
        let args = vec!["sh".to_string(), "-c".to_string(), script];
        let (tx, rx) = mpsc::unbounded_channel();
        let child = tokio::spawn(async move { run_in_process(&args, rx, None).await });
        while !ready.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        tx.send(libc::SIGTERM).unwrap();
        let code = tokio::time::timeout(std::time::Duration::from_secs(5), child)
            .await
            .expect("child did not exit after SIGTERM")
            .unwrap();
        let _ = std::fs::remove_file(&ready);
        assert_eq!(code, 7);
    }

    #[test]
    fn go_exit_text() {
        // raw wait status -> Go's ExitError text
        let cases = [
            (3 << 8, "exit status 3"),
            (0, "exit status 0"),
            (libc::SIGTERM, "signal: terminated"),
            (libc::SIGKILL, "signal: killed"),
            (libc::SIGSYS, "other"),
        ];
        for (raw, want) in cases {
            let status = ExitStatus::from_raw(raw);
            let want = match want {
                "other" => format!("signal: signal {raw}"),
                w => w.to_string(),
            };
            assert_eq!(super::go_exit_text(status), want, "{raw}");
        }
    }
}
