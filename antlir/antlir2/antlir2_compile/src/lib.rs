/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![feature(io_error_more)]

use std::collections::HashMap;
use std::fmt::Display;
use std::fs::File;
use std::io::BufReader;
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Mutex;

use antlir2_facts::fact::FactsUpdate;
use antlir2_features::Feature;
use buck_label::Label;
use cap_std::fs::Dir;
use nix::libc;
use openat2::OpenHow;
use openat2::ResolveFlags;
use openat2::openat2;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;

pub mod util;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no such user '{0}' in image")]
    NoSuchUser(String),
    #[error("no such group '{0}' in image")]
    NoSuchGroup(String),
    #[error(transparent)]
    LoadUsers(#[from] antlir2_users::Error),
    #[error(transparent)]
    IO(#[from] std::io::Error),
    #[error("extract has conflict: want to install a different version of {0:?}")]
    ExtractConflict(PathBuf),
    #[error(
        "feature requested compile outputs {0:?} but does not implement `compile_with_outputs`"
    )]
    UnhandledCompileOutputs(Vec<String>),
    #[error(
        "Building this image required execution of a cross-arch binary that \
        could not be done on this host. {what_failed} \
        If on Sandcastle, this capability can be added to a job to require this \
        support - https://www.internalfb.com/wiki/Sandcastle/Reference/General/Capabilities/#binfmt"
    )]
    CrossArchEmulation { what_failed: String },
    #[error(transparent)]
    Feature(#[from] antlir2_features::Error),
    #[error(transparent)]
    Isolate(#[from] antlir2_isolate::Error),
    // Use Debug display trait to also display the underlying error (vs
    // just context information).
    #[error("{0:?}")]
    Other(#[from] anyhow::Error),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arch {
    Aarch64,
    X86_64,
}

impl FromStr for Arch {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "aarch64" => Ok(Self::Aarch64),
            "x86_64" => Ok(Self::X86_64),
            _ => Err(s.to_owned()),
        }
    }
}

impl Display for Arch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Aarch64 => "aarch64",
            Self::X86_64 => "x86_64",
        })
    }
}

#[derive(Debug)]
pub struct CompilerContext {
    /// Buck label of the image being built
    label: Label,
    /// Architecture of the image being built (may not be the same as the host
    /// architecture)
    target_arch: Arch,
    /// Path to the root of the image being built
    root_path: PathBuf,
    /// Open fd to the image root directory
    root: Dir,
    plans: HashMap<String, serde_json::Value>,
    /// Compile outputs requested by features in this phase, keyed first
    /// by feature instance id and then by output name. These are buck
    /// output artifacts that the compile action is responsible for
    /// writing; they are not paths inside the image.
    compile_outputs: HashMap<String, HashMap<String, PathBuf>>,
    /// Facts updates features reported while compiling, in the order they
    /// reported them. The compile command applies them once every feature
    /// in the phase has run, since it doesn't write the output database
    /// until then.
    facts_updates: Mutex<Vec<FactsUpdate>>,
    /// Whether files copied into the image from the build host take the
    /// source's times. Not when the layer records modification times
    /// (cad-stack), as the host's would make it differ from build to build.
    copy_host_times: bool,
}

fn parse_file<T, E>(f: File) -> Result<T>
where
    T: FromStr<Err = E>,
    Error: From<E>,
{
    let src = std::io::read_to_string(BufReader::new(f))?;
    T::from_str(&src).map_err(Error::from)
}

impl CompilerContext {
    pub fn new(
        label: Label,
        target_arch: Arch,
        root: PathBuf,
        plans: HashMap<String, serde_json::Value>,
        compile_outputs: HashMap<String, HashMap<String, PathBuf>>,
        copy_host_times: bool,
    ) -> Result<Self> {
        let root_fd = Dir::open_ambient_dir(&root, cap_std::ambient_authority())?;
        Ok(Self {
            label,
            target_arch,
            root_path: root,
            root: root_fd,
            plans,
            compile_outputs,
            facts_updates: Mutex::new(Vec::new()),
            copy_host_times,
        })
    }

    /// Whether files copied into the image from the build host (buck-out)
    /// should take the source's access and modification times
    pub fn copy_host_times(&self) -> bool {
        self.copy_host_times
    }

    pub fn label(&self) -> &Label {
        &self.label
    }

    pub fn target_arch(&self) -> Arch {
        self.target_arch
    }

    /// Root directory for the image being built
    pub fn root(&self) -> &Dir {
        &self.root
    }

