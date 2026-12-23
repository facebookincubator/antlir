/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use chrono::Utc;
use clap::Parser;
use find_root::find_repo_root;
use serde::Deserialize;
use snapshot_common::Checksums;
use snapshot_common::Package;
use tokio::process::Command;
use tracing::info;
use tracing::warn;

use super::blob_status::Entry;
use super::buck_files;
use super::buck_target::DebSuite;
use super::buck_target::DescribedTarget;
use super::buck_target::YumRepo;
use super::buck_target::YumRepoSet;
use super::buck_target::make_repomd_checksums;
use super::progress;
use super::storage::MissingPackageBehavior;
use super::storage::SnapshotSettings;
use super::storage::StorageConfig;
use super::unchanged::SkippedNoChanges;

const BXL_TARGET: &str = "antlir//antlir/antlir2/package_managers/snapshot:snapshot.bxl:prepare";

#[derive(Debug, Clone, Deserialize)]
struct SnapshotConfig {
    targets: Vec<TargetConfig>,
    /// Repo sets whose members are in `targets`, with membership
    /// already rewritten to snapshot labels by prepare.
    #[serde(default)]
    repo_sets: Vec<RepoSetConfig>,
}

#[derive(Debug, Clone, Deserialize)]
struct RepoSetConfig {
    buck_package: PathBuf,
    target_name: String,
    source_label: String,
    repos_by_arch: BTreeMap<String, Vec<String>>,
}

