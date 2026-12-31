/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Reading package facts out of an image's rpm database.
//!
//! The planner knows what every transaction it resolves does, so a layer
//! antlir2 builds normally never has to ask the image what ended up in it.
//! Two cases fall outside that: a prebuilt image had no planner, and chef
//! recipes can shell out to dnf while chef converges, after antlir2 has
//! already installed everything the recipes asked for properly. Both read
//! the database with librpm from the build appliance rather than trusting
//! whatever the image contains.

use std::collections::BTreeMap;
use std::io::Seek;
use std::io::Write as _;
use std::path::Path;

use antlir2_facts::fact::Fact;
use antlir2_facts::fact::FactsUpdate;
use antlir2_facts::fact::rpm::InstallReason;
use antlir2_facts::fact::rpm::Rpm;
use antlir2_isolate::IsolationContext;
use antlir2_isolate::unshare;
use antlir2_path::PathExt;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;

const SCRIPT: &str = include_str!("rpmdb.py");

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

/// Every package installed in `root`, as facts. An image with no rpm
/// database has none to report, and neither do imported signing keys:
/// `gpg-pubkey` isn't in any transaction a planner resolves, so it isn't
/// a package fact here either.
#[tracing::instrument(skip_all, fields(root=%root.display()))]
pub fn installed_rpms(root: &Path, appliance: &Path) -> Result<Vec<Rpm>> {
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
        tracing::warn!("rpm db does not exist in image {}", root.display());
        return Ok(Vec::new());
    }

    let mut script = memfd::MemfdOptions::default()
        .close_on_exec(false)
        .create("rpmdb.py")?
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
    Ok(rpms
        .into_iter()
        .filter(|rpm| rpm.name() != "gpg-pubkey")
        .collect())
}

fn with_reason(rpm: &Rpm, reason: Option<InstallReason>) -> Rpm {
    Rpm::builder()
        .name(rpm.name())
        .epoch(rpm.epoch())
        .version(rpm.version())
        .release(rpm.release())
        .arch(rpm.arch())
        .maybe_changelog(rpm.changelog().map(str::to_owned))
        .maybe_size(rpm.size())
        .maybe_source_rpm(rpm.source_rpm().map(str::to_owned))
        .maybe_reason(reason)
        .build()
}

/// What changed between two reads of the same rpm database, as a
/// `FactsUpdate` that layers over the facts the planner already recorded.
///
/// Only the difference is reported. A package both reads agree on keeps
/// the fact its planner wrote, changelog and all, and a package the second
/// read can't find a reason for keeps the reason the first read found,
/// since losing dnf's history to a recipe shouldn't erase what antlir2
/// already knew.
pub fn diff(before: &[Rpm], after: &[Rpm]) -> Result<FactsUpdate> {
    fn by_key(rpms: &[Rpm]) -> BTreeMap<Vec<u8>, &Rpm> {
        rpms.iter()
            .map(|rpm| (rpm.key().as_ref().to_vec(), rpm))
            .collect()
    }
    let before = by_key(before);
    let after = by_key(after);

    let mut facts = FactsUpdate::default();
    for (key, rpm) in &before {
        if !after.contains_key(key) {
            facts.remove_key::<Rpm>(rpm.key())?;
        }
    }
    for (key, rpm) in &after {
        match before.get(key) {
            None => facts.add_fact(*rpm)?,
            Some(old) => {
                let rpm = match rpm.reason() {
                    Some(_) => (*rpm).clone(),
                    None => with_reason(rpm, old.reason()),
                };
                if rpm != **old {
                    facts.add_fact(&rpm)?;
                }
            }
        }
    }
    Ok(facts)
}

#[cfg(test)]
mod test {
    use super::*;

    fn rpm(name: &str, reason: Option<InstallReason>) -> Rpm {
        Rpm::builder()
            .name(name)
            .version("1")
            .release("1")
            .arch("noarch")
            .changelog("- Example changelog")
            .maybe_reason(reason)
            .build()
    }

    fn added(facts: &FactsUpdate) -> Vec<String> {
        facts
            .add()
            .iter()
            .map(|fact| {
                fact.value()["name"]
                    .as_str()
                    .expect("rpm facts have names")
                    .to_owned()
            })
            .collect()
    }

    fn removed(facts: &FactsUpdate) -> Vec<String> {
        facts
            .remove()
            .iter()
            .map(|fact| String::from_utf8_lossy(fact.key().as_ref()).into_owned())
            .collect()
    }

    #[test]
    fn only_the_difference_is_reported() {
        let before = vec![
            rpm("untouched", Some(InstallReason::User)),
            rpm("removed", Some(InstallReason::User)),
            rpm("removed-dep", Some(InstallReason::Dependency)),
            rpm("marked", Some(InstallReason::Dependency)),
            // the second read couldn't see dnf's history at all
            rpm("reason-lost", Some(InstallReason::Dependency)),
        ];
        let after = vec![
            rpm("untouched", Some(InstallReason::User)),
            rpm("installed", Some(InstallReason::User)),
            rpm("marked", Some(InstallReason::User)),
            rpm("reason-lost", None),
        ];

        let facts = diff(&before, &after).expect("diff succeeds");
        assert_eq!(
            removed(&facts),
            ["removed-dep:1-1.noarch", "removed:1-1.noarch"]
        );
        assert_eq!(added(&facts), ["installed", "marked"]);
        // the marked package carries its whole fact, not just the reason,
        // because the header is right there to read
        let marked = facts
            .add()
            .iter()
            .find(|fact| fact.value()["name"] == "marked")
            .expect("marked is reported");
        assert_eq!(marked.value()["reason"], "user");
        assert_eq!(marked.value()["changelog"], "- Example changelog");
        assert!(facts.update().is_empty());
    }

    #[test]
    fn nothing_changed() {
        let rpms = vec![rpm("foo", Some(InstallReason::User))];
        assert_eq!(
            diff(&rpms, &rpms).expect("diff succeeds"),
            FactsUpdate::default()
        );
    }
}
