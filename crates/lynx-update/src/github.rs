use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use lynx_client::Client;

use crate::archive::{unpack, verify};
use crate::error::{UpdateError, UpdateResult};
use crate::{Manifest, Release, Version};

/// The most a release download may be.
pub const MAX_DOWNLOAD: usize = 256 * 1024 * 1024;

/// Releases published on GitHub by the release workflow.
///
/// Each release carries three assets: `lynx-vX.Y.Z.tar.gz`, its `.sha256`,
/// and the `framework.json` inside it, published on its own so an
/// application without one can fetch the manifest of its version without
/// downloading the whole release. The archive is checked against the
/// checksum before it is unpacked; a mismatch stops the update.
pub struct GithubSource {
    client: Client,
    repository: String,
    /// version => asset name => download URL
    assets: Mutex<HashMap<Version, HashMap<String, String>>>,
}

impl GithubSource {
    pub const REPOSITORY: &'static str = "laikait/lynx";

    pub const API: &'static str = "https://api.github.com/repos/";

    /// From [`REPOSITORY`](Self::REPOSITORY), through `client` (so its hooks
    /// see the requests, and a test can fake them).
    pub fn new(client: &Client) -> Self {
        Self::with_repository(client, Self::REPOSITORY)
    }

    pub fn with_repository(client: &Client, repository: &str) -> Self {
        // GitHub sends every download to its CDN: the client follows that. A
        // release is larger than the client's usual limit, and slower.
        let client = client.timeout(Duration::from_secs(120)).retry(1).max_body(MAX_DOWNLOAD);
        Self {
            client,
            repository: repository.to_owned(),
            assets: Mutex::new(HashMap::new()),
        }
    }

    pub fn describe(&self) -> String {
        format!("github.com/{}", self.repository)
    }

    pub async fn latest(&self) -> UpdateResult<Version> {
        self.release("latest").await
    }

    /// Download, verify and unpack `version` under `work`.
    pub async fn fetch(&self, version: Version, work: &Path) -> UpdateResult<Release> {
        let assets = self.assets_of(version).await?;
        let name = archive_name(version);
        let what = format!("{} v{version}", self.describe());
        let archive_url = assets
            .get(&name)
            .ok_or_else(|| UpdateError::download(&what, &format!("it has no {name}")))?;
        let sum_url = assets
            .get(&format!("{name}.sha256"))
            .ok_or_else(|| UpdateError::download(&what, "it has no checksum"))?;
        let bytes = self.get(archive_url).await?;
        let checksum = String::from_utf8_lossy(&self.get(sum_url).await?).into_owned();
        verify(&bytes, &checksum, &name)?;
        fs::create_dir_all(work).map_err(|e| UpdateError::unwritable(&work.display().to_string(), e))?;
        let archive = work.join(&name);
        fs::write(&archive, &bytes).map_err(|e| UpdateError::unwritable(&archive.display().to_string(), e))?;
        let release = Release::open(&unpack(&archive, &work.join("release"))?)?;
        match release.manifest.version == version {
            true => Ok(release),
            false => Err(UpdateError::version_mismatch(
                &version.to_string(),
                &release.manifest.version.to_string(),
            )),
        }
    }

    /// The manifest `version` shipped with, without fetching the whole
    /// release; `None` if there is none to be had.
    pub async fn manifest(&self, version: Version) -> Option<Manifest> {
        let assets = self.assets_of(version).await.ok()?;
        let url = assets.get(Manifest::FILE)?;
        let json = self.get(url).await.ok()?;
        Manifest::from_json(
            &String::from_utf8_lossy(&json),
            &format!("{} v{version}", self.describe()),
        )
        .ok()
    }

    /// The version of the release at `latest` or `tags/vX.Y.Z`, remembering its assets.
    async fn release(&self, which: &str) -> UpdateResult<Version> {
        let url = format!("{}{}/releases/{which}", Self::API, self.repository);
        let body = self.get(&url).await?;
        let data: serde_json::Value =
            serde_json::from_slice(&body).map_err(|_| UpdateError::download(&url, "the answer is not JSON"))?;
        let version = data
            .get("tag_name")
            .and_then(serde_json::Value::as_str)
            .and_then(Version::parse)
            .ok_or_else(|| UpdateError::download(&url, "it names no version tag"))?;
        let assets = data
            .get("assets")
            .and_then(serde_json::Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|a| {
                        Some((
                            a.get("name")?.as_str()?.to_owned(),
                            a.get("browser_download_url")?.as_str()?.to_owned(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.assets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(version, assets);
        Ok(version)
    }

    async fn assets_of(&self, version: Version) -> UpdateResult<HashMap<String, String>> {
        let known = |s: &Self| {
            s.assets
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&version)
                .cloned()
        };
        if let Some(assets) = known(self) {
            return Ok(assets);
        }
        let found = self.release(&format!("tags/v{version}")).await?;
        if found != version {
            return Err(UpdateError::version_mismatch(&version.to_string(), &found.to_string()));
        }
        Ok(known(self).unwrap_or_default())
    }

    async fn get(&self, url: &str) -> UpdateResult<Vec<u8>> {
        let response = self
            .client
            .get(url)
            .header("accept", "application/vnd.github+json, application/octet-stream")
            .send()
            .await
            .map_err(|e| UpdateError::download(url, &e.to_string()))?;
        match response.status().as_u16() {
            200 => Ok(response.bytes().to_vec()),
            status => Err(UpdateError::download(url, &format!("HTTP {status}"))),
        }
    }
}

/// `lynx-v1.2.3.tar.gz`
pub fn archive_name(version: Version) -> String {
    format!("lynx-v{version}.tar.gz")
}
