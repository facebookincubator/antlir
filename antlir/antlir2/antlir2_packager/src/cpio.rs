/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;

use antlir2_isolate::IsolationContext;
use antlir2_isolate::unshare;
use anyhow::Context;
use anyhow::Result;
use serde::Deserialize;

use crate::BuildAppliance;
use crate::PackageFormat;
use crate::run_cmd;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cpio {
    build_appliance: BuildAppliance,
    /// Clamp modification times to this and write reproducible inode and
    /// device numbers
    #[serde(default)]
    source_date_epoch: Option<u64>,
}

impl PackageFormat for Cpio {
    fn build(&self, out: &Path, layer: &Path) -> Result<()> {
        File::create(out).context("failed to create output file")?;

        let isol_context = IsolationContext::builder(self.build_appliance.path())
            .ephemeral(false)
            .readonly()
            .tmpfs(Path::new("/__antlir2__/out"))
            .tmpfs(Path::new("/tmp"))
            .outputs(("/__antlir2__/out/cpio", out))
            .inputs((Path::new("/__antlir2__/root"), layer))
            .inputs((
                PathBuf::from("/__antlir2__/working_directory"),
                std::env::current_dir()?,
            ))
            .working_directory(Path::new("/__antlir2__/working_directory"))
            .build();

        // Include `.` itself: the kernel applies an archived root dir's mode
        // to the live rootfs at unpack time (init_mkdir + init_chmod in
        // init/initramfs.c), so this carries the layer root's actual mode
        // into the booted image instead of leaving the kernel default.
        let (root, reproducible) = match self.source_date_epoch {
            // the layer is read-only, so its modification times are clamped
            // in a copy
            Some(epoch) => (
                format!(
                    "/usr/bin/mkdir /tmp/clamped; \
                    /usr/bin/cp -a /__antlir2__/root/. /tmp/clamped; \
                    /usr/bin/find /tmp/clamped -newermt @{epoch} \
                        -exec /usr/bin/touch -h -d @{epoch} {{}} +; \
                    pushd /tmp/clamped"
                ),
                " --reproducible",
            ),
            None => ("pushd /__antlir2__/root".to_owned(), ""),
        };
        let cpio_script = format!(
            "set -ue -o pipefail; \
            {root}; \
            /usr/bin/find . ! -type s | \
            LANG=C /usr/bin/sort | \
            LANG=C /usr/bin/cpio -o -H newc{reproducible} \
            > /__antlir2__/out/cpio"
        );

        run_cmd(
            unshare(isol_context)?
                .command("/bin/bash")?
                .arg("-c")
                .arg(&cpio_script)
                .stdout(Stdio::piped()),
        )
        .context("Failed to build cpio archive")?;

        Ok(())
    }
}
