/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::num::NonZeroU32;
use std::path::Path;
use std::sync::OnceLock;

use anyhow::Result;
use async_trait::async_trait;
use serde::Deserialize;
use serde::Serialize;
use snapshot_common::Checksums;
use url::Url;

#[cfg(facebook)]
mod facebook;
#[cfg(facebook)]
use facebook::ManifoldStorage;
#[cfg(facebook)]
use facebook::ManifoldStorageConfig;

/// How many tree symlinks to create at once.
pub(crate) const MAX_CONCURRENT_SYMLINK: usize = 500;

/// Default cap on mutating storage requests per second, across the whole
/// process. Several snapshot jobs share one Manifold API key quota, so each
/// one stays well under it on its own.
pub(crate) const DEFAULT_WRITE_QPS: NonZeroU32 =
    NonZeroU32::new(2000).expect("2000 is indeed non-zero");

static WRITE_QPS: OnceLock<NonZeroU32> = OnceLock::new();

/// Set the process-wide write QPS cap. Must be called before the first
/// storage write; later calls are ignored.
pub(crate) fn set_write_qps(qps: NonZeroU32) {
    let _ = WRITE_QPS.set(qps);
}

#[cfg(facebook)]
pub(crate) fn write_qps() -> NonZeroU32 {
    WRITE_QPS.get().copied().unwrap_or(DEFAULT_WRITE_QPS)
}

/// The status of a blob in storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlobStatus {
    /// The blob does not exist in storage.
    Missing,
    /// The blob exists but its TTL is below the renewal threshold and should be
    /// extended.
    ExpiringSoon,
    /// The blob exists with sufficient TTL remaining.
    Fresh,
}

/// Trait for persistent storage backends that can store files and return URLs.
#[async_trait]
pub(crate) trait Storage: Send + Sync {
    /// Store a file and return a (URL, Checksums) pair.
    /// The file is written to the flat (content-addressed) namespace and
    /// a symlink is created in the tree namespace under `key`.
    async fn store(&self, file: &Path, key: &str) -> Result<UrlWithChecksums>;

    /// Store a file in the flat (content-addressed) namespace only.
    /// No tree symlink is created. Returns a (URL, Checksums) pair where
    /// the URL points to the flat object.
    async fn store_flat(&self, file: &Path) -> Result<UrlWithChecksums> {
        let checksums = Checksums::from_file_async(file.to_owned()).await?;
        self.store_flat_with_checksums(file, &checksums).await
    }

    /// Like `store_flat`, but reuses checksums the caller already computed for
    /// `file`, avoiding a redundant re-hash of the (potentially large) file.
    async fn store_flat_with_checksums(
        &self,
        file: &Path,
        checksums: &Checksums,
    ) -> Result<UrlWithChecksums>;

    /// Populate the flat namespace for `filename` with a backend-native
    /// cheap copy instead of a download + re-upload -- e.g. a Manifold
    /// `copyObj` reflink within a bucket, or (in a future backend) an
    /// `fbpkg clone`. The destination must be exactly the flat,
    /// content-addressed object that [`Storage::store_flat_with_checksums`]
    /// would have created for the same bytes, so tree symlinks, TTL and
    /// index building are unchanged.
    ///
    /// Try to copy the blob for `filename` into the flat namespace.
    /// Callers always invoke this and download only on `Ok(None)`, which
    /// means no fast-copy source is configured at all. Configured
    /// sources are tried in order, with only an absent object falling
    /// through to the next; any other copy failure is a hard error,
    /// since the configuration promises every blob is copyable and a
    /// silent download would mask a broken pattern. Sources that are
    /// all absent are reported as [`MissingUpstreamFile`] instead, so
    /// the caller can apply its [`MissingPackageBehavior`]. On
    /// `Ok(Some(_))` the flat object holds the bytes described by
    /// `checksums`; backends whose copy primitive cannot hash the bytes
    /// (Manifold `copyObj` included) trust the configured source to name
    /// those bytes, exactly as the repo metadata that produced
    /// `checksums` does.
    async fn fast_copy_flat(
        &self,
        _checksums: &Checksums,
        _filename: &str,
    ) -> Result<Option<UrlWithChecksums>> {
        Ok(None)
    }

    /// Check the status of a blob in storage: whether it is missing, expiring
    /// soon, or fresh. This is a single round-trip operation.
    async fn blob_status(&self, checksums: &Checksums) -> Result<BlobStatus>;

    /// Extend the TTL of the object with the given checksums.
    async fn extend_ttl(&self, checksums: &Checksums) -> Result<()>;