impl RepoSetConfig {
    fn described_target(&self) -> Result<DescribedTarget> {
        let label = |s: &str| {
            buck_label::Label::new(s.to_owned())
                .map_err(|e| anyhow::anyhow!("invalid label {s}: {e}"))
        };
        Ok(DescribedTarget {
            package_path: self.buck_package.clone(),
            target: Box::new(YumRepoSet {
                name: self.target_name.clone(),
                repos_by_arch: self
                    .repos_by_arch
                    .iter()
                    .map(|(arch, repos)| {
                        Ok((
                            arch.clone(),
                            repos.iter().map(|r| label(r)).collect::<Result<_>>()?,
                        ))
                    })
                    .collect::<Result<_>>()?,
                snapshot_source: Some(label(&self.source_label)?),
                visibility: vec!["PUBLIC".to_owned()],
            }),
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
struct YumArchConfig {
    arch: String,
    arch_modifier: String,
    metadata_tree: PathBuf,
    packages_baseurl: String,
    packages_indexes: Vec<PathBuf>,
    /// Entrypoint checksums of the previously generated snapshot for
    /// this arch (read from its `YumRepoInfo` by `snapshot.bxl`), if it
    /// has ever been snapshotted. Absent under `--rewrite-unchanged`,
    /// which skips the comparison entirely.
    #[serde(default)]
    previous_repomd_checksums: Option<Checksums>,
}

#[derive(Debug, Clone, Deserialize)]
struct TargetConfig {
    kind: RepoKind,
    buck_package: PathBuf,
    target_name: String,
    tree_prefix: String,
    snapshot_settings: SnapshotSettings,
    #[serde(default)]
    package_subtargets: Vec<String>,
    /// Extra rule attrs serialized verbatim into the generated
    /// target, from `SnapshottableInfo.attrs`. JSON values keyed by
    /// attr name (e.g. yum `gpg_keys` labels). The snapshotter does
    /// not interpret or store them.
    #[serde(default)]
    attrs: BTreeMap<String, serde_json::Value>,
    // Original label of the target being snapshotted, e.g.
    // "fbcode//antlir/antlir2/package_managers/yum:kernel-6.13.2-0_fbk7"
    #[serde(default)]
    source_label: Option<String>,
    // Yum-only: grouped arch entries
    #[serde(default)]
    arches: Vec<YumArchConfig>,
    // Deb-only
    #[serde(default)]
    metadata_tree: Option<PathBuf>,
    /// Entrypoint checksums of the previously generated snapshot (read
    /// from its `DebSuiteInfo` by `snapshot.bxl`), if it has ever been
    /// snapshotted. Absent under `--rewrite-unchanged`.
    #[serde(default)]
    previous_inrelease_checksums: Option<Checksums>,
    #[serde(default)]
    packages_baseurl: Option<String>,
    #[serde(default)]
    packages_indexes: Vec<PathBuf>,
    /// The same deb indexes, grouped by the architecture whose
    /// repodata each one is. Membership comes from here; the flat
    /// list above is only for uploading blobs.
    #[serde(default)]
    packages_indexes_by_arch: BTreeMap<String, Vec<PathBuf>>,
    #[serde(default)]
    architectures: Vec<String>,
    #[serde(default)]
    components: Vec<String>,
    #[serde(default)]
    distribution: Option<String>,
    /// Deb-only: file listing the `{name}_{version}_{arch}` members to
    /// upload, one per line. The snapshot keeps all of the suite's metadata
    /// but only these packages (those the suite does not have are ignored).
    #[serde(default)]
    members_allowlist: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RepoKind {
    Yum,
    Deb,
}

/// Run the full snapshot pipeline for one or more Buck target patterns.
///
/// Internally spawns `buck2 bxl` to analyze the targets and materialize
/// their metadata trees and package indexes, then uploads everything to
/// the per-target storage backend, and finally writes the regenerated
/// BUCK files.
#[derive(Parser, Debug)]
pub(crate) struct Snapshot {
    /// Buck target patterns to snapshot.
    #[clap(required = true)]
    targets: Vec<String>,

    /// Timestamp tag for this snapshot (e.g. "2026-05-21T15:00:00"). Used
    /// in the storage tree prefix so concurrent snapshots don't collide.
    /// Defaults to the current UTC time. ":" is allowed.
    #[clap(long)]
    timestamp: Option<String>,

    /// Path to the buck2 binary. Defaults to `buck2` in PATH.
    #[clap(long, default_value = "buck2")]
    buck2: PathBuf,

    /// How many packages to download and upload at once. Lower this if the
    /// mirror sheds connections under the default fan-out.
    #[clap(long, default_value_t = 100)]
    concurrency: usize,

    /// The cell-qualified package the generated BUCK files go under; a
    /// target's goes in a package below it named after the target, or at its
    /// `snapshot_buck_file`.
    #[clap(long, default_value = "fbcode//bot_generated/antlir/snapshot")]
    snapshot_root: String,

    /// Rewrite BUCK files even if we believe the snapshot to be unchanged. Use
    /// for any format changes to the BUCK files that do not change the actual
    /// underlying representation of the snapshot. Skips the unchanged check
    /// entirely: previous snapshot targets are not even analyzed, so their
    /// metadata trees are never built and no entrypoint comparison runs.
    #[clap(long)]
    rewrite_unchanged: bool,
}

struct ArchResult {
    arch: String,
    arch_modifier: String,
    dropped: std::collections::BTreeSet<String>,
    repomd_checksums: Checksums,
}

struct DebResult {
    dropped: std::collections::BTreeSet<String>,
    inrelease_checksums: Checksums,
}

fn read_allowlist(project_root: &Path, path: &Path) -> Result<BTreeSet<String>> {
    let contents = std::fs::read_to_string(project_root.join(path))
        .with_context(|| format!("failed to read members allowlist {}", path.display()))?;
    Ok(contents
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_owned)
        .collect())
}

fn entry_nevra(entry: &Entry) -> Option<String> {
    let field = |name| entry.rest().get(name)?.as_str();
    Some(format!(
        "{}_{}_{}",
        field("package")?,
        field("version")?,
        field("architecture")?
    ))
}

impl Snapshot {
    pub(crate) async fn run(self, fb: fbinit::FacebookInit) -> Result<()> {
        if self.concurrency == 0 {
            bail!("--concurrency must be at least 1");
        }
        // Timestamp may contain ":" (desired per user), defaults to format with ":".
        let timestamp = self
            .timestamp
            .unwrap_or_else(|| Utc::now().format("%Y-%m-%d+%H:%M:%S").to_string());
        info!(%timestamp, "snapshot timestamp");

        let project_root = project_root()?;

        let bxl_pb = progress::spinner("Running buck2 bxl prepare");
        let config = run_bxl_prepare(BxlPrepareRequest {
            buck2: &self.buck2,
            project_root: &project_root,
            snapshot_root: &self.snapshot_root,
            targets: &self.targets,
            timestamp: &timestamp,
            rewrite_unchanged: self.rewrite_unchanged,
        })
        .await
        .context("buck2 bxl preparation failed")?;
        bxl_pb.finish_with_message("buck2 bxl prepare complete");

        // Cheap unchanged check, right after prepare: hash just the
        // entrypoint file (repomd.xml / InRelease) inside each freshly
        // built metadata tree and compare against the checksums the
        // previous snapshot was pinned with. The entrypoint recursively
        // pins everything downstream, so equality means nothing could
        // have changed; skip uploads/downloads and BUCK rewrites for
        // those targets. `--rewrite-unchanged` skips even this: prepare
        // never analyzed the previous targets, and no comparison runs.
        let skipped = if self.rewrite_unchanged {
            BTreeSet::new()
        } else {
            unchanged_targets(&config, &project_root)
        };
        for target in &config.targets {
            if skipped.contains(&target.target_name) {
                info!(
                    target_name = target.target_name,
                    "skipping snapshot: entrypoint unchanged"
                );
            }
        }
        if !config.targets.is_empty() && skipped.len() == config.targets.len() {
            // The repos didn't move, but a set still can: its membership
            // comes from the live set, and it may not have been written
            // at all yet. Only skip when the sets on disk already say
            // exactly what this run would write.
            let rendered = buck_files::render_all(
                config
                    .repo_sets
                    .iter()
                    .map(RepoSetConfig::described_target)
                    .collect::<Result<_>>()?,
            )
            .context("failed to render repo set BUCK files")?;
            let changed: BTreeMap<PathBuf, String> = rendered
                .into_iter()
                .filter(|(path, content)| {
                    std::fs::read_to_string(project_root.join(path))
                        .map(|existing| existing != *content)
                        .unwrap_or(true)
                })
                .collect();
            if changed.is_empty() {
                warn!(
                    "{}: entrypoint unchanged for {} target(s), skipping snapshot",
                    super::unchanged::SKIP_MARKER,
                    skipped.len()
                );
                return Err(SkippedNoChanges.into());
            }
            info!(
                count = changed.len(),
                "repos unchanged; writing repo sets whose membership moved"
            );
            return write_buck_files_concurrent(&project_root, changed)
                .await
                .context("failed to write repo set BUCK files");
        }

        let mut described = Vec::new();

        // Compute progress total; skip targets with 0 arches (they will bail later with clear error)
        let total: usize = config
            .targets
            .iter()
            .filter(|t| !skipped.contains(&t.target_name))
            .map(|t| match t.kind {
                RepoKind::Yum => t.arches.len(),
                RepoKind::Deb => 1,
            })
            .sum();
        let overall_pb = progress::bar(total.max(1), "Snapshotting targets");

        for target in &config.targets {
            if skipped.contains(&target.target_name) {
                continue;
            }
            match target.kind {
                RepoKind::Yum => {
                    if target.arches.is_empty() {
                        bail!("no architectures found for target {}", target.target_name);
                    }
                    let mut arch_results = Vec::new();
                    for arch_cfg in &target.arches {
                        info!(
                            target_name = target.target_name,
                            arch = arch_cfg.arch,
                            "snapshotting yum arch"
                        );
                        let arch_pb = progress::spinner(format!(
                            "Snapshotting {} [{}]",
                            target.target_name, arch_cfg.arch
                        ));
                        let ar = snapshot_yum_arch(
                            arch_cfg,
                            target,
                            &project_root,
                            fb,
                            self.concurrency,
                        )
                        .await?;
                        arch_pb.finish_with_message(format!(
                            "Snapshotted {} [{}]",
                            target.target_name, arch_cfg.arch
                        ));
                        arch_results.push(ar);
                        overall_pb.inc(1);
                    }
                    let index_paths: Vec<(String, PathBuf)> = target
                        .arches
                        .iter()
                        .flat_map(|a| {
                            a.packages_indexes
                                .iter()
                                .cloned()
                                .map(move |path| (a.arch.clone(), path))
                        })
                        .collect();
                    let dropped: std::collections::BTreeSet<String> = arch_results
                        .iter()
                        .flat_map(|r| r.dropped.iter().cloned())
                        .collect();
                    let members = read_member_nevras(&project_root, &index_paths, &dropped).await?;
                    let dt = generate_yum_target(target, &arch_results, members)?;
                    described.push(dt);
                }
                RepoKind::Deb => {
                    info!(target_name = target.target_name, "snapshotting deb suite");
                    let suite_pb =
                        progress::spinner(format!("Snapshotting {} (deb)", target.target_name));
                    let deb_result =
                        snapshot_deb_target(target, &project_root, fb, self.concurrency).await?;
                    suite_pb.finish_with_message(format!("Snapshotted {}", target.target_name));
                    let index_paths: Vec<(String, PathBuf)> = target
                        .packages_indexes_by_arch
                        .iter()
                        .flat_map(|(arch, paths)| {
                            paths.iter().cloned().map(move |path| (arch.clone(), path))
                        })
                        .collect();
                    let mut members =
                        read_member_nevras(&project_root, &index_paths, &deb_result.dropped)
                            .await?;
                    if let Some(allowlist) = &target.members_allowlist {
                        let allowlist = read_allowlist(&project_root, allowlist)?;
                        members.retain(|nevra, _| allowlist.contains(nevra));
                    }
                    let dt = generate_deb_target(target, &deb_result, members)?;
                    described.push(dt);
                    overall_pb.inc(1);
                }
            }
        }
        overall_pb.finish_with_message("All targets snapshotted");
        described.extend(
            config
                .repo_sets
                .iter()
                .map(RepoSetConfig::described_target)
                .collect::<Result<Vec<_>>>()?,
        );

        let rendered = buck_files::render_all(described).context("failed to render BUCK files")?;
        info!(count = rendered.len(), "writing BUCK files");
        write_buck_files_concurrent(&project_root, rendered)
            .await
            .context("failed to write BUCK files")?;

        Ok(())
    }
}

async fn write_buck_files_concurrent(
    project_root: &Path,
    rendered: BTreeMap<PathBuf, String>,
) -> Result<()> {
    // Use cap-std Dir for containment: prevents out-of-tree writes via .. or symlink escape.
    // All operations after opening the project root are relative to the Dir handle.
    let project_root_owned = project_root.to_owned();
    tokio::task::spawn_blocking(move || -> Result<()> {
        use cap_std::fs::Dir;
        let dir = Dir::open_ambient_dir(&project_root_owned, cap_std::ambient_authority())
            .with_context(|| {
                format!(
                    "failed to open project root {}",
                    project_root_owned.display()
                )
            })?;

        // Deduplicated parent creation (cap-std Dir provides containment against out-of-tree writes)
        let mut parents: BTreeSet<PathBuf> = BTreeSet::new();
        for path in rendered.keys() {
            if let Some(parent) = path.parent() {
                parents.insert(parent.to_owned());
            }
        }
        for parent in &parents {
            dir.create_dir_all(parent)
                .with_context(|| format!("failed to create directory {}", parent.display()))?;
        }

        // Sequential writes are sufficient for BUCK files (small count, small size)
        // and avoid FD exhaustion vs unbounded try_join_all. If needed, can be
        // parallelized with scoped threads bounded to 50.
        for (rel_path, content) in &rendered {
            dir.write(rel_path, content.as_bytes())
                .with_context(|| format!("failed to write {}", rel_path.display()))?;
        }

        Ok(())
    })
    .await
    .context("spawn_blocking failed")??;

    Ok(())
}

struct BxlPrepareRequest<'a> {
    buck2: &'a Path,
    project_root: &'a Path,
    snapshot_root: &'a str,
    targets: &'a [String],
    timestamp: &'a str,
    rewrite_unchanged: bool,
}

async fn run_bxl_prepare(
    BxlPrepareRequest {
        buck2,
        project_root,
        snapshot_root,
        targets,
        timestamp,
        rewrite_unchanged,
    }: BxlPrepareRequest<'_>,
) -> Result<SnapshotConfig> {
    let mut args: Vec<String> = vec![
        "bxl".to_owned(),
        "--client-metadata".to_owned(),
        "id=antlir_snapshot".to_owned(),
        // The snapshot timestamp doubles as a cache buster: the
        // prepare analyses read it via `read_config` (see
        // `_cache_buster` in the yum/deb rules) and fold it into the
        // nondeterministic entrypoint downloads (repomd.xml,
        // InRelease), which are the one unpinned input and would
        // otherwise serve a stale cached copy forever. Everything
        // downstream is checksum-pinned and stays cached.
        "-c".to_owned(),
        format!("antlir_snapshot.cache_buster={timestamp}"),
        BXL_TARGET.to_owned(),
        "--".to_owned(),
        "--snapshot_root".to_owned(),
        snapshot_root.to_owned(),
        "--timestamp".to_owned(),
        timestamp.to_owned(),
    ];
    for target in targets {
        args.push("--target".to_owned());
        args.push(target.clone());
    }
    if rewrite_unchanged {
        args.push("--rewrite-unchanged=true".to_owned());
    }
    run_bxl(buck2, project_root, &args).await
}

pub(crate) fn project_root() -> Result<PathBuf> {
    let current_exe = std::env::current_exe().context("while getting current_exe")?;
    let project_root = find_repo_root(current_exe).context("while finding repo root")?;
    info!(project_root = %project_root.display(), "resolved project root");
    Ok(project_root)
}

/// Spawn `buck2 bxl` and read the JSON config whose path it prints.
/// Both `prepare` and `gc` talk to the binary this way.
pub(crate) async fn run_bxl<T: serde::de::DeserializeOwned>(
    buck2: &Path,
    project_root: &Path,
    args: &[String],
) -> Result<T> {
    let mut cmd = Command::new(buck2);
    cmd.current_dir(project_root);
    cmd.args(args);
    cmd.stderr(std::process::Stdio::inherit());
    cmd.stdout(std::process::Stdio::piped());

    info!(buck2 = %buck2.display(), ?args, "spawning buck2 bxl");
    let child = cmd.spawn().context("failed to spawn buck2 bxl")?;
    let output = child
        .wait_with_output()
        .await
        .context("failed to wait for buck2 bxl")?;
    if !output.status.success() {
        // Include truncated stdout for debugging BXL failures
        let stdout_lossy = String::from_utf8_lossy(&output.stdout);
        let truncated = if stdout_lossy.len() > 4096 {
            let boundary = stdout_lossy.floor_char_boundary(4096);
            format!("{}... (truncated)", &stdout_lossy[..boundary])
        } else {
            stdout_lossy.to_string()
        };
        bail!(
            "buck2 bxl exited with {} stdout: {}",
            output.status,
            truncated
        );
    }

    let stdout = std::str::from_utf8(&output.stdout).context("buck2 bxl stdout was not utf-8")?;
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("buck2 bxl produced no stdout — config path missing. {stderr}");
    }
    let config_path = PathBuf::from(trimmed);

    let contents = tokio::fs::read_to_string(&config_path)
        .await
        .with_context(|| format!("failed to read {}", config_path.display()))?;
    serde_json::from_str(&contents)
        .with_context(|| format!("failed to parse config JSON at {}", config_path.display()))
}

/// Generic snapshot of a single metadata tree + package indexes, used for both
/// yum and deb. It uploads the metadata tree and every package blob, and
/// returns the checksums of the repo entrypoint file (`repodata/repomd.xml`
/// for yum, `dists/<distribution>/InRelease` for deb). The generated BUCK
/// file carries only those checksums: buck2 pins the entrypoint with them
/// and everything downstream is pinned by the checksums inside it. No
/// index.json is computed, saved, or read anywhere in this flow.
struct SnapshotOneRequest<'a> {
    metadata_tree: PathBuf,
    packages_indexes: Vec<PathBuf>,
    packages_baseurl: String,
    tree_prefix: String,
    storage_config: &'a StorageConfig,
    missing_package_behavior: MissingPackageBehavior,
    concurrency: usize,
    /// Arch being snapshotted (yum only; deb snapshots all arches at
    /// once), used to substitute `{arch}` in storage patterns.
    arch: Option<String>,
    members_allowlist: Option<PathBuf>,
    /// Relpath (within the snapshot tree) of the repo entrypoint file
    /// whose checksums anchor the generated target: `repodata/repomd.xml`
    /// for yum, `dists/<distribution>/InRelease` for deb. The generated
    /// BUCK pins this file and nothing else; no index.json checksums are
    /// emitted any more.
    entrypoint_relpath: String,
}

async fn snapshot_one(
    req: SnapshotOneRequest<'_>,
    project_root: &Path,
    fb: fbinit::FacebookInit,
) -> Result<(Checksums, std::collections::BTreeSet<String>)> {
    // Use a single storage session for the whole snapshot – Manifold provides
    // read-after-write consistency, so we don't need fallback logic and we
    // avoid creating multiple clients.
    let storage: std::sync::Arc<dyn super::storage::Storage> = req
        .storage_config
        .build_with_tree_prefix(fb, &req.tree_prefix, req.arch.as_deref())
        .with_context(|| format!("failed to build storage for {}", req.tree_prefix))?
        .into();

    info!(
        tree_prefix = %req.tree_prefix,
        metadata_tree = %req.metadata_tree.display(),
        "uploading metadata"
    );
    let metadata_out = super::metadata::snapshot_metadata(storage.clone(), &req.metadata_tree)
        .await
        .context("metadata snapshot failed")?;

    let mut all_entries = read_all_entries(project_root, &req.packages_indexes).await?;
    if let Some(allowlist) = &req.members_allowlist {
        let allowlist = read_allowlist(project_root, allowlist)?;
        all_entries.retain(|e| entry_nevra(e).is_some_and(|n| allowlist.contains(&n)));
        info!(
            count = all_entries.len(),
            "uploading only the allowlisted packages"
        );
    }

    let blob_status = super::blob_status::check_blob_status(&*storage, all_entries.clone())
        .await
        .context("blob status check failed")?;

    // Upload any missing package blobs. The per-file checksums of what
    // was uploaded used to feed the snapshot index.json; with the
    // entrypoint-anchored flow nothing consumes them. Only the dropped
    // set (packages whose upstream files no longer exist) is kept, so
    // the generated members can exclude them.
    let (_packages_out, dropped) = super::packages::snapshot_packages(
        storage.clone(),
        blob_status,
        &all_entries,
        &req.packages_baseurl,
        req.concurrency,
        req.missing_package_behavior,
    )
    .await
    .context("packages snapshot failed")?;

    // The generated target pins only the entrypoint file (repomd.xml /
    // InRelease); everything downstream of it is pinned by the checksums
    // inside that file, so these are the only checksums we hand back.
    // Entrypoint checksums come straight from the metadata upload, whose
    // tree is required to contain the entrypoint.
    let entrypoint_url = metadata_out
        .files
        .get(&req.entrypoint_relpath)
        .with_context(|| {
            format!(
                "entrypoint '{}' not found in snapshot tree for {}",
                req.entrypoint_relpath, req.tree_prefix
            )
        })?;
    let entrypoint_checksums = metadata_out
        .checksums
        .get(entrypoint_url)
        .with_context(|| {
            format!(
                "entrypoint '{}' (url {}) missing checksums in output – metadata upload incomplete",
                req.entrypoint_relpath, entrypoint_url
            )
        })?
        .clone();

    Ok((entrypoint_checksums, dropped))
}

async fn snapshot_yum_arch(
    arch: &YumArchConfig,
    target: &TargetConfig,
    project_root: &Path,
    fb: fbinit::FacebookInit,
    concurrency: usize,
) -> Result<ArchResult> {
    let tree_prefix = format!("{}/{}", target.tree_prefix, arch.arch);
    let metadata_tree = project_root.join(&arch.metadata_tree);

    let (repomd_checksums, dropped) = snapshot_one(
        SnapshotOneRequest {
            metadata_tree,
            packages_indexes: arch.packages_indexes.clone(),
            packages_baseurl: arch.packages_baseurl.clone(),
            tree_prefix,
            storage_config: &target.snapshot_settings.storage,
            missing_package_behavior: target.snapshot_settings.missing_package_behavior,
            concurrency,
            arch: Some(arch.arch.clone()),
            members_allowlist: None,
            entrypoint_relpath: "repodata/repomd.xml".to_owned(),
        },
        project_root,
        fb,
    )
    .await?;

    Ok(ArchResult {
        arch: arch.arch.clone(),
        arch_modifier: arch.arch_modifier.clone(),
        dropped,
        repomd_checksums,
    })
}

async fn snapshot_deb_target(
    target: &TargetConfig,
    project_root: &Path,
    fb: fbinit::FacebookInit,
    concurrency: usize,
) -> Result<DebResult> {
    let metadata_tree = project_root.join(
        target
            .metadata_tree
            .as_ref()
            .context("deb target missing metadata_tree")?,
    );

    let baseurl = target
        .packages_baseurl
        .as_deref()
        .context("deb target missing packages_baseurl")?
        .to_owned();

    let distribution = target
        .distribution
        .as_deref()
        .context("deb target missing distribution")?;
    let (inrelease_checksums, dropped) = snapshot_one(
        SnapshotOneRequest {
            metadata_tree,
            packages_indexes: target.packages_indexes.clone(),
            packages_baseurl: baseurl,
            tree_prefix: target.tree_prefix.clone(),
            storage_config: &target.snapshot_settings.storage,
            missing_package_behavior: target.snapshot_settings.missing_package_behavior,
            concurrency,
            arch: None,
            members_allowlist: target.members_allowlist.clone(),
            entrypoint_relpath: format!("dists/{distribution}/InRelease"),
        },
        project_root,
        fb,
    )
    .await?;

    Ok(DebResult {
        dropped,
        inrelease_checksums,
    })
}

async fn read_all_entries(project_root: &Path, paths: &[PathBuf]) -> Result<Vec<Entry>> {
    // Use cap-std Dir to contain reads to project_root
    let project_root_owned = project_root.to_owned();
    let paths_owned = paths.to_owned();
    let per_index = tokio::task::spawn_blocking(move || -> Result<Vec<Vec<Entry>>> {
        use cap_std::fs::Dir;
        let dir = Dir::open_ambient_dir(&project_root_owned, cap_std::ambient_authority())
            .with_context(|| {
                format!(
                    "failed to open project root {}",
                    project_root_owned.display()
                )
            })?;
        let mut results = Vec::new();
        for rel in &paths_owned {
            let contents = dir
                .read_to_string(rel)
                .with_context(|| format!("failed to read {}", rel.display()))?;
            let parsed: Vec<Entry> = serde_json::from_str(&contents)
                .with_context(|| format!("failed to parse {}", rel.display()))?;
            results.push(parsed);
        }
        Ok(results)
    })
    .await
    .context("spawn_blocking failed")??;

    Ok(per_index.into_iter().flatten().collect())
}

/// Read every packages index and record, for each package, the
/// repository architectures whose repodata actually listed it.
///
/// The NEVRA is the package's name and nothing more here. Its final
/// arch suffix doesn't say where the package belongs -- x86 repodata
/// lists i686 and stray arm builds, and a shared vendor index lists
/// everything for everyone -- so the snapshotter doesn't keep it as a
/// separate fact to reason from later. Membership is the observation,
/// and it's what the generated target encodes.
async fn read_member_nevras(
    project_root: &Path,
    paths: &[(String, PathBuf)],
    exclude: &std::collections::BTreeSet<String>,
) -> Result<super::buck_target::Members> {
    let project_root_owned = project_root.to_owned();
    let paths_owned = paths.to_owned();
    let exclude = exclude.clone();
    tokio::task::spawn_blocking(move || -> Result<super::buck_target::Members> {
        use cap_std::fs::Dir;
        let dir = Dir::open_ambient_dir(&project_root_owned, cap_std::ambient_authority())
            .with_context(|| {
                format!(
                    "failed to open project root {}",
                    project_root_owned.display()
                )
            })?;
        let mut members = super::buck_target::Members::new();
        for (repo_arch, rel) in &paths_owned {
            let contents = dir
                .read_to_string(rel)
                .with_context(|| format!("failed to read {}", rel.display()))?;
            let parsed: Vec<Package> = serde_json::from_str(&contents)
                .with_context(|| format!("failed to parse {}", rel.display()))?;
            for pkg in &parsed {
                if exclude.contains(&pkg.filename) {
                    continue;
                }
                members
                    .entry(pkg.nevra())
                    .or_default()
                    .insert(repo_arch.clone());
            }
        }
        Ok(members)
    })
    .await
    .context("spawn_blocking failed")?
}

fn common_parts(
    target: &TargetConfig,
) -> Result<(
    super::buck_target::SnapshotSettings,
    BTreeSet<String>,
    Option<buck_label::Label>,
)> {
    let settings = super::buck_target::SnapshotSettings {
        missing_package_behavior: target.snapshot_settings.missing_package_behavior,
        storage: target.snapshot_settings.storage.as_user_dict(),
    };
    let package_aliases_subtargets = target
        .package_subtargets
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    let snapshot_source = match &target.source_label {
        Some(s) => Some(
            buck_label::Label::new(s.clone())
                .with_context(|| format!("invalid source_label: {}", s))?,
        ),
        None => None,
    };
    Ok((settings, package_aliases_subtargets, snapshot_source))
}

/// Whether the entrypoint file inside a freshly built metadata tree
/// still hashes to the checksums the previous snapshot was pinned
/// with. This is the whole unchanged check: the entrypoint
/// (repomd.xml / InRelease) recursively pins everything downstream
/// of it, so equality means nothing in the repo could have changed.
/// Any error is treated as changed, so missing data can never cause
/// a wrong skip.
fn entrypoint_matches(tree: &Path, relpath: &str, previous: &Checksums) -> bool {
    // An empty checksum set is no evidence of equality.
    if previous.sha256.is_none() && previous.sha1.is_none() {
        return false;
    }
    let path = tree.join(relpath);
    let Ok(file) = std::fs::File::open(&path) else {
        warn!(
            path = %path.display(),
            "entrypoint missing from metadata tree, snapshotting normally"
        );
        return false;
    };
    match Checksums::from_reader(file) {
        Ok(new) => new == *previous,
        Err(e) => {
            warn!("failed to hash entrypoint, snapshotting normally: {e:#}");
            false
        }
    }
}

/// Names of targets whose metadata is unchanged. Targets sharing a
/// BUCK file are skipped only as a group, so a rewrite of that file can
/// never drop a co-located target.
fn unchanged_targets(config: &SnapshotConfig, project_root: &Path) -> BTreeSet<String> {
    let per_target: Vec<bool> = config
        .targets
        .iter()
        .map(|target| match target.kind {
            // The allowlist can change without the metadata changing
            RepoKind::Deb if target.members_allowlist.is_some() => false,
            RepoKind::Deb => match (
                &target.metadata_tree,
                &target.distribution,
                &target.previous_inrelease_checksums,
            ) {
                (Some(tree), Some(distribution), Some(previous)) => entrypoint_matches(
                    &project_root.join(tree),
                    &format!("dists/{distribution}/InRelease"),
                    previous,
                ),
                _ => false,
            },
            RepoKind::Yum => {
                !target.arches.is_empty()
                    && target
                        .arches
                        .iter()
                        .all(|arch| match &arch.previous_repomd_checksums {
                            Some(previous) => entrypoint_matches(
                                &project_root.join(&arch.metadata_tree),
                                "repodata/repomd.xml",
                                previous,
                            ),
                            _ => false,
                        })
            }
        })
        .collect();
    let mut by_package: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
    for (idx, target) in config.targets.iter().enumerate() {
        by_package
            .entry(target.buck_package.clone())
            .or_default()
            .push(idx);
    }
    let mut skipped = BTreeSet::new();
    for indices in by_package.values() {
        if indices.iter().all(|&idx| per_target[idx]) {
            for &idx in indices {
                skipped.insert(config.targets[idx].target_name.clone());
            }
        }
    }
    skipped
}

fn generate_yum_target(
    target: &TargetConfig,
    arch_results: &[ArchResult],
    members: super::buck_target::Members,
) -> Result<DescribedTarget> {
    if arch_results.is_empty() {
        bail!("no architectures found for target {}", target.target_name);
    }

    let tree_base_url = target
        .snapshot_settings
        .storage
        .tree_base_url_with_prefix(&target.tree_prefix);
    let baseurl = format!("{}{{arch}}/", tree_base_url);

    let arch_names: Vec<String> = arch_results.iter().map(|r| r.arch.clone()).collect();

    let entries: Vec<(&str, &str, &Checksums)> = arch_results
        .iter()
        .map(|r| {
            (
                r.arch.as_str(),
                r.arch_modifier.as_str(),
                &r.repomd_checksums,
            )
        })
        .collect();
    let repomd_checksums = make_repomd_checksums(&entries)?;

    let (snapshot_settings, package_aliases_subtargets, snapshot_source) = common_parts(target)?;

    let repo = YumRepo {
        name: target.target_name.clone(),
        arches: arch_names,
        baseurl,
        members,
        package_aliases_subtargets,
        repomd_checksums,
        snapshot_source,
        snapshot_settings,
        visibility: vec!["PUBLIC".to_owned()],
        attrs: target.attrs.clone(),
    };

    Ok(DescribedTarget {
        package_path: target.buck_package.clone(),
        target: Box::new(repo),
    })
}

fn generate_deb_target(
    target: &TargetConfig,
    result: &DebResult,
    members: super::buck_target::Members,
) -> Result<DescribedTarget> {
    let tree_base_url = target
        .snapshot_settings
        .storage
        .tree_base_url_with_prefix(&target.tree_prefix);
    let archive_url = tree_base_url.clone();

    let distribution = target
        .distribution
        .as_deref()
        .context("deb target missing distribution")?
        .to_owned();

    let (snapshot_settings, package_aliases_subtargets, snapshot_source) = common_parts(target)?;

    let suite = DebSuite {
        name: target.target_name.clone(),
        architectures: target.architectures.clone(),
        archive_url,
        components: target.components.clone(),
        distribution,
        inrelease_checksums: result.inrelease_checksums.clone(),
        members,
        package_aliases_subtargets,
        snapshot_source,
        snapshot_settings,
        visibility: vec!["PUBLIC".to_owned()],
        attrs: target.attrs.clone(),
    };

    Ok(DescribedTarget {
        package_path: target.buck_package.clone(),
        target: Box::new(suite),
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use tokio::fs;

    use super::*;

    #[tokio::test]
    async fn bxl_prepare_passes_tool_identity_before_forwarded_arguments() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let buck2 = dir.path().join("buck2");
        fs::write(
            &buck2,
            r#"#!/bin/sh
set -eu
printf '%s\n' "$@" > args
printf '{"targets":[]}\n' > config.json
printf '%s/config.json\n' "$PWD"
"#,
        )
        .await?;
        let mut permissions = fs::metadata(&buck2).await?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&buck2, permissions).await?;

        let targets = vec!["root//apt:noble".to_owned(), "root//apt:pgdg".to_owned()];
        let timestamp = "2026-11-18+00:00:00";
        let config = run_bxl_prepare(BxlPrepareRequest {
            buck2: &buck2,
            project_root: dir.path(),
            snapshot_root: "root//apt/snapshot",
            targets: &targets,
            timestamp,
            rewrite_unchanged: true,
        })
        .await?;

        assert!(config.targets.is_empty());
        let args = fs::read_to_string(dir.path().join("args")).await?;
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            vec![
                "bxl",
                "--client-metadata",
                "id=antlir_snapshot",
                "-c",
                "antlir_snapshot.cache_buster=2026-11-18+00:00:00",
                BXL_TARGET,
                "--",
                "--snapshot_root",
                "root//apt/snapshot",
                "--timestamp",
                timestamp,
                "--target",
                "root//apt:noble",
                "--target",
                "root//apt:pgdg",
                "--rewrite-unchanged=true",
            ],
        );
        Ok(())
    }

