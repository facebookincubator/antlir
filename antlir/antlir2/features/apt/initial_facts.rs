/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs::File;
use std::io::BufWriter;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;

use antlir2_facts::fact::FactsUpdate;
use antlir2_facts::fact::deb::Deb;
use anyhow::Context;
use anyhow::Result;
use clap::Parser;

/// The deb facts a prebuilt image arrives with, as a `FactsUpdate`.
///
/// Everything antlir2 builds gets its package facts from the planner, but a
/// received image had no planner, so somebody has to read its dpkg status
/// once. That somebody lives here, next to the rest of the apt feature. The
/// status file is plain text, so this needs no build appliance at all.
#[derive(Parser, Debug)]
struct Args {
    #[clap(long)]
    root: PathBuf,
    #[clap(long)]
    rootless: bool,
    #[clap(long)]
    out: PathBuf,
    /// The dpkg status itself, for the layer supplement an apt planner
    /// building on top of this image reads its parent from
    #[clap(long)]
    dpkg_status_out: Option<PathBuf>,
}

fn initial_facts(root: &Path, dpkg_status_out: Option<&Path>) -> Result<FactsUpdate> {
    let contents = match std::fs::read_to_string(root.join("var/lib/dpkg/status")) {
        Ok(contents) => contents,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            // An image without dpkg installed its packages some other way,
            // and there aren't any facts to invent for it
            tracing::warn!("dpkg status does not exist in image {}", root.display());
            if let Some(out) = dpkg_status_out {
                std::fs::write(out, "")?;
            }
            return Ok(FactsUpdate::default());
        }
        Err(e) => return Err(e).context("while reading dpkg status"),
    };
    if let Some(out) = dpkg_status_out {
        std::fs::write(out, &contents)?;
    }
    let mut facts = FactsUpdate::default();
    for package in dpkg_status::packages(&contents)
        .into_iter()
        .filter(|package| package.is_installed())
    {
        facts.add_fact(
            &Deb::builder()
                .name(package.name)
                .version(package.version)
                .arch(package.arch)
                .maybe_source(package.source)
                .maybe_installed_size(package.installed_size)
                .build(),
        )?;
    }
    Ok(facts)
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
    if let Some(out) = &args.dpkg_status_out {
        File::create(out).context("while creating dpkg status output")?;
    }
    if args.rootless {
        antlir2_rootless::unshare_new_userns().context("while setting up userns")?;
    }
    let _root_guard = rootless_ctx
        .map(|r| r.escalate())
        .transpose()
        .context("while re-escalating privileges")?;

    let facts = initial_facts(
        &args
            .root
            .canonicalize()
            .context("while canonicalizing root")?,
        args.dpkg_status_out.as_deref(),
    )?;
    let out = BufWriter::new(File::create(&args.out).context("while opening output file")?);
    serde_json::to_writer(out, &facts).context("while serializing facts update")?;
    Ok(())
}
