// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! In-process lifecycle: run the user's app as a child, forward signals to it, and return its
//! exit code.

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

/// Runs `args` as a child process, sends it each signal from `signals`, and returns its exit
/// code.
pub async fn run_in_process(args: &[String], mut signals: mpsc::UnboundedReceiver<i32>) -> i32 {
    let Some((program, rest)) = args.split_first() else {
        error!("datadog-init: no command to run");
        return 1;
    };
    let mut child = match Command::new(program).args(rest).spawn() {
        Ok(child) => child,
        Err(e) => {
            error!("datadog-init: could not start {program}: {e}");
            return 1;
        }
    };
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