    /// Create a tree symlink at `key` pointing to an existing flat blob
    /// identified by `checksums`. Used to (re)build the tree namespace from
    /// content-addressed flat objects that are already known to exist.
    async fn symlink_flat_to_tree(&self, checksums: &Checksums, key: &str) -> Result<()>;

    /// Ensure parent directories for the given tree keys exist. This is a
    /// batched, deduplicated version of `ensure_tree_dir` used to pre-warm
    /// the directory cache before bulk symlink creation. The default
    /// implementation is a no-op for backends that don't need explicit dir
    /// creation.
    async fn ensure_tree_dirs(&self, _keys: &[String]) -> Result<()> {
        Ok(())
    }

    /// Check blob status and return full checksums from the flat object's
    /// properties in the same RPC if available. This avoids a second lookup
    /// per file when building the index.
    async fn flat_status_and_full_checksums(
        &self,
        checksums: &Checksums,
    ) -> Result<(BlobStatus, Option<Checksums>)> {
        // Default impl does a single status check and returns no full checksums;
        // callers fall back to the original checksums.
        let status = self.blob_status(checksums).await?;
        Ok((status, None))
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct UrlWithChecksums {
    pub(crate) url: Url,
    pub(crate) checksums: Checksums,
}

impl std::fmt::Debug for UrlWithChecksums {
    #[deny(unused_variables)]
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let Self { url, checksums } = self;
        f.debug_struct("UrlWithChecksums")
            .field("url", &url.to_string())
            .field("checksums", &checksums)
            .finish()
    }
}

/// The storage backend dict in a generated target's `snapshot_settings`
/// attr. `copy_obj_src_key` is always a list, even when a repo has only
/// one source; generated targets don't carry the older bare-string form.
/// Fields are alphabetical because that's how the dict renders.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StorageDict {
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub bucket: Option<String>,
    #[serde(default)]
    pub copy_obj_src_key: Vec<String>,
    #[serde(default)]
    pub tree_prefix: Option<String>,
    #[serde(default, rename = "type")]
    pub backend: Option<String>,
}

/// A plain dict, not a `StorageDict(...)` call: `serde_starlark` would
/// otherwise render the struct as a constructor the rule can't read.
impl Serialize for StorageDict {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;

        let mut map = serializer.serialize_map(None)?;
        if let Some(api_key) = &self.api_key {
            map.serialize_entry("api_key", api_key)?;
        }
        if let Some(bucket) = &self.bucket {
            map.serialize_entry("bucket", bucket)?;
        }
        if !self.copy_obj_src_key.is_empty() {
            map.serialize_entry("copy_obj_src_key", &self.copy_obj_src_key)?;
        }
        if let Some(tree_prefix) = &self.tree_prefix {
            map.serialize_entry("tree_prefix", tree_prefix)?;
        }
        if let Some(backend) = &self.backend {
            map.serialize_entry("type", backend)?;
        }
        map.end()
    }
}

/// Configuration for a storage backend.
/// In OSS builds this enum is uninhabitable (no variants) – build methods return an error instead
/// of non-exhaustive match compile failure.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum StorageConfig {
    #[cfg(facebook)]
    Manifold(ManifoldStorageConfig),
    #[cfg(not(facebook))]
    #[serde(other)]
    Unsupported,
}

impl StorageConfig {
    pub(crate) fn build(&self, fb: fbinit::FacebookInit) -> Result<Box<dyn Storage>> {
        match self {
            #[cfg(facebook)]
            StorageConfig::Manifold(c) => Ok(Box::new(ManifoldStorage::new(fb, c.clone())?)),
            #[cfg(not(facebook))]
            StorageConfig::Unsupported => {
                let _ = fb;
                anyhow::bail!("Manifold storage is only available in facebook builds")
            }
        }
    }

    /// Build storage for one snapshot tree. `arch` is the arch being
    /// snapshotted (yum snapshots run once per arch; deb passes `None`)
    /// and substitutes any `{arch}` placeholder in backend patterns such
    /// as Manifold's `copy_obj_src_key`.
    pub(crate) fn build_with_tree_prefix(
        &self,
        fb: fbinit::FacebookInit,
        tree_prefix: &str,
        arch: Option<&str>,
    ) -> Result<Box<dyn Storage>> {
        match self {
            #[cfg(facebook)]
            StorageConfig::Manifold(c) => Ok(Box::new(ManifoldStorage::new(
                fb,
                c.with_tree_prefix(tree_prefix).with_arch(arch),
            )?)),
            #[cfg(not(facebook))]
            StorageConfig::Unsupported => {
                let _ = fb;
                let _ = tree_prefix;
                let _ = arch;
                anyhow::bail!("Manifold storage is only available in facebook builds")
            }
        }
    }

