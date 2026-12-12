//! GitHub release metadata is data, never a source of arbitrary download URLs.
use anyhow::{bail, ensure, Context, Result};
use reqwest::{header::LOCATION, Client, StatusCode, Url};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::time::Duration;

const LATEST: &str = "https://api.github.com/repos/imsobluu/deploydeck/releases/latest";
const RELEASES: &str = "https://github.com/imsobluu/deploydeck/releases";
const MAX_ARCHIVE: usize = 64 * 1024 * 1024;

#[derive(Deserialize)]
struct Metadata {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Clone, Deserialize)]
struct Asset {
    name: String,
    state: String,
    digest: Option<String>,
}

#[derive(Clone)]
pub(super) struct Release {
    pub version: String,
    tag: String,
    package: Option<(Asset, Asset)>,
}

impl Release {
    pub fn notes(&self) -> String {
        format!("{RELEASES}/tag/{}", self.tag)
    }

    pub fn installable(&self) -> bool {
        self.package.is_some()
    }

    pub async fn latest() -> Result<Option<Self>> {
        let client = client()?;
        let data = fetch(&client, LATEST, 1024 * 1024, false).await?;
        parse(&data, env!("CARGO_PKG_VERSION"))
    }

    pub async fn verified_archive(&self) -> Result<Vec<u8>> {
        let (zip, sums) = self
            .package
            .as_ref()
            .context("No compatible update package was published.")?;
        let client = client()?;
        let base = format!("{RELEASES}/download/{}", self.tag);
        let manifest = fetch(&client, &format!("{base}/{}", sums.name), 64 * 1024, true).await?;
        if let Some(digest) = &sums.digest {
            verify(
                &manifest,
                digest
                    .strip_prefix("sha256:")
                    .context("Unsupported checksum format.")?,
            )?;
        }
        let expected = checksum(&manifest, &zip.name)?;
        if let Some(digest) = &zip.digest {
            ensure!(
                digest
                    .strip_prefix("sha256:")
                    .is_some_and(|hash| hash.eq_ignore_ascii_case(expected)),
                "GitHub and the release manifest disagree about the update checksum."
            );
        }
        let archive = fetch(&client, &format!("{base}/{}", zip.name), MAX_ARCHIVE, true).await?;
        verify(&archive, expected)?;
        Ok(archive)
    }
}

fn parse(data: &[u8], current: &str) -> Result<Option<Release>> {
    let metadata: Metadata =
        serde_json::from_slice(data).context("GitHub returned incomplete release information.")?;
    ensure!(
        !metadata.draft && !metadata.prerelease,
        "GitHub returned an unpublished or prerelease build."
    );
    let tag = metadata.tag_name;
    ensure!(tag.len() <= 128, "Invalid release tag.");
    let version = Version::parse(tag.strip_prefix('v').unwrap_or(&tag))
        .context("Invalid release version.")?;
    ensure!(
        version.pre.is_empty(),
        "GitHub returned a prerelease version."
    );
    if !version.cmp_precedence(&Version::parse(current)?).is_gt() {
        return Ok(None);
    }
    let asset = |name: &str| {
        let mut matches = metadata
            .assets
            .iter()
            .filter(|a| a.name == name && a.state == "uploaded");
        let first = matches.next()?;
        matches.next().is_none().then(|| first.clone())
    };
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x86_64"
    };
    let zip = ["universal", arch]
        .iter()
        .find_map(|label| asset(&format!("DeployDeck-{version}-macos-{label}.zip")));
    let sums = asset("SHA256SUMS.txt").or_else(|| asset("SHA256SUMS"));
    Ok(Some(Release {
        version: version.to_string(),
        tag,
        package: zip.zip(sums),
    }))
}

