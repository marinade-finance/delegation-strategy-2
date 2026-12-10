use super::{firedancer_lineage, ReleaseEntry, ReleaseFetcher, ReleaseSource};
use crate::common::{retry_blocking, QuadraticBackoffStrategy};
use crate::validator_version::ValidatorVersion;
use anyhow::Context;
use jiff::Timestamp;
use log::{debug, info, warn};
use serde::Deserialize;
use std::time::Duration;

pub const GITHUB_API: &str = "https://api.github.com";
const PER_PAGE: usize = 100;
/// Enough for every release Agave has ever published; a higher count means the loop lost its exit.
const MAX_PAGES: usize = 30;
const FETCH_ATTEMPTS: usize = 3;

/// `None` means the lineage follows from the version numbering, not from the repository.
const REPOS: [(&str, Option<&str>); 2] = [
    ("anza-xyz/agave", Some("agave")),
    ("firedancer-io/firedancer", None),
];

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    published_at: Option<Timestamp>,
    #[serde(default)]
    draft: bool,
    html_url: Option<String>,
}

pub struct GithubFetcher {
    api_url: String,
    token: Option<String>,
    client: reqwest::blocking::Client,
}

/// A client GitHub accepts: it answers 403 to a request without a user agent.
pub fn github_client(timeout: Duration) -> reqwest::Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .user_agent("marinade-delegation-strategy")
        .timeout(timeout)
        .build()
}

impl GithubFetcher {
    pub fn new(api_url: String, token: Option<String>) -> anyhow::Result<Self> {
        Ok(Self {
            api_url,
            token,
            client: github_client(Duration::from_secs(super::HTTP_TIMEOUT_S))?,
        })
    }

    fn fetch_page(&self, repo: &str, page: usize) -> anyhow::Result<Vec<GithubRelease>> {
        let url = format!(
            "{}/repos/{repo}/releases?per_page={PER_PAGE}&page={page}",
            self.api_url
        );
        let mut request = self.client.get(&url);
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        request
            .send()?
            .error_for_status()?
            .json()
            .with_context(|| format!("decoding {url}"))
    }

    fn fetch_repo(&self, repo: &str, lineage: Option<&str>) -> anyhow::Result<Vec<ReleaseEntry>> {
        let mut entries = Vec::new();
        let mut truncated = true;

        for page in 1..=MAX_PAGES {
            let releases = retry_blocking(
                || self.fetch_page(repo, page),
                QuadraticBackoffStrategy::iter_durations(FETCH_ATTEMPTS),
                |err, attempt, backoff| {
                    warn!("Failed to fetch {repo} releases page {page} (attempt {attempt}), retrying in {backoff:?}: {err:#}")
                },
            )?;
            let page_size = releases.len();

            for release in releases {
                if release.draft {
                    continue;
                }
                let Ok(version) = release.tag_name.parse::<ValidatorVersion>() else {
                    // Tags that are not a client version at all: tooling releases, milestone tags,
                    // and the odd `fdctl-` style tag.
                    debug!("Skipping {repo} tag {}", release.tag_name);
                    continue;
                };
                let Some(released_at) = release.published_at else {
                    // Nothing to place in an epoch, and storing it would blank a timestamp a
                    // previous run had.
                    debug!(
                        "Skipping {repo} tag {} with no publish time",
                        release.tag_name
                    );
                    continue;
                };

                entries.push(ReleaseEntry {
                    client_lineage: lineage
                        .unwrap_or_else(|| firedancer_lineage(&version))
                        .to_string(),
                    client_version: version,
                    feature_gate_epoch: None,
                    released_at: Some(released_at),
                    sfdp_floor_epoch: None,
                    release_url: release.html_url,
                    source: ReleaseSource::Github,
                });
            }

            if page_size < PER_PAGE {
                truncated = false;
                break;
            }
        }

        if truncated {
            warn!("Stopped at {MAX_PAGES} pages of {repo} releases, the older ones are missing");
        }

        info!("Fetched {} releases from {repo}", entries.len());

        Ok(entries)
    }
}

impl ReleaseFetcher for GithubFetcher {
    fn fetch(&self) -> anyhow::Result<Vec<ReleaseEntry>> {
        let mut entries = Vec::new();
        for (repo, lineage) in REPOS {
            entries.extend(self.fetch_repo(repo, lineage)?);
        }
        Ok(entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(secs: i64, nanos: u32) -> Timestamp {
        Timestamp::from_nanosecond(secs as i128 * 1_000_000_000 + nanos as i128).unwrap()
    }

    #[test]
    fn github_published_at_decodes() {
        let releases: Vec<GithubRelease> = serde_json::from_str(
            r#"[
                {"tag_name": "v2.0.0", "published_at": "2024-01-01T00:00:00Z", "draft": false, "html_url": null},
                {"tag_name": "v2.0.1", "published_at": null, "draft": false, "html_url": null}
            ]"#,
        )
        .unwrap();
        assert_eq!(releases[0].published_at, Some(ts(1_704_067_200, 0)));
        assert_eq!(releases[1].published_at, None);
    }
}
