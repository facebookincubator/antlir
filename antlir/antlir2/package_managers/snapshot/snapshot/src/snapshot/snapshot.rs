/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr as _;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use chrono::Utc;
use clap::Parser;
use find_root::find_repo_root;
use futures::StreamExt as _;
use json_arg::JsonFile;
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
use super::buck_target::make_repomd_checksums;
use super::progress;
use super::storage::StorageConfig;
use super::unchanged::SkippedNoChanges;

const BXL_TARGET: &str = "antlir//antlir/antlir2/package_managers/snapshot:snapshot.bxl:prepare";

#[derive(Debug, Clone, Deserialize)]
struct SnapshotConfig {
    targets: Vec<TargetConfig>,
}

#[derive(Debug, Clone, Deserialize)]
struct YumArchConfig {
    arch: String,
    arch_modifier: String,
    metadata_tree: PathBuf,
    packages_baseurl: String,
    packages_indexes: Vec<PathBuf>,
    #[serde(default)]
    metadata_checksums: Option<PathBuf>,
    /// Checksums of the previously generated snapshot's metadata tree
    /// for this arch (from `snapshot.bxl`), if it has ever been
    /// snapshotted.
    #[serde(default)]
    previous_metadata_checksums: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
struct TargetConfig {
    kind: RepoKind,
    buck_package: PathBuf,
    target_name: String,
    tree_prefix: String,
    snapshot_storage: StorageConfig,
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
    #[serde(default)]
    metadata_checksums: Option<PathBuf>,
    #[serde(default)]
    previous_metadata_checksums: Option<PathBuf>,
    #[serde(default)]
    packages_baseurl: Option<String>,
    #[serde(default)]
    packages_indexes: Vec<PathBuf>,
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
    /// underlying representation of the snapshot.
    #[clap(long)]
    rewrite_unchanged: bool,
}

struct ArchResult {
    arch: String,
    arch_modifier: String,
    index_checksums: Checksums,
}

struct DebResult {
    index_checksums: Checksums,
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

        let project_root = {
            let current_exe = std::env::current_exe().context("while getting current_exe")?;
            find_repo_root(current_exe).context("while finding repo root")?
        };
        info!(project_root = %project_root.display(), "resolved project root");

        let bxl_pb = progress::spinner("Running buck2 bxl prepare");
        let config = run_bxl_prepare(BxlPrepareRequest {
            buck2: &self.buck2,
            project_root: &project_root,
            snapshot_root: &self.snapshot_root,
            targets: &self.targets,
            timestamp: &timestamp,
        })
        .await
        .context("buck2 bxl preparation failed")?;
        bxl_pb.finish_with_message("buck2 bxl prepare complete");

        // As early as possible after prepare (which materializes the
        // metadata trees): the BXL also materialized the previous
        // snapshot's metadata tree for every target, so just compare
        // the two checksum files produced by the BXL. The metadata
        // determines the package indexes, so equality means nothing
        // could have changed. Skip all uploads/downloads and BUCK
        // rewrites for unchanged targets.
        let mut skipped = unchanged_targets(&config, &project_root);
        for target in &config.targets {
            if skipped.contains(&target.target_name) {
                info!(
                    target_name = target.target_name,
                    "skipping snapshot: metadata unchanged"
                );
            }
        }
        if !config.targets.is_empty() && skipped.len() == config.targets.len() {
            if self.rewrite_unchanged {
                skipped.clear();
                warn!(
                    "metadata unchanged for {} target(s), but snapshotting anyway",
                    skipped.len()
                );
            } else {
                warn!(
                    "{}: metadata unchanged for {} target(s), skipping snapshot",
                    super::unchanged::SKIP_MARKER,
                    skipped.len()
                );
                return Err(SkippedNoChanges.into());
            }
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
                    let index_paths: Vec<PathBuf> = target
                        .arches
                        .iter()
                        .flat_map(|a| a.packages_indexes.clone())
                        .collect();
                    let members = read_member_nevras(&project_root, &index_paths).await?;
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
                    let mut members =
                        read_member_nevras(&project_root, &target.packages_indexes).await?;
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
}

async fn run_bxl_prepare(
    BxlPrepareRequest {
        buck2,
        project_root,
        snapshot_root,
        targets,
        timestamp,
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

    let mut cmd = Command::new(buck2);
    cmd.current_dir(project_root);
    cmd.args(&args);
    cmd.stderr(std::process::Stdio::inherit());
    cmd.stdout(std::process::Stdio::piped());

    info!(buck2 = %buck2.display(), ?args, "spawning buck2 bxl");
    let child = cmd.spawn().context("failed to spawn buck2 bxl prepare")?;
    let output = child
        .wait_with_output()
        .await
        .context("failed to wait for buck2 bxl prepare")?;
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
            "buck2 bxl prepare exited with {} stdout: {}",
            output.status,
            truncated
        );
    }