    /// Path to root directory for the image being built
    pub fn root_path(&self) -> &Path {
        &self.root_path
    }

    pub fn plan<T>(&self, id: &str) -> Option<serde_json::Result<T>>
    where
        T: DeserializeOwned,
    {
        self.plans.get(id).cloned().map(serde_json::from_value)
    }

    /// Compile outputs requested by the feature instance with this id,
    /// keyed by output name.
    pub fn compile_outputs(&self, feature_id: &str) -> Option<&HashMap<String, PathBuf>> {
        self.compile_outputs.get(feature_id)
    }

    /// Report facts this feature changed in a way its planner couldn't have
    /// known about, for the compile command to apply to the phase's facts
    /// database. This is the exception rather than the way facts normally
    /// arrive: a planner that resolves a transaction already knows exactly
    /// what it will do, and files, users and systemd units get walked out
    /// of the finished layer either way.
    pub fn record_facts_update(&self, update: FactsUpdate) {
        self.facts_updates
            .lock()
            .expect("nothing panics while holding the facts updates")
            .push(update);
    }

    /// Everything features reported through
    /// [`record_facts_update`](Self::record_facts_update), for the compile
    /// command that owns the database.
    pub fn take_facts_updates(&self) -> Vec<FactsUpdate> {
        std::mem::take(
            &mut self
                .facts_updates
                .lock()
                .expect("nothing panics while holding the facts updates"),
        )
    }

    /// Join a (possibly absolute) path with the root directory of the image
    /// being built.
    pub fn dst_path<P>(&self, path: P) -> std::io::Result<PathBuf>
    where
        P: AsRef<Path>,
    {
        self.resolve_dst_path(path, ResolveMode::Parent)
    }

    fn resolve_dst_path<P>(&self, path: P, mode: ResolveMode) -> std::io::Result<PathBuf>
    where
        P: AsRef<Path>,
    {
        if path.as_ref() == Path::new("/") || path.as_ref() == Path::new("") {
            return Ok(self.root_path.clone());
        }
        let mut how = OpenHow::new(libc::O_PATH, 0);
        how.resolve |= ResolveFlags::IN_ROOT;

        let resolve_path = match mode {
            ResolveMode::Full => path.as_ref(),
            ResolveMode::Parent => path.as_ref().parent().unwrap_or(path.as_ref()),
        };

        match openat2(Some(self.root.as_raw_fd()), resolve_path, &how) {
            Ok(fd) => {
                // TODO: this is gross, refactor this API into a more fd focused
                // interface which is good for 90% of use cases, and have only the 10%
                // that actually need paths use this mildly gross implementation
                let real_path = std::fs::read_link(format!("/proc/self/fd/{fd}"))?;
                nix::unistd::close(fd)?;
                Ok(match mode {
                    ResolveMode::Full => real_path,
                    ResolveMode::Parent => match path.as_ref().file_name() {
                        Some(n) => real_path.join(n),
                        None => real_path,
                    },
                })
            }
            Err(e) => match e.kind() {
                std::io::ErrorKind::NotFound => {
                    // The path doesn't exist. OK, we can resolve the first path
                    // along the ancestor chain that does, then join the new
                    // parts that don't exist.
                    for ancestor in path
                        .as_ref()
                        .parent()
                        .expect("/ is always resolved")
                        .ancestors()
                    {
                        if let Ok(ancestor_real_path) =
                            self.resolve_dst_path(ancestor, ResolveMode::Full)
                        {
                            return Ok(ancestor_real_path.join(
                                path.as_ref()
                                    .strip_prefix(ancestor)
                                    .expect("ancestor can always be stripped"),
                            ));
                        }
                    }
                    unreachable!("the final ancestor / is always resolvable")
                }
                _ => Err(e),
            },
        }
    }

    pub fn user_db(&self) -> Result<antlir2_users::passwd::EtcPasswd> {
        match self.root.open("etc/passwd") {
            Ok(f) => parse_file(f.into_std()),
            Err(e) => match e.kind() {
                ErrorKind::NotFound => Ok(Default::default()),
                _ => Err(e.into()),
            },
        }
    }

    pub fn shadow_db(&self) -> Result<antlir2_users::shadow::EtcShadow> {
        match self.root.open("etc/shadow") {
            Ok(f) => parse_file(f.into_std()),
            Err(e) => match e.kind() {
                ErrorKind::NotFound => Ok(Default::default()),
                _ => Err(e.into()),
            },
        }
    }

