/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use clap::Parser;
use clap::ValueEnum;

#[derive(Debug, Parser)]
pub(crate) struct Decompress {
    input: PathBuf,
    out: PathBuf,
    #[clap(long)]
    format: Format,
}

#[derive(Debug, Clone, ValueEnum)]
enum Format {
    Gz,
    Xz,
    Zst,
}

impl Decompress {
    pub(crate) fn run(&self) -> Result<()> {
        let input = io::BufReader::new(
            std::fs::File::open(&self.input)
                .with_context(|| format!("failed to open {}", self.input.display()))?,
        );
        let mut output = io::BufWriter::new(
            std::fs::File::create(&self.out)
                .with_context(|| format!("failed to create {}", self.out.display()))?,
        );

        match self.format {
            Format::Gz => {
                let mut decoder = flate2::read::GzDecoder::new(input);
                io::copy(&mut decoder, &mut output).context("failed to decompress gzip")?;
            }
            Format::Xz => {
                let mut decoder = liblzma::read::XzDecoder::new(input);
                io::copy(&mut decoder, &mut output).context("failed to decompress xz")?;
            }
            Format::Zst => {
                let mut decoder =
                    zstd::stream::read::Decoder::new(input).context("failed to open zstd")?;
                io::copy(&mut decoder, &mut output).context("failed to decompress zstd")?;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    use std::io::Write as _;

    use super::*;

    #[test]
    fn decompress_zst_round_trip() {
        let dir =
            std::env::temp_dir().join(format!("metadata-decompress-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let input = dir.join("primary.xml.zst");
        let out = dir.join("primary.xml");
        let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 3).expect("zstd encoder");
        encoder.write_all(b"<metadata/>").expect("compress");
        std::fs::write(&input, encoder.finish().expect("finish zstd")).expect("write input");

        Decompress {
            input,
            out: out.clone(),
            format: Format::Zst,
        }
        .run()
        .expect("decompress should succeed");

        let mut contents = String::new();
        std::fs::File::open(&out)
            .expect("open output")
            .read_to_string(&mut contents)
            .expect("read output");
        assert_eq!(contents, "<metadata/>");
        std::fs::remove_dir_all(&dir).ok();
    }
}
