//! Bounded, cancellable subprocess execution. The caller constructs an explicit
//! executable and argument array; there is no shell in the production path.
use anyhow::{bail, Context, Result};
use nix::{
    sys::signal::{killpg, Signal},
    unistd::Pid,
};
use std::{process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

const MAX_STDOUT: u64 = 8 * 1024 * 1024;
const MAX_STDERR: u64 = 64 * 1024;
/// Characters of stderr kept in an error message (the tail is the useful part).
const STDERR_TAIL: usize = 600;

struct GroupGuard {
    pgid: Pid,
    armed: bool,
}
impl GroupGuard {
    fn kill(&mut self) {
        if self.armed {
            // The child is in a newly-created process group, never the caller's.
            let _ = killpg(self.pgid, Signal::SIGKILL);
            self.armed = false;
        }
    }
}
impl Drop for GroupGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Last characters of a diagnostic stream, on one line, without control characters.
pub fn tail(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let clean: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let clean = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = clean.chars().count();
    if count <= STDERR_TAIL {
        clean
    } else {
        format!(
            "…{}",
            clean.chars().skip(count - STDERR_TAIL).collect::<String>()
        )
    }
}

pub async fn run_bounded(mut cmd: Command, limit: Duration, stage: &str) -> Result<Vec<u8>> {
    cmd.process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("{stage} could not start"))?;
    let pid = child.id().context("Started child has no PID")?;
    let mut guard = GroupGuard {
        pgid: Pid::from_raw(i32::try_from(pid)?),
        armed: true,
    };
    let stdout = child.stdout.take().context("Missing child stdout")?;
    let stderr = child.stderr.take().context("Missing child stderr")?;
    let read_out = async {
        let mut output = Vec::new();
        stdout.take(MAX_STDOUT + 1).read_to_end(&mut output).await?;
        if output.len() as u64 > MAX_STDOUT {
            return Err(std::io::Error::other("Subprocess output exceeded limit"));
        }
        Ok::<Vec<u8>, std::io::Error>(output)
    };
    // stderr is fully drained so a chatty child never blocks on a full pipe;
    // only its last MAX_STDERR bytes are kept, because errors come at the end.
    let read_err = async {
        let mut stderr = stderr;
        let mut output = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = stderr.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            output.extend_from_slice(&buf[..n]);
            if output.len() as u64 > 2 * MAX_STDERR {
                output.drain(..output.len() - MAX_STDERR as usize);
            }
        }
        Ok::<Vec<u8>, std::io::Error>(output)
    };
    let result = timeout(limit, async {
        tokio::try_join!(child.wait(), read_out, read_err)
    })
    .await;
    match result {
        Ok(Ok((status, output, errors))) => {
            // Do not assume a failed Compose parent terminated its plugin.
            if status.success() {
                guard.armed = false;
                return Ok(output);
            }
            guard.kill();
            let detail = tail(&errors);
            if detail.is_empty() {
                bail!("{stage} failed (exit {:?})", status.code())
            }
            bail!("{stage} failed (exit {:?}): {detail}", status.code())
        }
        other => {
            guard.kill();
            let _ = timeout(Duration::from_secs(5), child.wait()).await;
            match other {
                Err(_) => bail!("{stage} timed out; subprocess group terminated"),
                Ok(Err(_)) => bail!("{stage} output/wait failed; subprocess group terminated"),
                _ => unreachable!(),
            }
        }
    }
}
