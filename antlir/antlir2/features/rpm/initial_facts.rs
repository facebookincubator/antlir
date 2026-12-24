/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs::File;
use std::io::BufWriter;
use std::io::Seek;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;

use antlir2_facts::fact::FactsUpdate;
use antlir2_facts::fact::rpm::Rpm;
use antlir2_isolate::IsolationContext;
use antlir2_isolate::unshare;
use antlir2_path::PathExt;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use clap::Parser;

const SCRIPT: &str = include_str!("initial_facts.py");

/// The rpm facts a prebuilt image arrives with, as a `FactsUpdate`.
///
/// Everything antlir2 builds gets its package facts from the planner, but a
/// received image had no planner, so somebody has to ask its rpm database
/// once. That somebody lives here, next to the rest of the rpm feature, and
/// runs librpm from the build appliance rather than trusting whatever the
/// image contains.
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

/// CentOS/RHEL ship `/usr/libexec/platform-python` as a guaranteed-present
/// system interpreter. No other distro creates that path (Fedora, Debian,
/// ...), so fall back to resolving `python3` on $PATH inside the appliance.
fn interpreter(appliance: &Path) -> &'static str {
    const PLATFORM_PYTHON: &str = "/usr/libexec/platform-python";
    // symlink_metadata, not exists(): platform-python is typically a symlink,
    // and exists() would resolve its target against the *host* root
    if appliance
        .join_abs(PLATFORM_PYTHON)
        .symlink_metadata()
        .is_ok()
    {
        PLATFORM_PYTHON
    } else {
        "python3"
    }
}

fn initial_facts(root: &Path, appliance: &Path) -> Result<FactsUpdate> {
    let root = root.canonicalize().context("while canonicalizing root")?;
    let isol = unshare(
        IsolationContext::builder(appliance)
            .ephemeral(true)
            .inputs((Path::new("/__antlir2__/root"), root.as_path()))
            .tmpfs_overlay(Path::new("/__antlir2__/root"))
            .working_directory(Path::new("/"))
            .build(),
    )
    .context("while preparing rpm unshare")?;
    let out = isol
        .command("rpm")?
        .arg("--root")
        .arg("/__antlir2__/root")
        .arg("-E")
        .arg("%{_dbpath}")
        .output()
        .context("while getting rpm db path")?;
    let dbpath = std::str::from_utf8(&out.stdout).context("while decoding rpm db path")?;
    if !root.join_abs(Path::new(dbpath.trim())).exists() {
        // An image with no rpm database installed its packages some other
        // way, and there aren't any facts to invent for it
        tracing::warn!("rpm db does not exist in image {}", root.display());
        return Ok(FactsUpdate::default());
    }

    let mut script = memfd::MemfdOptions::default()
        .close_on_exec(false)
        .create("initial_facts.py")?
        .into_file();
    script.write_all(SCRIPT.as_bytes())?;
    script.rewind()?;
    let mut cmd = isol.command(interpreter(appliance))?;
    cmd.arg("-").arg("--installroot").arg("/__antlir2__/root");
    cmd.stdin(script);
    let out = cmd.output().context("while reading the rpm database")?;
    if !out.stderr.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&out.stderr));
    }
    ensure!(
        out.status.success(),
        "reading the rpm database failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rpms: Vec<Rpm> = serde_json::from_slice(&out.stdout).with_context(|| {
        format!(
            "while parsing rpm facts: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        )
    })?;
    let mut facts = FactsUpdate::default();
    for rpm in &rpms {
        facts.add_fact(rpm)?;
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
    if args.rootless {
        antlir2_rootless::unshare_new_userns().context("while setting up userns")?;
    }
    let _root_guard = rootless_ctx
        .map(|r| r.escalate())
        .transpose()
        .context("while re-escalating privileges")?;
    antlir2_isolate::unshare_and_privatize_mount_ns().context("while isolating mount ns")?;

    let facts = initial_facts(&args.root, &args.build_appliance)?;
    let out = BufWriter::new(File::create(&args.out).context("while opening output file")?);
    serde_json::to_writer(out, &facts).context("while serializing facts update")?;
    Ok(())
}
