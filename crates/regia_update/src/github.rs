// SPDX-License-Identifier: MPL-2.0
//! Releases of a GitHub repository as a [`ReleaseSource`] (feature `github`).
//!
//! The source lists the repository's newest 20 releases through the REST API (newest first), takes the first that
//! is not a draft and has the manifest asset, and fetches that asset through its API URL. A private repository
//! needs a [`Credential`] for the API origin; the API answers an asset request with a redirect to its storage
//! host, and the credential is not sent there. Artifacts are downloaded through the API URL of the release asset
//! that has the artifact's file name, so a private release downloads with the same credential; the signed SHA-256
//! decides whether the bytes are right, the credential only grants access.
//!
//! The API base, repository and manifest asset name are the game's: there is no default for any of them.

use std::sync::Mutex;

use serde::Deserialize;

use crate::fetch::{Credential, FetchError, Http, ReleaseSource};
use crate::manifest::{Artifact, MAX_ENVELOPE};

/// How many releases one list request asks for (the API's newest first).
pub const PER_PAGE: u32 = 20;

/// The largest release list accepted.
const MAX_API_BODY: u64 = 2 * 1024 * 1024;

/// The media type of the REST API's JSON answers.
const API_JSON: &str = "application/vnd.github+json";

/// The REST API version the list request names.
const API_VERSION: &str = "2022-11-28";

/// The releases of `repo` on the GitHub API at `api_base`.
#[derive(Debug)]
pub struct GitHubReleases {
    api_base: String,
    repo: String,
    manifest_asset: String,
    credential: Option<Credential>,
    /// `(file name, API URL)` of every asset of the release the last manifest came from.
    assets: Mutex<Vec<(String, String)>>,
    /// That release's tag.
    tag: Mutex<Option<String>>,
}

impl GitHubReleases {
    /// The releases of `repo` (`owner/name`) on the API at `api_base` (for example the public API's base URL, or a
    /// GitHub Enterprise server's `/api/v3` base), with the signed manifest uploaded as the asset
    /// `manifest_asset`. `credential` (for the API base's origin) is needed for a private repository.
    ///
    /// # Errors
    /// [`FetchError::Refused`] for an API base that does not parse, a repository name that is not `owner/name`,
    /// a manifest asset name with a `/`, or a credential for another origin.
    pub fn new(
        api_base: &str,
        repo: &str,
        manifest_asset: &str,
        credential: Option<Credential>,
    ) -> Result<Self, FetchError> {
        let api_base = api_base.trim_end_matches('/');
        regia_asset::content::HttpUrl::parse(api_base).map_err(|_| FetchError::Refused("API base".into()))?;
        if !repo_name_ok(repo) {
            return Err(FetchError::Refused("repository name".into()));
        }
        let asset_ok = !manifest_asset.is_empty()
            && manifest_asset.len() <= 255
            && manifest_asset
                .bytes()
                .all(|b| b.is_ascii_graphic() && b != b'/' && b != b'\\');
        if !asset_ok {
            return Err(FetchError::Refused("manifest asset name".into()));
        }
        if credential.as_ref().is_some_and(|c| !c.applies_to(api_base)) {
            return Err(FetchError::Refused("credential origin".into()));
        }
        Ok(Self {
            api_base: api_base.to_owned(),
            repo: repo.to_owned(),
            manifest_asset: manifest_asset.to_owned(),
            credential,
            assets: Mutex::new(Vec::new()),
            tag: Mutex::new(None),
        })
    }

    /// The tag of the release the last manifest came from.
    #[must_use]
    pub fn release_tag(&self) -> Option<String> {
        self.tag
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The API URL of the asset of the last release named like the last path segment of `artifact_url`.
    #[must_use]
    pub fn asset_for(&self, artifact_url: &str) -> Option<String> {
        let path = artifact_url.split(['?', '#']).next().unwrap_or("");
        let name = path.rsplit('/').next().filter(|name| !name.is_empty())?;
        self.assets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|(asset, _)| asset == name)
            .map(|(_, url)| url.clone())
    }

    fn assets_prefix(&self) -> String {
        format!("{}/repos/{}/releases/assets/", self.api_base, self.repo)
    }
}

