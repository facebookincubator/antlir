/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! TEMPORARY standalone downloader for snapshot builds.
//!
//! Buck2's `download_file` action can only verify sha1/sha256 checksums,
//! but some repositories publish only sha512 (and the nondeterministic
//! entrypoints such as `repomd.xml` publish no checksum at all). This
//! binary fills that gap: it fetches `mf://<api-key>@<bucket>/<key>` URLs
//! with the Manifold client and plain http(s) URLs with `reqwest` (no
//! external `curl`), verifies the supplied sha1/sha256/sha512 (and
//! `--size`, when given) against the downloaded bytes, and only then
//! leaves `--out` in place, so callers can use it as a content-based
//! output. With `--nondeterministic <cache-buster>` it skips verification
//! entirely; the buster value itself is unused, it only has to appear in
//! the action key so each snapshot run really re-downloads.
//!
//! Remove this binary (and the sha512-only / nondeterministic branches
//! that call it in `download.bzl`, `download_from_index.bzl` and
//! `download_packages_subtargets.bzl`) when D136802098 lands: that diff
//! teaches `download_file` to verify sha512, after which every caller
//! here can go back to plain `actions.download_file`, and
//! nondeterministic entrypoints no longer need a custom action either.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use clap::Parser;
use snapshot_common::Checksums;
use tokio::io::AsyncWriteExt;
use tracing::error;

/// TEMPORARY: see the module docs. Delete when D136802098 lands.
#[derive(Debug, Parser)]
#[command(
    about = "TEMPORARY downloader for sha512-only and nondeterministic snapshot files (remove when D136802098 lands)"
)]
struct Args {
    /// URL to download: http(s):// or mf://<api-key>@<bucket>/<key>
    url: String,
    /// Write the verified bytes here
    #[clap(long)]
    out: PathBuf,
    #[clap(long)]
    sha1: Option<String>,
    #[clap(long)]
    sha256: Option<String>,
    #[clap(long)]
    sha512: Option<String>,
    /// Expected file size in bytes, when upstream publishes one
    #[clap(long)]
    size: Option<u64>,
    /// Download without verifying any checksum. The value (a snapshot
    /// run's cache buster, e.g. its timestamp) is not interpreted; it only
    /// needs to be part of the invoking action's key so the download is
    /// not reused across snapshot runs. Cannot be combined with
    /// --sha1/--sha256/--sha512.
    #[clap(long)]
    nondeterministic: Option<String>,
}

/// The parts of an `mf://<api-key>@<bucket>/<key>` URL.
#[derive(Debug, PartialEq)]
struct ManifoldUrl {
    api_key: String,
    bucket: String,
    key: String,
}

fn parse_manifold_url(url: &str) -> Result<ManifoldUrl> {
    let rest = url.strip_prefix("mf://").context("not an mf:// URL")?;
    let (api_key, rest) = rest
        .split_once('@')
        .with_context(|| format!("mf:// URL '{url}' is missing '<api-key>@'"))?;
    let (bucket, key) = rest
        .split_once('/')
        .with_context(|| format!("mf:// URL '{url}' is missing '/<key>'"))?;
    if api_key.is_empty() || bucket.is_empty() || key.is_empty() {
        bail!("mf:// URL '{url}' must be mf://<api-key>@<bucket>/<key>");
    }
    Ok(ManifoldUrl {
        api_key: api_key.to_owned(),
        bucket: bucket.to_owned(),
        key: key.to_owned(),
    })
}

impl Args {
    /// The checksums to verify, or `None` for a nondeterministic download.
    fn expected(&self) -> Result<Option<Checksums>> {
        if self.nondeterministic.is_some() {
            if self.sha1.is_some() || self.sha256.is_some() || self.sha512.is_some() {
                bail!("--nondeterministic cannot be combined with --sha1, --sha256 or --sha512");
            }
            return Ok(None);
        }
        if self.sha1.is_none() && self.sha256.is_none() && self.sha512.is_none() {
            bail!(
                "at least one of --sha1, --sha256 or --sha512 is required (or pass --nondeterministic <cache-buster> for an unverified download)"
            );
        }
        Ok(Some(
            Checksums::builder()
                .maybe_sha1(self.sha1.clone())
                .maybe_sha256(self.sha256.clone())
                .maybe_sha512(self.sha512.clone())
                .build()
                .context("while building expected checksums")?,
        ))
    }

