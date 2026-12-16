// Copyright 2025-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! In-process lifecycle: run the user's app as a child and return its exit code.

use tokio::process::Command;
use tracing::error;

/// Runs `args` as a child process and returns its exit code.
pub async fn run_in_process(args: &[String]) -> i32 {
    let Some((program, rest)) = args.split_first() else {
        error!("datadog-init: no command to run");
        return 1;
    };
    match Command::new(program).args(rest).status().await {
        Ok(status) => status.code().unwrap_or(1),
        Err(e) => {
            error!("datadog-init: could not start {program}: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            assert_eq!(run_in_process(&args).await, want, "args {args:?}");
        }
    }
}