    #[test]
    fn entrypoint_matches_compares_entrypoint_file() {
        let dir =
            std::env::temp_dir().join(format!("snapshot-entrypoint-test-{}", std::process::id()));
        let tree = dir.join("tree/repodata");
        std::fs::create_dir_all(&tree).expect("create test tree");
        std::fs::write(tree.join("repomd.xml"), b"entrypoint-bytes").expect("write entrypoint");
        let previous = snapshot_common::Checksums::from_reader(&b"entrypoint-bytes"[..])
            .expect("hash entrypoint bytes");
        let different =
            snapshot_common::Checksums::from_reader(&b"other-bytes"[..]).expect("hash other bytes");

        assert!(entrypoint_matches(
            &dir.join("tree"),
            "repodata/repomd.xml",
            &previous
        ));
        assert!(!entrypoint_matches(
            &dir.join("tree"),
            "repodata/repomd.xml",
            &different
        ));
        assert!(!entrypoint_matches(
            &dir.join("tree"),
            "repodata/missing.xml",
            &previous
        ));
        assert!(!entrypoint_matches(
            &dir.join("tree"),
            "repodata/repomd.xml",
            &snapshot_common::Checksums {
                sha1: None,
                sha256: None,
                sha512: None,
            },
        ));
        std::fs::remove_dir_all(&dir).ok();
    }
}
