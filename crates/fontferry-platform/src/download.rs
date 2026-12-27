use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use async_trait::async_trait;
use fontferry_core::filesystem;
use fontferry_core::{
    ArtifactProvider, ArtifactSource, DownloadedArtifact, FontDefinition, FontFerryError, Release,
    Result, select_variant_assets,
};
use futures_util::StreamExt;
use reqwest::{Client, StatusCode};
use sha2::{Digest, Sha256};
use tokio::{fs::File, io::AsyncWriteExt};
use url::Url;

use crate::{HttpClient, validate_public_https};

const MAX_DOWNLOAD_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_DOWNLOAD_ATTEMPTS: usize = 3;

struct ArtifactDownload {
    url: Url,
    digest: Option<String>,
    required_members: Vec<String>,
    include_all: bool,
}

impl ArtifactDownload {
    fn include_variant(&mut self, variant: &fontferry_core::Variant) {
        self.include_all |= variant.archive_members.is_empty();
        self.required_members
            .extend_from_slice(&variant.archive_members);
    }
}

#[async_trait]
impl ArtifactSource for HttpClient {
    async fn download(
        &self,
        font: &FontDefinition,
        provider: &ArtifactProvider,
        release: &Release,
        variant_ids: &[String],
        staging_directory: &Path,
    ) -> Result<Vec<DownloadedArtifact>> {
        let mut assets = BTreeMap::new();
        match provider {
            ArtifactProvider::GitHubAsset { .. } => {
                for (variant, asset) in select_variant_assets(font, release, variant_ids)? {
                    let download = match assets.entry(asset.name.clone()) {
                        std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            let url = Url::parse(&asset.url)
                                .map_err(|error| FontFerryError::Network(error.to_string()))?;
                            entry.insert(ArtifactDownload {
                                url,
                                digest: asset.digest.clone(),
                                required_members: Vec::new(),
                                include_all: false,
                            })
                        }
                    };
                    download.include_variant(variant);
                }
            }
            ArtifactProvider::DirectUrl { url } => {
                let name = url
                    .path_segments()
                    .and_then(Iterator::last)
                    .filter(|name| !name.is_empty())
                    .unwrap_or("font-download");
                let mut download = ArtifactDownload {
                    url: url.clone(),
                    digest: None,
                    required_members: Vec::new(),
                    include_all: variant_ids.is_empty(),
                };
                for variant in font
                    .variants
                    .iter()
                    .filter(|variant| variant_ids.contains(&variant.id))
                {
                    download.include_variant(variant);
                }
                assets.insert(name.to_owned(), download);
            }
        }

        let mut remaining = MAX_DOWNLOAD_BYTES;
        let mut downloaded = Vec::with_capacity(assets.len());
        for (index, (name, mut asset)) in assets.into_iter().enumerate() {
            validate_public_https(&asset.url)?;
            let (path, size) = download_with_retries(
                self.download_client(),
                &asset.url,
                &format!("{index}-{}", safe_filename(&name)),
                asset.digest.as_deref(),
                staging_directory,
                remaining,
            )
            .await?;
            remaining -= size;
            asset.required_members.sort();
            asset.required_members.dedup();
            downloaded.push(DownloadedArtifact {
                path,
                required_members: asset.required_members,
                include_all: asset.include_all,
            });
        }
        Ok(downloaded)
    }
}

async fn download_with_retries(
    client: &Client,
    url: &Url,
    filename: &str,
    expected_digest: Option<&str>,
    staging_directory: &Path,
    limit: u64,
) -> Result<(PathBuf, u64)> {
    filesystem::require_directory(staging_directory)
        .map_err(|e| FontFerryError::State(e.to_string()))?;
    if !crate::archive_path::valid_component(filename) {
        return Err(FontFerryError::DownloadRejected(
            "invalid download filename".into(),
        ));
    }
    let expected_digest = expected_digest.map(normalize_sha256).transpose()?;
    for attempt in 1..=MAX_DOWNLOAD_ATTEMPTS {
        match download_attempt(
            client,
            url,
            filename,
            expected_digest,
            staging_directory,
            limit,
        )
        .await
        {
            Ok(path) => return Ok(path),
            Err(AttemptError::Network(error)) => {
                let dns_rejection = crate::http::non_public_dns_error(&error);
                let retry =
                    dns_rejection.is_none() && attempt < MAX_DOWNLOAD_ATTEMPTS && retryable(&error);
                tracing::warn!(
                    attempt,
                    max_attempts = MAX_DOWNLOAD_ATTEMPTS,
                    retry,
                    status = ?error.status(),
                    "font download failed"
                );
                if !retry {
                    return Err(dns_rejection.unwrap_or_else(|| friendly_download_error(&error)));
                }
                tokio::time::sleep(std::time::Duration::from_millis(500 * attempt as u64)).await;
            }
            Err(AttemptError::Fatal(error)) => {
                return Err(error);
            }
        }
    }
    Err(FontFerryError::Network("下载失败，请检查网络后重试".into()))
}