    async fn run(&self, fb: fbinit::FacebookInit) -> Result<()> {
        let expected = self.expected()?;

        if self.url.starts_with("mf://") {
            self.fetch_manifold(fb).await?;
        } else if self.url.starts_with("https://") || self.url.starts_with("http://") {
            self.fetch_http().await?;
        } else {
            bail!(
                "unsupported URL '{}': only http(s):// and mf:// are supported",
                self.url
            );
        }

        if let Some(expected_size) = self.size {
            let actual_size = tokio::fs::metadata(&self.out)
                .await
                .with_context(|| format!("failed to stat {}", self.out.display()))?
                .len();
            if actual_size != expected_size {
                bail!(
                    "size mismatch for {}: expected {expected_size} bytes, got {actual_size}",
                    self.url
                );
            }
        }
        if let Some(expected) = expected {
            let computed = Checksums::from_file_async(self.out.clone())
                .await
                .context("while hashing downloaded file")?;
            expected
                .verify_against(&computed)
                .with_context(|| format!("checksum mismatch for {}", self.url))?;
        }
        Ok(())
    }

    async fn fetch_http(&self) -> Result<()> {
        // reqwest reads its proxy configuration from the environment,
        // which is how the calling action provides it.
        let client = reqwest::Client::builder()
            .build()
            .context("while building http client")?;
        let mut response = client
            .get(&self.url)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .with_context(|| format!("failed to download {}", self.url))?;
        let mut output = tokio::fs::File::create(&self.out)
            .await
            .with_context(|| format!("failed to create {}", self.out.display()))?;
        while let Some(chunk) = response
            .chunk()
            .await
            .with_context(|| format!("failed to download {}", self.url))?
        {
            output
                .write_all(&chunk)
                .await
                .with_context(|| format!("failed to write {}", self.out.display()))?;
        }
        output
            .flush()
            .await
            .with_context(|| format!("failed to write {}", self.out.display()))?;
        Ok(())
    }

    async fn fetch_manifold(&self, fb: fbinit::FacebookInit) -> Result<()> {
        let manifold = parse_manifold_url(&self.url)?;
        #[cfg(facebook)]
        {
            use manifold_client::ManifoldClient;
            use manifold_client::cpp_client::ClientOptionsBuilder;
            use manifold_client::cpp_client::ManifoldCppClient;
            use manifold_client::read::ReadRequestOptions;

            let opts = ClientOptionsBuilder::default()
                .api_key(manifold.api_key.clone())
                .build()
                .map_err(anyhow::Error::msg)
                .context("while building manifold client options")?;
            let client = ManifoldCppClient::from_options(fb, &manifold.bucket, &opts)
                .context("failed to create manifold client")?;
            let read_opts = ReadRequestOptions::default();
            let mut request = client
                .create_read_request(&read_opts)
                .context("failed to create manifold read request")?;
            request
                .read_into_file(&manifold.key, &self.out, false, false)
                .await
                .with_context(|| format!("failed to download {}", self.url))?;
            Ok(())
        }
        #[cfg(not(facebook))]
        {
            let _ = fb;
            let _ = manifold;
            bail!("mf:// downloads are only available in facebook builds")
        }
    }
}

#[fbinit::main]
async fn main(fb: fbinit::FacebookInit) -> ExitCode {
    tracing_subscriber::fmt()
        .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
        .init();
    let args = Args::parse();
    if let Err(e) = args.run(fb).await {
        error!("{e:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args() -> Args {
        Args {
            url: "https://example.com/foo.deb".to_owned(),
            out: PathBuf::from("/tmp/download-test-out"),
            sha1: None,
            sha256: None,
            sha512: None,
            size: None,
            nondeterministic: None,
        }
    }

    #[test]
    fn test_parse_manifold_url() {
        assert_eq!(
            parse_manifold_url("mf://my-key@my-bucket/tree/foo/bar.deb")
                .expect("valid mf url should parse"),
            ManifoldUrl {
                api_key: "my-key".to_owned(),
                bucket: "my-bucket".to_owned(),
                key: "tree/foo/bar.deb".to_owned(),
            }
        );
        for url in [
            "mf://my-bucket/tree/foo",
            "mf://@bucket/key",
            "mf://key@bucket/",
        ] {
            assert!(
                parse_manifold_url(url).is_err(),
                "invalid mf url {url} should fail"
            );
        }
    }

    #[test]
    fn test_expected_requires_a_checksum() {
        let err = args()
            .expected()
            .expect_err("missing checksums should fail before downloading");
        assert!(
            format!("{err:#}").contains("at least one"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn test_nondeterministic_allows_no_checksums() {
        let mut download = args();
        download.nondeterministic = Some("2026-12-11+00:00:00".to_owned());
        assert_eq!(
            download
                .expected()
                .expect("nondeterministic download needs no checksums"),
            None,
        );
    }

    #[test]
    fn test_nondeterministic_rejects_checksums() {
        let mut download = args();
        download.nondeterministic = Some("buster".to_owned());
        download.sha512 = Some("ab".repeat(64));
        let err = download
            .expected()
            .expect_err("nondeterministic with a checksum should fail");
        assert!(
            format!("{err:#}").contains("--nondeterministic"),
            "unexpected error: {err:#}"
        );
    }
}
