/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::path::PathBuf;

use antlir2_isolate::IsolationContext;
use antlir2_isolate::unshare;
use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use bytesize::ByteSize;
use serde::Deserialize;
use walkdir::WalkDir;

use crate::BuildAppliance;
use crate::PackageFormat;
use crate::pad_to_align;
use crate::run_cmd;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ext3 {
    build_appliance: BuildAppliance,
    label: Option<String>,
    size_mb: Option<u64>,
    free_mb: u64,
    #[serde(default)]
    align_bytes: Option<u64>,
}

const MAPPED_OUTPUT: &str = "/__antlir2__/out/ext3";
const BLOCK_SIZE: u64 = 4096;
const INODE_SIZE: u64 = 256;

fn free_space(image: &Path) -> Result<u64> {
    let mut superblock = [0; 64];
    File::open(image)?.read_exact_at(&mut superblock, 1024)?;
    ensure!(
        u16::from_le_bytes(superblock[56..58].try_into()?) == 0xef53,
        "invalid ext3 superblock magic"
    );
    let log_block_size = u32::from_le_bytes(superblock[24..28].try_into()?);
    ensure!(log_block_size <= 6, "invalid ext3 block size");
    let free_blocks = u32::from_le_bytes(superblock[12..16].try_into()?);
    Ok(u64::from(free_blocks) * (1024 << log_block_size))
}

impl PackageFormat for Ext3 {
    fn build(&self, out: &Path, layer: &Path) -> Result<()> {
        File::create(out).context("failed to create output file")?;

        let isol_context = IsolationContext::builder(self.build_appliance.path())
            .ephemeral(false)
            .readonly()
            .tmpfs(Path::new("/__antlir2__/out"))
            .outputs((MAPPED_OUTPUT, out))
            .inputs((Path::new("/__antlir2__/root"), layer))
            .inputs((
                PathBuf::from("/__antlir2__/working_directory"),
                std::env::current_dir()?,
            ))
            .working_directory(Path::new("/__antlir2__/working_directory"))
            .build();

        let isol = unshare(isol_context)?;
        let mut cmd = isol.command("mkfs.ext3")?;
        if let Some(label) = &self.label {
            cmd.arg("-L").arg(label);
        }
        cmd.arg("-d").arg("/__antlir2__/root");
        cmd.arg(MAPPED_OUTPUT);
        if let Some(size_mb) = self.size_mb {
            cmd.arg(format!("{}M", size_mb));
            run_cmd(&mut cmd).context("failed to build ext3 archive")?;
        } else {
            let total_file_size = ByteSize::b(
                WalkDir::new(layer)
                    .into_iter()
                    .map(|entry| {
                        entry.context("while walking directory").and_then(|e| {
                            let size = e.metadata().map(|m| m.len()).with_context(|| {
                                format!("while getting size of {}", e.path().display())
                            })?;
                            if size < 60 {
                                // small files can be stored entirely in the inode
                                Ok(INODE_SIZE)
                            } else {
                                // otherwise a file makes up some number of
                                // blocks, plus an inode
                                Ok((size.div_ceil(BLOCK_SIZE) * BLOCK_SIZE) + INODE_SIZE)
                            }
                        })
                    })
                    .collect::<Result<Vec<_>>>()?
                    .into_iter()
                    .sum(),
            );
            // Well this is kinda crazy... Here goes:
            // We can't really determine the minimal size of an ext3 image file
            // given a directory - we can only approximate it.
            // The "user annoyance factor" of a failed build is *extremely*
            // high, so let's dramatically overestimate (25% more than what we
            // think) the space that we might need, create an ext3 filesystem
            // with that much space, then shrink it down.
            let size = ByteSize::b((total_file_size.0 as f64 * 1.25) as u64);
            let size = std::cmp::max(
                size,
                // ext3 filesystems must be at least 2 MiB
                ByteSize::mib(2),
            );
            // Round up
            // It's just one kilobyte Michael, what could it cost? $10?
            let size_kb = (size.0 / 1024) + 1;
            cmd.arg(format!("{size_kb}K"));
            run_cmd(&mut cmd).context("failed to build ext3 archive")?;

            run_cmd(isol.command("resize2fs")?.arg("-M").arg(MAPPED_OUTPUT))
                .context("while minimizing fs size")?;

            // Now, if the user asked for some free space, we need to give it to
            // them.
            if self.free_mb != 0 {
                let f = std::fs::OpenOptions::new()
                    .write(true)
                    .open(out)
                    .context("while opening image file")?;
                let requested_free = self
                    .free_mb
                    .checked_mul(1024 * 1024)
                    .context("requested ext3 free space overflows")?;
                for _ in 0..8 {
                    let free = free_space(out).context("while measuring ext3 free space")?;
                    if free >= requested_free {
                        break;
                    }
                    let size = f.metadata().context("while getting image size")?.len();
                    let new_size = size
                        .checked_add(requested_free - free)
                        .context("ext3 image size overflows")?;
                    f.set_len(new_size).context("while growing image file")?;
                    run_cmd(isol.command("resize2fs")?.arg(MAPPED_OUTPUT))
                        .context("failed to resize ext3 archive")?;
                }
                ensure!(
                    free_space(out)? >= requested_free,
                    "ext3 filesystem did not reach the requested free space"
                );
            }
        };

        // Run e2fsck to clear residual fs state (journal replay, clean
        // unmount flag, etc.) left by mkfs.ext3/resize2fs. Exit code 1
        // means errors were found and corrected, which is the point of
        // running this — accept it as success.
        let mut fsck = isol.command("e2fsck")?;
        fsck.arg("-fy").arg(MAPPED_OUTPUT);
        let output = fsck
            .output()
            .with_context(|| format!("failed to run command: {fsck:?}"))?;
        let code = output.status.code().unwrap_or(-1);
        if code != 0 && code != 1 {
            return Err(anyhow::anyhow!(
                "e2fsck failed ({:?}): {}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            ));
        }

        if let Some(align) = self.align_bytes {
            pad_to_align(out, align).context("while aligning ext3 image")?;
        }

        Ok(())
    }
}
