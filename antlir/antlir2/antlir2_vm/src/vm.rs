/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::net::Ipv6Addr;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::str::FromStr;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;

use thiserror::Error;
use tracing::debug;
use tracing::error;
use tracing::info;
use tracing::warn;
use uuid::Uuid;

use crate::disk::QCow2DiskError;
use crate::disk::QCow2Disks;
use crate::ibft::IbftError;
use crate::ibft::IbftNic;
use crate::ibft::IbftTable;
use crate::ibft::IbftTarget;
use crate::iscsi::IscsiError;
use crate::iscsi::IscsiTargetDaemon;
use crate::isolation::IsolationError;
use crate::isolation::Platform;
use crate::net::VirtualNICError;
use crate::net::VirtualNICs;
use crate::pci::PCIBridgeError;
use crate::pci::PCIBridges;
use crate::qmp::Qmp;
use crate::qmp::QmpError;
use crate::share::Share;
use crate::share::ShareError;
use crate::share::Shares;
use crate::ssh::GuestSSHCommand;
use crate::ssh::GuestSSHError;
use crate::tpm::TPMDevice;
use crate::tpm::TPMError;
use crate::types::CpuIsa;
use crate::types::ISCSI_LINGERING_CONNECTIONS_LOG;
use crate::types::MachineOpts;
use crate::types::QemuDevice;
use crate::types::ShareOpts;
use crate::types::TypeError;
use crate::types::VMArgs;
use crate::utils::log_command;
use crate::utils::redirect_output_to_file;

#[derive(Debug)]
pub(crate) struct VM<S: Share> {
    /// VM machine specification
    machine: MachineOpts,
    /// VM execution behavior
    args: VMArgs,
    /// List of PCI bridges
    pci_bridges: PCIBridges,
    /// List of writable drives created for the VM. We need to hold the ownership
    /// to prevent the temporary disks from getting cleaned up prematuresly.
    disks: QCow2Disks,
    /// All directories to be shared into the VM
    shares: Shares<S>,
    /// Virtual NICs to create and attach
    nics: VirtualNICs,
    /// Directory to keep all ephemeral states
    state_dir: PathBuf,
    /// Handles to sidecar services
    sidecar_handles: Vec<JoinHandle<Result<ExitStatus>>>,
    /// TPM device
    tpm: Option<TPMDevice>,
    /// iSCSI target daemon. Dropping it kills tgtd, so it must outlive the
    /// QEMU process.
    iscsi_daemon: Option<IscsiTargetDaemon>,
    ibft: Option<IbftTable>,
    /// Uuid for this VM. Randomly generated to aid debugging when multiple VMs are running
    identifier: String,
}

pub(crate) const BOOT_FAILURE_MARKER: &str = "BOOT_FAILURE";

