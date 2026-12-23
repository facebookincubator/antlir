/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Deleting snapshots whose source no longer exists.
//!
//! A snapshot records where it came from in `snapshot_source`, and
//! that turns out to be the whole garbage collection question. The
//! sync that writes the live dnf repos writes exactly the repos its
//! sets name, so a repo that drops out of every set also drops out of
//! `repos/BUCK`. Asking about set membership instead would get the
//! standalone repos and the deb suites wrong, because those were
//! never in a set and layers name them directly. Their sources still
//! exist, so they stay.
//!
//! It's a separate command rather than a step of `snapshot` because
//! the caller should get to say what's in scope. The fast snapshot
//! train collects the yum repos and the sets it just rewrote, while a
//! run snapshotting one deb suite shouldn't be deleting anything at
//! all, let alone something outside the files its diff will commit.
//!
//! `snapshot.bxl` supplies the inventory, since only buck can say
//! whether a source target still exists or what a generated set
//! names. This module decides which BUCK files go and deletes them.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use clap::Parser;
use serde::Deserialize;
use tracing::info;

/// One target already generated under the snapshot root.
#[derive(Debug, Clone, Deserialize)]
struct ExistingSnapshot {
    buck_file: PathBuf,
    label: String,
    /// The live target this snapshot was made from. Absent for a
    /// target the snapshotter didn't generate, which is never ours to
    /// delete.
    #[serde(default)]
    snapshot_source: Option<String>,
    source_exists: bool,
}

const BXL_TARGET: &str = "antlir//antlir/antlir2/package_managers/snapshot:snapshot.bxl:gc";

#[derive(Debug, Deserialize)]
struct GcConfig {
    existing_snapshots: Vec<ExistingSnapshot>,
    /// The snapshot targets each generated repo set BUCK file names,
    /// across the whole root rather than just the selection.
    repo_set_references: BTreeMap<PathBuf, Vec<String>>,
    /// Labels the expression selected, with repo sets already expanded
    /// to the snapshots they name.
    selected: BTreeSet<String>,
    snapshot_root_path: PathBuf,
}

/// Delete snapshotted targets whose source no longer exists.
///
/// The expression names the snapshots to consider, and a repo set
/// stands for itself and the snapshots it names. A snapshot goes when
/// the `snapshot_source` it was made from has been deleted, which is
/// how a repo that drops out of every dnf.conf eventually stops being
/// snapshotted. Nothing else about it matters: a standalone repo no
/// set has ever named stays for as long as its source does.
///
/// Run this after snapshotting the sets that used to name the deleted
/// repos. Until those sets are rewritten they still point at the
/// snapshots, and `gc` leaves a snapshot alone rather than leaving a
/// set dangling.
#[derive(Parser, Debug)]
pub(crate) struct Gc {
    /// Buck target patterns naming snapshotted repos, suites or repo
    /// sets, such as `fbcode//bot_generated/antlir/snapshot/yum/...`.
    #[clap(required = true)]
    targets: Vec<String>,

    /// Path to the buck2 binary. Defaults to `buck2` in PATH.
    #[clap(long, default_value = "buck2")]
    buck2: PathBuf,

    /// The cell-qualified package the generated BUCK files go under.
    #[clap(long, default_value = "fbcode//bot_generated/antlir/snapshot")]
    snapshot_root: String,

    /// Report what would be deleted without deleting it.
    #[clap(long)]
    dry_run: bool,
}

impl Gc {
    pub(crate) async fn run(self) -> Result<()> {
        let project_root = super::snapshot::project_root()?;
        let mut args: Vec<String> = vec![
            "bxl".to_owned(),
            "--client-metadata".to_owned(),
            "id=antlir_snapshot".to_owned(),
            BXL_TARGET.to_owned(),
            "--".to_owned(),
            "--snapshot_root".to_owned(),
            self.snapshot_root.clone(),
        ];
        for target in &self.targets {
            args.push("--target".to_owned());
            args.push(target.clone());
        }
        let config: GcConfig = super::snapshot::run_bxl(&self.buck2, &project_root, &args)
            .await
            .context("buck2 bxl gc failed")?;

        let stale = stale_buck_files(
            &config.existing_snapshots,
            &config.repo_set_references,
            &config.selected,
        );
        // The paths are the command's output either way, so a train log
        // and a dry run say the same thing.
        for buck_file in stale.keys() {
            println!("{}", buck_file.display());
        }
        if self.dry_run {
            return Ok(());
        }
        info!(
            count = stale.len(),
            selected = config.selected.len(),
            "garbage collecting snapshots whose source no longer exists"
        );
        delete(&project_root, &config.snapshot_root_path, &stale).await
    }
}

