// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! In-process lifecycle: run the user's app as a child, forward signals to it, and return its
//! exit code.

use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;

use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;
use tracing::{debug, error};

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
/// code datadog-init should exit with (see [`exit_code`]).
pub async fn run_in_process(args: &[String], signals: mpsc::UnboundedReceiver<i32>) -> i32 {
    let result = run_child(args, signals).await;
    if let Err(e) = &result {
        // Go logs this for every run that isn't a clean exit 0, not just a failed start.
        error!("ERROR: Failed to execute command: {e}");
    }
    exit_code(&result)
}

/// Why the child did not exit cleanly with code 0. The text follows Go's `exec` errors.
#[derive(Debug)]
pub enum RunError {
    NoCommand,
    Start(String, std::io::Error),
    Wait(std::io::Error),
    Exited(ExitStatus),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::NoCommand => write!(f, "no command to run"),
            RunError::Start(program, e) => write!(f, "fork/exec {program}: {e}"),
            RunError::Wait(e) => write!(f, "wait: {e}"),
            RunError::Exited(status) => write!(f, "{status}"),
        }
    }
}

/// Go's `exitcode.From`: the child's code; -1 for a signal death, which `os.Exit(-1)` turns
/// into 255 (not 128+N); 1 when there is no exit status at all.
pub fn exit_code(result: &Result<(), RunError>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(RunError::Exited(status)) => match status.code() {
            Some(code) => code,
            None if status.signal().is_some() => 255,
            None => 1,
        },
        Err(_) => 1,
    }
}

async fn run_child(
    args: &[String],
    mut signals: mpsc::UnboundedReceiver<i32>,
) -> Result<(), RunError> {
    let (program, rest) = args.split_first().ok_or(RunError::NoCommand)?;
    let mut child = Command::new(program)
        .args(rest)
        .spawn()
        .map_err(|e| RunError::Start(program.clone(), e))?;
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
        ];
        for (name, result, want) in cases {
            assert_eq!(exit_code(&result), want, "{name}");
        }
    }

    #[tokio::test]
    async fn returns_child_exit_code() {
        let cases: [(&[&str], i32); 5] = [
            (&["sh", "-c", "exit 0"], 0),
            (&["sh", "-c", "exit 3"], 3),
            (&["sh", "-c", "kill -KILL $$"], 255),
            (&["/does/not/exist"], 1),
            (&[], 1),
        ];
        for (args, want) in cases {
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            let (_tx, rx) = mpsc::unbounded_channel();
            assert_eq!(run_in_process(&args, rx).await, want, "args {args:?}");
        }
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
        let child = tokio::spawn(async move { run_in_process(&args, rx).await });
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
