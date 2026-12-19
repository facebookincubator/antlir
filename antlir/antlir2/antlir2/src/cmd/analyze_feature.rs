/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[cfg(feature = "bundled_plugins")]
use std::fs::File;
#[cfg(feature = "bundled_plugins")]
use std::io::BufWriter;
use std::path::PathBuf;

#[cfg(feature = "bundled_plugins")]
use antlir2_depgraph_if::AnalyzedFeature;
use antlir2_features::Feature;
#[cfg(feature = "bundled_plugins")]
use anyhow::Context;
use clap::Parser;
use json_arg::JsonFile;

use crate::Result;

#[derive(Parser, Debug)]
/// Analyze a single feature with the bundled implementations. Only
/// available in bundled builds; dynamic builds use the standalone
/// `analyze` binary with `--plugin` instead.
pub(crate) struct AnalyzeFeature {
    #[clap(long)]
    /// Path to the feature JSON to analyze
    feature: JsonFile<Feature>,
    #[clap(long)]
    /// Path to write the analyzed feature JSON to
    out: PathBuf,
}

impl AnalyzeFeature {
    pub(crate) fn run(self) -> Result<()> {
        #[cfg(feature = "bundled_plugins")]
        {
            let feature = self.feature.into_inner();
            let bundled = antlir2_plugins::as_requires_provides(&feature)
                .context("while loading bundled feature implementation")?;
            let requires = bundled
                .requires()
                .map_err(anyhow::Error::msg)
                .context("while determining feature requires")?;
            let provides = bundled
                .provides()
                .map_err(anyhow::Error::msg)
                .context("while determining feature provides")?;
            let analyzed = AnalyzedFeature::new(feature, requires, provides);
            let mut out =
                BufWriter::new(File::create(&self.out).context("while opening output file")?);
            serde_json::to_writer(&mut out, &analyzed).context("while serializing analysis")?;
            Ok(())
        }
        #[cfg(not(feature = "bundled_plugins"))]
        {
            Err(anyhow::anyhow!(
                "analyze-feature is only available in bundled builds; \
                 use the analyze binary with --plugin instead"
            )
            .into())
        }
    }
}
