/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! TEMPORARY standalone downloader for snapshot builds.
//!
//! Buck2's `download_file` action can only verify sha1/sha256 checksums,
//! but some repositories publish only sha512. This binary fills that gap
//! for http(s) URLs: it streams the response body to `--out` with
//! `reqwest` while hashing the bytes in the same pass, then verifies the
//! sha512 (and `--size`, when given) against the streamed result, so the
//! output file is never re-read for verification. Callers must resolve
//! non-http URLs (e.g. `mf://`) to http(s) before invoking it - see
//! `resolve_snapshot_url` in `snapshot_urls.bzl`, which `download.bzl`
//! applies to every URL first. Files with a sha1 or sha256 keep using
//! `actions.download_file`; this binary is only for the sha512-only case.
//!
//! Remove this binary (and the sha512-only branch that calls it in
//! `download.bzl` and `download_packages_subtargets.bzl`) when
//! D136802098 lands: that diff teaches `download_file` to verify
//! sha512, after which every caller here can go back to plain
//! `actions.download_file`.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use clap::Parser;
use snapshot_common::ChecksumHasher;
use snapshot_common::Checksums;
use tokio::io::AsyncWriteExt;
use tracing::error;

/// TEMPORARY: see the module docs. Delete when D136802098 lands.
#[derive(Debug, Parser)]
#[command(
    about = "TEMPORARY downloader for sha512-only snapshot files (remove when D136802098 lands)"
)]
struct Args {
    /// URL to download: http(s):// only. `mf://` URLs must already have
    /// been resolved to http(s) by the caller (see `download.bzl`).
    url: String,
    /// Write the verified bytes here
    #[clap(long)]
    out: PathBuf,
    /// Expected sha512 of the downloaded bytes, as hex. This is the one
    /// checksum `actions.download_file` cannot verify, and the only
    /// reason this binary exists.
    #[clap(long)]
    sha512: String,
    /// Expected file size in bytes, when upstream publishes one
    #[clap(long)]
    size: Option<u64>,
}

/// Checksums and byte count computed while a download was streamed to
/// disk, so verification never has to re-read the output file.
#[derive(Debug, PartialEq)]
struct Downloaded {
    checksums: Checksums,
    size: u64,
}

/// Writes downloaded chunks to `--out` while hashing them, so the
/// checksum is ready as soon as the last chunk lands and the file never
/// needs to be re-read for verification.
struct StreamingWriter {
    output: tokio::fs::File,
    hasher: ChecksumHasher,
    out_display: String,
}

impl StreamingWriter {
    async fn create(out: &std::path::Path) -> Result<Self> {
        let output = tokio::fs::File::create(out)
            .await
            .with_context(|| format!("failed to create {}", out.display()))?;
        Ok(Self {
            output,
            hasher: ChecksumHasher::new(),
            out_display: out.display().to_string(),
        })
    }

    async fn write_chunk(&mut self, chunk: &[u8]) -> Result<()> {
        self.hasher.update(chunk);
        self.output
            .write_all(chunk)
            .await
            .with_context(|| format!("failed to write {}", self.out_display))
    }

    async fn finish(mut self) -> Result<Downloaded> {
        self.output
            .flush()
            .await
            .with_context(|| format!("failed to write {}", self.out_display))?;
        let size = self.hasher.len();
        let checksums = std::mem::take(&mut self.hasher).finalize();
        Ok(Downloaded { checksums, size })
    }
}

fn ensure_http_url(url: &str) -> Result<()> {
    if url.starts_with("https://") || url.starts_with("http://") {
        return Ok(());
    }
    if url.starts_with("mf://") {
        bail!(
            "unsupported URL '{url}': mf:// URLs must be resolved to http(s) by the caller (see resolve_snapshot_url in snapshot_urls.bzl)"
        );
    }
    bail!("unsupported URL '{url}': only http(s):// URLs are supported");
}

impl Args {
    fn expected(&self) -> Result<Checksums> {
        Checksums::new_sha512_hex(&self.sha512).context("while building expected checksums")
    }

