/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fmt::Display;
use std::fmt::Write as _;
use std::os::linux::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;

use antlir2_isolate::IsolationContext;
use antlir2_isolate::unshare;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use chrono::prelude::*;
use itertools::Itertools;
#[cfg(feature = "libcap")]
use libcap::FileExt as _;
use nix::unistd::Gid;
use nix::unistd::Group;
use nix::unistd::Uid;
use nix::unistd::User;
use serde::Deserialize;

use crate::BuildAppliance;
use crate::PackageFormat;
use crate::run_cmd;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rpm {
    build_appliance: BuildAppliance,
    #[serde(rename = "rpm_name")]
    name: String,
    epoch: i32,
    version: Option<String>,
    release: Option<String>,
    arch: String,
    os: String,
    license: String,
    summary: Option<String>,
    #[serde(default)]
    build_requires: Vec<String>,
    #[serde(default)]
    requires: Vec<String>,
    #[serde(default)]
    requires_post: Vec<String>,
    #[serde(default)]
    requires_pre_uninstall: Vec<String>,
    #[serde(default)]
    requires_post_uninstall: Vec<String>,
    #[serde(default)]
    recommends: Vec<String>,
    #[serde(default)]
    provides: Vec<String>,
    #[serde(default)]
    supplements: Vec<String>,
    #[serde(default)]
    conflicts: Vec<String>,
    description: Option<String>,
    packager: Option<String>,
    post_install_script: Option<Scriptlet>,
    pre_uninstall_script: Option<Scriptlet>,
    post_uninstall_script: Option<Scriptlet>,
    transfiletriggerpostun_script: Option<Scriptlet>,
    #[serde(default)]
    transfiletriggerpostun_paths: Vec<String>,
    sign_with_private_key: Option<PathBuf>,
    sign_digest_algo: Option<String>,
    changelog: Option<String>,
    #[serde(default)]
    extra_files: Vec<String>,
    #[serde(default)]
    dirs: Vec<String>,
    #[serde(default)]
    owned_dir_trees: Vec<PathBuf>,
    #[serde(default)]
    python_bytecompile: bool,
    #[serde(default)]
    autoreq: bool,
    #[serde(default)]
    autoprov: bool,
    binary_payload: Option<String>,
    disable_strip: bool,
    disable_build_id_links: bool,
    disable_ldconfig: bool,
    #[serde(rename = "_strip")]
    strip: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum Scriptlet {
    WithInterpreter(String, String),
    Bare(String),
}

impl Display for Scriptlet {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Bare(script) => write!(f, "\n{script}"),
            Self::WithInterpreter(interpreter, script) => write!(f, "-p {interpreter}\n{script}"),
        }
    }
}

