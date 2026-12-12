//! Installation runs on a blocking worker after the release ZIP passes SHA-256 verification.
use crate::discovery::run_probe;
use anyhow::{ensure, Context, Result};
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{self, Cursor, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use zip::ZipArchive;

const APP: &str = "DeployDeck.app";
const BINARY: &str = "Contents/MacOS/deploydeck";
const INFO: &str = "Contents/Info.plist";
const CODESIGN: &str = "/usr/bin/codesign";
const ARCH: &str = if cfg!(target_arch = "aarch64") {
    "arm64"
} else {
    "x86_64"
};

struct Staging {
    dir: PathBuf,
    keep: bool,
}

impl Staging {
    fn new(parent: &Path) -> Result<Self> {
        let dir = parent.join(format!(".deploydeck-{}", uuid::Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&dir).context(
            "Cannot stage this update beside DeployDeck. Check Applications folder permissions.",
        )?;
        Ok(Self { dir, keep: false })
    }

    fn activate(mut self, bundle: &Path, launch: impl FnOnce() -> Result<()>) -> Result<()> {
        let staged = self.dir.join(APP);
        exchange(bundle, &staged)
            .context("Could not replace DeployDeck. The original app is unchanged.")?;
        // From here until launch succeeds, the staged path is our only backup.
        self.keep = true;
        if let Err(error) = launch() {
            exchange(bundle, &staged).with_context(|| {
                format!(
                    "Could not relaunch or restore DeployDeck. The previous app is at {}.",
                    staged.display()
                )
            })?;
            self.keep = false;
            return Err(error.context("Could not relaunch DeployDeck. Restored the previous app."));
        }
        self.keep = false;
        Ok(())
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

fn exchange(a: &Path, b: &Path) -> io::Result<()> {
    let a = CString::new(a.as_os_str().as_bytes())?;
    let b = CString::new(b.as_os_str().as_bytes())?;
    // SAFETY: both C strings live through the call. macOS swaps both directory
    // entries in one transaction or leaves them untouched.
    if unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn unpack(archive: &[u8], staged: &Path) -> Result<()> {
    let mut zip = ZipArchive::new(Cursor::new(archive)).context("Invalid DeployDeck ZIP")?;
    ensure!(zip.len() <= 64, "Unexpected number of update files");
    // Use fixed destinations from the release packaging script. Neither ZIP paths,
    // permissions nor AppleDouble metadata are applied to the filesystem.
    for (name, limit) in [
        (INFO, 64 * 1024),
        (BINARY, 128 * 1024 * 1024),
        ("Contents/Resources/AppIcon.icns", 8 * 1024 * 1024),
        ("Contents/_CodeSignature/CodeResources", 1024 * 1024),
    ] {
        let entry = zip
            .by_name(&format!("{APP}/{name}"))
            .with_context(|| format!("Update is missing {name}"))?;
        let size = entry.size();
        ensure!(
            entry.is_file() && (1..=limit).contains(&size),
            "Invalid update file {name}"
        );
        let dest = staged.join(name);
        fs::create_dir_all(dest.parent().context("Missing destination folder")?)?;
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(if name == BINARY { 0o755 } else { 0o644 })
            .open(dest)?;
        ensure!(
            io::copy(&mut entry.take(size + 1), &mut file)? == size,
            "Wrong length for {name}"
        );
        file.sync_all()?;
    }
    Ok(())
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str().context("Invalid application path")
}

fn probe(tool: &str, args: &[&str]) -> Result<std::process::Output> {
    Ok(run_probe(
        tool,
        args,
        Instant::now() + Duration::from_secs(12),
    )?)
}

fn check_info(app: &Path, version: &str) -> Result<()> {
    let info = app.join(INFO);
    let output = probe(
        "/usr/bin/plutil",
        &["-convert", "json", "-o", "-", path_str(&info)?],
    )?;
    ensure!(output.status.success(), "Cannot inspect DeployDeck version");
    let plist: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    ensure!(
        plist["CFBundleIdentifier"] == "com.deploydeck.app"
            && plist["CFBundleExecutable"] == "deploydeck"
            && plist["CFBundlePackageType"] == "APPL"
            && plist["CFBundleShortVersionString"] == version,
        "Unexpected application or version. Reopen DeployDeck and check for updates again."
    );
    Ok(())
}

// A Developer ID installation must remain signed by the same Apple team, even
// when the release and its checksum are replaced together.
fn signing_requirement(signed: bool, details: &str) -> Result<String> {
    let mut requirement = String::from(r#"-R=identifier "com.deploydeck.app""#);
    if !signed {
        ensure!(
            details
                .trim_end()
                .ends_with(": code object is not signed at all"),
            "Could not inspect the current signature"
        );
    } else if !details.lines().any(|s| s == "Signature=adhoc") {
        let team = details
            .lines()
            .find_map(|s| s.strip_prefix("TeamIdentifier="))
            .filter(|id| id.len() == 10 && id.bytes().all(|c| c.is_ascii_alphanumeric()))
            .context("Cannot verify the current signing team. Update manually.")?;
        requirement.push_str(&format!(
            r#" and anchor apple generic and certificate leaf[subject.OU] = "{team}""#
        ));
    }
    Ok(requirement)
}

fn check_signature(installed: &Path, staged: &Path) -> Result<()> {
    let current = probe(
        CODESIGN,
        &["--display", "--verbose=2", path_str(installed)?],
    )?;
    let requirement = signing_requirement(
        current.status.success(),
        &String::from_utf8_lossy(&current.stderr),
    )?;
    let path = path_str(staged)?;
    ensure!(
        probe(CODESIGN, &["--display", "--architecture", ARCH, path])?
            .status
            .success(),
        "Update is unsigned or incompatible with this Mac. Update manually."
    );
    ensure!(
        probe(
            CODESIGN,
            &[
                "--verify",
                "--strict",
                "--deep",
                "--all-architectures",
                &requirement,
                path
            ]
        )?
        .status
        .success(),
        "The update signature or signing team could not be verified."
    );
    Ok(())
}

fn installed_id(app: &Path) -> Result<[(u64, u64, i64, i64); 3]> {
    fn identity(path: &Path, dir: bool) -> Result<(u64, u64, i64, i64)> {
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            if dir { meta.is_dir() } else { meta.is_file() },
            "Unexpected installation layout"
        );
        Ok((meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()))
    }
    Ok([
        identity(app, true)?,
        identity(&app.join(INFO), false)?,
        identity(&app.join(BINARY), false)?,
    ])
}

pub(super) fn install(bundle: &Path, version: &str, archive: &[u8], tray_only: bool) -> Result<()> {
    ensure!(
        bundle.is_absolute() && bundle.ends_with(APP),
        "Unexpected DeployDeck path"
    );
    // Two running copies must not both pass validation and swap the same installation.
    let lock = fs::File::open(bundle)?;
    lock.try_lock().context("Another update is in progress.")?;
    let original = installed_id(bundle)?;
    check_info(bundle, env!("CARGO_PKG_VERSION"))?;
    let stage = Staging::new(bundle.parent().context("Missing Applications folder")?)?;
    let replacement = stage.dir.join(APP);
    unpack(archive, &replacement)?;
    check_info(&replacement, version)?;
    check_signature(bundle, &replacement)?;
    ensure!(
        installed_id(bundle)? == original,
        "DeployDeck changed while preparing the update. Reopen it to continue."
    );
    stage.activate(bundle, || {
        let path = path_str(bundle)?;
        let mut args = vec!["-n", path];
        if tray_only {
            args.extend(["--args", "--tray-only"]);
        }
        ensure!(
            probe("/usr/bin/open", &args)?.status.success(),
            "macOS rejected the update"
        );
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    #[test]
    fn swaps_both_paths_and_restores_the_previous_app_if_launch_fails() {
        let root = Staging::new(&std::env::temp_dir()).unwrap();
        let app = root.dir.join(APP);
        fs::create_dir(&app).unwrap();
        fs::write(app.join("version"), "old").unwrap();
        let stage = Staging::new(&root.dir).unwrap();
        assert!(stage
            .activate(&app, || panic!("missing bundle launched"))
            .is_err());
        for succeed in [false, true] {
            let stage = Staging::new(&root.dir).unwrap();
            let candidate = stage.dir.join(APP);
            fs::create_dir(&candidate).unwrap();
            fs::write(candidate.join("version"), "new").unwrap();
            let result = stage.activate(&app, || {
                assert_eq!(fs::read_to_string(app.join("version"))?, "new");
                assert_eq!(fs::read_to_string(candidate.join("version"))?, "old");
                ensure!(succeed, "simulated launch failure");
                Ok(())
            });
            assert_eq!(result.is_ok(), succeed);
            assert_eq!(
                fs::read_to_string(app.join("version")).unwrap(),
                if succeed { "new" } else { "old" }
            );
            assert!(!candidate.parent().unwrap().exists());
        }
    }

    #[test]
    fn backup_survives_if_rollback_cannot_complete() {
        let root = Staging::new(&std::env::temp_dir()).unwrap();
        let app = root.dir.join(APP);
        let stage = Staging::new(&root.dir).unwrap();
        let backup = stage.dir.join(APP);
        fs::create_dir(&app).unwrap();
        fs::write(app.join("version"), "old").unwrap();
        fs::create_dir(&backup).unwrap();
        let result = stage.activate(&app, || {
            fs::remove_dir(&app)?;
            anyhow::bail!("simulated launch failure")
        });
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(backup.join("version")).unwrap(), "old");
    }

    #[test]
    fn staging_rejects_oversized_files_and_links_and_ignores_untrusted_paths() {
        let root = Staging::new(&std::env::temp_dir()).unwrap();
        for is_link in [false, true] {
            let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
            let options = SimpleFileOptions::default();
            zip.start_file("../outside", options).unwrap();
            zip.write_all(b"ignored").unwrap();
            if is_link {
                zip.add_symlink(format!("{APP}/{INFO}"), "../../outside", options)
                    .unwrap();
            } else {
                zip.start_file(format!("{APP}/{INFO}"), options).unwrap();
                zip.write_all(&vec![0; 65537]).unwrap();
            }
            let data = zip.finish().unwrap().into_inner();
            let stage = Staging::new(&root.dir).unwrap();
            let result = unpack(&data, &stage.dir.join(APP)).unwrap_err();
            assert!(result.to_string().contains("Invalid update file"));
            assert!(!root.dir.join("outside").exists());
        }
    }

    #[test]
    fn stale_or_locked_installations_cannot_update() {
        let root = Staging::new(&std::env::temp_dir()).unwrap();
        let app = root.dir.join(APP);
        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        fs::write(app.join(BINARY), "original").unwrap();
        fs::write(app.join(INFO), br#"{"CFBundleIdentifier":"com.deploydeck.app","CFBundleExecutable":"deploydeck","CFBundlePackageType":"APPL","CFBundleShortVersionString":"0.0.0"}"#).unwrap();
        let lock = fs::File::open(&app).unwrap();
        lock.try_lock().unwrap();
        let error = install(&app, "2.0.0", &[], false).unwrap_err();
        assert!(error.to_string().contains("in progress"));
        drop(lock);
        check_info(&app, "0.0.0").unwrap();
        let error = install(&app, "2.0.0", &[], false).unwrap_err();
        assert!(error
            .to_string()
            .contains("Unexpected application or version"));
        assert_eq!(fs::read_to_string(app.join(BINARY)).unwrap(), "original");
    }

    #[test]
    fn requires_the_same_apple_team_for_signed_apps() {
        let rule = signing_requirement(true, "TeamIdentifier=ABCDE12345").unwrap();
        assert!(rule.contains("anchor apple generic") && rule.contains("ABCDE12345"));
        assert!(signing_requirement(true, "TeamIdentifier=not set").is_err());
        assert!(signing_requirement(false, "access denied").is_err());
        let adhoc = signing_requirement(true, "Signature=adhoc\nTeamIdentifier=not set").unwrap();
        assert_eq!(
            adhoc,
            signing_requirement(false, "app: code object is not signed at all").unwrap()
        );
    }
}
