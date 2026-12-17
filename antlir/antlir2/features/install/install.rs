/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fs::File;
use std::fs::FileTimes;
use std::fs::Permissions;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::fs::fchown;
use std::path::Path;
use std::path::PathBuf;

use antlir2_compile::CompilerContext;
use antlir2_compile::util::copy_with_metadata;
use antlir2_depgraph_if::Requirement;
use antlir2_depgraph_if::Validator;
use antlir2_depgraph_if::item::FileType;
use antlir2_depgraph_if::item::FsEntry;
use antlir2_depgraph_if::item::Item;
use antlir2_depgraph_if::item::ItemKey;
use antlir2_depgraph_if::item::Path as PathItem;
use antlir2_features::stat::Mode;
use antlir2_features::types::BuckOutSource;
use antlir2_features::types::PathInLayer;
use antlir2_users::GroupId;
use antlir2_users::Id;
use antlir2_users::UserId;
use anyhow::Context;
use base64::Engine;
use base64::alphabet::STANDARD;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::GeneralPurpose;
use base64::engine::general_purpose::GeneralPurposeConfig;
#[cfg(feature = "setcap")]
use libcap::Capabilities;
#[cfg(feature = "setcap")]
use libcap::FileExt as _;
use serde::Deserialize;
use serde::de::Deserializer;
use serde::de::Error as _;
#[cfg(feature = "setcap")]
use serde_with::DisplayFromStr;
use serde_with::serde_as;
use tracing::debug;
use walkdir::WalkDir;
use xattr::FileExt as _;

