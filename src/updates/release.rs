//! GitHub release metadata is data, never a source of arbitrary download URLs.
use anyhow::{bail, ensure, Context, Result};
use reqwest::{Client, StatusCode, Url};
use semver::Version;
use serde::Deserialize;
use std::time::Duration;

const LATEST: &str = "https://api.github.com/repos/imsobluu/deploydeck/releases/latest";
const RELEASES: &str = "https://github.com/imsobluu/deploydeck/releases";

#[derive(Deserialize)]
struct Metadata {
    tag_name: String,
    draft: bool,
    prerelease: bool,
}

#[derive(Clone)]
pub(super) struct Release {
    pub version: String,
    tag: String,
}

impl Release {
    pub fn notes(&self) -> String {
        format!("{RELEASES}/tag/{}", self.tag)
    }

    pub async fn latest() -> Result<Option<Self>> {
        let client = client()?;
        let data = fetch(&client, LATEST, 1024 * 1024).await?;
        parse(&data, env!("CARGO_PKG_VERSION"))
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
    Ok(Some(Release {
        version: version.to_string(),
        tag,
    }))
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!("DeployDeck/", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(6))
        .build()?)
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

async fn fetch(client: &Client, url: &str, limit: usize) -> Result<Vec<u8>> {
    let timeout = Duration::from_secs(12);
    let request = |url: Url| async move {
        client.get(url).timeout(timeout).send().await.map_err(|_| {
            anyhow::anyhow!("Could not reach GitHub. Check your connection and try again.")
        })
    };
    let mut response = request(Url::parse(url)?).await?;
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
    fn require_complete_success_response() {
        for code in [206, 302, 304, 403, 404, 429, 500] {
            assert!(validate_response(StatusCode::from_u16(code).unwrap(), None, 1024).is_err());
        }
        assert!(validate_response(StatusCode::OK, Some(1025), 1024).is_err());
        assert!(validate_response(StatusCode::OK, None, 1024).is_ok());
    }
}