enum AttemptError {
    Network(reqwest::Error),
    Fatal(FontFerryError),
}

async fn download_attempt(
    client: &Client,
    url: &Url,
    filename: &str,
    expected_digest: Option<&str>,
    staging_directory: &Path,
    limit: u64,
) -> std::result::Result<(PathBuf, u64), AttemptError> {
    let response = client
        .get(url.clone())
        .header(reqwest::header::USER_AGENT, "FontFerry/0.2")
        .send()
        .await
        .map_err(AttemptError::Network)?
        .error_for_status()
        .map_err(AttemptError::Network)?;
    if response
        .content_length()
        .is_some_and(|length| length > limit)
    {
        return Err(AttemptError::Fatal(FontFerryError::DownloadRejected(
            "downloads exceed the 2 GiB operation limit".into(),
        )));
    }

    let state_error = |e: std::io::Error| AttemptError::Fatal(FontFerryError::State(e.to_string()));
    filesystem::require_directory(staging_directory).map_err(state_error)?;
    let temporary = tempfile::NamedTempFile::new_in(staging_directory).map_err(state_error)?;
    let mut file = File::from_std(temporary.as_file().try_clone().map_err(state_error)?);
    let completed = staging_directory.join(filename);
    let mut stream = response.bytes_stream();
    let mut size = 0_u64;
    let mut hash = Sha256::new();
    let transfer = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(AttemptError::Network)?;
            size = size.saturating_add(chunk.len() as u64);
            if size > limit {
                return Err(AttemptError::Fatal(FontFerryError::DownloadRejected(
                    "downloads exceed the 2 GiB operation limit".into(),
                )));
            }
            hash.update(&chunk);
            file.write_all(&chunk).await.map_err(state_error)?;
        }
        Ok(())
    }
    .await;
    // Even on a stream error, drain Tokio's pending write before the temporary
    // path is removed. An outstanding handle can delay deletion on Windows.
    file.flush().await.map_err(state_error)?;
    drop(file);
    transfer?;
    let actual = hex::encode(hash.finalize());
    if let Some(expected) = expected_digest
        && !actual.eq_ignore_ascii_case(expected)
    {
        return Err(AttemptError::Fatal(FontFerryError::DownloadRejected(
            format!("SHA-256 mismatch for '{filename}'"),
        )));
    }
    filesystem::require_directory(staging_directory).map_err(state_error)?;
    temporary
        .persist_noclobber(&completed)
        .map_err(|e| state_error(e.error))?;
    Ok((completed, size))
}

fn retryable(error: &reqwest::Error) -> bool {
    error.is_timeout()
        || error.is_connect()
        || error.is_body()
        || error.is_decode()
        || error.status().is_some_and(|status| {
            status.is_server_error()
                || status == StatusCode::REQUEST_TIMEOUT
                || status == StatusCode::TOO_MANY_REQUESTS
        })
}

fn friendly_download_error(error: &reqwest::Error) -> FontFerryError {
    let message = if error.is_timeout() {
        "下载超时：连接长时间没有收到数据，请检查网络后重试"
    } else if error.is_connect() {
        "无法连接下载服务器，请检查网络或代理设置后重试"
    } else if error.is_body() || error.is_decode() {
        "下载连接中断，收到的文件不完整，请重试"
    } else if let Some(status) = error.status() {
        return FontFerryError::Network(format!("下载服务器返回 HTTP {status}"));
    } else {
        "下载失败，请检查网络后重试"
    };
    FontFerryError::Network(message.into())
}

fn normalize_sha256(value: &str) -> Result<&str> {
    fontferry_core::sha256_digest(value)
        .ok_or_else(|| FontFerryError::DownloadRejected("expected a SHA-256 digest".into()))
}