/// The generated BUCK files a run should delete, as a map from file to
/// the snapshots in it.
///
/// A file goes only when every target in it came from a source that's
/// gone. Targets sharing a file are collected as a group for the same
/// reason they're skipped as one: a file that still holds a live
/// target gets fixed by the rewrite that target's next snapshot does,
/// not by a deletion that would take the live target with it.
///
/// Only a file holding something the expression selected is a
/// candidate, but a snapshot another generated repo set still names
/// stays even then, because deleting it would leave that set dangling
/// until somebody snapshotted the set again. A set that's stale and
/// selected doesn't keep its repos alive, though. Repeating that step
/// to a fixpoint is what lets a deleted set and the repos only it
/// named go in one run instead of two.
fn stale_buck_files(
    existing: &[ExistingSnapshot],
    references: &BTreeMap<PathBuf, Vec<String>>,
    selected: &BTreeSet<String>,
) -> BTreeMap<PathBuf, Vec<ExistingSnapshot>> {
    let mut remaining: BTreeMap<PathBuf, Vec<ExistingSnapshot>> = BTreeMap::new();
    for snapshot in existing {
        remaining
            .entry(snapshot.buck_file.clone())
            .or_default()
            .push(snapshot.clone());
    }

    let mut stale = BTreeMap::new();
    loop {
        let collectable: Vec<PathBuf> = remaining
            .iter()
            .filter(|(buck_file, snapshots)| {
                snapshots.iter().any(|s| selected.contains(&s.label))
                    && snapshots.iter().all(|s| !s.source_exists)
                    && !snapshots.iter().any(|s| {
                        named_by_a_remaining_set(&s.label, buck_file, references, &remaining)
                    })
            })
            .map(|(buck_file, _)| buck_file.clone())
            .collect();
        if collectable.is_empty() {
            return stale;
        }
        for buck_file in collectable {
            let snapshots = remaining
                .remove(&buck_file)
                .expect("should still hold the file just found");
            stale.insert(buck_file, snapshots);
        }
    }
}

fn named_by_a_remaining_set(
    label: &str,
    buck_file: &Path,
    references: &BTreeMap<PathBuf, Vec<String>>,
    remaining: &BTreeMap<PathBuf, Vec<ExistingSnapshot>>,
) -> bool {
    references.iter().any(|(set_file, labels)| {
        // A set's deps include the set itself, so a file naming
        // itself must not keep itself alive.
        set_file != buck_file
            && remaining.contains_key(set_file)
            && labels.iter().any(|l| l == label)
    })
}

