//! Help > Check for Updates: ask GitHub for the newest published release and
//! compare it with this build's version.
//!
//! Nothing here runs unless the user picks the menu item. The request goes to
//! the GitHub API for the repository named in Cargo's `repository` field, with
//! the same build-time User-Agent the tile fetcher sends. Drafts and
//! pre-releases are not "latest" to GitHub, so they are never offered.

use std::cmp::Ordering;
use std::time::Duration;

use serde::Deserialize;

/// This build's version, from Cargo.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The project's home, from Cargo's `repository` field.
pub const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");

/// The newest published release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// The version without the tag's leading `v`, e.g. `0.4.0`.
    pub version: String,
    /// The release's page on GitHub, where the downloads are.
    pub page_url: String,
}

/// What a check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    /// A release newer than this build is out.
    Newer(Release),
    /// This build is the latest release, or newer than it (a development build).
    Current(Release),
}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    html_url: String,
}

/// Ask GitHub for the latest release and compare it with this build.
pub async fn check() -> Result<Check, String> {
    let api = api_url(REPOSITORY).ok_or_else(|| format!("no GitHub repository is set for this build ({REPOSITORY:?})"))?;
    let client = reqwest::Client::builder()
        .user_agent(crate::places::TILE_USER_AGENT)
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get(&api)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .map_err(|e| format!("could not reach GitHub: {e}"))?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err("GitHub lists no published release for qicasa".to_owned());
    }
    if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err("GitHub is limiting requests from this network. Try again in an hour".to_owned());
    }
    if !status.is_success() {
        return Err(format!("GitHub answered {status}"));
    }
    let body: ApiRelease = resp.json().await.map_err(|e| format!("could not read GitHub's answer: {e}"))?;
    compare(&body.tag_name, body.html_url, CURRENT_VERSION)
}

/// The API address for `https://github.com/<owner>/<repo>`, or `None` for anything else.
fn api_url(repository: &str) -> Option<String> {
    let rest = repository.trim_end_matches('/').trim_end_matches(".git").strip_prefix("https://github.com/")?;
    let (owner, repo) = rest.split_once('/')?;
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return None;
    }
    Some(format!("https://api.github.com/repos/{owner}/{repo}/releases/latest"))
}

/// Compare a release tag (`v0.4.0` or `0.4.0`) with this build's version.
fn compare(tag: &str, page_url: String, current: &str) -> Result<Check, String> {
    let version = tag.strip_prefix('v').unwrap_or(tag).to_owned();
    let latest = parse(&version).ok_or_else(|| format!("the latest release has a tag qicasa cannot read: {tag}"))?;
    let ours = parse(current).ok_or_else(|| format!("this build's version cannot be read: {current}"))?;
    let release = Release { version, page_url };
    Ok(match latest.cmp(&ours) {
        Ordering::Greater => Check::Newer(release),
        _ => Check::Current(release),
    })
}

/// `MAJOR.MINOR.PATCH` as numbers. Anything after a `-` or `+` (a pre-release or build tag) is
/// ignored, so `0.4.0-dev` counts as `0.4.0`.
fn parse(version: &str) -> Option<(u64, u64, u64)> {
    let core = version.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    let v = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(tag: &str, current: &str) -> Result<Check, String> {
        compare(tag, "https://example.invalid/r".to_owned(), current)
    }

    #[test]
    fn api_url_from_the_repository_field() {
        let want = Some("https://api.github.com/repos/higheraims/qicasa/releases/latest".to_owned());
        assert_eq!(api_url("https://github.com/higheraims/qicasa"), want);
        assert_eq!(api_url("https://github.com/higheraims/qicasa/"), want);
        assert_eq!(api_url("https://github.com/higheraims/qicasa.git"), want);
        assert_eq!(api_url(""), None);
        assert_eq!(api_url("https://gitlab.com/higheraims/qicasa"), None);
        assert_eq!(api_url("https://github.com/higheraims"), None);
        assert_eq!(api_url("https://github.com/higheraims/qicasa/releases"), None);
    }

    #[test]
    fn the_build_points_at_github() {
        assert!(api_url(REPOSITORY).is_some(), "Cargo.toml's repository is {REPOSITORY:?}");
    }

    #[test]
    fn newer_release_is_offered() {
        let Ok(Check::Newer(r)) = check("v0.4.0", "0.3.0") else { panic!() };
        assert_eq!(r.version, "0.4.0");
        assert!(matches!(check("v0.3.1", "0.3.0"), Ok(Check::Newer(_))));
        assert!(matches!(check("v1.0.0", "0.9.9"), Ok(Check::Newer(_))));
        // Numbers, not strings: 0.10 is after 0.9.
        assert!(matches!(check("v0.10.0", "0.9.0"), Ok(Check::Newer(_))));
    }

    #[test]
    fn same_or_older_release_is_current() {
        assert!(matches!(check("v0.3.0", "0.3.0"), Ok(Check::Current(_))));
        assert!(matches!(check("0.3.0", "0.3.0"), Ok(Check::Current(_))));
        assert!(matches!(check("v0.3.0", "0.4.0"), Ok(Check::Current(_))));
        assert!(matches!(check("v0.3.0", "0.3.1-dev"), Ok(Check::Current(_))));
    }

    #[test]
    fn unreadable_versions_are_errors() {
        assert!(check("latest", "0.3.0").is_err());
        assert!(check("v0.3", "0.3.0").is_err());
        assert!(check("v0.3.0.1", "0.3.0").is_err());
        assert!(check("v0.3.0", "x").is_err());
    }
}