fn safe_filename(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .take(180)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::{io::AsyncReadExt, net::TcpListener, time::timeout};

    use super::*;

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    async fn serve(listener: TcpListener, responses: &[(usize, &str)]) -> std::io::Result<()> {
        timeout(TEST_TIMEOUT, async {
            for (length, body) in responses {
                let (mut stream, _) = listener.accept().await?;
                let _ = stream.read(&mut [0; 1024]).await?;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
                );
                stream.write_all(response.as_bytes()).await?;
            }
            Ok(())
        })
        .await?
    }

    #[test]
    fn filename_removes_path_and_shell_characters() {
        assert_eq!(safe_filename("../../evil font.zip"), ".._.._evil_font.zip");
        assert_eq!(safe_filename("font;$x.zip"), "font__x.zip");
    }

    #[test]
    fn only_explicit_sha256_digests_are_accepted() -> Result<()> {
        let hash = "ab".repeat(32);
        assert_eq!(normalize_sha256(&format!("sha256:{hash}"))?, hash);
        assert_eq!(normalize_sha256(&hash)?, hash);
        for invalid in ["", "sha256:", "unknown:123", &"z".repeat(64)] {
            assert!(normalize_sha256(invalid).is_err(), "{invalid:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn retries_an_interrupted_response_and_replaces_partial_file()
    -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = Url::parse(&format!("http://{}/font.zip", listener.local_addr()?))?;
        let client = Client::builder().no_proxy().timeout(TEST_TIMEOUT).build()?;
        let directory = tempfile::tempdir()?;
        let download = download_with_retries(
            &client,
            &url,
            "font.zip",
            None,
            directory.path(),
            MAX_DOWNLOAD_BYTES,
        );
        let (server, result) = tokio::join!(
            serve(listener, &[(10, "abc"), (10, "0123456789")]),
            download
        );
        server?;
        let (path, size) = result?;
        assert_eq!(size, 10);
        assert_eq!(path, directory.path().join("font.zip"));
        assert_eq!(tokio::fs::read(&path).await?, b"0123456789");
        let entries = std::fs::read_dir(directory.path())?
            .map(|entry| entry.map(|file| file.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        assert_eq!(entries, [path]);
        Ok(())
    }

    #[tokio::test]
    async fn downloaded_file_must_match_published_digest()
    -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let client = Client::builder().no_proxy().timeout(TEST_TIMEOUT).build()?;
        let directory = tempfile::tempdir()?;
        let digest = format!("sha256:{}", hex::encode(Sha256::digest(b"abc")));
        let wrong = format!("sha256:{}", "0".repeat(64));
        for (expected, limit, ok) in [(&wrong, 3, false), (&digest, 2, false), (&digest, 3, true)] {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let url = Url::parse(&format!("http://{}/font.zip", listener.local_addr()?))?;
            let download = download_with_retries(
                &client,
                &url,
                "font.zip",
                Some(expected),
                directory.path(),
                limit,
            );
            let (server, result) = tokio::join!(serve(listener, &[(3, "abc")]), download);
            server?;
            if ok {
                let (file, size) = result?;
                assert_eq!(size, 3);
                assert_eq!(tokio::fs::read(file).await?, b"abc");
            } else {
                assert!(matches!(result, Err(FontFerryError::DownloadRejected(_))));
                assert!(std::fs::read_dir(directory.path())?.next().is_none());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn failed_stream_and_digest_mismatch_leave_staging_empty()
    -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let client = Client::builder().no_proxy().timeout(TEST_TIMEOUT).build()?;
        let digest = "0".repeat(64);
        for interrupted in [true, false] {
            let directory = tempfile::tempdir()?;
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let url = Url::parse(&format!("http://{}/font.zip", listener.local_addr()?))?;
            let responses = [(if interrupted { 10 } else { 3 }, "abc")];
            let download = download_attempt(
                &client,
                &url,
                "font.zip",
                Some(&digest),
                directory.path(),
                MAX_DOWNLOAD_BYTES,
            );
            let (server, result) = tokio::join!(serve(listener, &responses), download);
            server?;
            if interrupted {
                assert!(matches!(result, Err(AttemptError::Network(_))));
            } else {
                assert!(
                    matches!(result, Err(AttemptError::Fatal(FontFerryError::DownloadRejected(message)))
                    if message.contains("SHA-256 mismatch"))
                );
            }
            assert!(std::fs::read_dir(directory.path())?.next().is_none());
        }
        Ok(())
    }
}