impl ReleaseSource for GitHubReleases {
    /// A `404` from the release list is an error, not `None`: it is also what the API answers a request without
    /// access to a private repository, whereas a repository with no releases answers an empty list.
    fn manifest(&self, http: &Http) -> Result<Option<Vec<u8>>, FetchError> {
        let list_url = format!(
            "{}/repos/{}/releases?per_page={PER_PAGE}",
            self.api_base, self.repo
        );
        let headers = [("Accept", API_JSON), ("X-GitHub-Api-Version", API_VERSION)];
        let Some(body) = http.get_small(&list_url, &headers, self.credential.as_ref(), MAX_API_BODY)? else {
            return Err(FetchError::Status(404));
        };
        // A list that does not parse is an error, not an empty release list.
        let list: Vec<ApiRelease> = serde_json::from_slice(&body)
            .map_err(|_| FetchError::Offline("unreadable release list".into()))?;
        let Some(picked) = pick(list, &self.assets_prefix(), &self.manifest_asset) else {
            return Ok(None);
        };
        let Some((_, manifest_url)) = picked
            .assets
            .iter()
            .find(|(name, _)| *name == self.manifest_asset)
        else {
            return Ok(None);
        };
        let octets = [("Accept", "application/octet-stream")];
        let envelope = http.get_small(
            manifest_url,
            &octets,
            self.credential.as_ref(),
            MAX_ENVELOPE as u64,
        )?;
        if envelope.is_some() {
            *self.tag.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(picked.tag);
            *self
                .assets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = picked.assets;
        }
        Ok(envelope)
    }

    fn artifact_url(&self, artifact: &Artifact) -> String {
        self.asset_for(&artifact.url)
            .unwrap_or_else(|| artifact.url.clone())
    }

    fn artifact_headers(&self) -> Vec<(String, String)> {
        vec![("Accept".to_owned(), "application/octet-stream".to_owned())]
    }

    fn credential(&self) -> Option<&Credential> {
        self.credential.as_ref()
    }
}

/// One release of the API's list; unknown fields are ignored.
#[derive(Deserialize)]
struct ApiRelease {
    /// A release without the field counts as a draft.
    #[serde(default = "missing_is_draft")]
    draft: bool,
    #[serde(default)]
    tag_name: Option<String>,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
struct ApiAsset {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    url: Option<String>,
}

fn missing_is_draft() -> bool {
    true
}

struct Picked {
    tag: String,
    assets: Vec<(String, String)>,
}

/// The first non-draft release of the list (newest first) with a `manifest_asset`. Asset URLs that are not
/// `<assets_prefix><digits>` are dropped, so an odd answer cannot send the credential elsewhere. The list is read
/// into fixed types, not a generic JSON value, before anything in it is trusted.
fn pick(list: Vec<ApiRelease>, assets_prefix: &str, manifest_asset: &str) -> Option<Picked> {
    list.into_iter()
        .filter(|release| !release.draft)
        .find_map(|release| {
            let assets: Vec<(String, String)> = release
                .assets
                .into_iter()
                .filter_map(|asset| {
                    let (name, url) = (asset.name?, asset.url?);
                    let id = url.strip_prefix(assets_prefix)?;
                    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then_some((name, url))
                })
                .collect();
            assets
                .iter()
                .any(|(name, _)| name == manifest_asset)
                .then(|| Picked {
                    tag: release.tag_name.unwrap_or_default(),
                    assets,
                })
        })
}

/// `owner/name`, each part letters, digits, `-`, `_` and `.`, and neither part `.` or `..`.
#[must_use]
pub fn repo_name_ok(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let part_ok = |part: Option<&str>| {
        part.is_some_and(|p| {
            !p.is_empty()
                && p != "."
                && p != ".."
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
        })
    };
    part_ok(parts.next()) && part_ok(parts.next()) && parts.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repository_names_are_owner_slash_name() {
        for good in ["partner-game/partner-game", "a/b", "A_b.c/d-e"] {
            assert!(repo_name_ok(good), "{good}");
        }
        for bad in [
            "", "a", "a/", "/b", "a/b/c", "../b", "a/..", "a b/c", "a/b?x", "a/b#",
        ] {
            assert!(!repo_name_ok(bad), "{bad}");
        }
    }

    #[test]
    fn foreign_and_non_numeric_asset_urls_are_dropped() {
        let prefix = "https://api.example.test/repos/o/r/releases/assets/";
        let body = br#"[
            {"draft": false, "tag_name": "v2", "assets": [
                {"name": "m.json", "url": "https://elsewhere.test/repos/o/r/releases/assets/1"},
                {"name": "m.json", "url": "https://api.example.test/repos/o/r/releases/assets/1/../2"}
            ]},
            {"tag_name": "v1.5", "assets": [
                {"name": "m.json", "url": "https://api.example.test/repos/o/r/releases/assets/7"}
            ]},
            {"draft": false, "tag_name": "v1", "assets": [
                {"name": "m.json", "url": "https://api.example.test/repos/o/r/releases/assets/3"}
            ]}
        ]"#;
        let list: Vec<ApiRelease> = serde_json::from_slice(body).expect("a list");
        let picked = pick(list, prefix, "m.json").expect("a release");
        assert_eq!(picked.tag, "v1");
        assert_eq!(picked.assets, vec![("m.json".to_owned(), format!("{prefix}3"))]);
        assert!(serde_json::from_slice::<Vec<ApiRelease>>(b"{\"not\": \"a list\"}").is_err());
    }
}