fn checksum<'a>(data: &'a [u8], name: &str) -> Result<&'a str> {
    let mut matched = None;
    for line in std::str::from_utf8(data)?
        .lines()
        .filter(|s| !s.trim().is_empty())
    {
        let mut parts = line.split_ascii_whitespace();
        let hash = parts.next().context("Missing release checksum.")?;
        let file = parts.next().context("Missing checksum filename.")?;
        ensure!(
            parts.next().is_none()
                && hash.len() == 64
                && hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "Malformed release checksum."
        );
        if file.strip_prefix('*').unwrap_or(file) == name {
            ensure!(matched.is_none(), "Duplicate release checksums.");
            matched = Some(hash);
        }
    }
    matched.context("No release checksum for this update.")
}

fn verify(bytes: &[u8], expected: &str) -> Result<()> {
    ensure!(
        format!("{:x}", Sha256::digest(bytes)).eq_ignore_ascii_case(expected),
        "The downloaded update failed SHA-256 verification. The current app was left in place."
    );
    Ok(())
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!("DeployDeck/", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(6))
        .build()?)
}

fn asset_redirect(location: &str) -> Result<Url> {
    let url = Url::parse(location).context("Invalid release download redirect.")?;
    ensure!(
        url.scheme() == "https"
            && matches!(
                url.host_str(),
                Some("release-assets.githubusercontent.com" | "objects.githubusercontent.com")
            )
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "Refused an untrusted release download redirect."
    );
    Ok(url)
}

fn validate_response(status: StatusCode, length: Option<u64>, limit: usize) -> Result<()> {
    match status {
        StatusCode::OK => {}
        StatusCode::TOO_MANY_REQUESTS | StatusCode::FORBIDDEN => {
            bail!("GitHub refused the request. Try again later.")
        }
        StatusCode::NOT_FOUND => bail!("No published release or matching download was found."),
        _ => bail!(
            "Unexpected update response from GitHub (HTTP {}).",
            status.as_u16()
        ),
    }
    ensure!(
        length.is_none_or(|n| n <= limit as u64),
        "The update response is too large."
    );
    Ok(())
}