// Bring back the pre 0.20 bevahiour and allow either padded or un-padded base64 strings at decode time.
const STANDARD_INDIFFERENT: GeneralPurpose = GeneralPurpose::new(
    &STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

pub type Feature = Install;

#[serde_as]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Install {
    pub dst: PathInLayer,
    pub group: NameOrId<GroupId>,
    pub mode: Mode,
    pub src: BuckOutSource,
    pub user: NameOrId<UserId>,
    pub binary_info: Option<BinaryInfo>,
    pub xattrs: HashMap<String, XattrValue>,
    #[cfg(feature = "setcap")]
    #[serde_as(as = "Option<DisplayFromStr>")]
    pub setcap: Option<Capabilities>,
    #[cfg(not(feature = "setcap"))]
    pub setcap: Option<String>,
    pub always_use_gnu_debuglink: bool,
    pub shared_libraries: Option<SharedLibraries>,
    pub implicit_resources: Option<ImplicitResources>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum NameOrId<I: Id> {
    Name(String),
    Id(I),
}

impl<I: Id> From<&str> for NameOrId<I> {
    fn from(s: &str) -> Self {
        Self::Name(s.to_owned())
    }
}

impl Install {
    pub fn is_dir(&self) -> bool {
        self.src.is_dir()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
pub struct SplitBinaryMetadata {
    #[serde(default)]
    pub buildid: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum BinaryInfo {
    Dev,
    Installed(InstalledBinary),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
pub struct SharedLibrary {
    pub soname: String,
    pub target: BuckOutSource,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
pub struct SharedLibraries {
    pub so_targets: Vec<SharedLibrary>,
    pub dir_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
pub struct ImplicitResources {
    pub resources_json: BuckOutSource,
    pub resources_dir: BuckOutSource,
    pub resources_dir_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct InstalledBinary {
    pub debuginfo: BuckOutSource,
    pub dwp: Option<BuckOutSource>,
    pub metadata: SplitBinaryMetadata,
    pub resources_debuginfo: Option<BuckOutSource>,
    pub resources_metadata: Option<BuckOutSource>,
}

/// Buck2's `record` will always include `null` values, but serde's native enum
/// deserialization will fail if there are multiple keys, even if the others are
/// null.
/// TODO(vmagro): make this general in the future (either codegen from `record`s
/// or as a proc-macro)
impl<'de> Deserialize<'de> for BinaryInfo {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Deser {
            dev: Option<bool>,
            installed: Option<InstalledBinary>,
        }

        Deser::deserialize(deserializer).and_then(|s| match (s.dev, s.installed) {
            (Some(true), None) => Ok(Self::Dev),
            (None, Some(installed)) => Ok(Self::Installed(installed)),
            (_, _) => Err(D::Error::custom(
                "exactly one of {dev=True, installed} must be set",
            )),
        })
    }
}

impl<'de> Deserialize<'de> for InstalledBinary {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Deser {
            debuginfo: BuckOutSource,
            dwp: Option<BuckOutSource>,
            metadata: Metadata,
            resources_debuginfo: Option<BuckOutSource>,
            resources_metadata: Option<BuckOutSource>,
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Metadata {
            Metadata(SplitBinaryMetadata),
            Path(BuckOutSource),
        }

        Deser::deserialize(deserializer).and_then(|s| {
            Ok(Self {
                dwp: s.dwp,
                debuginfo: s.debuginfo,
                metadata: match s.metadata {
                    Metadata::Path(path) => {
                        let metadata = std::fs::read(path).map_err(D::Error::custom)?;
                        SplitBinaryMetadata::deserialize(
                            &mut serde_json::Deserializer::from_reader(std::io::Cursor::new(
                                metadata,
                            )),
                        )
                        .map_err(D::Error::custom)?
                    }
                    Metadata::Metadata(metadata) => metadata,
                },
                resources_debuginfo: s.resources_debuginfo,
                resources_metadata: s.resources_metadata,
            })
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XattrValue(Vec<u8>);

impl<'de> Deserialize<'de> for XattrValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        if let Some(hex_value) = s.strip_prefix("0x") {
            let bytes = hex::decode(hex_value).map_err(D::Error::custom)?;
            Ok(Self(bytes))
        } else if let Some(b64) = s.strip_prefix("0s") {
            let bytes = STANDARD_INDIFFERENT.decode(b64).map_err(D::Error::custom)?;
            Ok(Self(bytes))
        } else {
            Ok(Self(s.into_bytes()))
        }
    }
}

fn walkdir_entry_to_path_item(path: PathBuf, entry: &walkdir::DirEntry) -> Result<Item, String> {
    if entry.file_type().is_file() {
        Ok(Item::Path(PathItem::Entry(FsEntry {
            path,
            file_type: FileType::File,
            mode: 0o444,
        })))
    } else if entry.file_type().is_dir() {
        Ok(Item::Path(PathItem::Entry(FsEntry {
            path,
            file_type: FileType::Directory,
            mode: 0o755,
        })))
    } else if entry.file_type().is_symlink() {
        let target = std::fs::read_link(entry.path())
            .with_context(|| format!("while reading link target of {}", entry.path().display()))
            .map_err(|e| e.to_string())?;
        Ok(Item::Path(PathItem::Symlink { link: path, target }))
    } else {
        Err(format!(
            "unexpected walkdir file type {entry:?} for {path:?}"
        ))
    }
}

/// The entries of a binary's resources dir: the dirs that hold the resources,
/// then each resource its manifest names, with the resource's contents. A
/// resource is followed, since it is a symlink into buck-out until the
/// debuginfo splitter copies it, but a symlink inside a resource stays a
/// symlink, so it can neither loop nor reach outside the resource.
fn implicit_resource_entries(
    implicit_resources: &ImplicitResources,
) -> anyhow::Result<Vec<walkdir::DirEntry>> {
    let manifest: BTreeMap<String, PathBuf> = serde_json::from_slice(
        &std::fs::read(&implicit_resources.resources_json)
            .context("while reading the resources manifest")?,
    )
    .context("while parsing the resources manifest")?;
    let resources = manifest
        .values()
        .map(|path| {
            path.strip_prefix(&implicit_resources.resources_dir_name)
                .map(|relpath| implicit_resources.resources_dir.join(relpath))
                .with_context(|| {
                    format!(
                        "resource {} is not in {}",
                        path.display(),
                        implicit_resources.resources_dir_name
                    )
                })
        })
        .collect::<anyhow::Result<BTreeSet<_>>>()?;
    let walk_context = || {
        format!(
            "while walking resources dir {:?}",
            implicit_resources.resources_dir
        )
    };
    let mut entries = WalkDir::new(&implicit_resources.resources_dir)
        .min_depth(1)
        .into_iter()
        .filter_entry(|entry| !resources.contains(entry.path()))
        .collect::<Result<Vec<_>, walkdir::Error>>()
        .with_context(walk_context)?;
    for resource in &resources {
        // The resource itself, followed, then its contents, whose symlinks are
        // not.
        let resource_walk = WalkDir::new(resource)
            .follow_links(true)
            .max_depth(0)
            .into_iter()
            .chain(WalkDir::new(resource).follow_root_links(true).min_depth(1));
        for entry in resource_walk {
            entries.push(entry.with_context(walk_context)?);
        }
    }
    Ok(entries)
}
impl antlir2_depgraph_if::RequiresProvides for Install {
    fn provides(&self) -> Result<Vec<Item>, String> {
        if self.is_dir() {
            let mut v = vec![Item::Path(PathItem::Entry(FsEntry {
                path: self.dst.components().collect(),
                file_type: FileType::Directory,
                mode: self.mode.as_raw(),
            }))];
            for entry in WalkDir::new(&self.src) {
                let entry = entry
                    .with_context(|| format!("while walking src dir {}", self.src.display()))
                    .map_err(|e| e.to_string())?;
                let relpath = entry
                    .path()
                    .strip_prefix(&self.src)
                    .expect("this has to be under src");
                if relpath == Path::new("") {
                    continue;
                }
                v.push(walkdir_entry_to_path_item(self.dst.join(relpath), &entry)?);
            }
            Ok(v)
        } else {
            let mut provides = vec![Item::Path(PathItem::Entry(FsEntry {
                path: self.dst.to_owned(),
                file_type: FileType::File,
                mode: self.mode.as_raw(),
            }))];
            if let Some(binary) = &self.binary_info {
                match binary {
                    BinaryInfo::Dev => {
                        provides.push(Item::Path(PathItem::Entry(FsEntry {
                            path: std::path::Path::new("/usr/lib/debug").into(),
                            file_type: FileType::Directory,
                            mode: 0o755,
                        })));
                    }
                    BinaryInfo::Installed(installed) => {
                        if let Some(buildid) = &installed.metadata.buildid {
                            let debug_dir = buildid_debug_path(buildid);
                            provides.push(Item::Path(PathItem::Entry(FsEntry {
                                path: debug_dir.parent().expect("must have parent").to_owned(),
                                file_type: FileType::Directory,
                                mode: 0o555,
                            })));
                        }
                        if let Some(resources_metadata) = &installed.resources_metadata {
                            for entry in WalkDir::new(resources_metadata) {
                                let entry = entry
                                    .with_context(|| {
                                        format!(
                                            "while walking resources metadata dir {:?}",
                                            resources_metadata
                                        )
                                    })
                                    .map_err(|e| e.to_string())?;
                                if !entry.file_type().is_file() {
                                    continue;
                                }
                                let metadata_content =
                                    std::fs::read(entry.path()).map_err(|e| e.to_string())?;
                                let metadata: SplitBinaryMetadata =
                                    serde_json::from_slice(&metadata_content)
                                        .map_err(|e| e.to_string())?;
                                if let Some(buildid) = &metadata.buildid {
                                    let debug_dir = buildid_debug_path(buildid);
                                    provides.push(Item::Path(PathItem::Entry(FsEntry {
                                        path: debug_dir
                                            .parent()
                                            .expect("must have parent")
                                            .to_owned(),
                                        file_type: FileType::Directory,
                                        mode: 0o555,
                                    })));
                                }
                            }
                        }
                    }
                }
            }
            if let Some(implicit_resources) = &self.implicit_resources
                // dev mode binaries are symlinked and thus already alongside resources
                && self.binary_info != Some(BinaryInfo::Dev)
            {
                let dst_parent = self.dst.parent().expect("must have parent");
                let resources_dir = dst_parent.join(&implicit_resources.resources_dir_name);
                provides.push(Item::Path(PathItem::Entry(FsEntry {
                    path: resources_dir.to_path_buf(),
                    file_type: FileType::Directory,
                    mode: 0o555,
                })));
                for entry in
                    implicit_resource_entries(implicit_resources).map_err(|e| format!("{e:#}"))?
                {
                    let relpath = entry
                        .path()
                        .strip_prefix(&implicit_resources.resources_dir)
                        .expect("this must be under src");

                    provides.push(walkdir_entry_to_path_item(
                        resources_dir.join(relpath),
                        &entry,
                    )?);
                }
                provides.push(Item::Path(PathItem::Entry(FsEntry {
                    path: dst_parent.join(format!(
                        "{}.resources.json",
                        self.dst
                            .file_name()
                            .expect("dst has filename")
                            .to_string_lossy()
                    )),
                    file_type: FileType::File,
                    mode: 0o444,
                })));
            }
            Ok(provides)
        }
    }

    fn requires(&self) -> Result<Vec<Requirement>, String> {
        let mut requires = vec![];
        // if a user gives us the numeric ids, we have to just assume they know
        // what they are doing and intend to bypass the user existence check
        // here
        if let NameOrId::Name(u) = &self.user {
            requires.push(Requirement::ordered(
                ItemKey::User(u.to_owned()),
                Validator::Exists,
            ));
        }
        if let NameOrId::Name(g) = &self.group {
            requires.push(Requirement::ordered(
                ItemKey::Group(g.to_owned()),
                Validator::Exists,
            ));
        }
        // For relative dest paths (or `/`), parent() could be the empty string
        if let Some(parent) = self.dst.parent()
            && !parent.as_os_str().is_empty()
        {
            requires.push(Requirement::ordered(
                ItemKey::Path(parent.to_owned()),
                Validator::FileType(FileType::Directory),
            ));
        }
        Ok(requires)
    }
}

impl antlir2_compile::CompileFeature for Install {
    #[tracing::instrument(name = "install", skip(ctx), ret, err)]
    fn compile(&self, ctx: &CompilerContext) -> antlir2_compile::Result<()> {
        let uid = match &self.user {
            NameOrId::Name(n) => ctx.uid(n)?,
            NameOrId::Id(i) => *i,
        };
        let gid = match &self.group {
            NameOrId::Name(n) => ctx.gid(n)?,
            NameOrId::Id(i) => *i,
        };
        if self.is_dir() {
            debug!("{:?} is a dir", self.src);
            for entry in WalkDir::new(&self.src) {
                let entry = entry.map_err(std::io::Error::from)?;
                let relpath = entry
                    .path()
                    .strip_prefix(&self.src)
                    .expect("this must be under src");

                debug!("relpath is {relpath:?}");

                let dst_path = ctx.dst_path(self.dst.join(relpath))?;
                debug!("dst path is {dst_path:?}");

                // the depgraph already ensured that there are no conflicts, so if
                // this exists then it must have the correct contents
                if dst_path.exists() {
                    tracing::debug!(
                        dst_path = dst_path.display().to_string(),
                        "install destination already exists"
                    );
                    continue;
                }

                copy_output(ctx.copy_host_times(), entry.path(), &dst_path, uid, gid)?;
            }

            let dir_path = ctx.dst_path(&self.dst)?;
            for (key, val) in self.xattrs.iter() {
                xattr::set(&dir_path, key, &val.0)?;
            }
        } else {
            let dst = ctx.dst_path(&self.dst)?;

            let dst_file = match &self.binary_info {
                Some(binary_info) => match binary_info {
                    BinaryInfo::Dev => {
                        // If we are installing a buck-built binary in @mode/dev, it must be
                        // executed from the exact same path so that it can find relatively
                        // located .so libraries. There are two ways to do this:
                        // 1) make a symlink to the binary
                        // 2) install a shell script that `exec`s the real binary at the right
                        // path
                        //
                        // Antlir2 chooses option 1, since it's substantially simpler and does
                        // not require any assumptions about the layer (like /bin/sh even
                        // existing).
                        let src_abspath = std::fs::canonicalize(&self.src)?;
                        std::os::unix::fs::symlink(src_abspath, &dst)?;

                        // TODO(vmagro): figure out how to kill this - it exists
                        // only so that /usr/lib/debug can be unconditionally
                        // cloned out of the source layer, but this feels dirty
                        std::fs::create_dir_all(ctx.dst_path("/usr/lib/debug")?)?;

                        None
                    }
                    BinaryInfo::Installed(InstalledBinary {
                        dwp,
                        debuginfo,
                        metadata,
                        ..
                    }) => {
                        if self.always_use_gnu_debuglink {
                            let debug_dst = dst.with_extension("debug");
                            cp_debug_symbols(
                                ctx.copy_host_times(),
                                debuginfo,
                                &debug_dst,
                                dwp,
                                uid,
                                gid,
                            )?;
                            copy_output(ctx.copy_host_times(), &self.src, &dst, uid, gid)?;
                            add_gnu_debuglink(&dst, &debug_dst)?;
                        } else if let Some(buildid) = &metadata.buildid {
                            let debug_dst = ctx
                                .dst_path(buildid_debug_path(buildid))?
                                .with_extension("debug");
                            cp_debug_symbols(
                                ctx.copy_host_times(),
                                debuginfo,
                                &debug_dst,
                                dwp,
                                uid,
                                gid,
                            )?;
                            copy_output(ctx.copy_host_times(), &self.src, &dst, uid, gid)?;
                        } else {
                            copy_output(ctx.copy_host_times(), &self.src, &dst, uid, gid)?;
                        };
                        let dst_file = File::options().write(true).open(&dst)?;
                        Some(dst_file)
                    }
                },
                None => {
                    std::fs::copy(&self.src, &dst)?;
                    let dst_file = File::options().write(true).open(&dst)?;
                    Some(dst_file)
                }
            };

            if let Some(dst_file) = dst_file {
                fchown(&dst_file, Some(uid.into()), Some(gid.into()))?;
                dst_file.set_permissions(Permissions::from_mode(self.mode.as_raw()))?;

                // Sync the file times with the source. This is not strictly necessary
                // but does lead to some better reproducibility of image builds as it's
                // one less entropic thing to change between runs when the input did not
                // change
                if ctx.copy_host_times() {
                    let src_meta = std::fs::metadata(&self.src)?;
                    let times = FileTimes::new()
                        .set_accessed(src_meta.accessed()?)
                        .set_modified(src_meta.modified()?);
                    dst_file.set_times(times)?;
                }
                for (key, val) in &self.xattrs {
                    dst_file.set_xattr(key, &val.0)?;
                }
                if let Some(cap) = self.setcap.as_ref() {
                    // Technically we could just use self.setcap directly, but
                    // then that would still result in a syscall to clear the
                    // file capabilities (which won't even be there)
                    #[cfg(feature = "setcap")]
                    dst_file.set_capabilities(Some(cap))?;
                    #[cfg(not(feature = "setcap"))]
                    return Err(anyhow::anyhow!(
                        "setcap ({cap}) is not supported on this platform"
                    )
                    .into());
                }
            }

            if let Some(shared_libraries) = &self.shared_libraries {
                // dev mode binaries are symlinked thus already alongside their shared libraries
                if self.binary_info != Some(BinaryInfo::Dev) {
                    let shared_lib_dir = dst
                        .parent()
                        .expect("must have parent")
                        .join(&shared_libraries.dir_name);
                    std::fs::create_dir_all(&shared_lib_dir)?;
                    for shared_lib in &shared_libraries.so_targets {
                        install_shared_library(
                            ctx.copy_host_times(),
                            &shared_lib.target,
                            &shared_lib_dir,
                            &shared_lib.soname,
                            uid,
                            gid,
                        )?;
                    }
                }
            }
            if let Some(implicit_resources) = &self.implicit_resources
                // dev mode binaries are symlinked and thus already alongside resources
                && self.binary_info != Some(BinaryInfo::Dev)
            {
                let dst_parent = dst.parent().expect("must have parent");
                let resources_dir = dst_parent.join(&implicit_resources.resources_dir_name);
                std::fs::create_dir_all(&resources_dir)?;
                for entry in implicit_resource_entries(implicit_resources)? {
                    let relpath = entry
                        .path()
                        .strip_prefix(&implicit_resources.resources_dir)
                        .expect("this must be under src");

                    let dst_path = resources_dir.join(relpath);
                    if !dst_path.exists() {
                        // A symlink inside a resource is copied as a symlink.
                        let src = if entry.file_type().is_symlink() {
                            entry.path().to_owned()
                        } else {
                            std::fs::canonicalize(entry.path())?
                        };
                        copy_output(ctx.copy_host_times(), &src, &dst_path, uid, gid)?;
                    }
                }
                copy_output(
                    ctx.copy_host_times(),
                    &implicit_resources.resources_json,
                    &dst_parent.join(format!(
                        "{}.resources.json",
                        dst.file_name().expect("dst has filename").to_string_lossy()
                    )),
                    uid,
                    gid,
                )?;
            }
            if let Some(BinaryInfo::Installed(installed)) = &self.binary_info
                && let Some(resources_debuginfo) = &installed.resources_debuginfo
                && let Some(resources_metadata) = &installed.resources_metadata
            {
                for entry in WalkDir::new(resources_metadata) {
                    let entry = entry.map_err(std::io::Error::from)?;
                    if !entry.file_type().is_file() {
                        continue;
                    }
                    // The splitter writes each resource file's record at the
                    // file's own path under the metadata dir.
                    let resource_relpath = entry
                        .path()
                        .strip_prefix(resources_metadata)
                        .expect("must be under metadata dir");

                    let metadata_content = std::fs::read(entry.path())?;
                    let metadata: SplitBinaryMetadata =
                        serde_json::from_slice(&metadata_content)
                            .context("reading resource split metadata")?;

                    if let Some(buildid) = &metadata.buildid {
                        let debuginfo_src = resources_debuginfo.join(resource_relpath);
                        let debug_dst = ctx
                            .dst_path(buildid_debug_path(buildid))?
                            .with_extension("debug");
                        cp_debug_symbols(
                            ctx.copy_host_times(),
                            &debuginfo_src,
                            &debug_dst,
                            &None,
                            uid,
                            gid,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Copies a build output into the layer. buck2 keeps its outputs read-only, and the copy is
/// the layer's own, so a regular file gets its owner's write bit back; whatever else the mode
/// says is kept, as is a directory's or a symlink's.
fn copy_output(
    times: bool,
    src: &Path,
    dst: &Path,
    uid: UserId,
    gid: GroupId,
) -> antlir2_compile::Result<()> {
    copy_with_metadata()
        .src(src)
        .dst(dst)
        .uid(uid.as_raw())
        .gid(gid.as_raw())
        .times(times)
        .call()?;
    let metadata = std::fs::symlink_metadata(dst)?;
    if metadata.is_file() {
        std::fs::set_permissions(dst, Permissions::from_mode(metadata.mode() | 0o200))?;
    }
    Ok(())
}

fn buildid_debug_path(buildid: &str) -> PathBuf {
    Path::new("/usr/lib/debug/.build-id")
        .join(&buildid[..2])
        .join(&buildid[2..])
}

fn cp_debug_symbols(
    times: bool,
    debug_src: &Path,
    debug_dst: &Path,
    maybe_dwp: &Option<BuckOutSource>,
    uid: UserId,
    gid: GroupId,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(
        debug_dst
            .parent()
            .expect("debug_dst will always have parent"),
    )?;

    copy_output(times, debug_src, debug_dst, uid, gid)?;
    if let Some(dwp) = maybe_dwp {
        // We want dwps to live alongside the split *.debug file as *.debug.dwp such
        // that it's discoverable by lldb
        copy_output(times, dwp, &debug_dst.with_extension("debug.dwp"), uid, gid)?;
    }
    Ok(())
}

/// Installs `src` into `dir` as `soname`. Prebuilt libraries are often a
/// relative symlink to a versioned file in the same directory
/// (libz.so -> libz.so.1.2.13). Such symlinks are reproduced in `dir` together
/// with the file they point to, so that they do not dangle.
fn install_shared_library(
    times: bool,
    src: &Path,
    dir: &Path,
    soname: &str,
    uid: UserId,
    gid: GroupId,
) -> anyhow::Result<()> {
    // Fails on a symlink cycle, which guarantees that the loop terminates.
    let real_path = std::fs::canonicalize(src)?;

    let mut src = src.to_owned();
    let mut dst = dir.join(soname);
    loop {
        // Symlink chains of multiple libraries may end at the same file.
        if dst.symlink_metadata().is_ok() {
            return Ok(());
        }

        let link_target = if src.symlink_metadata()?.is_symlink() {
            Some(std::fs::read_link(&src)?)
        } else {
            None
        };
        let Some(link_target) = link_target.filter(|t| t.file_name() == Some(t.as_os_str())) else {
            copy_output(times, &real_path, &dst, uid, gid)?;
            return Ok(());
        };

        // The soname may coincide with a name further along the chain
        // (libz.so -> libz.so.1 -> libz.so.1.2.13).
        if dst.file_name() != Some(link_target.as_os_str()) {
            copy_output(times, &src, &dst, uid, gid)?;
        }
        src.set_file_name(&link_target);
        dst.set_file_name(&link_target);
    }
}

fn add_gnu_debuglink(src: &Path, debug: &Path) -> anyhow::Result<()> {
    let mut objcopy = std::process::Command::new("objcopy");
    objcopy.arg("--add-gnu-debuglink").arg(debug).arg(src);
    objcopy.status()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;

    #[test]
    fn decode_xattr() {
        assert_eq!(
            XattrValue(b"foo".to_vec()),
            serde_json::from_str::<XattrValue>(r#""foo""#).expect("failed to deserialize")
        );
        assert_eq!(
            XattrValue(b"bar".to_vec()),
            serde_json::from_str::<XattrValue>(r#""0x626172""#).expect("failed to deserialize")
        );
        assert_eq!(
            XattrValue(b"baz".to_vec()),
            serde_json::from_str::<XattrValue>(r#""0sYmF6""#).expect("failed to deserialize")
        );
    }

    struct SharedLibraryTest {
        _tmp: tempfile::TempDir,
        src_dir: PathBuf,
        dst_dir: PathBuf,
        uid: UserId,
        gid: GroupId,
    }

    impl SharedLibraryTest {
        fn new() -> Self {
            let tmp = tempfile::tempdir().expect("failed to create tempdir");
            let src_dir = tmp.path().join("src");
            let dst_dir = tmp.path().join("dst");
            std::fs::create_dir(&src_dir).expect("failed to create src dir");
            std::fs::create_dir(&dst_dir).expect("failed to create dst dir");
            let meta = tmp.path().metadata().expect("failed to stat tempdir");
            Self {
                _tmp: tmp,
                src_dir,
                dst_dir,
                uid: UserId::from_raw(meta.uid()),
                gid: GroupId::from_raw(meta.gid()),
            }
        }

        fn file(&self, name: &str) {
            std::fs::write(self.src_dir.join(name), name).expect("failed to write file");
        }

        fn symlink(&self, name: &str, target: impl AsRef<Path>) {
            std::os::unix::fs::symlink(target, self.src_dir.join(name))
                .expect("failed to create symlink");
        }

        fn install(&self, name: &str, soname: &str) {
            install_shared_library(
                true,
                &self.src_dir.join(name),
                &self.dst_dir,
                soname,
                self.uid,
                self.gid,
            )
            .expect("failed to install shared library");
        }

        fn installed(&self) -> Vec<(String, Option<PathBuf>)> {
            let mut entries: Vec<_> = std::fs::read_dir(&self.dst_dir)
                .expect("failed to read dst dir")
                .map(|entry| {
                    let entry = entry.expect("failed to read dir entry");
                    let name = entry
                        .file_name()
                        .into_string()
                        .expect("non-UTF-8 file name");
                    (name, std::fs::read_link(entry.path()).ok())
                })
                .collect();
            entries.sort();
            entries
        }

        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.dst_dir.join(name)).expect("failed to read file")
        }
    }

    #[test]
    fn shared_library_symlink_chain() {
        let t = SharedLibraryTest::new();
        t.file("libz.so.1.2.13");
        t.symlink("libz.so", "libz.so.1.2.13");
        t.install("libz.so", "libz.so.1");
        assert_eq!(
            t.installed(),
            [
                (
                    "libz.so.1".to_owned(),
                    Some(PathBuf::from("libz.so.1.2.13"))
                ),
                ("libz.so.1.2.13".to_owned(), None),
            ],
            "the soname should link to a copy of the versioned file",
        );
        assert_eq!(t.read("libz.so.1"), "libz.so.1.2.13");
    }

    #[test]
    fn shared_library_soname_in_chain() {
        let t = SharedLibraryTest::new();
        t.file("libz.so.1.2.13");
        t.symlink("libz.so.1", "libz.so.1.2.13");
        t.symlink("libz.so", "libz.so.1");
        t.install("libz.so", "libz.so.1");
        assert_eq!(
            t.installed(),
            [
                (
                    "libz.so.1".to_owned(),
                    Some(PathBuf::from("libz.so.1.2.13"))
                ),
                ("libz.so.1.2.13".to_owned(), None),
            ],
            "the soname should not become a symlink to itself",
        );
        assert_eq!(t.read("libz.so.1"), "libz.so.1.2.13");
    }

    #[test]
    fn shared_library_symlink_to_other_dir() {
        let t = SharedLibraryTest::new();
        std::fs::create_dir(t.src_dir.join("real")).expect("failed to create dir");
        std::fs::write(t.src_dir.join("real/libfoo.so.1.0"), "foo").expect("failed to write file");
        t.symlink("libfoo.so", "real/libfoo.so.1.0");
        t.install("libfoo.so", "libfoo.so.1");
        assert_eq!(
            t.installed(),
            [("libfoo.so.1".to_owned(), None)],
            "a symlink outside of the directory should be copied as the file it resolves to",
        );
        assert_eq!(t.read("libfoo.so.1"), "foo");
    }

    #[test]
    fn shared_library_regular_file() {
        let t = SharedLibraryTest::new();
        t.file("libfoo.so");
        t.install("libfoo.so", "libfoo.so.1");
        assert_eq!(t.installed(), [("libfoo.so.1".to_owned(), None)]);
        assert_eq!(t.read("libfoo.so.1"), "libfoo.so");
    }
}