/// Delete the stale BUCK files, then any directories they leave empty
/// on the way back up to the snapshot root.
async fn delete(
    project_root: &Path,
    snapshot_root: &Path,
    stale: &BTreeMap<PathBuf, Vec<ExistingSnapshot>>,
) -> Result<()> {
    for (buck_file, snapshots) in stale {
        if !buck_file.starts_with(snapshot_root) || buck_file == snapshot_root {
            bail!(
                "refusing to garbage collect {}: not under the snapshot root {}",
                buck_file.display(),
                snapshot_root.display()
            );
        }
        for snapshot in snapshots {
            info!(
                label = snapshot.label,
                snapshot_source = snapshot.snapshot_source.as_deref().unwrap_or(""),
                "garbage collecting snapshot whose source no longer exists"
            );
        }
    }
    if stale.is_empty() {
        return Ok(());
    }

    let project_root = project_root.to_owned();
    let snapshot_root = snapshot_root.to_owned();
    let buck_files: Vec<PathBuf> = stale.keys().cloned().collect();
    tokio::task::spawn_blocking(move || -> Result<()> {
        // The same containment the BUCK writer uses, which matters
        // more here: these paths get deleted rather than written.
        let dir = cap_std::fs::Dir::open_ambient_dir(&project_root, cap_std::ambient_authority())
            .with_context(|| {
            format!("failed to open project root {}", project_root.display())
        })?;
        for buck_file in &buck_files {
            match dir.remove_file(buck_file) {
                Ok(()) => {}
                // The inventory saw the target, so the file was there then.
                // Somebody removing it since isn't a failure.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("failed to delete {}", buck_file.display()));
                }
            }
            // Prune what the file leaves empty, stopping at the first
            // directory that still holds something and never going
            // above the snapshot root.
            let mut parent = buck_file.parent();
            while let Some(path) = parent {
                if path == snapshot_root || !path.starts_with(&snapshot_root) {
                    break;
                }
                if dir.remove_dir(path).is_err() {
                    break;
                }
                parent = path.parent();
            }
        }
        Ok(())
    })
    .await
    .context("spawn_blocking failed")?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(buck_file: &str, label: &str, source_exists: bool) -> ExistingSnapshot {
        ExistingSnapshot {
            buck_file: PathBuf::from(buck_file),
            label: label.to_owned(),
            snapshot_source: Some(format!("fbcode//live:{label}")),
            source_exists,
        }
    }

    fn stale(
        existing: &[ExistingSnapshot],
        references: &BTreeMap<PathBuf, Vec<String>>,
        selected: &[&str],
    ) -> Vec<PathBuf> {
        stale_buck_files(
            existing,
            references,
            &selected.iter().map(|s| s.to_string()).collect(),
        )
        .into_keys()
        .collect()
    }

    /// Everything in the fixture, which is what pointing `gc` at the
    /// whole snapshot root selects.
    fn all(existing: &[ExistingSnapshot]) -> Vec<&str> {
        existing.iter().map(|s| s.label.as_str()).collect()
    }

    #[test]
    fn deleted_source_goes_and_unreferenced_live_source_stays() {
        // The c8 backports repo, whose source the sync removed, beside
        // a standalone repo and a deb suite. No generated set names
        // either of the latter in this fixture, which is exactly why
        // membership can't be the test.
        let existing = [
            snapshot("snap/yum/centos/8.x/backports/BUCK", "backports", false),
            snapshot("snap/yum/centos/9/systemd-cd/BUCK", "systemd-cd", true),
            snapshot("snap/deb/trixie/BUCK", "trixie", true),
            snapshot("snap/yum/common/BUCK", "common", false),
        ];
        assert_eq!(
            stale(&existing, &BTreeMap::new(), &all(&existing)),
            [
                PathBuf::from("snap/yum/centos/8.x/backports/BUCK"),
                PathBuf::from("snap/yum/common/BUCK"),
            ]
        );
    }

    #[test]
    fn a_file_holding_anything_live_or_unowned_stays() {
        let mut unowned = snapshot("snap/mixed/BUCK", "hand-written", true);
        unowned.snapshot_source = None;
        let existing = [
            snapshot("snap/sets/BUCK", "centos9", true),
            snapshot("snap/sets/BUCK", "centos8", false),
            snapshot("snap/mixed/BUCK", "gone", false),
            unowned,
        ];
        assert_eq!(
            stale(&existing, &BTreeMap::new(), &all(&existing)),
            Vec::<PathBuf>::new(),
            "the rewrite of a live co-located target drops the stale one"
        );
    }

    #[test]
    fn a_repo_a_remaining_set_names_stays_until_that_set_is_rewritten() {
        let existing = [
            snapshot("snap/yum/gone/BUCK", "gone", false),
            snapshot("snap/standalone/BUCK", "standalone", true),
        ];
        // A set's deps include itself, which is why "standalone" is in
        // its own list.
        let references = BTreeMap::from([(
            PathBuf::from("snap/standalone/BUCK"),
            vec!["gone".to_owned(), "standalone".to_owned()],
        )]);
        // Selecting the set too doesn't change anything while the set
        // itself is live. Snapshotting it again is what drops "gone"
        // from its membership, and the next gc collects the repo.
        assert_eq!(
            stale(&existing, &references, &all(&existing)),
            Vec::<PathBuf>::new(),
            "deleting it would leave the standalone set dangling"
        );
        let rewritten = BTreeMap::from([(
            PathBuf::from("snap/standalone/BUCK"),
            vec!["standalone".to_owned()],
        )]);
        assert_eq!(
            stale(&existing, &rewritten, &all(&existing)),
            [PathBuf::from("snap/yum/gone/BUCK")]
        );
    }

    #[test]
    fn a_deleted_set_and_the_repos_only_it_named_go_together() {
        let existing = [
            snapshot("snap/yum/gone/BUCK", "gone", false),
            snapshot("snap/yum/also-gone/BUCK", "also-gone", false),
            snapshot("snap/sets/BUCK", "centos8", false),
        ];
        let references = BTreeMap::from([(
            PathBuf::from("snap/sets/BUCK"),
            vec![
                "also-gone".to_owned(),
                "centos8".to_owned(),
                "gone".to_owned(),
            ],
        )]);
        assert_eq!(
            stale(&existing, &references, &all(&existing)),
            [
                PathBuf::from("snap/sets/BUCK"),
                PathBuf::from("snap/yum/also-gone/BUCK"),
                PathBuf::from("snap/yum/gone/BUCK"),
            ]
        );
    }

    #[test]
    fn only_what_the_expression_selected_is_a_candidate() {
        // A stale set the expression didn't name keeps the repos it
        // names, because this run isn't the one that gets to delete it.
        let existing = [
            snapshot("snap/yum/gone/BUCK", "gone", false),
            snapshot("snap/deb/gone/BUCK", "gone-suite", false),
            snapshot("snap/sets/BUCK", "centos8", false),
        ];
        let references = BTreeMap::from([(
            PathBuf::from("snap/sets/BUCK"),
            vec!["centos8".to_owned(), "gone".to_owned()],
        )]);
        assert_eq!(
            stale(&existing, &references, &["gone"]),
            Vec::<PathBuf>::new(),
            "the unselected set still names it"
        );
        assert_eq!(
            stale(&existing, &BTreeMap::new(), &["gone"]),
            [PathBuf::from("snap/yum/gone/BUCK")],
            "and a stale suite outside the expression isn't touched either"
        );
    }

    #[tokio::test]
    async fn delete_prunes_empty_directories_and_stops_at_the_rest() {
        let root = tempfile::tempdir().expect("tempdir");
        let snapshot_root = Path::new("fbcode/bot_generated/antlir/snapshot");
        let gone = snapshot_root.join("yum/centos/8.x/backports/BUCK");
        let kept = snapshot_root.join("yum/centos/9/backports/BUCK");
        for file in [&gone, &kept] {
            std::fs::create_dir_all(root.path().join(file.parent().expect("has a parent")))
                .expect("create dirs");
            std::fs::write(root.path().join(file), "generated\n").expect("write BUCK");
        }

        let stale = BTreeMap::from([(
            gone.clone(),
            vec![snapshot(&gone.to_string_lossy(), "backports", false)],
        )]);
        delete(root.path(), snapshot_root, &stale)
            .await
            .expect("delete should succeed");

        assert!(!root.path().join(&gone).exists(), "the stale BUCK goes");
        assert!(
            !root
                .path()
                .join(snapshot_root)
                .join("yum/centos/8.x")
                .exists(),
            "and so do the directories it leaves empty"
        );
        assert!(root.path().join(&kept).exists(), "a live sibling stays");

        // Deleting the last thing under the root still leaves the root.
        let stale = BTreeMap::from([(
            kept.clone(),
            vec![snapshot(&kept.to_string_lossy(), "backports", false)],
        )]);
        delete(root.path(), snapshot_root, &stale)
            .await
            .expect("delete should succeed");
        assert!(root.path().join(snapshot_root).is_dir(), "the root stays");
        assert!(
            !root.path().join(snapshot_root).join("yum").exists(),
            "everything below it was empty"
        );
    }

    #[tokio::test]
    async fn delete_refuses_a_path_outside_the_snapshot_root() {
        let root = tempfile::tempdir().expect("tempdir");
        let outside = BTreeMap::from([(
            PathBuf::from("fbcode/antlir/BUCK"),
            vec![snapshot("fbcode/antlir/BUCK", "antlir", false)],
        )]);
        let err = delete(
            root.path(),
            Path::new("fbcode/bot_generated/antlir/snapshot"),
            &outside,
        )
        .await
        .expect_err("a path outside the root must not be deleted");
        assert!(
            format!("{err:#}").contains("not under the snapshot root"),
            "unexpected error: {err:#}"
        );
    }
}