async fn fetch(client: &Client, url: &str, limit: usize, asset: bool) -> Result<Vec<u8>> {
    let timeout = Duration::from_secs(if limit == MAX_ARCHIVE { 45 } else { 12 });
    let request = |url: Url| async move {
        client.get(url).timeout(timeout).send().await.map_err(|_| {
            anyhow::anyhow!("Could not reach GitHub. Check your connection and try again.")
        })
    };
    let mut response = request(Url::parse(url)?).await?;
    // Only GitHub itself can choose one CDN hop. No redirects for metadata,
    // redirects between CDN endpoints, or URLs supplied by IPC.
    if asset && matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
        let value = response
            .headers()
            .get(LOCATION)
            .context("Missing download redirect.")?
            .to_str()?;
        response = request(asset_redirect(value)?).await?;
    }
    validate_response(response.status(), response.content_length(), limit)?;
    let mut bytes = Vec::with_capacity(response.content_length().unwrap_or_default() as usize);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("The update download was interrupted."))?
    {
        ensure!(
            chunk.len() <= limit - bytes.len(),
            "The update response is too large."
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn metadata(tag: &str, assets: &[&str]) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "tag_name":tag, "prerelease":false, "draft":false,
            "html_url":"https://example.invalid/",
            "assets":assets.iter().map(|name|json!({"name":name,"state":"uploaded","browser_download_url":"https://example.invalid/"})).collect::<Vec<_>>()
        })).unwrap()
    }

    #[test]
    fn only_newer_stable_versions_are_offered() {
        for tag in ["0.1.9", "v0.1.9", "v0.1.9+new", "0.0.99"] {
            assert!(parse(&metadata(tag, &[]), "0.1.9").unwrap().is_none());
        }
        for tag in ["v0.1.10", "1.0.0", "v0.2.0+123"] {
            let item = parse(&metadata(tag, &[]), "0.1.9").unwrap().unwrap();
            assert_eq!(item.notes(), format!("{RELEASES}/tag/{tag}"));
            assert!(!item.installable());
        }
        assert!(parse(&metadata("v1.0.0", &[]), "1.0.0-rc.2")
            .unwrap()
            .is_some());
        for tag in ["1.2", "vv1.2.3", "v1.2.3/../", "v2.0.0-rc.1"] {
            assert!(parse(&metadata(tag, &[]), "0.1.0").is_err());
        }
        assert!(parse(b"{}", "0.1.0").is_err());
    }

    #[test]
    fn choose_only_known_release_files_for_this_architecture() {
        let name = "DeployDeck-1.2.3-macos-universal.zip";
        let selected = |names: &[&str]| {
            parse(&metadata("v1.2.3", names), "0.1.0")
                .unwrap()
                .unwrap()
                .package
        };
        assert!(selected(&[name]).is_none());
        assert!(selected(&["other.zip", "SHA256SUMS"]).is_none());
        assert!(selected(&[name, "SHA256SUMS.txt"]).is_some());
        let native = if cfg!(target_arch = "aarch64") {
            "DeployDeck-1.2.3-macos-arm64.zip"
        } else {
            "DeployDeck-1.2.3-macos-x86_64.zip"
        };
        assert!(selected(&[native, "SHA256SUMS"]).is_some());
        assert_eq!(
            selected(&[native, name, "SHA256SUMS"]).unwrap().0.name,
            name
        );
    }

    #[test]
    fn only_confirmed_standalone_updates_can_start() {
        use super::super::{Location, Phase, State};
        let data = metadata(
            "v1.2.3",
            &["DeployDeck-1.2.3-macos-universal.zip", "SHA256SUMS.txt"],
        );
        let mut state = State {
            location: Location::Homebrew,
            release: parse(&data, "1.2.2").unwrap(),
            phase: Phase::Checked,
            ..State::default()
        };
        assert_eq!(state.status().method, "homebrew");
        assert!(state.begin_install("1.2.3").is_err());
        state.location = Location::Manual;
        assert!(state.begin_install("1.2.3").is_err());
        state.location = Location::Standalone("/Applications/DeployDeck.app".into());
        assert_eq!(state.status().method, "standalone");
        assert!(state.begin_install("1.2.2").is_err());
        assert_eq!(state.begin_install("1.2.3").unwrap().1.version, "1.2.3");
        assert!(state.begin_install("1.2.3").is_err());
        assert!(!state.begin_check());
    }

    #[test]
    fn checksums_are_exact_unique_and_verified() {
        let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        for sep in ["  ", " *"] {
            let text = format!("{hash}  other.zip\n{hash}{sep}app.zip\r\n");
            let expected = checksum(text.as_bytes(), "app.zip").unwrap();
            verify(b"abc", expected).unwrap();
            assert!(verify(b"changed", expected).is_err());
        }
        for bad in [
            format!("{hash}  ./app.zip"),
            format!("{hash}  app.zip\n{hash}  app.zip"),
            format!("{hash}  app.zip extra"),
            "bad  app.zip".into(),
            format!("{}  app.zip", "z".repeat(64)),
        ] {
            assert!(checksum(bad.as_bytes(), "app.zip").is_err());
        }
    }

    #[test]
    fn allow_only_a_trusted_cdn_and_a_complete_success_response() {
        assert!(
            asset_redirect("https://release-assets.githubusercontent.com/example?ticket=1").is_ok()
        );
        for url in [
            "//example.invalid",
            "https://objects.githubusercontent.com.example.invalid/",
            "https://objects.githubusercontent.com@other.invalid/",
            "http://objects.githubusercontent.com/",
            "https://user@objects.githubusercontent.com/",
            "https://objects.githubusercontent.com:8080/",
        ] {
            assert!(asset_redirect(url).is_err());
        }
        for code in [206, 302, 304, 403, 404, 429, 500] {
            assert!(validate_response(StatusCode::from_u16(code).unwrap(), None, 1024).is_err());
        }
        assert!(validate_response(StatusCode::OK, Some(1025), 1024).is_err());
        assert!(validate_response(StatusCode::OK, None, 1024).is_ok());
    }
}