    let stdout = std::str::from_utf8(&output.stdout).context("buck2 bxl stdout was not utf-8")?;
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("buck2 bxl prepare produced no stdout — config path missing. {stderr}");
    }
    let config_path = PathBuf::from(trimmed);

    let contents = tokio::fs::read_to_string(&config_path)
        .await
        .with_context(|| format!("failed to read {}", config_path.display()))?;
    serde_json::from_str(&contents)
        .with_context(|| format!("failed to parse config JSON at {}", config_path.display()))
}

/// Generic snapshot of a single metadata tree + package indexes, used for both
/// yum and deb. It builds a JSON index file that maps every file in the
/// snapshot (metadata files + packages) to its checksums, stores that index
/// in Manifold at `index.json`, and returns the checksums for the index file
/// itself. This way the generated BUCK file only needs to carry the checksum
/// for the index, and buck2 can download any other file via dynamic deps
/// using the index.
struct SnapshotOneRequest<'a> {
    metadata_tree: PathBuf,
    packages_indexes: Vec<PathBuf>,
    packages_baseurl: String,
    tree_prefix: String,
    storage_config: &'a StorageConfig,
    concurrency: usize,
    /// Arch being snapshotted (yum only; deb snapshots all arches at
    /// once), used to substitute `{arch}` in storage patterns.
    arch: Option<String>,
    members_allowlist: Option<PathBuf>,
}

