use super::{GithubMetadata, HttpClient, bounded_body, network_error, rate_limit_message};
use fontferry_core::{
    FontDefinition, FontFerryError, Release, ReleaseAsset, ReleaseChannel, Result, VersionProvider,
};
use reqwest::{Response, StatusCode, header::USER_AGENT};
use time::OffsetDateTime;
use url::Url;

fn invalid() -> FontFerryError {
    FontFerryError::Network("无法从作者发布页确认版本和附件，请稍后重试".into())
}

fn safe_component(value: &str) -> bool {
    !matches!(value, "" | "." | "..")
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-._".contains(&b))
}

fn tag_from_url(url: &Url, repo: &str) -> Result<String> {
    let prefix = format!("/{repo}/releases/tag/");
    let path = url.path();
    if url.origin().ascii_serialization() != "https://github.com"
        || !path
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(&prefix))
        || !safe_component(&path[prefix.len()..])
    {
        return Err(invalid());
    }
    Ok(path[prefix.len()..].to_owned())
}

fn first_feed_tag(feed: &str, repo: &str) -> Result<String> {
    // Ignore the release notes: their contents are supplied by the author.
    let (_, entry) = feed.split_once("<entry>").ok_or_else(invalid)?;
    let header = entry.split("<content").next().ok_or_else(invalid)?;
    let link = header.split("<link ").nth(1).ok_or_else(invalid)?;
    let href = link
        .split_once("href=\"")
        .and_then(|(_, s)| s.split_once('"'))
        .ok_or_else(invalid)?
        .0;
    tag_from_url(&Url::parse(href).map_err(|_| invalid())?, repo)
}

fn parse_assets(html: &str, repo: &str, tag: &str) -> Result<Vec<ReleaseAsset>> {
    let prefix = format!("/{repo}/releases/download/");
    let tag_prefix = format!("{tag}/");
    let mut assets = Vec::new();
    for item in html
        .split("</li>")
        .filter(|row| row.contains("/releases/download/"))
    {
        // Only ever construct an asset URL from a same-repository, same-tag filename.
        let mut links = item
            .split("href=\"")
            .skip(1)
            .filter_map(|s| s.split_once('"').map(|(href, _)| href))
            .filter(|href| href.contains("/releases/download/"));
        let href = links.next().ok_or_else(invalid)?;
        let name = href
            .get(prefix.len()..)
            .and_then(|path| path.strip_prefix(&tag_prefix))
            .ok_or_else(invalid)?;
        if links.next().is_some()
            || !href[..prefix.len()].eq_ignore_ascii_case(&prefix)
            || !safe_component(name)
        {
            return Err(invalid());
        }
        let mut digest = None;
        for s in item.split("sha256:").skip(1) {
            let value = s.get(..64).ok_or_else(invalid)?;
            if !value.bytes().all(|b| b.is_ascii_hexdigit())
                || s.as_bytes().get(64).is_some_and(u8::is_ascii_hexdigit)
            {
                return Err(invalid());
            }
            let hash = format!("sha256:{value}");
            if digest.as_ref().is_some_and(|previous| previous != &hash) {
                return Err(invalid());
            }
            digest = Some(hash);
        }
        assets.push(ReleaseAsset {
            name: name.to_owned(),
            url: format!("https://github.com{href}"),
            digest,
            id: None,
            size: 0,
        });
    }
    if assets.is_empty() {
        return Err(invalid());
    }
    Ok(assets)
}

pub(super) fn limited(response: &Response) -> bool {
    response.status() == StatusCode::TOO_MANY_REQUESTS
        || (response.status() == StatusCode::FORBIDDEN
            && (response.headers().contains_key("retry-after")
                || response
                    .headers()
                    .get("x-ratelimit-remaining")
                    .is_some_and(|h| h == "0")))
}

impl HttpClient {
    async fn github_text(&self, path: &str) -> Result<String> {
        let response = self
            .inner
            .get(format!("https://github.com{path}"))
            .header(USER_AGENT, "FontFerry/0.2")
            .send()
            .await
            .map_err(network_error)?
            .error_for_status()
            .map_err(network_error)?;
        if response.url().origin().ascii_serialization() != "https://github.com"
            || !response.url().path().eq_ignore_ascii_case(path)
        {
            return Err(invalid());
        }
        String::from_utf8(bounded_body(response, 5 * 1024 * 1024).await?).map_err(|_| invalid())
    }

