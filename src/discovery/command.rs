//! Synchronous command capture with bounded output and a shared deadline.

use super::augmented_path;
use std::collections::VecDeque;
use std::io::{self, PipeReader, PipeWriter, Read};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

pub(crate) fn run_probe(program: &str, args: &[&str], deadline: Instant) -> io::Result<Output> {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let (out, out_writer) = io::pipe()?;
    let (err, err_writer) = io::pipe()?;
    let status = run(
        program,
        args,
        deadline,
        (out_writer, err_writer),
        [out, err],
        |idx, bytes| {
            let (target, limit) = if idx == 0 {
                (&mut stdout, 8 * 1024 * 1024)
            } else {
                (&mut stderr, 64 * 1024)
            };
            if target.len() + bytes.len() > limit {
                return Err(io::Error::other("Probe output exceeds limit"));
            }
            target.extend_from_slice(bytes);
            Ok(())
        },
    )?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// A single pipe preserves interleaved stdout/stderr ordering for log tails.
pub(crate) fn run_merged(
    program: &str,
    args: &[&str],
    deadline: Instant,
    max_bytes: usize,
) -> io::Result<(ExitStatus, VecDeque<u8>)> {
    let mut tail = VecDeque::new();
    let (reader, writer) = io::pipe()?;
    let status = run(
        program,
        args,
        deadline,
        (writer.try_clone()?, writer),
        [reader],
        |_, bytes| {
            let bytes = &bytes[bytes.len().saturating_sub(max_bytes)..];
            tail.drain(..(tail.len() + bytes.len()).saturating_sub(max_bytes));
            tail.extend(bytes);
            Ok(())
        },
    )?;
    Ok((status, tail))
}

// Start a new process group so a timed-out helper cannot leave its own children
// holding pipes open. No polling thread or async runtime is needed by the CLI.
fn run<const N: usize>(
    program: &str,
    args: &[&str],
    deadline: Instant,
    writers: (PipeWriter, PipeWriter),
    readers: [PipeReader; N],
    store: impl FnMut(usize, &[u8]) -> io::Result<()>,
) -> io::Result<ExitStatus> {
    remaining(deadline)?;
    let mut child = Command::new(program)
        .args(args)
        .env("PATH", augmented_path())
        .stdin(Stdio::null())
        .stdout(writers.0)
        .stderr(writers.1)
        .process_group(0)
        .spawn()?;
    let result = collect(&mut child, deadline, readers, store);
    if result.is_err() {
        // SAFETY: process_group(0) created a fresh process group led by this
        // child. It hasn't been reaped, so its PID cannot have been reused.
        let group = child.id() as libc::pid_t;
        if group > 1 {
            unsafe { libc::kill(-group, libc::SIGKILL) };
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}

fn collect<const N: usize>(
    child: &mut Child,
    deadline: Instant,
    mut readers: [PipeReader; N],
    mut store: impl FnMut(usize, &[u8]) -> io::Result<()>,
) -> io::Result<ExitStatus> {
    let mut fds = readers.each_ref().map(|reader| libc::pollfd {
        fd: reader.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    });
    // Drain both pipes concurrently. Reading either to EOF first can deadlock
    // against a tool blocked on a full pipe for the other stream.
    let mut buf = [0; 16 * 1024];
    while fds.iter().any(|fd| fd.fd >= 0) {
        let timeout = remaining(deadline)?.as_millis().clamp(1, i32::MAX as u128) as i32;
        // SAFETY: fds contains N initialized pollfd entries, and their pipe
        // handles remain open here. Negative descriptors are ignored by poll.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        for (idx, fd) in fds.iter_mut().enumerate() {
            if fd.revents == 0 || fd.fd < 0 {
                continue;
            }
            match readers[idx].read(&mut buf) {
                Ok(0) => fd.fd = -1,
                Ok(len) => store(idx, &buf[..len])?,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
    }
    // A process may close its streams before exiting. Even then the deadline
    // applies. Normally try_wait succeeds immediately after the last EOF.
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        std::thread::sleep(remaining(deadline)?.min(Duration::from_millis(1)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drains_both_pipes_and_preserves_exit_status() {
        let result = run_probe(
            "/bin/sh",
            &[
                "-c",
                "head -c 60000 /dev/zero >&2; head -c 200000 /dev/zero; exit 7",
            ],
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(result.status.code(), Some(7));
        assert_eq!(result.stdout.len(), 200_000);
        assert_eq!(result.stderr.len(), 60_000);
    }

    #[test]
    fn merged_output_keeps_the_latest_bytes_in_write_order() {
        let (status, mut tail) = run_merged(
            "/bin/sh",
            &[
                "-c",
                "head -c 90000 /dev/zero; printf before; printf middle >&2; printf after",
            ],
            Instant::now() + Duration::from_secs(5),
            13,
        )
        .unwrap();
        assert!(status.success());
        assert_eq!(tail.make_contiguous(), b"remiddleafter");
    }

    #[test]
    fn times_out_while_waiting_for_a_grandchild_or_after_eof() {
        for command in ["sleep 30 & exit 0", "exec >/dev/null 2>&1; exec sleep 30"] {
            let start = Instant::now();
            let result = run_probe(
                "/bin/sh",
                &["-c", command],
                start + Duration::from_millis(125),
            );
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
            assert!(start.elapsed() < Duration::from_secs(5));
        }
    }

    #[test]
    fn rejects_expired_probes_and_excessive_output_without_partial_results() {
        let result = run_probe("/nonexistent", &[], Instant::now() - Duration::from_secs(1));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        let result = run_probe(
            "/bin/sh",
            &["-c", "head -c 65537 /dev/zero >&2"],
            Instant::now() + Duration::from_secs(5),
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Other);
    }
}
