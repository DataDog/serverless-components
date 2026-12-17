// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! In-process lifecycle: run the user's app as a child, forward signals to it, and return its
//! exit code.

use std::io::Write;
use std::process::Stdio;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, error};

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

/// Runs `args` as a child process, sends it each signal from `signals`, and returns its exit
/// code. With `capture`, the child's stdout and stderr go through pipes: each read is written
/// to our own stdout/stderr first, then queued for the logs pipeline. Like Go's `cmd.Wait`,
/// this returns once the pipes are drained too.
pub async fn run_in_process(
    args: &[String],
    mut signals: mpsc::UnboundedReceiver<i32>,
    capture: Option<mpsc::Sender<Captured>>,
) -> i32 {
    let Some((program, rest)) = args.split_first() else {
        error!("datadog-init: no command to run");
        return 1;
    };
    debug!("Launching subprocess {args:?}");
    let mut command = Command::new(program);
    command.args(rest);
    if capture.is_some() {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            error!("datadog-init: could not start {program}: {e}");
            return 1;
        }
    };
    let mut copiers: Vec<JoinHandle<()>> = Vec::new();
    if let Some(tx) = capture {
        if let Some(out) = child.stdout.take() {
            copiers.push(tokio::spawn(copy_output(out, false, tx.clone())));
        }
        if let Some(err) = child.stderr.take() {
            copiers.push(tokio::spawn(copy_output(err, true, tx)));
        }
    }
    let code = wait_forwarding_signals(&mut child, program, &mut signals).await;
    for copier in copiers {
        let _ = copier.await;
    }
    code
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
    program: &str,
    signals: &mut mpsc::UnboundedReceiver<i32>,
) -> i32 {
    loop {
        tokio::select! {
            status = child.wait() => return match status {
                Ok(status) => status.code().unwrap_or(1),
                Err(e) => {
                    error!("datadog-init: waiting for {program}: {e}");
                    1
                }
            },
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

    #[tokio::test]
    async fn returns_child_exit_code() {
        let cases: [(&[&str], i32); 4] = [
            (&["sh", "-c", "exit 0"], 0),
            (&["sh", "-c", "exit 3"], 3),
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
}
