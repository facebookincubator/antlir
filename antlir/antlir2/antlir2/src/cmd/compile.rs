/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use antlir2_btrfs::Subvolume;
use antlir2_compile::Arch;
use antlir2_compile::CompileFeature;
use antlir2_compile::CompilerContext;
use antlir2_facts::RwDatabase;
use antlir2_facts::fact::dir_entry::DirEntry as DirEntryFact;
use antlir2_facts::fact::subvolume::Subvolume as SubvolumeFact;
use antlir2_features::Feature;
use antlir2_features::plugin::Plugin;
use antlir2_features::plugin::PluginArg;
use antlir2_rootless::Rootless;
use antlir2_working_volume::Layer;
use antlir2_working_volume::LayerArg;
use antlir2_working_volume::WorkingFormat;
use antlir2_working_volume::WorkingVolume;
use anyhow::Context;
use anyhow::anyhow;
use buck_label::Label;
use cad_stack_fs::add_root_dir_with_mtimes;
use cad_stack_fs::extract_root_dir;
use cap_std::ambient_authority;
use cap_std::fs::Dir;
use clap::Parser;
use json_arg::JsonFile;
use serde::Deserialize;
use tempfile::TempDir;
use tracing::debug;
use tracing::trace;
use tracing::warn;

use crate::Error;
use crate::Result;

#[derive(Parser, Debug)]
/// Compile image features into a directory
pub(crate) struct Compile {
    #[clap(long)]
    /// Label of the image being built
    label: Label,
    #[clap(long)]
    /// Use an unprivileged usernamespace
    rootless: bool,

    #[clap(flatten)]
    parent_layer: LayerArg,
    #[clap(long)]
    /// buck-out path to store the reference to this volume
    output: PathBuf,

    #[clap(value_enum, long, default_value_t=WorkingFormat::Btrfs)]
    /// On-disk format of the layer storage
    working_format: WorkingFormat,

    #[clap(long)]
    /// Architecture of the image being built
    target_arch: Arch,

    #[clap(long = "plugin")]
    /// Plugins that implement the features
    plugins: Vec<PluginArg>,
    #[clap(long)]
    /// Path to features to build into this image
    features: JsonFile<Vec<Feature>>,

    #[clap(long)]
    parent_facts_db: Option<PathBuf>,
    #[clap(long)]
    facts_db_out: PathBuf,

    #[clap(long)]
    /// Pre-computed plans for this compilation phase
    plans: JsonFile<HashMap<String, PathBuf>>,

    #[clap(long)]
    /// Struct holding the compile outputs requested by this phase's
    /// features (see FeatureAnalysis.compile_output_names), passed to
    /// the compile action only. Each entry names the id of the feature
    /// instance that requested it, an output name, and the buck-out
    /// path of the artifact the compile action is responsible for
    /// writing. The paths are grouped by feature instance id and stored
    /// in the CompilerContext, so each feature receives exactly the
    /// outputs it requested when it is compiled.
    compile_outputs: Option<JsonFile<Vec<CompileOutput>>>,
}

/// One entry of the struct passed to the compile action holding a
/// compile output requested by a feature.
#[derive(Debug, Clone, Deserialize)]
struct CompileOutput {
    /// Id of the feature instance that requested this output, as
    /// assigned by the layer rule (see `Feature.id`).
    id: String,
    name: String,
    path: PathBuf,
}

/// Group the compile-outputs struct by feature instance id, then by
/// output name, for storage in the CompilerContext.
fn compile_outputs_by_id(outputs: &[CompileOutput]) -> HashMap<String, HashMap<String, PathBuf>> {
    let mut by_id: HashMap<String, HashMap<String, PathBuf>> = HashMap::new();
    for output in outputs {
        by_id
            .entry(output.id.clone())
            .or_default()
            .insert(output.name.clone(), output.path.clone());
    }
    by_id
}

#[derive(Debug)]
enum WorkingLayer {
    Btrfs(Subvolume),
    /// On RE, we don't necessarily have a btrfs volume to work with, and it's
    /// of limited utility even if we did because we would never be able to
    /// snapshot it
    TempDir(TempDir),
}