    async fn run(&self) -> Result<()> {
        ensure_http_url(&self.url)?;
        let expected = self.expected()?;

        let downloaded = self.fetch_http().await?;

        if let Some(expected_size) = self.size {
            if downloaded.size != expected_size {
                bail!(
                    "size mismatch for {}: expected {expected_size} bytes, got {}",
                    self.url,
                    downloaded.size
                );
            }
        }
        expected
            .verify_against(&downloaded.checksums)
            .with_context(|| format!("checksum mismatch for {}", self.url))?;
        Ok(())
    }

    async fn fetch_http(&self) -> Result<Downloaded> {
        // reqwest reads its proxy configuration from the environment,
        // which is how the calling action provides it.
        let client = reqwest::Client::builder()
            // Checksums cover the exact bytes published at the URL. Disable
            // reqwest's transparent content-decoding so a `Content-Encoding`
            // response is hashed and stored as served, not decompressed first.
            .no_gzip()
            .no_brotli()
            .no_zstd()
            .no_deflate()
            .build()
            .context("while building http client")?;
        let mut response = client
            .get(&self.url)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .with_context(|| format!("failed to download {}", self.url))?;
        let mut writer = StreamingWriter::create(&self.out).await?;
        while let Some(chunk) = response
            .chunk()
            .await
            .with_context(|| format!("failed to download {}", self.url))?
        {
            writer.write_chunk(&chunk).await?;
        }
        writer.finish().await
    }
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
        .init();
    let args = Args::parse();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            error!("failed to build tokio runtime: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = runtime.block_on(args.run()) {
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
            sha512: "ab".repeat(64),
            size: None,
        }
    }

    #[test]
    fn test_ensure_http_url_accepts_http_and_https() {
        assert!(ensure_http_url("https://example.com/foo.deb").is_ok());
        assert!(ensure_http_url("http://example.com/foo.deb").is_ok());
    }

    #[test]
    fn test_ensure_http_url_rejects_manifold() {
        let err = ensure_http_url("mf://my-key@my-bucket/tree/foo.deb")
            .expect_err("mf:// URL should be rejected");
        assert!(
            format!("{err:#}").contains("mf://"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn test_ensure_http_url_rejects_other_schemes() {
        for url in ["ftp://example.com/foo.deb", "example.com/foo.deb"] {
            assert!(
                ensure_http_url(url).is_err(),
                "non-http url {url} should fail"
            );
        }
    }

    #[test]
    fn test_expected_builds_sha512_only() {
        let expected = args().expected().expect("valid sha512 should build");
        assert!(expected.sha512.is_some());
        assert!(expected.sha1.is_none());
        assert!(expected.sha256.is_none());
    }

    #[test]
    fn test_expected_rejects_invalid_sha512() {
        let mut download = args();
        download.sha512 = "not-hex".to_owned();
        assert!(
            download.expected().is_err(),
            "invalid sha512 should fail before downloading"
        );
    }

    #[test]
    fn test_streaming_writer_hashes_while_writing() {
        let out = std::env::temp_dir().join(format!(
            "download-streaming-writer-test-{}",
            std::process::id()
        ));
        let downloaded = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime should build")
            .block_on(async {
                let mut writer = StreamingWriter::create(&out)
                    .await
                    .expect("writer should create file");
                writer
                    .write_chunk(b"Hello ")
                    .await
                    .expect("first chunk should write");
                writer
                    .write_chunk(b"world\n")
                    .await
                    .expect("second chunk should write");
                // Chunk boundaries must not affect the hash: empty chunks are no-ops.
                writer
                    .write_chunk(b"")
                    .await
                    .expect("empty chunk should write");
                writer.finish().await.expect("writer should finish")
            });
        let on_disk = std::fs::read(&out).expect("output file should be readable");
        let _ = std::fs::remove_file(&out);
        assert_eq!(on_disk, b"Hello world\n");
        assert_eq!(downloaded.size, 12);
        assert_eq!(
            downloaded.checksums,
            Checksums::from_reader("Hello world\n".as_bytes())
                .expect("reference checksums should compute"),
            "streamed checksums must match hashing the same bytes after the fact"
        );

        // Checking the streamed result against a wrong expectation must fail.
        let wrong = Checksums::builder()
            .sha512("00".repeat(64))
            .build()
            .expect("wrong expectation should build");
        assert!(
            wrong.verify_against(&downloaded.checksums).is_err(),
            "mismatched sha512 should fail verification"
        );
    }
}