    pub(crate) fn tree_base_url_with_prefix(&self, tree_prefix: &str) -> String {
        match self {
            #[cfg(facebook)]
            StorageConfig::Manifold(c) => c.with_tree_prefix(tree_prefix).tree_base_url(),
            #[cfg(not(facebook))]
            StorageConfig::Unsupported => {
                let _ = tree_prefix;
                String::new()
            }
        }
    }

    /// Render this config as the user-facing dict that appears under the
    /// `storage` key of a rule's `snapshot_settings` attr. A configured
    /// `tree_prefix` is a base
    /// prefix (the per-target prefix is derived underneath it at snapshot
    /// time), so it round-trips here; without one the dict omits it.
    /// api_key is intentionally included – it is a non-secret public
    /// identifier separate from access controls per user guidance.
    pub(crate) fn as_user_dict(&self) -> StorageDict {
        match self {
            #[cfg(facebook)]
            StorageConfig::Manifold(c) => StorageDict {
                api_key: Some(c.api_key().to_owned()),
                bucket: Some(c.bucket().to_owned()),
                copy_obj_src_key: c.copy_obj_src_key().to_vec(),
                tree_prefix: c.tree_prefix().map(str::to_owned),
                backend: Some("manifold".to_owned()),
            },
            #[cfg(not(facebook))]
            StorageConfig::Unsupported => StorageDict::default(),
        }
    }
}

/// What to do when a package listed in the repo metadata cannot be
/// fetched because the upstream file no longer exists (the repo pruned
/// it after publishing metadata that still lists it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum MissingPackageBehavior {
    /// Any unfetchable package fails the snapshot.
    #[default]
    Fail,
    /// Packages whose upstream files are gone are dropped from the
    /// snapshot (excluded from the tree and the generated members).
    /// Every other failure still fails the snapshot.
    Ignore,
}

impl MissingPackageBehavior {
    pub(crate) fn is_fail(&self) -> bool {
        matches!(self, Self::Fail)
    }
}

/// Per-target snapshot configuration, from a rule's `snapshot_settings`
/// attr (`{"storage": {...}, "missing_package_behavior": "ignore"}`).
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SnapshotSettings {
    pub storage: StorageConfig,
    #[serde(default)]
    pub missing_package_behavior: MissingPackageBehavior,
}

/// A package's bytes could not be fetched because the source no longer
/// has them: an HTTP 404 from the mirror, or a fast-copy source object
/// that does not exist. Producers raise this typed error at the point
/// of failure so callers classify it by type, never by message text.
#[derive(Debug, thiserror::Error)]
#[error("upstream package file no longer exists: {0}")]
pub(crate) struct MissingUpstreamFile(pub String);

#[cfg(test)]
mod tests {
    use super::*;

    fn settings_json(extra: serde_json::Value) -> serde_json::Value {
        let mut json = serde_json::json!({
            "storage": {"type": "manifold", "bucket": "b", "api_key": "k"}
        });
        json.as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("object").clone());
        json
    }

    #[test]
    fn settings_default_missing_behavior_is_fail() {
        let settings: SnapshotSettings =
            serde_json::from_value(settings_json(serde_json::json!({})))
                .expect("settings without behavior parse");
        assert_eq!(
            settings.missing_package_behavior,
            MissingPackageBehavior::Fail,
            "absent behavior defaults to fail"
        );
    }

    #[test]
    fn missing_behavior_serde_is_kebab_case() {
        let settings: SnapshotSettings = serde_json::from_value(settings_json(
            serde_json::json!({"missing_package_behavior": "ignore"}),
        ))
        .expect("settings with ignore parse");
        assert_eq!(
            settings.missing_package_behavior,
            MissingPackageBehavior::Ignore
        );
        assert_eq!(
            serde_json::to_value(MissingPackageBehavior::Ignore).expect("serializes"),
            serde_json::json!("ignore")
        );
        assert_eq!(
            serde_json::to_value(MissingPackageBehavior::Fail).expect("serializes"),
            serde_json::json!("fail")
        );
        serde_json::from_value::<SnapshotSettings>(settings_json(
            serde_json::json!({"missing_package_behavior": "drop"}),
        ))
        .expect_err("unknown behavior is rejected");
    }
}