    pub fn groups_db(&self) -> Result<antlir2_users::group::EtcGroup> {
        match self.root.open("etc/group") {
            Ok(f) => parse_file(f.into_std()),
            Err(e) => match e.kind() {
                ErrorKind::NotFound => Ok(Default::default()),
                _ => Err(e.into()),
            },
        }
    }

    /// Get the uid for a user inside of the image being built
    pub fn uid(&self, name: &str) -> Result<antlir2_users::UserId> {
        self.user_db()?
            .get_user_by_name(name)
            .map(|u| u.uid)
            .ok_or_else(|| Error::NoSuchUser(name.to_owned()))
    }

    /// Get the gid for a group inside of the image being built
    pub fn gid(&self, name: &str) -> Result<antlir2_users::GroupId> {
        self.groups_db()?
            .get_group_by_name(name)
            .map(|g| g.gid)
            .ok_or_else(|| Error::NoSuchGroup(name.to_owned()))
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum ResolveMode {
    /// Resolve the entirety of the path
    Full,
    /// Resolve symlinks down to the parent but leave the last component alone
    Parent,
}

pub trait CompileFeature {
    fn compile(&self, ctx: &CompilerContext) -> Result<()>;

    /// Compile this feature, with the compile outputs it requested (see
    /// `FeatureAnalysis.compile_output_names`) keyed by output name.
    ///
    /// The default implementation calls `compile` when no outputs were
    /// requested, and fails when outputs were requested, so only
    /// features that write compile outputs need to override this
    /// method.
    fn compile_with_outputs(
        &self,
        ctx: &CompilerContext,
        compile_outputs: &HashMap<String, PathBuf>,
    ) -> Result<()> {
        if compile_outputs.is_empty() {
            self.compile(ctx)
        } else {
            let mut names: Vec<String> = compile_outputs.keys().cloned().collect();
            names.sort();
            Err(Error::UnhandledCompileOutputs(names))
        }
    }
}

static_assertions::assert_obj_safe!(CompileFeature);

/// PluginExt indirects the implementation of [CompileFeature] through a .so
/// plugin. The underlying crates all provide a type that implements
/// [CompileFeature], and some generated code provides a set of exported symbols
/// that let us call that implementation.
trait PluginExt {
    fn as_compile_feature_fn(
        &self,
    ) -> Result<libloading::Symbol<fn(&Feature) -> antlir2_features::Result<Box<dyn CompileFeature>>>>;
}

impl PluginExt for antlir2_features::plugin::Plugin {
    fn as_compile_feature_fn(
        &self,
    ) -> Result<libloading::Symbol<fn(&Feature) -> antlir2_features::Result<Box<dyn CompileFeature>>>>
    {
        self.get_symbol(b"as_compile_feature\0")
            .map_err(Error::from)
    }
}

impl CompileFeature for Feature {
    fn compile(&self, ctx: &CompilerContext) -> Result<()> {
        let func = self.plugin()?.as_compile_feature_fn()?;
        let feat = func(self)?;
        let empty = HashMap::new();
        let compile_outputs = ctx.compile_outputs(&self.id).unwrap_or(&empty);
        feat.compile_with_outputs(ctx, compile_outputs)
    }
}

#[cfg(test)]
mod test {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::str::FromStr;

    use super::Arch;
    use super::CompileFeature;
    use super::CompilerContext;
    use super::Error;
    use super::Result;

    struct Dummy;

    impl CompileFeature for Dummy {
        fn compile(&self, _ctx: &CompilerContext) -> Result<()> {
            Ok(())
        }
    }

    fn ctx() -> CompilerContext {
        CompilerContext::new(
            super::Label::from_str("fbcode//antlir/antlir2:layer").expect("label parses"),
            Arch::X86_64,
            PathBuf::from("/"),
            HashMap::new(),
            HashMap::new(),
            false,
        )
        .expect("context creates")
    }

    #[test]
    fn compile_with_outputs_default() {
        let ctx = ctx();
        let dummy = Dummy;

        assert!(dummy.compile_with_outputs(&ctx, &HashMap::new()).is_ok());

        let outputs = HashMap::from([("resources".to_string(), PathBuf::from("/out/resources"))]);
        let err = dummy
            .compile_with_outputs(&ctx, &outputs)
            .expect_err("unhandled outputs must fail");
        assert!(
            matches!(
                err,
                Error::UnhandledCompileOutputs(ref names)
                if names == &vec!["resources".to_string()]
            ),
            "unexpected error: {err}"
        );
    }
}