#[derive(Error, Debug)]
pub(crate) enum VMError {
    #[error("Failed to create directory for VM states")]
    StateDirError(std::io::Error),
    #[error(transparent)]
    PCIBridgeError(#[from] PCIBridgeError),
    #[error(transparent)]
    DiskInitError(#[from] QCow2DiskError),
    #[error(transparent)]
    ShareInitError(#[from] ShareError),
    #[error(transparent)]
    NICInitError(#[from] VirtualNICError),
    #[error(transparent)]
    SSHCommandError(#[from] GuestSSHError),
    #[error(transparent)]
    TPMError(#[from] TPMError),
    #[error(transparent)]
    TypeError(#[from] TypeError),
    #[error(transparent)]
    IbftError(#[from] IbftError),
    #[error(transparent)]
    IscsiError(#[from] IscsiError),
    #[error("Failed to spawn qemu process: `{0}`")]
    QemuProcessError(std::io::Error),
    #[error("Failed to open output file: {path}: {err}")]
    FileOutputError { path: PathBuf, err: std::io::Error },
    #[error("Failed to start sidecar process: `{0}'")]
    SidecarError(std::io::Error),
    #[error("Failed to boot VM: {desc}: `{err}`")]
    BootError { desc: String, err: std::io::Error },
    #[error("VM terminated early unexpectedly: {0}")]
    EarlyTerminationError(ExitStatus),
    #[error("SSH Command exited with error: {0}")]
    SSHCommandResultError(ExitStatus),
    #[error("VM error after boot: `{0}`")]
    RunError(String),
    #[error("VM timed out")]
    TimeOutError,
    #[error("Failed to clean up: {desc}: `{err}`")]
    CleanupError { desc: String, err: std::io::Error },
    #[error(transparent)]
    Isolation(#[from] IsolationError),
    #[error(transparent)]
    Qmp(#[from] QmpError),
    #[error("Failed to {action} VM state: {desc}: `{err}`")]
    SnapshotError {
        action: &'static str,
        desc: String,
        err: std::io::Error,
    },
    #[error("VM boot previously failed during prewarm: {0}")]
    PrewarmBootFailure(String),
}

type Result<T> = std::result::Result<T, VMError>;

impl<S: Share> VM<S> {
    /// Create a new VM along with its virtual resources
    pub(crate) fn new(machine: MachineOpts, args: VMArgs) -> Result<Self> {
        let state_dir = Self::create_state_dir()?;
        let pci_bridges = PCIBridges::new(machine.disks.len())?;
        let disks = QCow2Disks::new(&machine.disks, &pci_bridges, &state_dir)?;
        let mut all_output_dirs = args.get_vm_output_dirs();
        for dir in &machine.output_dirs {
            all_output_dirs.insert(PathBuf::from(dir.concat()));
        }
        let all_input_dirs: BTreeSet<PathBuf> = machine
            .input_dirs
            .iter()
            .map(|d| PathBuf::from(d.concat()))
            .collect();
        // Detect if extra_qemu_args provides custom NUMA memory backends.
        // When true, the shares layer skips its default single-node NUMA setup.
        let custom_numa = machine
            .extra_qemu_args
            .iter()
            .flatten()
            .any(|arg| arg.contains("memory-backend-memfd"));
        // A VM that is about to be frozen must not cache virtiofs
        // contents in the guest, or the snapshot would serve them stale
        // in every thaw. Resumed VMs negotiate caching with a fresh
        // virtiofsd, which offers the normal `Always` policy again.
        let cache_policy = if args.freeze_to.is_some() {
            crate::share::VirtiofsCachePolicy::Never
        } else {
            crate::share::VirtiofsCachePolicy::Always
        };
        let shares = Self::create_shares(
            Self::get_all_shares_opts(&all_input_dirs, &all_output_dirs),
            &state_dir,
            machine.mem_mib,
            custom_numa,
            cache_policy,
        )?;
        let mut nics = VirtualNICs::new(machine.num_nics, machine.max_combined_channels)?;
        if nics.len() > 0 {
            if let Err(e) = nics[0].try_dump_file(args.eth0_output_file.clone()) {
                let err = format!("Failed to set eth0 dump file: {:?}", e);
                warn!(err);
                // Leave a hint that we could not set the dump file by writing a textual error in the .pcap file.
                // This will generate a corrupted .pcap file that an operator can look into to debug and understand what went wrong.
                if let Some(filename) = args.eth0_output_file.as_ref() {
                    // If any part of this fail, we don't want to fail the VM creation.
                    let _ =
                        fs::File::create(filename).and_then(|mut f| f.write_all(err.as_bytes()));
                }
            }
        }
        let tpm = match machine.use_tpm {
            true => Some(TPMDevice::new(&state_dir, machine.arch)?),
            false => None,
        };

        let iscsi_disks: Vec<_> = disks
            .iter()
            .filter_map(|d| d.iscsi_backing_file_path().map(|p| (d.id(), p)))
            .collect();
        let iscsi_daemon = if !iscsi_disks.is_empty() {
            let mut daemon = IscsiTargetDaemon::start(&state_dir, args.logs_dir.as_deref())?;
            for (id, backing_file) in &iscsi_disks {
                daemon.add_target(*id, backing_file)?;
            }
            Some(daemon)
        } else {
            None
        };

        let ibft_disk = disks.iter().find(|d| d.iscsi_ibft());
        let ibft = if let (Some(disk), true) = (ibft_disk, nics.len() > 0) {
            let first_id = disk.id();
            let host_ip = nics[0].host_ipv6_addr();
            let guest_ip = Ipv6Addr::from(u128::from(host_ip) + 1);
            let mac_str = nics[0].guest_mac();
            let mac_bytes: Vec<u8> = mac_str
                .split(':')
                .map(|b| u8::from_str_radix(b, 16).expect("valid MAC byte"))
                .collect();
            let mut mac = [0u8; 6];
            mac.copy_from_slice(&mac_bytes);

            Some(IbftTable::generate(
                &state_dir,
                "iqn.2024-01.com.meta.vmtest:initiator",
                &IbftTarget {
                    iqn: crate::iscsi::target_iqn(first_id),
                    portal_ip: host_ip,
                    portal_port: 3260,
                    lun: crate::iscsi::ISCSI_LUN as u64,
                },
                &IbftNic {
                    ip: guest_ip,
                    prefix: 64,
                    gateway: host_ip,
                    mac,
                },
            )?)
        } else {
            None
        };

        let identifier = Uuid::new_v4().to_string();

        Ok(VM {
            machine,
            args,
            pci_bridges,
            disks,
            shares,
            nics,
            state_dir,
            sidecar_handles: vec![],
            tpm,
            iscsi_daemon,
            ibft,
            identifier,
        })
    }

    /// If this run is using a frozen artifact that previously failed to boot,
    /// surface that failure immediately with its captured console output.
    fn check_for_previous_boot_failure(&self, dir: &Path) -> Result<()> {
        let marker = dir.join(BOOT_FAILURE_MARKER);
        if marker.exists() {
            let content = fs::read_to_string(&marker)
                .unwrap_or_else(|e| format!("<failed to read {}: {}>", marker.display(), e));
            return Err(VMError::PrewarmBootFailure(format!(
                "Frozen artifact at {} was produced by a prewarm action that FAILED to boot.\n\
                The buck build was intentionally kept green, but the VM cannot be thawed.\n\n\
                {}\n\n\
                Fix the rootfs/kernel/initrd that causes the boot failure, then rebuild. \
                The full prewarm failure is above (including entire VM console output if captured).",
                dir.display(),
                content
            )));
        }
        Ok(())
    }

    fn console_output_content(&self) -> Option<String> {
        if let Some(path) = self.args.console_output_file() {
            match fs::read_to_string(&path) {
                Ok(s) => Some(s),
                Err(e) => Some(format!(
                    "<failed to read console output file {}: {}>",
                    path.display(),
                    e
                )),
            }
        } else {
            None
        }
    }

    fn enrich_error_with_console(&self, err: VMError) -> VMError {
        if let Some(console) = self.console_output_content() {
            VMError::RunError(format!(
                "{}\n\n\
                ===== VM CONSOLE OUTPUT (full) =====\n\
                {}\n\
                ===== END CONSOLE OUTPUT =====\n\
                Note: console output was captured from {:?}. \
                If the VM timed out waiting for READY, the console likely shows the boot hang.",
                err,
                console,
                self.args.console_output_file()
            ))
        } else {
            err
        }
    }

    fn write_boot_failure_file(&self, dir: &Path, err: &VMError) -> std::io::Result<()> {
        // Ensure dir exists - it is the buck output dir for frozen artifact
        fs::create_dir_all(dir)?;
        let console = self.console_output_content().unwrap_or_else(|| {
            "<no console output captured - logs_dir was not set or file missing>".to_string()
        });
        let elapsed = self
            .args
            .timeout_secs
            .map(|t| format!("{}s (configured timeout)", t))
            .unwrap_or_else(|| "none configured".to_string());
        let content = format!(
            "VM prewarm FAILED\n\
            Error type: {}\n\
            Error details: {}\n\
            Configured timeout: {}\n\
            Freeze_to dir: {}\n\
            Logs dir: {:?}\n\
            Console file: {:?}\n\n\
            ===== FULL ERROR =====\n\
            {}\n\
            ===== END ERROR =====\n\n\
            ===== VM CONSOLE OUTPUT (full) =====\n\
            {}\n\
            ===== END CONSOLE OUTPUT =====\n\n\
            This file was written so that `buck build` of vm tests stays green even when prewarm boot fails.\n\
            The downstream test (with prewarm=True) will read this file during thaw and fail with this reasoning,\n\
            making the failure visible as a test failure rather than an expensive build failure.\n\
            To debug, inspect the console output above. Common causes: kernel panic, systemd units failing to start,\n\
            dracut/initrd issues, or timeout waiting for READY signal.\n",
            std::any::type_name_of_val(err),
            err,
            elapsed,
            dir.display(),
            self.args.logs_dir,
            self.args.console_output_file(),
            err,
            console
        );
        let marker_path = dir.join(BOOT_FAILURE_MARKER);
        fs::write(&marker_path, content)?;
        // Also copy console output as separate file for easier access
        let _ = fs::write(dir.join("console.txt"), console);
        info!(
            "Wrote boot failure marker to {} (preserving buck build as green)",
            marker_path.display()
        );
        Ok(())
    }

    /// Run the VM and wait for it to finish
    pub(crate) fn run(&mut self) -> Result<()> {
        let start_ts = Instant::now();
        self.sidecar_handles = self.spawn_sidecar_services()?;

        // If we are about to thaw from a previously failed prewarm, fail fast
        // with that failure's reasoning instead of trying to restore missing disks.
        if let Some(dir) = &self.args.thaw_from {
            self.check_for_previous_boot_failure(dir)?;
        }

        if self.args.first_boot_command.is_some() {
            info!("Booting VM for first boot command. It could take seconds to minutes...");
            match self.spawn_vm() {
                Ok(proc) => {
                    let ssh_first_boot_cmd = match self.ssh_first_boot_command() {
                        Ok(c) => c,
                        Err(e) => {
                            if let Some(freeze_to) = &self.args.freeze_to {
                                let _ = self.write_boot_failure_file(freeze_to, &e);
                                return Ok(());
                            } else {
                                return Err(self.enrich_error_with_console(e));
                            }
                        }
                    };
                    if let Err(e) = self.wait_for_vm(proc, ssh_first_boot_cmd, true, start_ts) {
                        if let Some(freeze_to) = &self.args.freeze_to {
                            let _ = self.write_boot_failure_file(freeze_to, &e);
                            return Ok(());
                        } else {
                            return Err(self.enrich_error_with_console(e));
                        }
                    }
                    thread::sleep(Duration::from_secs(1));
                }
                Err(e) => {
                    if let Some(freeze_to) = &self.args.freeze_to {
                        let _ = self.write_boot_failure_file(freeze_to, &e);
                        return Ok(());
                    } else {
                        return Err(self.enrich_error_with_console(e));
                    }
                }
            }
        }
        if let Some(dir) = self.args.thaw_from.clone() {
            // The check above already looked for BOOT_FAILURE, but restore_disks
            // also checks for it to give a good error if someone calls it directly.
            if let Err(e) = self.restore_disks(&dir) {
                // restore_disks will already have produced a PrewarmBootFailure if
                // it saw the marker; otherwise enrich with console
                if matches!(e, VMError::PrewarmBootFailure(_)) {
                    return Err(e);
                } else if let Some(freeze_to) = self.args.freeze_to.as_ref() {
                    // This is a thaw during a freeze? unlikely, but handle
                    let _ = self.write_boot_failure_file(freeze_to, &e);
                    return Ok(());
                } else {
                    return Err(self.enrich_error_with_console(e));
                }
            }
            info!("Restoring VM from frozen state instead of booting...");
        } else {
            info!("Booting VM. It could take seconds to minutes...");
        }
        let proc = match self.spawn_vm() {
            Ok(p) => p,
            Err(e) => {
                if let Some(freeze_to) = &self.args.freeze_to {
                    let _ = self.write_boot_failure_file(freeze_to, &e);
                    return Ok(());
                } else {
                    return Err(self.enrich_error_with_console(e));
                }
            }
        };
        let ssh_cmd = match self.ssh_command() {
            Ok(c) => c,
            Err(e) => {
                if let Some(freeze_to) = &self.args.freeze_to {
                    let _ = self.write_boot_failure_file(freeze_to, &e);
                    return Ok(());
                } else {
                    return Err(self.enrich_error_with_console(e));
                }
            }
        };
        match self.wait_for_vm(proc, ssh_cmd, false, start_ts) {
            Ok(()) => Ok(()),
            Err(e) => {
                if let Some(freeze_to) = &self.args.freeze_to {
                    let _ = self.write_boot_failure_file(freeze_to, &e);
                    // Return Ok so buck build stays green; the marker file explains failure
                    Ok(())
                } else {
                    Err(self.enrich_error_with_console(e))
                }
            }
        }
    }

    /// Create a directory to store VM state. We rely on container for clean
    /// up to simplify resource tracking.
    fn create_state_dir() -> Result<PathBuf> {
        const STATE_DIR: &str = "/run/vm_state";
        fs::create_dir(STATE_DIR).map_err(VMError::StateDirError)?;
        Ok(PathBuf::from(STATE_DIR))
    }

    /// All platform paths needs to be mounted inside the VM as read-only shares.
    /// Collect them into ShareOpts along with others. Inputs are `BTreeSet` so
    /// iteration order is deterministic (sorted) — a share's position decides
    /// which `virtiofsd` instance serves it and which PCI slot it lands in, and
    /// `HashSet` ordering varies between processes because of the random hash
    /// seed.
    fn get_all_shares_opts(
        inputs: &BTreeSet<PathBuf>,
        outputs: &BTreeSet<PathBuf>,
    ) -> Vec<ShareOpts> {
        Platform::get()
            .iter()
            .cloned()
            .map(|path| ShareOpts {
                path,
                read_only: true,
                mount_tag: None,
            })
            .chain(inputs.iter().cloned().map(|path| ShareOpts {
                path,
                read_only: true,
                mount_tag: None,
            }))
            .chain(outputs.iter().cloned().map(|path| ShareOpts {
                path,
                read_only: false,
                mount_tag: None,
            }))
            .collect()
    }

    /// Create all shares, start virtiofsd daemon and generate necessary unit files
    fn create_shares(
        shares: Vec<ShareOpts>,
        state_dir: &Path,
        mem_mb: usize,
        custom_numa: bool,
        cache_policy: crate::share::VirtiofsCachePolicy,
    ) -> Result<Shares<S>> {
        let virtiofs_shares: Result<Vec<_>> = shares
            .into_iter()
            .enumerate()
            .map(|(i, opts)| -> Result<S> {
                let share =
                    S::new_with_cache_policy(opts, i, state_dir.to_path_buf(), cache_policy);
                Ok(share)
            })
            .collect();
        let shares = Shares::new(
            virtiofs_shares?,
            mem_mb,
            state_dir.to_path_buf(),
            custom_numa,
            cache_policy,
        )?;
        shares.generate_unit_files()?;
        Ok(shares)
    }

    /// If timeout is specified, returns time until timeout, or TimeOutError
    /// if already timed out.
    fn time_left(&self, start_ts: Instant) -> Result<Duration> {
        match self.args.timeout_secs {
            Some(timeout) => {
                let elapsed = Instant::now()
                    .checked_duration_since(start_ts)
                    .unwrap_or(Duration::MAX);
                let left = Duration::from_secs(timeout.into()).saturating_sub(elapsed);
                if !left.is_zero() {
                    Ok(left)
                } else {
                    Err(VMError::TimeOutError)
                }
            }
            None => Ok(Duration::MAX),
        }
    }

    fn notify_file(&self) -> PathBuf {
        self.state_dir
            .join(format!("vmtest_notify-{}.sock", self.identifier))
    }

    fn qmp_file(&self) -> PathBuf {
        self.state_dir
            .join(format!("vmtest_qmp-{}.sock", self.identifier))
    }

    /// Snapshot a booted VM into `dir` so it can be thawed later.
    ///
    /// `stop` comes first so the guest is quiesced and the memory image and the
    /// disk overlays describe the same instant. `mapped-ram` lays guest RAM
    /// down at fixed offsets, which keeps the artifact sparse.
    fn freeze(&self, dir: &Path, start_ts: Instant, connected_qmp: Option<Qmp>) -> Result<()> {
        info!("Freezing VM into {}", dir.display());
        fs::create_dir_all(dir).map_err(|err| VMError::SnapshotError {
            action: "freeze",
            desc: format!("failed to create {}", dir.display()),
            err,
        })?;

        let mut qmp = match connected_qmp {
            Some(qmp) => qmp,
            None => Qmp::connect(&self.qmp_file(), Duration::from_secs(60))?,
        };
        qmp.stop()?;
        qmp.enable_mapped_ram()?;
        qmp.migrate_to_file(&Self::state_mem(dir))?;
        qmp.await_migration(self.time_left(start_ts).unwrap_or(Duration::from_secs(300)))?;

        // Disk overlays live in the ephemeral state dir and would die with the
        // container, so they have to be captured alongside the memory image.
        self.copy_disks(&self.state_dir, &Self::disks_dir(dir), "freeze")?;

        qmp.quit()?;
        info!(
            "VM frozen after {} seconds",
            start_ts.elapsed().as_secs_f32()
        );
        Ok(())
    }

    /// Load a frozen memory image into a VM started with `-incoming defer` and
    /// resume it.
    fn thaw(&self, dir: &Path, start_ts: Instant) -> Result<()> {
        info!("Thawing VM from {}", dir.display());
        let mut qmp = Qmp::connect(&self.qmp_file(), Duration::from_secs(60))?;
        // Order matters: the capability has to be negotiated before the stream
        // is read, which is why the VM is started with `-incoming defer`
        // instead of `-incoming file:`.
        qmp.enable_mapped_ram()?;
        qmp.migrate_incoming_file(&Self::state_mem(dir))?;
        qmp.await_migration(self.time_left(start_ts).unwrap_or(Duration::from_secs(300)))?;
        qmp.cont()?;
        info!(
            "VM thawed and running after {} seconds",
            start_ts.elapsed().as_secs_f32()
        );
        Ok(())
    }

    /// Restore the frozen disk overlays over the freshly created ones.
    ///
    /// The fresh overlays already point at the right base image for this build,
    /// so their backing pointer is read first and stamped back onto the frozen
    /// copies: the base image lives at a buck-out path that is not guaranteed
    /// to be the same one it had at freeze time.
    fn restore_disks(&self, dir: &Path) -> Result<()> {
        // If this frozen dir is actually a boot failure marker from a previous
        // prewarm that we kept green for buck, surface it now.
        self.check_for_previous_boot_failure(dir)?;

        let frozen = Self::disks_dir(dir);
        for overlay in Self::qcow2_files(&self.state_dir, "thaw")? {
            let name = overlay.file_name().expect("qcow2 files are named");
            let src = frozen.join(name);
            if !src.exists() {
                return Err(VMError::SnapshotError {
                    action: "thaw",
                    desc: format!(
                        "frozen state has no overlay for disk {}",
                        name.to_string_lossy()
                    ),
                    err: std::io::Error::from(std::io::ErrorKind::NotFound),
                });
            }
            let backing = Self::backing_file(&overlay)?;
            fs::copy(&src, &overlay).map_err(|err| VMError::SnapshotError {
                action: "thaw",
                desc: format!("failed to copy {} to {}", src.display(), overlay.display()),
                err,
            })?;
            if let Some(backing) = backing {
                Self::rebase_overlay(&overlay, &backing)?;
            }
        }
        Ok(())
    }

    fn state_mem(dir: &Path) -> PathBuf {
        dir.join("state.mem")
    }

    fn disks_dir(dir: &Path) -> PathBuf {
        dir.join("disks")
    }

    fn qcow2_files(dir: &Path, action: &'static str) -> Result<Vec<PathBuf>> {
        let entries = fs::read_dir(dir).map_err(|err| VMError::SnapshotError {
            action,
            desc: format!("failed to list {}", dir.display()),
            err,
        })?;
        let mut files: Vec<_> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "qcow2"))
            .collect();
        files.sort();
        Ok(files)
    }

    fn copy_disks(&self, from: &Path, to: &Path, action: &'static str) -> Result<()> {
        fs::create_dir_all(to).map_err(|err| VMError::SnapshotError {
            action,
            desc: format!("failed to create {}", to.display()),
            err,
        })?;
        for src in Self::qcow2_files(from, action)? {
            let dst = to.join(src.file_name().expect("qcow2 files are named"));
            fs::copy(&src, &dst).map_err(|err| VMError::SnapshotError {
                action,
                desc: format!("failed to copy {} to {}", src.display(), dst.display()),
                err,
            })?;
        }
        Ok(())
    }

    fn backing_file(overlay: &Path) -> Result<Option<PathBuf>> {
        let out = Command::new("qemu-img")
            .args(["info", "--output=json"])
            .arg(overlay)
            .output()
            .map_err(|err| VMError::SnapshotError {
                action: "thaw",
                desc: format!("qemu-img info failed for {}", overlay.display()),
                err,
            })?;
        let info: serde_json::Value =
            serde_json::from_slice(&out.stdout).map_err(|e| VMError::RunError(e.to_string()))?;
        Ok(info
            .get("full-backing-filename")
            .or_else(|| info.get("backing-filename"))
            .and_then(|v| v.as_str())
            .map(PathBuf::from))
    }

    /// `-u` is metadata-only: it rewrites the backing pointer without touching
    /// any data, so this stays O(1) no matter how big the base image is.
    fn rebase_overlay(overlay: &Path, backing: &Path) -> Result<()> {
        let mut cmd = Command::new("qemu-img");
        cmd.arg("rebase")
            .arg("-u")
            .arg("-b")
            .arg(backing)
            .arg("-F")
            .arg("raw")
            .arg(overlay);
        let status = log_command(&mut cmd)
            .status()
            .map_err(|err| VMError::SnapshotError {
                action: "thaw",
                desc: format!("qemu-img rebase failed for {}", overlay.display()),
                err,
            })?;
        if !status.success() {
            return Err(VMError::RunError(format!(
                "qemu-img rebase of {} onto {} failed: {status}",
                overlay.display(),
                backing.display()
            )));
        }
        Ok(())
    }

    fn ssh_command(&self) -> Result<Command> {
        let mut ssh_cmd = GuestSSHCommand::new()?.ssh_cmd();
        if self.args.mode.command.is_none() {
            // Force pseudo-terminal allocation for interactive use case. Or
            // ssh hang instead because we add a bash command below.
            ssh_cmd.arg("-t");
        }
        let mut cd_cmd = OsString::from("cd ");
        cd_cmd.push(Platform::repo_root()?);
        cd_cmd.push(";");
        ssh_cmd.arg(cd_cmd);
        ssh_cmd.arg("env");
        ssh_cmd.arg("--");
        self.args.command_envs.iter().for_each(|kv| {
            ssh_cmd.arg(kv.to_os_string_for_env());
        });
        if let Some(command) = &self.args.mode.command {
            ssh_cmd.args(command);
        } else {
            ssh_cmd.args(["/bin/bash", "-l"]);
        }
        Ok(ssh_cmd)
    }

    fn ssh_first_boot_command(&self) -> Result<Command> {
        let mut ssh_cmd = GuestSSHCommand::new()?.ssh_cmd();
        ssh_cmd.arg("env");
        self.args.command_envs.iter().for_each(|kv| {
            ssh_cmd.arg(kv.to_os_string_for_env());
        });

        if let Some(command) = &self.args.first_boot_command {
            // Try to canonicalize the firstboot command to an absolute path
            // which will be valid in the vm
            ssh_cmd.arg(std::fs::canonicalize(command).unwrap_or_else(|_| command.into()));
        }

        info!("First boot command: {:?}", ssh_cmd);
        Ok(ssh_cmd)
    }

    fn ssh_poweroff_command(&self) -> Result<Command> {
        let mut ssh_cmd = GuestSSHCommand::new()?.ssh_cmd();
        ssh_cmd.arg("nohup shutdown 1 &> /dev/null &disown");
        Ok(ssh_cmd)
    }

    /// Drop guest caches just before freezing, once, so every thaw re-reads
    /// virtiofs shares from the host.
    ///
    /// A frozen snapshot captures the guest page cache too, so a file that
    /// was read from a virtiofs share before freezing (a test binary a
    /// prewarm unit ran, a script it consumed) would otherwise serve its
    /// pre-freeze contents in every thaw, no matter how often the host
    /// edits it. That defeats iterating on a thawed VM: edit on the host,
    /// thaw, and the guest must execute what is on the host now. Doing it
    /// here costs one SSH round-trip per snapshot; doing it on thaw would
    /// repeat that cost (and the re-reads) for every test that restores it.
    fn ssh_drop_caches_command(&self) -> Result<Command> {
        let mut ssh_cmd = GuestSSHCommand::new()?.ssh_cmd();
        ssh_cmd.arg("sync; echo 3 > /proc/sys/vm/drop_caches");
        Ok(ssh_cmd)
    }

    /// The sidecar services will continue to run indefinitely until the outer
    /// container is torn down. Thus we just spawn them and forget.
    fn spawn_sidecar_services(&self) -> Result<Vec<JoinHandle<Result<ExitStatus>>>> {
        // Fall back to the state dir when there is nowhere to upload logs from,
        // so a sidecar's output never leaks into our own stdout.
        let log_dir = self.args.logs_dir.as_deref().unwrap_or(&self.state_dir);

        self.machine
            .sidecar_services
            .iter()
            // Buck passes all args as one string, so what we have is a list of
            // an inner list containing a single space-separated string as one
            // command to execute. This space splitting is not foolproof, but we
            // control sidecars so we can make it work.
            .flatten()
            .zip(self.machine.sidecar_logs())
            .map(|(cmd_str, (_binary, log_name))| {
                let mut args = cmd_str.split(' ');
                let mut command = Command::new(args.next().unwrap_or(cmd_str));
                command.args(args);
                let path = log_dir.join(log_name);
                redirect_output_to_file(&mut command, &path)
                    .map_err(|err| VMError::FileOutputError { path, err })?;
                Ok(thread::spawn(move || -> Result<ExitStatus> {
                    log_command(&mut command)
                        .status()
                        .map_err(VMError::SidecarError)
                }))
            })
            .collect()
    }

    /// We assume the sidecar services are simple and fast, so we don't wait for
    /// their startup or have complicated scheme to assess their health. Just do
    /// a minimal check to ensure none have crashed immediately.
    fn check_sidecar_services(&mut self) -> Result<()> {
        if !self.sidecar_handles.iter().any(|x| x.is_finished()) {
            return Ok(());
        }

        // Print out the terimnated sidecar service(s) for debugging
        let results: Result<Vec<_>> = self
            .sidecar_handles
            .drain(..)
            .enumerate()
            .map(|(i, x)| -> Result<()> {
                if x.is_finished() {
                    let msg = format!("Sidecar service at index {} finished unexpectedly", i);
                    error!("{}", &msg);
                    let status = x.join().map_err(|e| {
                        VMError::SidecarError(std::io::Error::other(format!(
                            "Failed to join thread for sidecar service at index {}: {:?}",
                            i, e
                        )))
                    })?;
                    error!("Exit status {:#?}", status);
                    return Err(VMError::SidecarError(std::io::Error::other(msg)));
                }
                Ok(())
            })
            .collect();
        results?;
        Ok(())
    }

    /// Figure out what we want to do with stdin/out/err for the VM process
    /// based on mode of operation.
    fn redirect_input_output(&self, mut command: Command) -> Result<Command> {
        // Leave stdin/out/err as is for console mode. The vm process we spawn
        // will be the same process we interact with in console mode.
        if !self.args.mode.console {
            // Disable stdin as input will come from elsewhere.
            command.stdin(Stdio::null());
            if let Some(path) = self.args.console_output_file() {
                redirect_output_to_file(&mut command, &path)
                    .map_err(|err| VMError::FileOutputError { path, err })?;
            } else {
                // Disable stdout/err if we neither need it on screen or in file.
                command.stdout(Stdio::null());
                command.stderr(Stdio::null());
            }
        }
        Ok(command)
    }

    /// Extra QEMU arguments from the machine spec. These are raw arguments
    /// that allow advanced device configurations not natively supported by
    /// the VM framework (e.g., custom PCI devices, chardevs, netdevs).
    /// Buck2's attrs.arg() serializes each arg as a single-element list,
    /// so we flatten the nested Vec<Vec<String>> into individual args.
    fn extra_qemu_args(&self) -> Vec<OsString> {
        self.machine
            .extra_qemu_args
            .iter()
            .flatten()
            .map(OsString::from)
            .collect()
    }

    /// Spawn qemu-system process. It won't immediately start running until we connect
    /// to the notify socket.
    fn spawn_vm(&self) -> Result<Child> {
        // Start virtiofsd daemons now that we are about to launch QEMU
        self.shares.start_shares()?;

        let mut args = self.common_qemu_args()?;
        args.extend(self.non_disk_boot_qemu_args());
        args.extend(self.pci_bridges.qemu_args());
        args.extend(self.disks.qemu_args());
        args.extend(self.shares.qemu_args());
        args.extend(self.nics.qemu_args());
        if let Some(tpm) = &self.tpm {
            args.extend(tpm.qemu_args());
        }
        if let Some(ibft) = &self.ibft {
            args.extend(ibft.qemu_args());
        }
        args.extend(self.extra_qemu_args());
        if self.args.thaw_from.is_some() {
            // `-incoming file:` would begin loading immediately, before the
            // mapped-ram capability can be negotiated, and the load then fails
            // with "Capability mapped-ram is off, but received capability is
            // on". Defer so the handshake happens over QMP first.
            args.push("-incoming".into());
            args.push("defer".into());
        }

        let mut command = Command::new(&self.machine.qemu_binary);
        command = self.redirect_input_output(command)?;
        let command = command.args(&args);

        log_command(command)
            .spawn()
            .map_err(VMError::QemuProcessError)
    }

    /// Closing the notify socket will result in VM's termination. If VM
    /// terminates on its own, the socket will be closed. So we poll the notify
    /// socket until timeout. If we are waiting for a thread, complete early if
    /// the thread exits.
    fn wait_for_timeout<T>(
        &self,
        mut socket: &UnixStream,
        start_ts: Instant,
        thread_handle: Option<JoinHandle<T>>,
    ) -> Result<Option<T>> {
        // Poll until either socket close or timeout. The buffer size is arbitrary,
        // because we don't expect any data.
        let mut buf = [0; 8];
        socket
            .set_nonblocking(true)
            .map_err(|err| VMError::BootError {
                desc: "Failed to set non-blocking socket option".into(),
                err,
            })?;
        let mut result = None;
        while !self.time_left(start_ts)?.is_zero() {
            if let Some(ref handle) = thread_handle {
                if handle.is_finished() {
                    result = Some(
                        thread_handle
                            .expect("Handle must exist here")
                            .join()
                            .map_err(|e| {
                                VMError::RunError(format!("SSH command thread panic'ed: {:?}", e))
                            })?,
                    );
                    break;
                }
            }
            match socket.read(&mut buf) {
                Ok(0) => {
                    debug!("Notify socket closed. VM exited");
                    break;
                }
                Ok(_read) => debug!("Received unexpected data from VM notify socket: {buf:?}"),
                Err(_) => thread::sleep(Duration::from_secs(1)),
            }
        }
        // Finishing the command is a success for this function. Let caller
        // decide how to interpret the results.
        Ok(result)
    }

    /// Execute ssh command and wait for timeout specified for the VM.
    fn run_cmd_and_wait(
        &self,
        mut cmd: Command,
        socket: &UnixStream,
        start_ts: Instant,
    ) -> Result<ExitStatus> {
        // Spawn command in a separate thread so that we can enforce timeout.
        let handle = thread::spawn(move || {
            log_command(&mut cmd).status().map_err(|err| {
                VMError::RunError(format!("Failed to run command `{:?}`: {}", cmd, err))
            })
        });
        let status = self.wait_for_timeout(socket, start_ts, Some(handle))?;
        match status {
            Some(s) => Ok(s?),
            None => Err(VMError::RunError(
                "Command didn't return before VM is terminated".into(),
            )),
        }
    }

    /// We control VM process through sockets. If VM process exited for any reason
    /// before socket connection is established, it's an error. Detect such early
    /// failure by polling process status.
    fn try_wait_vm_proc(&self, child: &mut Child) -> Result<()> {
        match child.try_wait() {
            Ok(Some(status)) => Err(VMError::EarlyTerminationError(status)),
            Ok(None) => Ok(()),
            Err(err) => Err(VMError::BootError {
                desc: "Error attempting to wait for VM process".into(),
                err,
            }),
        }
    }

    /// We no longer expect / need the VM to be running. Let's clean up the process
    /// within the allowed timeout window.
    fn cleanup_vm(
        &mut self,
        mut vm_proc: Child,
        socket: &UnixStream,
        cleanup_needed: bool,
        start_ts: Instant,
    ) -> Result<()> {
        if !cleanup_needed {
            // Do not clean up the VM resources if we are exiting in any case.
            // Rely on the container / process exit instead. This reduces the
            // risk of reporting errors after successful workload runs.
            return Ok(());
        }
        // If the VM is still running, shut it down
        if vm_proc
            .try_wait()
            .map_err(|err| VMError::CleanupError {
                desc: "Error attempting to wait on the VM process".into(),
                err,
            })?
            .is_none()
        {
            let poweroff = self.ssh_poweroff_command()?;
            self.run_cmd_and_wait(poweroff, socket, start_ts)?;

            while !self.time_left(start_ts)?.is_zero() {
                match vm_proc.try_wait() {
                    Ok(Some(_)) => {
                        break;
                    }
                    Ok(None) => {
                        thread::sleep(Duration::from_millis(100));
                    }
                    Err(err) => {
                        return Err(VMError::CleanupError {
                            desc: "Error attempting to wait on the VM process".into(),
                            err,
                        });
                    }
                }
            }
        }

        // We are done with the socket. Close it.
        socket
            .shutdown(Shutdown::Both)
            .map_err(|err| VMError::CleanupError {
                desc: "Failed to shutdown socket".into(),
                err,
            })?;

        // Remove the notify file if it exists
        match self.notify_file().try_exists() {
            Ok(false) => {} // do nothing,
            Ok(true) => {
                // delete the file
                match std::fs::remove_file(self.notify_file()) {
                    Ok(_) => {}
                    Err(err) => {
                        return Err(VMError::CleanupError {
                            desc: format!(
                                "Unable to remove notify file {}",
                                self.notify_file().to_str().expect("Invalid file name")
                            ),
                            err,
                        });
                    }
                }
            }
            Err(err) => {
                return Err(VMError::CleanupError {
                    desc: format!(
                        "Unable to access notify file {}",
                        self.notify_file().to_str().expect("Invalid file name")
                    ),
                    err,
                });
            }
        }
        Ok(())
    }

    /// Connect to the notify socket, wait for boot ready message and wait for the VM
    /// to terminate. If time out is specified, this function will return error
    /// upon timing out.
    fn wait_for_vm(
        &mut self,
        mut vm_proc: Child,
        ssh_cmd: Command,
        cleanup_needed: bool,
        start_ts: Instant,
    ) -> Result<()> {
        // Wait for notify file to be created by qemu
        debug!("Waiting for notify file to be created");
        while !self.time_left(start_ts)?.is_zero() {
            match self.notify_file().try_exists() {
                Ok(true) => break,
                Ok(false) => {
                    self.try_wait_vm_proc(&mut vm_proc)?;
                    thread::sleep(Duration::from_millis(100));
                }
                Err(err) => {
                    return Err(VMError::BootError {
                        desc: "Unable to access notify file".into(),
                        err,
                    });
                }
            }
        }

        // Connect to the notify socket. This starts the boot process.
        self.check_sidecar_services()?;
        if !self.args.mode.console {
            if let Some(path) = self.args.console_output_file() {
                info!("Note: console output is redirected to {}", path.display());
            }
        }
        let socket = UnixStream::connect(self.notify_file()).map_err(|err| VMError::BootError {
            desc: "Failed to connect to notify socket".into(),
            err,
        })?;

        // Spawn container shell immediately if requested. VM is probably not
        // booting or one wouldn't be debugging this. There is also nothing to
        // do once the container shell closes.
        if self.args.mode.container {
            let mut cmd = Command::new("/bin/bash");
            cmd.arg("-l");
            self.run_cmd_and_wait(cmd, &socket, start_ts)?;
            self.cleanup_vm(vm_proc, &socket, cleanup_needed, start_ts)?;
            return Ok(());
        }

        let socket = if let Some(dir) = self.args.thaw_from.clone() {
            // A thawed guest already signalled READY before it was frozen and
            // will not do so again, so there is no boot event to wait for.
            self.thaw(&dir, start_ts)?;
            socket
        } else {
            // Wait for boot notify message. We expect "READY" message once VM boots
            debug!("Waiting for boot notify message");
            if self.args.timeout_secs.is_some() {
                socket
                    .set_read_timeout(Some(self.time_left(start_ts)?))
                    .map_err(|err| VMError::BootError {
                        desc: "Failed to set notify socket read timeout".into(),
                        err,
                    })?;
            }
            let mut response = String::new();
            let mut f = BufReader::new(socket);
            let desc = "Failed to read boot event from the notify socket. This
        indicates the VM failed to boot to default target. Please check the
        console log for further analysis"
                .into();
            f.read_line(&mut response)
                .map_err(|err| VMError::BootError { desc, err })?;
            info!(
                "Received boot event {} after {} seconds",
                response.trim(),
                start_ts.elapsed().as_secs_f32()
            );
            let socket = f.into_inner();
            // Clear the deadline the boot wait installed; later reads on this
            // socket are liveness polls, not boot waits.
            socket
                .set_read_timeout(None)
                .map_err(|err| VMError::BootError {
                    desc: "Failed to clear notify socket read timeout".into(),
                    err,
                })?;
            socket
        };

        // VM booted
        self.check_sidecar_services()?;

        // Freezing is terminal for this process: snapshot the running guest and
        // tear it down rather than running any command inside it.
        if let Some(dir) = self.args.freeze_to.clone() {
            // Connect QMP before dropping caches so `stop` is the very next
            // action after the drop: anything the guest manages to re-read
            // from a virtiofs share in that one round-trip window is all
            // that can sneak back into the snapshot's cache.
            let qmp = Qmp::connect(&self.qmp_file(), Duration::from_secs(60))?;
            let status =
                self.run_cmd_and_wait(self.ssh_drop_caches_command()?, &socket, start_ts)?;
            if !status.success() {
                return Err(VMError::SSHCommandResultError(status));
            }
            self.freeze(&dir, start_ts, Some(qmp))?;
            self.cleanup_vm(vm_proc, &socket, cleanup_needed, start_ts)?;
            return Ok(());
        }

        let mut exit_status = None;
        if self.args.mode.console {
            // Just wait for the human that's trying to debug with console
            self.wait_for_timeout::<()>(&socket, start_ts, None)?;
        } else if !self.args.mode.container {
            exit_status = Some(self.run_cmd_and_wait(ssh_cmd, &socket, start_ts)?);
        }
        info!("VM executed for {} seconds", start_ts.elapsed().as_secs());

        // We care about exit code only if we are running a command
        if let Some(status) = exit_status {
            if self.args.mode.command.is_some() && !status.success() {
                return Err(VMError::SSHCommandResultError(status));
            }
        }

        // If the test expects the VM to exit on its own (e.g., after guest
        // poweroff), wait for the QEMU process to terminate. This verifies
        // that guest-initiated ACPI shutdown actually works.
        if let Some(expect_vm_exit) = self.args.expect_vm_exit {
            let vm_exit_timeout = Duration::from_secs(expect_vm_exit as u64);
            let wait_start = Instant::now();
            info!(
                "Waiting up to {}s for VM process to exit (expect_vm_exit)",
                vm_exit_timeout.as_secs()
            );
            loop {
                match vm_proc.try_wait() {
                    Ok(Some(status)) => {
                        info!(
                            "VM process exited with {} after {}s (guest-initiated shutdown)",
                            status,
                            wait_start.elapsed().as_secs()
                        );
                        // Fall through to cleanup_vm so socket files and other
                        // debris are still removed. It won't kill the VM since
                        // the process has already exited.
                        break;
                    }
                    Ok(None) if wait_start.elapsed() < vm_exit_timeout => {
                        thread::sleep(Duration::from_millis(200));
                    }
                    Ok(None) => {
                        return Err(VMError::RunError(format!(
                            "VM did not exit within {}s after guest command completed — \
                                guest-initiated shutdown (ACPI S5) may be broken",
                            vm_exit_timeout.as_secs()
                        )));
                    }
                    Err(err) => {
                        return Err(VMError::CleanupError {
                            desc: "Error waiting for VM process to exit".into(),
                            err,
                        });
                    }
                }
            }
        }

        // Dump connection state before tgtd is torn down, so a postmortem test
        // can verify the guest logged out cleanly on shutdown.
        if self.iscsi_daemon.is_some() {
            if let Some(dir) = &self.args.logs_dir {
                let conns = IscsiTargetDaemon::list_connections()?;
                let path = dir.join(ISCSI_LINGERING_CONNECTIONS_LOG);
                fs::write(&path, &conns).map_err(|err| VMError::FileOutputError { path, err })?;
                info!("iSCSI connections after VM exit: {}", conns);
            }
        }

        self.cleanup_vm(vm_proc, &socket, cleanup_needed, start_ts)?;
        Ok(())
    }

    // Query current arch that's executing this binary.
    fn current_arch(&self) -> CpuIsa {
        CpuIsa::from_str(std::env::consts::ARCH).expect("unknown cpu architecture")
    }

    // Some args depending on whether the execution platform is same as the
    // platform being emulated.
    fn arch_emulation_args(&self, current_arch: CpuIsa) -> Vec<OsString> {
        if current_arch == self.machine.arch {
            return ["-cpu", "host", "-enable-kvm"]
                .into_iter()
                .map(|x| x.into())
                .collect();
        }

        // Without KVM, qemu emulates the guest CPU via TCG with "-cpu max". On
        // aarch64, qemu's "max" enables FEAT_LPA2 (52-bit physical addressing),
        // which hangs the edk2 firmware's PEI memory setup under TCG so the guest
        // never boots (this is how aarch64 VM tests run on x86_64 hosts). Disable
        // just that feature; the rest of "max" is kept.
        let cpu = match self.machine.arch {
            CpuIsa::AARCH64 => "max,lpa2=off",
            CpuIsa::X86_64 => "max",
        };
        ["-cpu", cpu].into_iter().map(|x| x.into()).collect()
    }

    fn common_qemu_args(&self) -> Result<Vec<OsString>> {
        let mut args = vec![];
        args.append(
            &mut [
                // General
                "-no-reboot",
                "-display",
                "none",
            ]
            .iter()
            .map(|x| x.into())
            .collect(),
        );

        let mut serial = vec![];
        (0..self.machine.serial_index).for_each(|_| {
            serial.push("-serial");
            serial.push("null");
        });
        serial.append(&mut vec!["-serial", "mon:stdio"]);
        args.append(&mut serial.into_iter().map(|x| x.into()).collect());

        args.append(
            &mut [
                // Basic machine info
                "-machine",
                &self.machine.machine_type,
                "-smp",
                &self.machine.cpus.to_string(),
                "-m",
                &format!("{}M", self.machine.mem_mib),
                // Common devices
                "-object",
                "rng-random,filename=/dev/urandom,id=rng0",
                "-device",
                "virtio-rng-pci,rng=rng0",
                "-device",
                "virtio-serial",
                // socket/serial device pair (for communicating with VM)
                "-chardev",
                &format!(
                    "socket,path={},id=notify,server=on",
                    self.notify_file().to_str().expect("Invalid file name")
                ),
                "-device",
                "virtserialport,chardev=notify,name=notify-host",
                // Control channel for freeze/thaw. Harmless when unused.
                "-qmp",
                &format!(
                    "unix:{},server=on,wait=off",
                    self.qmp_file().to_str().expect("Invalid file name")
                ),
            ]
            .iter()
            .map(|x| x.into())
            .collect(),
        );

        // firmware
        if let Some(fw) = &self.machine.firmware {
            args.push("-bios".into());
            args.push(fw.into());
        } else {
            args.push("-drive".into());
            args.push(
                format!(
                    "if=pflash,format=raw,unit=0,file={},readonly=on",
                    match self.machine.arch {
                        CpuIsa::AARCH64 => "/usr/share/edk2/aarch64/QEMU_EFI.fd",
                        CpuIsa::X86_64 => "/usr/share/edk2/ovmf/OVMF_CODE.fd",
                    }
                )
                .into(),
            );
        }
        args.extend(self.arch_emulation_args(self.current_arch()));

        for (k, v) in self
            .args
            .systemd_credential
            .iter()
            .map(|pair| (&pair.key, pair.value.clone()))
            .chain(
                self.machine
                    .systemd_credentials
                    .iter()
                    .map(|(k, v)| (k, v.into())),
            )
        {
            args.push("-smbios".into());
            let mut arg: OsString = format!("type=11,value=io.systemd.credential:{k}=").into();
            arg.push(v);
            args.push(arg);
        }

        Ok(args)
    }

    fn non_disk_boot_qemu_args(&self) -> Vec<OsString> {
        match &self.machine.non_disk_boot_opts {
            Some(opts) => {
                let mut args: Vec<_> = [
                    "-initrd",
                    &opts.initrd,
                    // kernel
                    "-kernel",
                    &opts.kernel,
                ]
                .iter()
                .map(|x| x.into())
                .collect();
                if !opts.append.is_empty() {
                    args.push("-append".into());
                    args.push(opts.append.clone().into());
                }
                args
            }
            None => vec![],
        }
    }
}

#[cfg(test)]
mod test {
    use std::net::Shutdown;
    use std::thread;

    use tempfile::TempDir;
    use tempfile::tempdir;

    use super::*;
    use crate::share::VirtiofsShare;
    use crate::types::MountPlatformDecision;
    use crate::types::NonDiskBootOpts;
    use crate::types::VMArgs;
    use crate::utils::qemu_args_to_string;

    // Return TempDir along with VM to keep it alive for the duration of the test
    fn get_vm_no_disk() -> (VM<VirtiofsShare>, TempDir) {
        let machine = MachineOpts {
            cpus: 1,
            mem_mib: 1024,
            num_nics: 1,
            qemu_binary: "qemu-system-x86_64".to_string(),
            machine_type: "pc".to_string(),
            ..Default::default()
        };
        let args = VMArgs::default();
        let state_dir = tempdir().expect("Failed to create tempdir");
        let share_opts = ShareOpts {
            path: PathBuf::from("/path"),
            read_only: true,
            mount_tag: None,
        };
        let share = VirtiofsShare::new(share_opts, 1, state_dir.path().to_path_buf());
        let pci_bridges = PCIBridges::new(0).expect("Failed to create PCIBridges");
        let disks =
            QCow2Disks::new(&[], &pci_bridges, state_dir.path()).expect("Failed to create disks");
        let nics = VirtualNICs::new(0, 0).expect("Failed to create NICs");
        let vm = VM {
            machine,
            args,
            pci_bridges,
            disks,
            shares: Shares::new(
                vec![share],
                1024,
                state_dir.path().to_path_buf(),
                false,
                crate::share::VirtiofsCachePolicy::Always,
            )
            .expect("Failed to create Shares"),
            nics,
            state_dir: state_dir.path().to_path_buf(),
            sidecar_handles: vec![],
            tpm: None,
            iscsi_daemon: None,
            ibft: None,
            identifier: "one".to_string(),
        };
        (vm, state_dir)
    }

    #[test]
    fn test_arch_emulation_args() {
        let (mut vm, _state_dir) = get_vm_no_disk();
        vm.machine.arch = CpuIsa::AARCH64;
        assert_eq!(
            vm.arch_emulation_args(CpuIsa::AARCH64),
            vec!["-cpu", "host", "-enable-kvm"],
        );
        // Emulating an aarch64 guest under TCG: "max" minus FEAT_LPA2, which
        // otherwise hangs the edk2 firmware's memory setup.
        assert_eq!(
            vm.arch_emulation_args(CpuIsa::X86_64),
            vec!["-cpu", "max,lpa2=off"],
        );

        vm.machine.arch = CpuIsa::X86_64;
        assert_eq!(vm.arch_emulation_args(CpuIsa::AARCH64), vec!["-cpu", "max"]);
        assert_eq!(
            vm.arch_emulation_args(CpuIsa::X86_64),
            vec!["-cpu", "host", "-enable-kvm"],
        );
    }

    #[test]
    fn test_common_qemu_args() {
        let (mut vm, _state_dir) = get_vm_no_disk();
        let common_args =
            qemu_args_to_string(&vm.common_qemu_args().expect("Failed to build qemu args"));
        assert!(common_args.contains("-cpu "));
        assert!(common_args.contains("-smp 1"));
        assert!(common_args.contains("-m 1024M"));
        assert!(common_args.contains(&format!(
            "-chardev socket,path={}/vmtest_notify-one.sock,id=notify,server=on",
            vm.state_dir.to_str().expect("Invalid tempdir path"),
        )));
        assert!(common_args.contains(
            "if=pflash,format=raw,unit=0,file=/usr/share/edk2/ovmf/OVMF_CODE.fd,readonly=on"
        ));

        vm.machine.serial_index = 2;
        let common_args =
            qemu_args_to_string(&vm.common_qemu_args().expect("Failed to build qemu args"));
        assert!(common_args.contains("none -serial null -serial null -serial mon:stdio"));
    }

    #[test]
    fn test_time_left() {
        let (mut vm, _state_dir) = get_vm_no_disk();

        // no timeout
        assert_eq!(
            vm.time_left(Instant::now()).expect("Unexpected timeout"),
            Duration::MAX
        );

        // with timeout
        vm.args.timeout_secs = Some(60);
        let start_ts = Instant::now();
        assert!(vm.time_left(start_ts).expect("Unexpected timeout") > Duration::from_secs(1));
        vm.args.timeout_secs = Some(1);
        thread::sleep(Duration::from_secs(1));
        assert!(vm.time_left(start_ts).is_err());
    }

    #[test]
    fn test_common_qemu_args_machine_type() {
        let (mut vm, _state_dir) = get_vm_no_disk();

        // Test x86_64 machine type
        vm.machine.arch = CpuIsa::X86_64;
        vm.machine.machine_type = "pc".to_string();
        let args = qemu_args_to_string(&vm.common_qemu_args().expect("Failed to build qemu args"));
        assert!(args.contains("-machine pc"));

        // Test aarch64 machine type
        vm.machine.arch = CpuIsa::AARCH64;
        vm.machine.machine_type = "virt".to_string();
        let args = qemu_args_to_string(&vm.common_qemu_args().expect("Failed to build qemu args"));
        assert!(args.contains("-machine virt"));

        // Test custom machine type
        vm.machine.machine_type = "q35".to_string();
        let args = qemu_args_to_string(&vm.common_qemu_args().expect("Failed to build qemu args"));
        assert!(args.contains("-machine q35"));
    }

    #[test]
    fn test_extra_qemu_args() {
        let (mut vm, _state_dir) = get_vm_no_disk();

        // Empty by default
        assert!(vm.extra_qemu_args().is_empty());

        // Flattens nested single-element lists from Buck2's attrs.arg()
        vm.machine.extra_qemu_args = vec![
            vec!["-device".to_string()],
            vec!["vfio-pci,host=01:00.0".to_string()],
            vec!["-netdev".to_string()],
            vec!["tap,id=net0".to_string()],
        ];
        assert_eq!(
            vm.extra_qemu_args(),
            vec![
                OsString::from("-device"),
                OsString::from("vfio-pci,host=01:00.0"),
                OsString::from("-netdev"),
                OsString::from("tap,id=net0"),
            ]
        );
    }

    #[test]
    fn test_non_boot_qemu_args() {
        let (mut vm, _state_dir) = get_vm_no_disk();
        assert_eq!(vm.non_disk_boot_qemu_args(), Vec::<OsString>::new());

        vm.machine.non_disk_boot_opts = Some(NonDiskBootOpts {
            initrd: "initrd".to_string(),
            kernel: "kernel".to_string(),
            append: "whatever".to_string(),
        });
        let args = qemu_args_to_string(&vm.non_disk_boot_qemu_args());
        assert!(args.contains("-initrd initrd"));
        assert!(args.contains("-kernel kernel"));
        assert!(args.contains("-append whatever"));
    }

    #[test]
    fn test_wait_for_timeout_without_command() {
        // Terminate after timeout
        let (mut vm, _state_dir) = get_vm_no_disk();
        vm.args.timeout_secs = Some(3);
        let (_send, recv) = UnixStream::pair().expect("Failed to create sockets");
        let start_ts = Instant::now();
        let handle = thread::spawn(move || {
            assert!(vm.wait_for_timeout::<()>(&recv, start_ts, None).is_err());
        });
        thread::sleep(Duration::from_secs(1));
        assert!(!handle.is_finished());
        handle.join().expect("Test thread panic'ed");
        let elapsed = Instant::now()
            .checked_duration_since(start_ts)
            .expect("Invalid duration");
        assert!(elapsed > Duration::from_secs(3));

        // Terminate before timeout due to closed socket
        let (mut vm, _state_dir) = get_vm_no_disk();
        vm.args.timeout_secs = Some(10);
        let (send, recv) = UnixStream::pair().expect("Failed to create sockets");
        let start_ts = Instant::now();
        let handle = thread::spawn(move || {
            assert!(vm.wait_for_timeout::<()>(&recv, start_ts, None).is_ok());
        });
        thread::sleep(Duration::from_secs(1));
        assert!(!handle.is_finished());
        send.shutdown(Shutdown::Both)
            .expect("Failed to shutdown sender");
        handle.join().expect("Test thread panic'ed");
        let elapsed = Instant::now()
            .checked_duration_since(start_ts)
            .expect("Invalid duration");
        assert!(elapsed < Duration::from_secs(10));

        // Without timeout
        let (mut vm, _state_dir) = get_vm_no_disk();
        vm.args.timeout_secs = None;
        let (send, recv) = UnixStream::pair().expect("Failed to create sockets");
        let handle = thread::spawn(move || {
            assert!(
                vm.wait_for_timeout::<()>(&recv, Instant::now(), None)
                    .is_ok()
            );
        });
        thread::sleep(Duration::from_secs(1));
        assert!(!handle.is_finished());
        send.shutdown(Shutdown::Both)
            .expect("Failed to shutdown sender");
        handle.join().expect("Test thread panic'ed");
    }

    #[test]
    fn test_wait_for_timeout_with_command() {
        // Command finished before timeout.
        let (mut vm, _state_dir) = get_vm_no_disk();
        vm.args.timeout_secs = Some(10);
        let start_ts = Instant::now();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_secs(3));
        });
        let (send, recv) = UnixStream::pair().expect("Failed to create sockets");
        assert!(
            vm.wait_for_timeout::<()>(&recv, start_ts, Some(handle))
                .is_ok()
        );
        let elapsed = Instant::now()
            .checked_duration_since(start_ts)
            .expect("Invalid duration");
        assert!(elapsed < Duration::from_secs(10));
        assert!(elapsed > Duration::from_secs(3));
        send.shutdown(Shutdown::Both)
            .expect("Failed to shutdown sender");

        // Command exceeded timeout.
        let (mut vm, _state_dir) = get_vm_no_disk();
        vm.args.timeout_secs = Some(3);
        let start_ts = Instant::now();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_secs(5));
        });
        let (send, recv) = UnixStream::pair().expect("Failed to create sockets");
        assert!(
            vm.wait_for_timeout::<()>(&recv, start_ts, Some(handle))
                .is_err()
        );
        assert!(elapsed > Duration::from_secs(3));
        assert!(elapsed < Duration::from_secs(5));
        send.shutdown(Shutdown::Both)
            .expect("Failed to shutdown sender");
    }

    #[test]
    fn test_run_cmd_and_wait() {
        let (mut vm, _state_dir) = get_vm_no_disk();
        vm.args.timeout_secs = Some(1);

        // timeout
        let (_send, recv) = UnixStream::pair().expect("Failed to create sockets");
        let mut command = Command::new("/usr/bin/sleep");
        command.arg("5");
        assert!(vm.run_cmd_and_wait(command, &recv, Instant::now()).is_err());

        // reset timeout for all tests below that shouldn't timeout
        vm.args.timeout_secs = Some(5);

        // command completes with success
        let (_send, recv) = UnixStream::pair().expect("Failed to create sockets");
        let command = Command::new("/usr/bin/ls");
        let result = vm.run_cmd_and_wait(command, &recv, Instant::now());
        println!("{:?}", result);
        assert!(result.is_ok());
        assert!(result.expect("Already checked").success());

        // command completes with non-zero exit code
        let (_send, recv) = UnixStream::pair().expect("Failed to create sockets");
        let mut command = Command::new("/usr/bin/ls");
        command.arg("non_existent_file");
        let result = vm.run_cmd_and_wait(command, &recv, Instant::now());
        println!("{:?}", result);
        assert!(result.is_ok());
        assert!(!result.expect("Already checked").success());
    }

    #[test]
    fn test_try_wait_vm_proc() {
        let (vm, _state_dir) = get_vm_no_disk();
        let mut child = Command::new("sleep")
            .arg("1")
            .spawn()
            .expect("Failed to spawn test process");
        assert!(vm.try_wait_vm_proc(&mut child).is_ok());
        Command::new("sleep")
            .arg("1")
            .status()
            .expect("Failed to finish second sleep");
        assert!(vm.try_wait_vm_proc(&mut child).is_err());
    }

    #[test]
    fn test_get_all_shares_opts() {
        let mount_platform = MountPlatformDecision(true);
        Platform::set(&mount_platform).expect("Failed to query platform");

        let outputs = BTreeSet::from([PathBuf::from("/path")]);
        let opt = ShareOpts {
            path: PathBuf::from("/path"),
            read_only: false,
            mount_tag: None,
        };
        let all_opts = VM::<VirtiofsShare>::get_all_shares_opts(&BTreeSet::new(), &outputs);
        assert!(all_opts.contains(&opt));

        let inputs = BTreeSet::from([PathBuf::from("/extra/input")]);
        let mut extended_outputs = outputs.clone();
        extended_outputs.insert(PathBuf::from("/extra/output"));
        let all_opts = VM::<VirtiofsShare>::get_all_shares_opts(&inputs, &extended_outputs);
        assert!(all_opts.contains(&ShareOpts {
            path: PathBuf::from("/extra/input"),
            read_only: true,
            mount_tag: None,
        }));
        assert!(all_opts.contains(&ShareOpts {
            path: PathBuf::from("/extra/output"),
            read_only: false,
            mount_tag: None,
        }));
    }

    #[test]
    fn test_sidecar_services_happy() {
        let (mut vm, _state_dir) = get_vm_no_disk();
        vm.machine.sidecar_services = vec![
            vec!["sleep".to_string(), "3".to_string()],
            vec!["sleep".to_string(), "5".to_string()],
        ];
        vm.sidecar_handles = vm
            .spawn_sidecar_services()
            .expect("Failed to spawn sidecar services");
        assert!(vm.check_sidecar_services().is_ok());
    }

    #[test]
    fn test_sidecar_services_early_finish() {
        let (mut vm, _state_dir) = get_vm_no_disk();
        vm.machine.sidecar_services = vec![vec!["command_does_not_exist".to_string()]];
        vm.sidecar_handles = vm
            .spawn_sidecar_services()
            .expect("Failed to spawn sidecar services");
        thread::sleep(Duration::from_secs(1));
        assert!(vm.check_sidecar_services().is_err());
    }
}
