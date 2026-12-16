/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io::BufRead;
use std::io::BufReader;

use anyhow::Context as _;
use anyhow::Result;
use clap::Parser;
use clap::Subcommand;

mod deb;
mod yum;

/// Find the single index file in `dir` whose name starts with
/// `stem` (e.g. `Packages` or `Contents-amd64`). Index downloads keep
/// exactly one published variant per directory, so this is how
/// directory-based parsers locate an index without knowing in
/// advance which compression the archive served.
pub(crate) fn find_index(dir: &std::path::Path, stem: &str) -> Result<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir)
        .with_context(|| format!("reading index directory {}", dir.display()))?
    {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(stem) {
            found.push(entry.path());
        }
    }
    match found.as_slice() {
        [only] => Ok(only.clone()),
        _ => anyhow::bail!(
            "expected exactly one '{stem}*' index in {}, found {}",
            dir.display(),
            found.len(),
        ),
    }
}

/// Wrap `reader` in a decompressing reader when its leading bytes are
/// a known compression magic (gzip, xz, zstd); otherwise return it
/// unchanged. Parsers consume index files exactly as published, so
/// they must accept every form the archive serves without callers
/// materializing a decompressed copy first.
pub(crate) fn maybe_decompress<'a, R: BufRead + 'a>(
    mut reader: R,
) -> Result<Box<dyn BufRead + 'a>> {
    let head = reader.fill_buf().context("peeking at input magic")?;
    if head.starts_with(&[0x1f, 0x8b]) {
        Ok(Box::new(BufReader::new(flate2::read::GzDecoder::new(
            reader,
        ))))
    } else if head.starts_with(&[0xfd, b'7', b'z', b'X', b'Z', 0x00]) {
        Ok(Box::new(BufReader::new(liblzma::read::XzDecoder::new(
            reader,
        ))))
    } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        Ok(Box::new(BufReader::new(
            zstd::stream::read::Decoder::new(reader).context("opening zstd stream")?,
        )))
    } else {
        Ok(Box::new(reader))
    }
}

#[derive(Debug, Parser)]
pub(crate) struct Parse {
    #[clap(subcommand)]
    sub: Sub,
}

#[derive(Debug, Subcommand)]
enum Sub {
    /// Parse metadata from yum repos
    Yum(yum::Parse),
    /// Parse metadata from deb repos
    Deb(deb::Parse),
}

impl Parse {
    pub(crate) fn run(&self) -> Result<()> {
        match &self.sub {
            Sub::Yum(sub) => sub.run(),
            Sub::Deb(sub) => sub.run(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::io::Read as _;
    use std::io::Write as _;

    use super::*;

    fn roundtrip(encoded: Vec<u8>) -> String {
        let mut out = String::new();
        maybe_decompress(Cursor::new(encoded))
            .expect("wrap reader")
            .read_to_string(&mut out)
            .expect("read decompressed");
        out
    }

    #[test]
    fn sniff_plain_gz_xz_zst() {
        let plain = b"Package: foo\n".to_vec();
        assert_eq!(roundtrip(plain.clone()), "Package: foo\n");

        let mut gz = Vec::new();
        let mut enc = flate2::write::GzEncoder::new(&mut gz, flate2::Compression::fast());
        enc.write_all(&plain).expect("gz encode");
        enc.finish().expect("gz finish");
        assert_eq!(roundtrip(gz), "Package: foo\n");

        let mut xz = Vec::new();
        let mut enc = liblzma::write::XzEncoder::new(&mut xz, 6);
        enc.write_all(&plain).expect("xz encode");
        enc.finish().expect("xz finish");
        assert_eq!(roundtrip(xz), "Package: foo\n");

        let mut zst = Vec::new();
        let mut enc = zstd::stream::write::Encoder::new(&mut zst, 1).expect("zst encoder");
        enc.write_all(&plain).expect("zst encode");
        enc.finish().expect("zst finish");
        assert_eq!(roundtrip(zst), "Package: foo\n");
    }
}
