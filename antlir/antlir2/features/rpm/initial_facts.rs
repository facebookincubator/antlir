/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs::File;
use std::io::BufWriter;
use std::path::PathBuf;

use antlir2_facts::fact::FactsUpdate;
use anyhow::Context;
use anyhow::Result;
use clap::Parser;

/// The rpm facts a prebuilt image arrives with, as a `FactsUpdate`.
///
/// A received image had no planner to record its transactions, so somebody
/// has to ask its rpm database once. That somebody lives here, next to the
/// rest of the rpm feature.
#[derive(Parser, Debug)]
struct Args {
    #[clap(long)]
    root: PathBuf,
    #[clap(long)]
    build_appliance: PathBuf,
    #[clap(long)]
    rootless: bool,
    #[clap(long)]
    out: PathBuf,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .init();
    let args = Args::parse();

    // Create the output as the unprivileged user first, the way the planner
    // does, so no root-owned file is left in buck-out
    let rootless_ctx = if !args.rootless {
        Some(antlir2_rootless::init().context("while setting up antlir2_rootless")?)
    } else {
        None
    };
    File::create(&args.out).context("while creating output file")?;
    if args.rootless {
        antlir2_rootless::unshare_new_userns().context("while setting up userns")?;
    }
    let _root_guard = rootless_ctx
        .map(|r| r.escalate())
        .transpose()
        .context("while re-escalating privileges")?;
    antlir2_isolate::unshare_and_privatize_mount_ns().context("while isolating mount ns")?;

    let mut facts = FactsUpdate::default();
    for rpm in &rpmdb::installed_rpms(&args.root, &args.build_appliance)? {
        facts.add_fact(rpm)?;
    }
    let out = BufWriter::new(File::create(&args.out).context("while opening output file")?);
    serde_json::to_writer(out, &facts).context("while serializing facts update")?;
    Ok(())
}