impl PackageFormat for Rpm {
    fn build(&self, out: &Path, layer: &Path) -> Result<()> {
        let build_requires = self
            .build_requires
            .iter()
            .map(|r| format!("BuildRequires: {r}"))
            .join("\n");

        let requires = self
            .requires
            .iter()
            .map(|r| format!("Requires: {r}"))
            .join("\n");

        let requires_post = self
            .requires_post
            .iter()
            .map(|r| format!("Requires(post): {r}"))
            .join("\n");

        let requires_post_uninstall = self
            .requires_post_uninstall
            .iter()
            .map(|r| format!("Requires(postun): {r}"))
            .join("\n");

        let requires_pre_uninstall = self
            .requires_pre_uninstall
            .iter()
            .map(|r| format!("Requires(preun): {r}"))
            .join("\n");

        let recommends = self
            .recommends
            .iter()
            .map(|r| format!("Recommends: {r}"))
            .join("\n");

        let provides = self
            .provides
            .iter()
            .map(|p| format!("Provides: {p}"))
            .join("\n");

        let supplements = self
            .supplements
            .iter()
            .map(|p| format!("Supplements: {p}"))
            .join("\n");

        let conflicts = self
            .conflicts
            .iter()
            .map(|p| format!("Conflicts: {p}"))
            .join("\n");

        let Self {
            name,
            epoch,
            version,
            release,
            arch,
            license,
            os,
            ..
        } = self;

        let localtime: DateTime<Local> = Local::now();
        let mut spec = format!(
            r#"Name: {name}
Epoch: {epoch}
Version: {version}
Release: {release}

Summary: {summary}
License: {license}
AutoReq: {autoreq}
AutoProv: {autoprov}

{packager}
{build_requires}
{requires}
{requires_post}
{requires_post_uninstall}
{requires_pre_uninstall}
{recommends}
{provides}
{supplements}
{conflicts}

%description
{description}

{changelog}

{post_install_script}
{pre_uninstall_script}
{post_uninstall_script}
{transfiletriggerpostun_script}
"#,
            autoreq = if self.autoreq { "yes" } else { "no" },
            autoprov = if self.autoprov { "yes" } else { "no" },
            summary = self.summary.as_deref().unwrap_or(name.as_str()),
            version = version
                .as_deref()
                .unwrap_or(&localtime.format("%Y%m%d").to_string()),
            release = release
                .as_deref()
                .unwrap_or(&localtime.format("%H%M%S").to_string()),
            build_requires = build_requires,
            requires = requires,
            requires_post = requires_post,
            requires_post_uninstall = requires_post_uninstall,
            requires_pre_uninstall = requires_pre_uninstall,
            recommends = recommends,
            provides = provides,
            supplements = supplements,
            conflicts = conflicts,
            description = self.description.as_deref().unwrap_or_default(),
            packager = self
                .packager
                .as_ref()
                .map(|s| format!("Packager: {s}\n"))
                .unwrap_or_default(),
            post_install_script = self
                .post_install_script
                .as_ref()
                .map(|s| format!("%post {s}\n"))
                .unwrap_or_default(),
            pre_uninstall_script = self
                .pre_uninstall_script
                .as_ref()
                .map(|s| format!("%preun {s}\n"))
                .unwrap_or_default(),
            post_uninstall_script = self
                .post_uninstall_script
                .as_ref()
                .map(|s| format!("%postun {s}\n"))
                .unwrap_or_default(),
            transfiletriggerpostun_script = match (
                &self.transfiletriggerpostun_script,
                &self.transfiletriggerpostun_paths
            ) {
                (Some(s), paths) => {
                    let path_args = paths.join(" ");
                    match s {
                        Scriptlet::Bare(script) => {
                            format!("%transfiletriggerpostun -- {path_args}\n{script}\n")
                        }
                        Scriptlet::WithInterpreter(interpreter, script) => {
                            format!(
                                "%transfiletriggerpostun -p {interpreter} -- {path_args}\n{script}\n"
                            )
                        }
                    }
                }
                _ => String::new(),
            },
            changelog = self
                .changelog
                .as_ref()
                .map(|c| format!("%changelog\n{c}\n"))
                .unwrap_or_default(),
        );

        if os == "darwin" {
            // T67659468 explains need for this
            spec.push_str("%define _smp_build_ncpus 1\n");
            // Do not compress man pages.
            spec.push_str("%define __brp_compress %{nil}\n");
        }
        if !self.python_bytecompile {
            spec.push_str("%define __brp_python_bytecompile %{nil}\n");
        }
        if self.disable_strip {
            spec.push_str("%define __strip /usr/bin/true\n");
        } else if let Some(strip) = &self.strip {
            spec.push_str("%define __strip ");
            let mut strip = strip.iter();
            let path = strip.next().context("strip command is empty")?;
            spec.push_str("/__antlir2__/working_directory/");
            spec.push_str(path);
            for arg in strip {
                spec.push_str(arg);
                spec.push(' ');
            }
            spec.push('\n');
        }
        if self.disable_build_id_links {
            spec.push_str("%define _build_id_links none\n");
        }
        if self.disable_ldconfig {
            spec.push_str("%define __brp_ldconfig %{nil}\n");
        }
        if let Some(binary_payload) = &self.binary_payload {
            spec.push_str(&format!("%define _binary_payload {binary_payload}\n"));
        }
        // rpmbuild may silently change shebangs from /bin/bash to /usr/bin/bash (see
        // https://asamalik.fedorapeople.org/tmp-docs-preview/packaging-guidelines/#_shebang_lines).
        // This breaks PARs, so we want to disable it.
        spec.push_str("%undefine __brp_mangle_shebangs\n");
        // EL10's redhat-rpm-config runs check-rpaths, which rejects every
        // absolute RPATH/RUNPATH outside the system lib dirs, including the
        // /usr/local/fbcode ones that fbcode binaries carry.
        spec.push_str("%undefine __brp_check_rpaths\n");
        // EL10 also runs brp-remove-la-files, which deletes libtool .la files
        // from the buildroot even though the generated %files still lists
        // them, so rpmbuild fails with "File not found".
        spec.push_str("%undefine __brp_remove_la_files\n");

        if std::fs::read_dir(layer)
            .context("failed to list layer contents")?
            .count()
            != 0
        {
            spec.push_str("%install\n");
            writeln!(spec, "cp -rp \"/__antlir2__/root\"/* %{{buildroot}}/")?;
            spec.push_str("%files\n");
            for entry in walkdir::WalkDir::new(layer) {
                let entry = entry.context("while walking layer")?;
                let relpath = Path::new("/").join(
                    entry
                        .path()
                        .strip_prefix(layer)
                        .expect("must be under layer"),
                );
                if relpath == Path::new("/") {
                    continue;
                }
                let is_dir = entry.file_type().is_dir();
                if is_dir
                    && !self
                        .owned_dir_trees
                        .iter()
                        .any(|tree| relpath.starts_with(tree))
                {
                    continue;
                }
                if !is_dir && !entry.file_type().is_symlink() {
                    let f = std::fs::File::open(entry.path())?;
                    #[cfg(feature = "libcap")]
                    if let Some(caps) = f.get_capabilities()? {
                        let caps = caps.to_text()?;
                        spec.push_str("%caps(");
                        spec.push_str(&caps);
                        spec.push_str(") ");
                    }
                }
                let metadata = std::fs::symlink_metadata(entry.path())
                    .context("while getting file metadata")?;
                let group_name = Group::from_gid(Gid::from_raw(metadata.st_gid()))
                    .context("while getting group name")?
                    .expect("must be a valid group");
                let user_name = User::from_uid(Uid::from_raw(metadata.st_uid()))
                    .context("while getting user name")?
                    .expect("must be a valid user");
                // keep default mode which preserves permission bits
                spec.push_str(
                    format!("%attr(-, {}, {}) ", user_name.name, group_name.name).as_str(),
                );
                if is_dir {
                    spec.push_str("%dir ");
                }

                let mut path_str = relpath
                    .to_str()
                    .expect("our paths are always valid utf8")
                    .to_owned();
                // Paths with spaces need to be quoted so rpmbuild doesn't die
                if path_str.contains(" ") {
                    path_str = format!("\"{path_str}\"");
                }
                spec.push_str(&path_str);
                if relpath.starts_with("/usr/share/man") {
                    // rpmbuild will automatically compress man pages so we must add a glob here
                    // https://docs.fedoraproject.org/en-US/packaging-guidelines/#_manpages
                    spec.push('*');
                }
                spec.push('\n');
            }
        } else {
            spec.push_str("%files\n");
        }
        for extra_file in &self.extra_files {
            spec.push_str(extra_file);
            spec.push('\n');
        }
        for dir in &self.dirs {
            spec.push_str(&format!("%dir \"{dir}\"\n"));
        }

        let output_dir = tempfile::tempdir().context("while creating temp dir for rpm output")?;
        // create the arch-specific output dir explicitly so that it'll be
        // owned by the build user on the host, not root
        std::fs::create_dir(output_dir.path().join(arch)).context("while creating output dir")?;

        // Note we use a standard dir for /tmp rather than tmpfs because we write full
        // build artifacts here, and can thus easily run out of ramdisk
        let tmp = tempfile::tempdir().context("while creating temp dir for rpm build")?;
        let rpm_spec_file = tmp.path().join("rpmspec");
        std::fs::write(rpm_spec_file, spec.as_bytes()).context("while writing rpm spec file")?;

        let mut isol_context = IsolationContext::builder(self.build_appliance.path());
        isol_context
            .ephemeral(false)
            .readonly()
            .hostname("antlir2")
            // random buck-out paths that might be being used (for installing .rpms)
            .inputs((
                PathBuf::from("/__antlir2__/working_directory"),
                std::env::current_dir()?,
            ))
            .working_directory(Path::new("/__antlir2__/working_directory"))
            .inputs((Path::new("/__antlir2__/root"), layer))
            .outputs((Path::new("/__antlir2__/out"), output_dir.path()))
            .outputs((Path::new("/tmp"), tmp.path()))
            .tmpfs(Path::new("/dev"))
            .inputs(Path::new("/dev/null"));
        #[cfg(facebook)]
        isol_context
            .platform(Path::new("/usr/local/fbcode"))
            .platform(Path::new("/mnt/gvfs"));
        let isol_context = isol_context.build();

        run_cmd(
            unshare(isol_context.clone())?
                .command("/bin/rpmbuild")?
                .arg("-bb")
                .arg("--target")
                .arg(format!("{arch}-{os}"))
                .arg("--define")
                .arg(format!("_arch {arch}"))
                .arg("--define")
                .arg("_rpmdir /__antlir2__/out")
                .arg("--define")
                .arg("_topdir /tmp/rpmbuild/top")
                .arg("--define")
                .arg("_tmppath /tmp/rpmbuild/tmp")
                .arg("/tmp/rpmspec")
                .stdout(Stdio::piped()),
        )
        .context("Failed to build rpm")?;

        let outputs: Vec<_> = output_dir
            .path()
            .join(arch)
            .read_dir()
            .context("while reading rpm output dir")?
            .filter_map(Result::ok)
            .collect();

        ensure!(
            outputs.len() == 1,
            "expected exactly one output rpm file, got: {outputs:?}"
        );

        if let Some(privkey) = &self.sign_with_private_key {
            let mut isol_context = IsolationContext::builder(self.build_appliance.path());
            isol_context
                .ephemeral(false)
                .readonly()
                .hostname("antlir2")
                .working_directory(Path::new("/__antlir2__/working_directory"))
                .tmpfs(Path::new("/tmp"))
                .inputs(("/tmp/privkey", privkey.as_path()))
                .outputs((Path::new("/__antlir2__/out"), output_dir.path()))
                .tmpfs(Path::new("/dev"))
                .inputs(Path::new("/dev/null"));
            let isol_context = isol_context.build();
            run_cmd(
                unshare(isol_context)?
                    .command("bash")?
                    .arg("-c")
                    .arg(format!(r#"
                set -ex

                export GNUPGHOME="/tmp/gpghome"
                mkdir "$GNUPGHOME"

                gpg --import /tmp/privkey
                keyid="$(gpg --show-keys --with-colons /tmp/privkey | awk -F':' '$1=="fpr"{{{{print $10}}}}' | head -1)"
                rpmsign --key-id "$keyid" {maybe_digest_algo} --addsign /__antlir2__/out/**/*.rpm
                    "#,
                    maybe_digest_algo = self.sign_digest_algo.as_ref().map(|a| format!("--digest-algo {a}")).unwrap_or_default(),
                ))
                    .stdout(Stdio::piped()),
            )
            .context("failed to sign rpm")?;
        }

        std::fs::copy(outputs[0].path(), out).context("while moving output to correct location")?;

        // fail loudly if there was a permissions error removing the
        // temporary output directory, otherwise a later buck build will
        // fail with permissions errors - spooky action at a distance
        output_dir
            .close()
            .context("while cleaning up output tmpdir")?;

        Ok(())
    }
}