impl WorkingLayer {
    fn path(&self) -> &Path {
        match self {
            WorkingLayer::Btrfs(subvol) => subvol.path(),
            WorkingLayer::TempDir(dir) => dir.path(),
        }
    }
}

impl Compile {
    #[tracing::instrument(name = "compile", skip_all, ret, err)]
    pub(crate) fn run(mut self, rootless: Rootless) -> Result<()> {
        // cad-stack layers record the modification times from before this
        let build_started = SystemTime::now();
        // Load plugins now that the host tracing subscriber is installed; see `PluginArg`.
        let host_dispatch = tracing::Dispatch::default();
        let _loaded_plugins = Plugin::load_all(std::mem::take(&mut self.plugins), host_dispatch)
            .context("while loading plugins")?;

        // this must happen before unshare
        let working_volume = match self.working_format {
            WorkingFormat::Btrfs => Some(WorkingVolume::ensure()?),
            WorkingFormat::CadStack => Some(WorkingVolume::ensure()?),
        };

        let rootless = match self.rootless {
            true => None,
            false => Some(rootless),
        };

        if self.rootless {
            antlir2_rootless::unshare_new_userns().context("while setting up userns")?;
        }

        let root_guard = rootless.map(|r| r.escalate()).transpose()?;

        antlir2_isolate::unshare_and_privatize_mount_ns().context("while isolating mount ns")?;

        let layer = self.create_new_layer(working_volume.as_ref(), &rootless)?;

        drop(root_guard);

        let plans = self
            .plans
            .as_inner()
            .iter()
            .map(|(id, path)| {
                let plan = std::fs::read_to_string(path)
                    .with_context(|| format!("while reading plan '{}'", path.display()))?;
                let plan: serde_json::Value = serde_json::from_str(&plan)
                    .with_context(|| format!("while parsing plan '{}'", path.display()))?;
                Result::Ok((id.to_owned(), plan))
            })
            .collect::<Result<_>>()?;
        let ctx = self.compiler_context(layer.path().to_owned(), plans)?;

        let root_guard = rootless.map(|r| r.escalate()).transpose()?;
        for feature in self.features.as_inner() {
            feature.compile(&ctx)?;
        }
        drop(root_guard);

        if let Some(parent) = &self.parent_facts_db {
            RwDatabase::copy(parent, &self.facts_db_out).with_context(|| {
                format!("while copying existing facts db '{}'", parent.display())
            })?;
        }

        // A feature whose effects its planner couldn't have known about
        // reports them while it compiles (chef recipes that shell out to
        // dnf are the case that exists). Apply those over the planned
        // facts, but before the layer gets walked, so the files, users and
        // units that actually ended up in the image still win.
        let facts_updates = ctx.take_facts_updates();
        if !facts_updates.is_empty() {
            let mut db = match &self.parent_facts_db {
                Some(_) => RwDatabase::open(&self.facts_db_out),
                None => RwDatabase::create(&self.facts_db_out),
            }
            .with_context(|| format!("while opening facts db '{}'", self.facts_db_out.display()))?;
            let mut tx = db.transaction()?;
            for update in &facts_updates {
                tx.apply_facts_update(update)?;
            }
            tx.commit()?;
        }

        match layer {
            WorkingLayer::Btrfs(mut subvol) => {
                let root_guard = rootless.map(|r| r.escalate()).transpose()?;
                if self.output.exists() {
                    trace!("removing existing output {}", self.output.display());
                    // Don't fail if the old subvol couldn't be deleted, just print
                    // a warning. We really don't want to fail someone's build if
                    // the only thing that went wrong is not being able to delete
                    // the last version of it.
                    match Subvolume::open(&self.output) {
                        Ok(old_subvol) => {
                            if let Err((mut old_subvol, e)) = old_subvol.delete() {
                                warn!(
                                    "couldn't delete old subvol '{}': {e:?}",
                                    old_subvol.path().display()
                                );
                                let _ = old_subvol.set_readonly(false);
                                if let Err(e) = std::fs::remove_dir_all(old_subvol.path()) {
                                    warn!(
                                        "couldn't delete contents of old subvol '{}': {e:?}",
                                        old_subvol.path().display()
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            warn!(
                                "couldn't open old subvol '{}': {e:?}",
                                self.output.display()
                            );
                        }
                    }
                }

                debug!("compile finished, making subvol {subvol:?} readonly");

                subvol
                    .set_readonly(true)
                    .context("while making subvol r/o")?;

                let facts_db = antlir2_facts::update_db::sync_db_with_layer()
                    .db(&self.facts_db_out)
                    .layer(subvol.path())
                    .call()?;
                // drop privs immediately after inspecting the entire image
                drop(root_guard);

                // if there are any nested subvolumes that are not empty, fail
                // the build - their contents *will* be lost as soon as they are
                // snapshotted, so this is deemed very unsafe and surprising to
                // image authors
                for subvol in facts_db.iter::<SubvolumeFact>()? {
                    if subvol.path() == Path::new("/") {
                        continue;
                    }
                    let empty = facts_db
                        .iter_prefix::<DirEntryFact>(&DirEntryFact::key(subvol.path()))?
                        .filter(|de| de.path().starts_with(subvol.path()))
                        .count()
                        == 1;
                    if !empty {
                        return Err(Error::NestedSubvolume(subvol.path().to_owned()));
                    }
                }

                debug!(
                    "linking {} -> {}",
                    self.output.display(),
                    subvol.path().display(),
                );

                match self.working_format {
                    WorkingFormat::Btrfs => {
                        let _ = std::fs::remove_file(&self.output);
                        std::os::unix::fs::symlink(subvol.path(), &self.output)
                            .context("while making symlink")?;
                    }
                    _ => return Err(anyhow!("Btrfs only makes sense with Btrfs").into()),
                }

                let root_guard = rootless.map(|r| r.escalate()).transpose()?;
                if let Err(e) = working_volume
                    .as_ref()
                    .expect("WorkingVolume always exists for btrfs")
                    .garbage_collect_old_subvols()
                {
                    warn!("failed to gc old subvols: {e:#?}")
                }
                drop(root_guard);
            }
            WorkingLayer::TempDir(dir) => match self.working_format {
                WorkingFormat::CadStack => {
                    let root_guard = rootless.map(|r| r.escalate()).transpose()?;
                    antlir2_facts::update_db::sync_db_with_layer()
                        .db(&self.facts_db_out)
                        .layer(dir.path())
                        .call()?;
                    drop(root_guard);

                    let store = self
                        .parent_layer
                        .open_with_top(self.output.clone())
                        .context("while creating cad_stack object store")?;
                    // The tempdir was created and populated while escalated,
                    // so it and its contents may be root-owned: re-escalate
                    // to package them into the object store and clean up.
                    let root_guard = rootless.map(|r| r.escalate()).transpose()?;
                    add_root_dir_with_mtimes(
                        &store,
                        Dir::open_ambient_dir(dir.path(), ambient_authority())
                            .context("while opening subvol root")?,
                        build_started,
                    )
                    .context("while adding root to object store")?;
                    dir.close().context("while cleaning up tempdir")?;
                    drop(root_guard);
                }
                _ => return Err(anyhow!("TempDir only makes sense with CadStack").into()),
            },
        }

        Ok(())
    }

    fn compiler_context(
        &self,
        root: PathBuf,
        plans: HashMap<String, serde_json::Value>,
    ) -> Result<CompilerContext> {
        let compile_outputs = self
            .compile_outputs
            .as_ref()
            .map(|outputs| compile_outputs_by_id(outputs.as_inner()))
            .unwrap_or_default();
        CompilerContext::new(
            self.label.clone(),
            self.target_arch,
            root,
            plans,
            compile_outputs,
            matches!(self.working_format, WorkingFormat::Btrfs),
        )
        .map_err(Error::Compile)
    }

    /// Create a new mutable subvolume
    #[tracing::instrument(skip(self), ret, err)]
    fn create_new_layer(
        &self,
        working_volume: Option<&WorkingVolume>,
        rootless: &Option<antlir2_rootless::Rootless>,
    ) -> Result<WorkingLayer> {
        match self.working_format {
            WorkingFormat::Btrfs => {
                let dst = working_volume
                    .context("working_volume must have been created for btrfs")?
                    .allocate_new_subvol_path()
                    .context("while allocating new path for subvol")?;
                let _guard = rootless.map(|r| r.escalate()).transpose()?;
                let subvol = match self.parent_layer.layer() {
                    None => Subvolume::create(&dst)?,
                    Some(Layer::SubvolSymlink(parent)) => {
                        trace!("snapshotting parent {parent:?}");
                        let parent = Subvolume::open(parent)?;
                        parent.snapshot(&dst, Default::default())?
                    }
                    Some(Layer::CadStack(_)) => {
                        return Err(anyhow!("btrfs layer cannot have a cad-stack parent").into());
                    }
                };
                debug!("produced r/w subvol '{subvol:?}'");
                Ok(WorkingLayer::Btrfs(subvol))
            }
            WorkingFormat::CadStack => {
                let _dst = working_volume
                    .context("working_volume must have been created for btrfs")?
                    .allocate_new_subvol_path()
                    .context("while allocating new path for subvol")?;
                let _guard = rootless.map(|r| r.escalate()).transpose()?;
                // Create the working dir inside the buck action scratch dir
                // when available, so that any root-owned leftovers land under
                // buck-out/ where tests can find them (via the repo mount)
                // instead of host /tmp, which test containers cannot see.
                let root_tempdir = match std::env::var_os("BUCK_SCRATCH_PATH") {
                    Some(scratch) if Path::new(&scratch).is_dir() => {
                        tempfile::Builder::new().tempdir_in(scratch)
                    }
                    _ => tempfile::Builder::new().tempdir(),
                }
                .context("while creating tmpdir")?;
                if let Some(parent) = self
                    .parent_layer
                    .open_parent_store()
                    .context("while opening parent")?
                {
                    extract_root_dir(
                        &parent,
                        &Dir::open_ambient_dir(root_tempdir.path(), ambient_authority())
                            .context("while opening new root")?,
                    )
                    .context("while re-hydrating parent")?;
                }
                debug!("produced r/w tempdir '{:?}'", root_tempdir.path());
                Ok(WorkingLayer::TempDir(root_tempdir))
            }
        }
    }
}

#[cfg(test)]
mod test {
    use std::collections::HashMap;
    use std::path::PathBuf;

    use super::CompileOutput;
    use super::compile_outputs_by_id;

    #[test]
    fn group_compile_outputs_by_id() {
        let outputs = [
            CompileOutput {
                id: "compile/0".to_string(),
                name: "resources".to_string(),
                path: "/out/compile-0-resources".into(),
            },
            CompileOutput {
                id: "compile/0".to_string(),
                name: "extra".to_string(),
                path: "/out/compile-0-extra".into(),
            },
            // A different feature instance, even of the same type,
            // gets only its own outputs.
            CompileOutput {
                id: "compile/1".to_string(),
                name: "other".to_string(),
                path: "/out/compile-1-other".into(),
            },
        ];

        assert_eq!(
            compile_outputs_by_id(&outputs),
            HashMap::from([
                (
                    "compile/0".to_string(),
                    HashMap::from([
                        (
                            "resources".to_string(),
                            PathBuf::from("/out/compile-0-resources"),
                        ),
                        ("extra".to_string(), PathBuf::from("/out/compile-0-extra")),
                    ]),
                ),
                (
                    "compile/1".to_string(),
                    HashMap::from([("other".to_string(), PathBuf::from("/out/compile-1-other"),)]),
                ),
            ])
        );
        assert!(compile_outputs_by_id(&[]).is_empty());
    }
}