    async fn page_release(
        &self,
        repo: &str,
        preview: bool,
        requested: Option<&str>,
    ) -> Result<Release> {
        let version = if preview {
            let feed = self.github_text(&format!("/{repo}/releases.atom")).await?;
            first_feed_tag(&feed, repo)?
        } else {
            let response = self
                .inner
                .head(format!("https://github.com/{repo}/releases/latest"))
                .header(USER_AGENT, "FontFerry/0.2")
                .send()
                .await
                .map_err(network_error)?
                .error_for_status()
                .map_err(network_error)?;
            tag_from_url(response.url(), repo)?
        };
        if requested.is_some_and(|tag| tag != version) {
            return Err(FontFerryError::Network(
                "发布页只能核对当前版本，无法确认指定标签".into(),
            ));
        }
        let html = self
            .github_text(&format!("/{repo}/releases/expanded_assets/{version}"))
            .await?;
        let assets = parse_assets(&html, repo, &version)?;
        // This path is not used for date policies or ordering. Do not invent a publication time.
        Ok(Release {
            version,
            prerelease: preview,
            published_at: OffsetDateTime::UNIX_EPOCH,
            assets,
        })
    }

    pub(super) async fn limited_release(
        &self,
        reset: i64,
        font: &FontDefinition,
        repo: &str,
        requested: Option<&str>,
    ) -> Result<Vec<Release>> {
        let reason = rate_limit_message(reset);
        let preview = matches!(
            font.version_provider,
            VersionProvider::GitHubRelease {
                channel: ReleaseChannel::Prerelease,
                ..
            }
        );
        let policy = &font.version_policy;
        if (!policy.upstream_latest && !preview)
            || policy.major.is_some()
            || policy.maximum_version.is_some()
            || policy.updates_through.is_some()
        {
            return Err(FontFerryError::RateLimited(reason));
        }
        self.page_release(repo, preview, requested)
            .await
            .map(|release| vec![release])
            .map_err(|err| FontFerryError::Network(format!("{reason} {err}")))
    }

    pub(super) async fn probe_releases(&self) -> Result<()> {
        let repo = "atelier-anchor/smiley-sans";
        match self
            .github_metadata(super::release_url(repo, None)?)
            .await?
        {
            GithubMetadata::Available(response) => {
                response.error_for_status().map_err(network_error)?;
            }
            GithubMetadata::Limited(_) => {
                self.page_release(repo, false, None).await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_accept_expected_repository_and_release()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let repo = "test/font";
        assert_eq!(
            tag_from_url(
                &Url::parse("https://github.com/Test/Font/releases/tag/v2.1")?,
                repo
            )?,
            "v2.1"
        );
        for bad in [
            "https://github.com/Test/Other/releases/tag/v2.1",
            "https://example.org/test/font/releases/tag/v2",
            "https://github.com/test/font/releases/tag/a%2Fb",
        ] {
            assert!(tag_from_url(&Url::parse(bad)?, repo).is_err());
        }
        assert_eq!(
            first_feed_tag(
                r#"<entry><link href="https://github.com/test/font/releases/tag/v2"/><content>ignored"#,
                repo
            )?,
            "v2"
        );
        Ok(())
    }

    #[test]
    fn asset_metadata_is_bound_and_ambiguous_digests_are_rejected() -> Result<()> {
        let link = r#"<li><a href="/Test/Font/releases/download/v1/font.zip">"#;
        let hash = "a".repeat(64);
        let item = format!("{link}sha256:{hash}</li>");
        let parsed = parse_assets(&item, "test/font", "v1")?;
        assert_eq!(parsed[0].digest, Some(format!("sha256:{hash}")));
        assert!(parse_assets(&item, "other/font", "v1").is_err());
        assert!(parse_assets(&item, "test/font", "v2").is_err());
        assert!(parse_assets(&item, "test/font", "V1").is_err());
        assert!(parse_assets(&format!("{link}sha256:bad"), "test/font", "v1").is_err());
        assert!(
            parse_assets(
                &format!("{link}sha256:{hash} sha256:{}", "b".repeat(64)),
                "test/font",
                "v1"
            )
            .is_err()
        );
        assert!(parse_assets(&link.replace("font.zip", "../font.zip"), "test/font", "v1").is_err());
        Ok(())
    }
}
