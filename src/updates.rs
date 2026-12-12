//! App-only updates. The CLI and MCP modes never start a release check.
mod install;
mod release;

use anyhow::{ensure, Context, Result};
use chrono::Utc;
use release::Release;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

#[derive(Clone, Copy, Default, PartialEq, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    #[default]
    Idle,
    Checking,
    Checked,
    Installing,
    Error,
}

#[derive(Debug, Default, PartialEq, Clone)]
enum Location {
    #[default]
    Manual,
    Homebrew,
    Standalone(PathBuf),
}

fn classify(exe: &Path, home: Option<&Path>, caskrooms: &[PathBuf]) -> Location {
    if !exe.ends_with("DeployDeck.app/Contents/MacOS/deploydeck") {
        return Location::Manual;
    }
    let Some(bundle) = exe.ancestors().nth(3) else {
        return Location::Manual;
    };
    let applications = Path::new("/Applications/DeployDeck.app");
    let user_app = home.map(|h| h.join("Applications/DeployDeck.app"));
    let standard = bundle == applications || user_app.as_deref() == Some(bundle);
    if caskrooms.iter().any(|room| {
        let cask = room.join("deploydeck");
        bundle.starts_with(&cask) || (standard && cask.is_dir())
    }) {
        return Location::Homebrew;
    }
    if standard && !bundle.is_symlink() && !bundle.join("Contents/_MASReceipt").exists() {
        return Location::Standalone(bundle.to_owned());
    }
    Location::Manual
}

fn location() -> Location {
    let Ok(exe) = std::env::current_exe() else {
        return Location::Manual;
    };
    let mut rooms = vec![
        PathBuf::from("/opt/homebrew/Caskroom"),
        PathBuf::from("/usr/local/Caskroom"),
    ];
    if let Some(prefix) = std::env::var_os("HOMEBREW_PREFIX") {
        rooms.push(PathBuf::from(prefix).join("Caskroom"));
    }
    if let Some(room) = std::env::var_os("HOMEBREW_CASKROOM") {
        rooms.push(PathBuf::from(room));
    }
    classify(&exe, dirs::home_dir().as_deref(), &rooms)
}

#[derive(Debug, Serialize)]
pub struct Status {
    current_version: &'static str,
    pub available_version: Option<String>,
    release_url: Option<String>,
    method: &'static str,
    pub phase: Phase,
    error: Option<String>,
    checked_at: Option<String>,
}

#[derive(Default)]
struct State {
    release: Option<Release>,
    location: Location,
    phase: Phase,
    error: Option<String>,
    checked_at: Option<String>,
}

impl State {
    fn status(&self) -> Status {
        let release = self.release.as_ref();
        Status {
            current_version: env!("CARGO_PKG_VERSION"),
            available_version: release.map(|r| r.version.clone()),
            release_url: release.map(Release::notes),
            method: match self.location {
                Location::Homebrew => "homebrew",
                Location::Standalone(_) if release.is_none_or(Release::installable) => "standalone",
                _ => "manual",
            },
            phase: self.phase,
            error: self.error.clone(),
            checked_at: self.checked_at.clone(),
        }
    }

    fn begin_check(&mut self) -> bool {
        if matches!(self.phase, Phase::Checking | Phase::Installing) {
            return false;
        }
        self.phase = Phase::Checking;
        self.error = None;
        true
    }

    fn begin_install(&mut self, version: &str) -> Result<(PathBuf, Release)> {
        ensure!(
            !matches!(self.phase, Phase::Checking | Phase::Installing),
            "An update is already in progress."
        );
        let Location::Standalone(path) = &self.location else {
            anyhow::bail!("This copy of DeployDeck must be updated separately.");
        };
        let release = self
            .release
            .as_ref()
            .filter(|r| r.version == version && r.installable())
            .context("The selected release changed. Check for updates again.")?;
        self.phase = Phase::Installing;
        self.error = None;
        Ok((path.clone(), release.clone()))
    }

    fn fail(&mut self, error: &anyhow::Error) {
        self.phase = Phase::Error;
        self.error = Some(error.to_string());
    }
}

#[derive(Default)]
pub struct Updater {
    state: Mutex<State>,
    tray_only: bool,
}

impl Updater {
    pub fn new(tray_only: bool) -> Self {
        Self {
            tray_only,
            ..Self::default()
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn status(&self) -> Status {
        self.state().status()
    }

    pub async fn check(&self, changed: impl Fn()) -> Status {
        {
            let mut state = self.state();
            if !state.begin_check() {
                return state.status();
            }
        }
        changed();
        let (source, latest) =
            tokio::join!(tokio::task::spawn_blocking(location), Release::latest());
        let status = {
            let mut state = self.state();
            state.location = source.unwrap_or_default();
            match latest {
                Ok(release) => {
                    state.checked_at = Some(Utc::now().to_rfc3339());
                    state.release = release;
                    state.phase = Phase::Checked;
                }
                Err(error) => state.fail(&error),
            }
            state.status()
        };
        changed();
        status
    }

    pub async fn install(&self, version: &str, changed: impl Fn()) -> Result<()> {
        // The webview supplies only the version it displayed for confirmation.
        // The package, checksum and destination always come from Rust.
        let (path, release) = self.state().begin_install(version)?;
        changed();
        let tray_only = self.tray_only;
        let result = async {
            let archive = release.verified_archive().await?;
            tokio::task::spawn_blocking(move || {
                ensure!(
                    location() == Location::Standalone(path.clone()),
                    "Installation location changed. Check for updates again."
                );
                install::install(&path, &release.version, &archive, tray_only)
            })
            .await?
        }
        .await;
        if let Err(error) = result {
            self.state().fail(&error);
            changed();
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn homebrew_wins_over_a_standard_bundle_location() {
        let temp = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let bundle = temp.join("Applications/DeployDeck.app");
        let exe = bundle.join("Contents/MacOS/deploydeck");
        let rooms = [temp.join("Caskroom")];
        assert_eq!(
            classify(&exe, Some(&temp), &rooms),
            Location::Standalone(bundle.clone())
        );
        assert_eq!(classify(&exe, None, &rooms), Location::Manual);
        assert_eq!(
            classify(&temp.join("target/debug/deploydeck"), Some(&temp), &rooms),
            Location::Manual
        );
        std::fs::create_dir_all(bundle.join("Contents/_MASReceipt")).unwrap();
        assert_eq!(classify(&exe, Some(&temp), &rooms), Location::Manual);
        std::fs::remove_dir_all(&bundle).unwrap();
        std::fs::create_dir_all(rooms[0].join("deploydeck")).unwrap();
        assert_eq!(classify(&exe, Some(&temp), &rooms), Location::Homebrew);
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn simultaneous_checks_and_unconfirmed_installs_cannot_race() {
        let mut s = State::default();
        assert!(s.begin_install("1.2.3").is_err());
        assert!(s.begin_check());
        assert!(!s.begin_check());
        assert!(s.begin_install("1.2.3").is_err());
        s.fail(&anyhow::anyhow!("offline"));
        assert_eq!(s.status().phase, Phase::Error);
        assert!(s.begin_check());
        assert!(s.status().error.is_none());
        s.phase = Phase::Installing;
        assert!(!s.begin_check());
    }
}
