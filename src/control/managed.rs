//! Stdout and stderr for processes started by DeployDeck.
use crate::{discovery::augmented_path, storage::Storage};
use anyhow::{bail, Context, Result};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::{Child, Command};

pub const LIMIT_SETTING: &str = "limit_managed_logs";
pub const ROTATOR: &str = "/usr/sbin/rotatelogs";

fn open_append(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("Could not open managed log")?;
    if !file.metadata()?.is_file() {
        bail!("Invalid managed log file");
    }
    Ok(file)
}

pub fn rolling_path(path: &Path) -> PathBuf {
    path.with_extension("rolling").join("current.log")
}

pub fn open(storage: &Storage, id: &str) -> Result<File> {
    let path = storage.managed_log_path(id);
    if !storage.get_bool_setting(LIMIT_SETTING, false) {
        return open_append(&path);
    }
    // The platform logger must outlive this app and any short-lived MCP session.
    // EOF from the service closes the logger. No polling or copy-truncate window.
    let (writer, mut child) = open_rolling(&path)?;
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(writer)
}

fn open_rolling(path: &Path) -> Result<(File, Child)> {
    let dir = path.with_extension("rolling");
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    }
    let info = dir.symlink_metadata()?;
    if !info.is_dir() || info.mode() & 0o077 != 0 || info.uid() != unsafe { libc::geteuid() } {
        bail!("Expected a private directory for rolling logs");
    }
    // Only these new files are rotated. Preserve any existing unbounded log.
    // Reject aliases to other files before the system utility may truncate one.
    let link = match rolling_path(path).symlink_metadata() {
        Ok(m) if m.is_file() => Some(m),
        Ok(_) => bail!("Invalid rolling log link"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    for name in ["output", "output.1"] {
        let meta = open_append(&dir.join(name))?.metadata()?;
        let linked = link
            .as_ref()
            .is_some_and(|m| m.dev() == meta.dev() && m.ino() == meta.ino());
        if meta.nlink() != 1 + u64::from(linked) {
            bail!("Unexpected hard link in rolling log directory");
        }
    }
    let (reader, writer) = io::pipe()?;
    let mut cmd = Command::new(ROTATOR);
    cmd.current_dir(dir)
        .env("PATH", augmented_path())
        .args(["-n", "2", "-L", "current.log", "output", "5M"])
        .stdin(reader)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.as_std_mut().process_group(0);
    let child = cmd
        .spawn()
        .context("Could not start the macOS log rotation utility")?;
    Ok((File::from(OwnedFd::from(writer)), child))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[tokio::test]
    async fn rotation_bounds_new_output_and_leaves_existing_files_intact() {
        let dir = std::env::temp_dir().join(format!("deploydeck-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let log = dir.join("service.log");
        fs::write(&log, "existing history").unwrap();
        let (mut writer, mut child) = open_rolling(&log).unwrap();
        let block = [b'x'; 65536];
        for _ in 0..256 {
            writer.write_all(&block).unwrap();
        }
        writer.write_all(b"latest").unwrap();
        drop(writer);
        assert!(child.wait().await.unwrap().success());
        let folder = log.with_extension("rolling");
        for file in ["output", "output.1"] {
            let size = folder.join(file).metadata().unwrap().len();
            assert!((1..=(5 * 1024 * 1024 + 65536)).contains(&size));
        }
        assert!(fs::read(rolling_path(&log)).unwrap().ends_with(b"latest"));
        let (mut writer, mut child) = open_rolling(&log).unwrap();
        writer.write_all(b"restarted").unwrap();
        drop(writer);
        assert!(child.wait().await.unwrap().success());
        assert!(fs::read(rolling_path(&log))
            .unwrap()
            .ends_with(b"restarted"));
        assert_eq!(fs::read_to_string(&log).unwrap(), "existing history");

        fs::remove_file(folder.join("output")).unwrap();
        std::os::unix::fs::symlink(&log, folder.join("output")).unwrap();
        assert!(open_rolling(&log).is_err());
        fs::remove_file(folder.join("output")).unwrap();
        fs::hard_link(&log, folder.join("output")).unwrap();
        assert!(open_rolling(&log).is_err());
        assert_eq!(fs::read_to_string(&log).unwrap(), "existing history");
        fs::remove_dir_all(dir).unwrap();
    }
}