async fn snapshot_one(
    req: SnapshotOneRequest<'_>,
    project_root: &Path,
    fb: fbinit::FacebookInit,
) -> Result<Checksums> {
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

    let mut blob_status = super::blob_status::check_blob_status(&*storage, all_entries.clone())
        .await
        .context("blob status check failed")?;

    // Move the full-checksum map out for index building before handing the rest
    // of blob_status (missing + expiring_soon) to snapshot_packages, which never
    // reads full_checksums.
    let blob_status_full = std::mem::take(&mut blob_status.full_checksums);

    let packages_out = super::packages::snapshot_packages(
        storage.clone(),
        blob_status,
        &all_entries,
        &req.packages_baseurl,
        req.concurrency,
    )
    .await
    .context("packages snapshot failed")?;

    // Build a combined index of every file in the snapshot, mapping relpath
    // → checksums. For metadata we already have full checksums from the store
    // operation. For packages we reuse full checksums fetched during the blob
    // status check (flat properties) and from the packages that were newly
    // uploaded, avoiding a separate get_file_checksums RPC per file.
    let mut index: BTreeMap<String, Checksums> = BTreeMap::new();

    for (relpath, url) in &metadata_out.files {
        let cs = metadata_out.checksums.get(url).with_context(|| {
            format!(
                "metadata file '{}' (url {}) missing checksums in output – metadata upload incomplete",
                relpath, url
            )
        })?;
        index.insert(relpath.clone(), cs.clone());
    }

    // Assemble package checksums from cached data.
    let mut packages_full_map: BTreeMap<String, Checksums> = BTreeMap::new();

    // Existing blobs: full checksums were fetched during blob status check.
    for (filename, full) in &blob_status_full {
        packages_full_map.insert(filename.clone(), full.clone());
    }

    // Newly uploaded blobs: full checksums returned from store_flat.
    for (filename, url) in &packages_out.files {
        if let Some(full) = packages_out.checksums.get(url) {
            packages_full_map.insert(filename.clone(), full.clone());
        }
    }

    // Fallback for any entries not covered by cached data (e.g. race where
    // a missing blob was found to exist during upload). This path ensures
    // completeness and is expected to be rare.
    let mut fallback_entries = Vec::new();
    for entry in &all_entries {
        if !packages_full_map.contains_key(&entry.filename) {
            fallback_entries.push(entry.clone());
        }
    }

    if !fallback_entries.is_empty() {
        info!(
            count = fallback_entries.len(),
            "fetching full checksums for {} fallback entries",
            fallback_entries.len()
        );
        let checksum_pb = progress::bar(
            fallback_entries.len(),
            "Fetching fallback package checksums",
        );
        // Retry each fetch with exponential backoff, at lower concurrency.
        let fallback_checksums = futures::stream::iter(fallback_entries.into_iter().map(|entry| {
            let relpath = entry.filename.clone();
            let storage = storage.clone();
            let pb = checksum_pb.clone();
            async move {
                let full = backoff::future::retry(super::storage::retry_policy(), || async {
                    storage
                        .get_file_checksums(&relpath)
                        .await
                        .map_err(backoff::Error::transient)
                })
                .await
                .with_context(|| format!("failed to get checksums for {}", relpath))?;
                pb.inc(1);
                Ok::<_, anyhow::Error>((relpath, full))
            }
        }))
        .buffer_unordered(50)
        .collect::<Vec<Result<_, _>>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .context("failed to fetch fallback package checksums")?;
        checksum_pb.finish_with_message("Fetched fallback checksums");

        for (relpath, cs) in fallback_checksums {
            packages_full_map.insert(relpath, cs);
        }
    }

    for (relpath, cs) in packages_full_map {
        index.insert(relpath, cs);
    }

    // Serialize index to a temp file and store it at index.json.
    let index_pb = progress::spinner("Writing index.json");
    let tmp = tokio::task::spawn_blocking(move || -> Result<tempfile::NamedTempFile> {
        let mut tmp =
            tempfile::NamedTempFile::new().context("failed to create temp file for index")?;
        serde_json::to_writer(&mut tmp, &index).context("failed to write index JSON")?;
        tmp.flush().context("failed to flush index JSON")?;
        Ok(tmp)
    })
    .await
    .context("spawn_blocking failed")??;

    let stored = storage
        .store(tmp.path(), "index.json")
        .await
        .context("failed to store index.json")?;
    index_pb.finish_with_message("Wrote index.json");

    Ok(stored.checksums)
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

    let index_checksums = snapshot_one(
        SnapshotOneRequest {
            metadata_tree,
            packages_indexes: arch.packages_indexes.clone(),
            packages_baseurl: arch.packages_baseurl.clone(),
            tree_prefix,
            storage_config: &target.snapshot_storage,
            concurrency,
            arch: Some(arch.arch.clone()),
            members_allowlist: None,
        },
        project_root,
        fb,
    )
    .await?;

    Ok(ArchResult {
        arch: arch.arch.clone(),
        arch_modifier: arch.arch_modifier.clone(),
        index_checksums,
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

    let index_checksums = snapshot_one(
        SnapshotOneRequest {
            metadata_tree,
            packages_indexes: target.packages_indexes.clone(),
            packages_baseurl: baseurl,
            tree_prefix: target.tree_prefix.clone(),
            storage_config: &target.snapshot_storage,
            concurrency,
            arch: None,
            members_allowlist: target.members_allowlist.clone(),
        },
        project_root,
        fb,
    )
    .await?;

    Ok(DebResult { index_checksums })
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

/// Read every packages index and return member NEVRAs mapped to their
/// architecture (from [`Package::architecture`], never parsed back out
/// of the NEVRA string) for the generated `members` attr (see
/// [`Package::nevra`] – the Starlark rule side recomputes the same
/// strings to map members back to files).
async fn read_member_nevras(
    project_root: &Path,
    paths: &[PathBuf],
) -> Result<BTreeMap<String, String>> {
    let project_root_owned = project_root.to_owned();
    let paths_owned = paths.to_owned();
    tokio::task::spawn_blocking(move || -> Result<BTreeMap<String, String>> {
        use cap_std::fs::Dir;
        let dir = Dir::open_ambient_dir(&project_root_owned, cap_std::ambient_authority())
            .with_context(|| {
                format!(
                    "failed to open project root {}",
                    project_root_owned.display()
                )
            })?;
        let mut members = BTreeMap::new();
        for rel in &paths_owned {
            let contents = dir
                .read_to_string(rel)
                .with_context(|| format!("failed to read {}", rel.display()))?;
            let parsed: Vec<Package> = serde_json::from_str(&contents)
                .with_context(|| format!("failed to parse {}", rel.display()))?;
            for pkg in &parsed {
                members.insert(pkg.nevra(), pkg.architecture.clone());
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
    BTreeMap<String, String>,
    BTreeSet<String>,
    Option<buck_label::Label>,
)> {
    let storage_map = target
        .snapshot_storage
        .as_user_dict()
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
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
    Ok((storage_map, package_aliases_subtargets, snapshot_source))
}

/// Load the checksum JSON produced for a metadata tree by
/// `snapshot.bxl`.
fn load_checksums(path: &Path) -> Result<JsonFile<BTreeMap<String, Checksums>>> {
    let path = path
        .to_str()
        .with_context(|| format!("non-utf8 checksum path {}", path.display()))?;
    JsonFile::from_str(path).with_context(|| format!("failed to load checksums from {path}"))
}

/// Whether two metadata checksum files are identical. Any error is
/// treated as changed, so missing data can never cause a wrong skip.
fn metadata_checksums_equal(new: &Path, previous: &Path) -> bool {
    match (load_checksums(new), load_checksums(previous)) {
        // An empty checksum set is no evidence of equality.
        (Ok(new), Ok(previous)) => !new.is_empty() && new == previous,
        (Err(e), _) | (_, Err(e)) => {
            warn!("failed to compare metadata checksums, snapshotting normally: {e:#}");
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
                &target.metadata_checksums,
                &target.previous_metadata_checksums,
            ) {
                (Some(new), Some(previous)) => {
                    metadata_checksums_equal(&project_root.join(new), &project_root.join(previous))
                }
                _ => false,
            },
            RepoKind::Yum => {
                !target.arches.is_empty()
                    && target.arches.iter().all(|arch| {
                        match (&arch.metadata_checksums, &arch.previous_metadata_checksums) {
                            (Some(new), Some(previous)) => metadata_checksums_equal(
                                &project_root.join(new),
                                &project_root.join(previous),
                            ),
                            _ => false,
                        }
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
    members: BTreeMap<String, String>,
) -> Result<DescribedTarget> {
    if arch_results.is_empty() {
        bail!("no architectures found for target {}", target.target_name);
    }

    let tree_base_url = target
        .snapshot_storage
        .tree_base_url_with_prefix(&target.tree_prefix);
    let baseurl = format!("{}{{arch}}/", tree_base_url);

    let arch_names: Vec<String> = arch_results.iter().map(|r| r.arch.clone()).collect();

    let entries: Vec<(&str, &str, &Checksums)> = arch_results
        .iter()
        .map(|r| {
            (
                r.arch.as_str(),
                r.arch_modifier.as_str(),
                &r.index_checksums,
            )
        })
        .collect();
    let index_checksums = make_repomd_checksums(&entries)?;

    let (storage_map, package_aliases_subtargets, snapshot_source) = common_parts(target)?;

    let repo = YumRepo {
        name: target.target_name.clone(),
        arches: arch_names,
        baseurl,
        members,
        package_aliases_subtargets,
        index_checksums,
        snapshot_source,
        snapshot_storage: storage_map,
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
    members: BTreeMap<String, String>,
) -> Result<DescribedTarget> {
    let tree_base_url = target
        .snapshot_storage
        .tree_base_url_with_prefix(&target.tree_prefix);
    let archive_url = tree_base_url.clone();

    let distribution = target
        .distribution
        .as_deref()
        .context("deb target missing distribution")?
        .to_owned();

    let (storage_map, package_aliases_subtargets, snapshot_source) = common_parts(target)?;

    let suite = DebSuite {
        name: target.target_name.clone(),
        architectures: target.architectures.clone(),
        archive_url,
        components: target.components.clone(),
        distribution,
        index_checksums: result.index_checksums.clone(),
        members,
        package_aliases_subtargets,
        snapshot_source,
        snapshot_storage: storage_map,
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
            ],
        );
        Ok(())
    }

    #[test]
    fn metadata_checksums_equal_compares_json_files() {
        let dir =
            std::env::temp_dir().join(format!("snapshot-checksums-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create test dir");
        let first = dir.join("first.json");
        let second = dir.join("second.json");
        let different = dir.join("different.json");
        let checksums_json = format!("{{\"a.txt\":{{\"sha256\":\"{}\"}}}}", "0".repeat(64));
        std::fs::write(&first, &checksums_json).expect("write first checksums");
        std::fs::write(&second, &checksums_json).expect("write second checksums");
        std::fs::write(
            &different,
            format!("{{\"a.txt\":{{\"sha256\":\"{}\"}}}}", "1".repeat(64)),
        )
        .expect("write different checksums");

        assert!(metadata_checksums_equal(&first, &second));
        assert!(!metadata_checksums_equal(&first, &different));
        std::fs::write(&first, "{}").expect("write empty checksums");
        std::fs::write(&second, "{}").expect("write empty checksums");
        assert!(!metadata_checksums_equal(&first, &second));
        assert!(!metadata_checksums_equal(&first, &dir.join("missing.json")));
        std::fs::remove_dir_all(&dir).ok();
    }
}
