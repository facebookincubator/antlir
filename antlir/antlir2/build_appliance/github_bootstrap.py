#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

# @noautodeps -- GitHub Actions runs this directly; it isn't a Buck target.


"""Build antlir2 bootstrap build appliances from public repositories.

The GitHub Actions workflow owns only the jobs, artifacts and release
upload. This script owns the variants and the package-manager-specific
work, because debootstrap and ``dnf --installroot`` don't have much in
common beyond producing a rootfs directory.

CentOS 9 and 10 need RPM appliances right now, and both use dnf4.
The RPM variants are still described by their repositories and signing
keys rather than by CentOS-specific code, so another dnf4 distro is
mostly another entry in ``VARIANTS``. A dnf5 distro will need its own
backend when one actually needs support; pretending the commands are
the same wouldn't help anyone.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shlex
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

# Package sets from the build appliance features. Keep these in sync with
# //antlir/antlir2/package_managers/apt/build_appliance:features and
# //antlir/antlir2/package_managers/dnf/build_appliance:features; the
# bootstrap appliance is what those features would have built if there
# had already been an appliance to build them with.
APT_PACKAGES = ("apt", "base-files", "dpkg", "mount", "python3", "python3-apt")
DNF_PACKAGES = (
    "dnf",
    "python3",
    "python3-dnf",
    "python3-hawkey",
    "python3-libdnf",
    "python3-rpm",
    "/bin/mount",
)

# Directories from //antlir/antlir2/build_appliance:features, plus the
# dnf cache and repos directories from the dnf features.
APPLIANCE_DIRS = (
    "dev",
    "__antlir2__",
    "__antlir2__/root",
    "__antlir2__/build_appliance",
    "__antlir2__/working_directory",
    "__antlir2__/out",
)
DNF_DIRS = ("__antlir2__/dnf/cache", "__antlir2__/dnf/repos")


@dataclass(frozen=True)
class Build:
    arch: str
    runner: str


X86_64 = "ubuntu-26.04"
ARM64 = "ubuntu-26.04-arm"


@dataclass(frozen=True)
class AptVariant:
    name: str
    suite: str
    mirror: str
    builds: tuple[Build, ...]
    packages: tuple[str, ...] = APT_PACKAGES


@dataclass(frozen=True)
class RpmRepository:
    id: str
    name: str
    # May contain {release} and {arch}, which are filled in for the
    # variant and build being bootstrapped.
    baseurl: str


@dataclass(frozen=True)
class RpmVariant:
    name: str
    os_id: str
    release: str
    repositories: tuple[RpmRepository, ...]
    # Signing key on the host, from distribution-gpg-keys. dnf imports
    # it into the installroot while it verifies the packages.
    gpg_key: Path
    builds: tuple[Build, ...]
    rpmdb_path: Path = Path("/usr/lib/sysimage/rpm")
    module_platform_id: str | None = None
    packages: tuple[str, ...] = DNF_PACKAGES


Variant = AptVariant | RpmVariant

# Stream 9 and 10 use the same mirror layout, so the release and arch
# placeholders are the only difference between their repositories.
CENTOS_STREAM_REPOSITORIES = (
    RpmRepository(
        id="baseos",
        name="CentOS Stream {release} BaseOS",
        baseurl=("https://mirror.stream.centos.org/{release}-stream/BaseOS/{arch}/os/"),
    ),
    RpmRepository(
        id="appstream",
        name="CentOS Stream {release} AppStream",
        baseurl=(
            "https://mirror.stream.centos.org/{release}-stream/AppStream/{arch}/os/"
        ),
    ),
)

VARIANTS: tuple[Variant, ...] = (
    AptVariant(
        name="debian-trixie",
        suite="trixie",
        mirror="http://deb.debian.org/debian",
        builds=(Build("amd64", X86_64), Build("arm64", ARM64)),
    ),
    AptVariant(
        name="ubuntu-noble",
        suite="noble",
        mirror="http://archive.ubuntu.com/ubuntu",
        builds=(Build("amd64", X86_64),),
    ),
    AptVariant(
        name="ubuntu-stonking",
        suite="stonking",
        mirror="http://archive.ubuntu.com/ubuntu",
        builds=(Build("amd64", X86_64), Build("arm64", ARM64)),
    ),
    RpmVariant(
        name="centos9",
        os_id="centos",
        release="9",
        repositories=CENTOS_STREAM_REPOSITORIES,
        # RPM-GPG-KEY-CentOS-9 is this same official key (8483C65D),
        # but its SHA1 self-signature is rejected by modern
        # rpm-sequoia, so dnf can't import it. CentOS also publishes
        # the key re-signed with SHA256 for Stream 10.
        gpg_key=Path(
            "/usr/share/distribution-gpg-keys/centos/RPM-GPG-KEY-CentOS-Official-SHA256"
        ),
        builds=(Build("x86_64", X86_64), Build("aarch64", ARM64)),
        # CentOS 10 moved the RPM database to /usr/lib/sysimage/rpm;
        # 9 still expects it under /var/lib/rpm.
        rpmdb_path=Path("/var/lib/rpm"),
        module_platform_id="platform:el9",
    ),
    RpmVariant(
        name="centos10",
        os_id="centos",
        release="10",
        repositories=CENTOS_STREAM_REPOSITORIES,
        gpg_key=Path("/usr/share/distribution-gpg-keys/centos/RPM-GPG-KEY-CentOS-10"),
        builds=(Build("x86_64", X86_64), Build("aarch64", ARM64)),
        module_platform_id="platform:el10",
    ),
)


def get_variant(name: str) -> Variant:
    for variant in VARIANTS:
        if variant.name == name:
            return variant
    names = ", ".join(variant.name for variant in VARIANTS)
    raise SystemExit(f"unknown variant {name!r} (expected one of: {names})")


def get_build(variant: Variant, arch: str) -> Build:
    for build in variant.builds:
        if build.arch == arch:
            return build
    arches = ", ".join(build.arch for build in variant.builds)
    raise SystemExit(
        f"variant {variant.name!r} has no {arch!r} build (expected: {arches})"
    )


def matrix() -> list[dict[str, str]]:
    return [
        {"variant": variant.name, "arch": build.arch, "runner": build.runner}
        for variant in VARIANTS
        for build in variant.builds
    ]


def run(command: list[str]) -> None:
    print(f"+ {shlex.join(command)}", flush=True)
    subprocess.run(command, check=True)


def sudo(*command: str) -> None:
    run(["sudo", *command])


def install_host_tools(variant: Variant) -> None:
    if isinstance(variant, AptVariant):
        tools = ["debootstrap", "debian-archive-keyring", "ubuntu-keyring", "zstd"]
    elif isinstance(variant, RpmVariant):
        tools = ["dnf", "distribution-gpg-keys", "zstd"]
    else:
        raise TypeError(f"unsupported variant: {variant!r}")
    sudo("apt-get", "update")
    sudo("apt-get", "install", "-y", "--no-install-recommends", *tools)


def bootstrap_apt(variant: AptVariant, arch: str, rootfs: Path) -> None:
    sudo(
        "debootstrap",
        f"--arch={arch}",
        "--variant=minbase",
        f"--include={','.join(variant.packages)}",
        variant.suite,
        str(rootfs),
        variant.mirror,
    )


def dnf_config() -> str:
    # dnf prepends the installroot to cachedir, logdir and persistdir,
    # so these are paths inside the rootfs being created. Filelists are
    # needed to resolve file provides like /bin/mount.
    return "\n".join(
        [
            "[main]",
            "best=True",
            "cachedir=/var/cache/dnf",
            "check_config_file_age=False",
            "gpgcheck=True",
            "install_weak_deps=False",
            "localpkg_gpgcheck=True",
            "logdir=/var/log",
            "optional_metadata_types=filelists",
            "persistdir=/var/lib/dnf",
            "",
        ]
    )


def dnf_repositories(variant: RpmVariant, arch: str) -> str:
    sections = []
    for repo in variant.repositories:
        values = {"release": variant.release, "arch": arch}
        sections.append(
            "\n".join(
                [
                    f"[{repo.id}]",
                    f"name={repo.name.format(**values)}",
                    f"baseurl={repo.baseurl.format(**values)}",
                    "enabled=1",
                    "gpgcheck=1",
                    f"gpgkey=file://{variant.gpg_key}",
                ]
            )
        )
    return "\n\n".join(sections) + "\n"


def dnf_command(
    variant: RpmVariant, arch: str, rootfs: Path, dnf_dir: Path
) -> list[str]:
    command = [
        "sudo",
        "env",
        # The runner's rpm library refuses to install RPMs unless it's
        # told that doing so somewhere other than the host is intended.
        "RPM_FORCE_DEBIAN=1",
        "dnf",
        f"--config={dnf_dir / 'dnf.conf'}",
        f"--installroot={rootfs}",
        f"--releasever={variant.release}",
        f"--forcearch={arch}",
        "--noplugins",
        "--assumeyes",
        f"--setopt=reposdir={dnf_dir / 'repos'}",
        f"--setopt=varsdir={dnf_dir / 'vars'}",
    ]
    if variant.module_platform_id:
        command.append(f"--setopt=module_platform_id={variant.module_platform_id}")
    return [*command, "install", *variant.packages]


def bootstrap_rpm(variant: RpmVariant, arch: str, rootfs: Path) -> None:
    if not variant.gpg_key.is_file():
        raise SystemExit(
            f"signing key {variant.gpg_key} not found; "
            "is distribution-gpg-keys installed?"
        )
    with tempfile.TemporaryDirectory(prefix="antlir-dnf-") as tmp:
        dnf_dir = Path(tmp)
        (dnf_dir / "repos").mkdir()
        (dnf_dir / "vars").mkdir()
        (dnf_dir / "dnf.conf").write_text(dnf_config())
        (dnf_dir / "repos" / "bootstrap.repo").write_text(
            dnf_repositories(variant, arch)
        )

        # The runner's rpm isn't a system package manager, so its
        # default database path is under $HOME. The distro expects the
        # database that dnf creates in the installroot to live at its
        # own path, so say that explicitly.
        macros = dnf_dir / "macros.dbpath"
        macros.write_text(f"%_dbpath {variant.rpmdb_path}\n%_db_backend sqlite\n")
        sudo("install", "-D", "-m", "0644", str(macros), "/etc/rpm/macros.dbpath")

        sudo("mkdir", "-p", str(rootfs))
        run(dnf_command(variant, arch, rootfs, dnf_dir))


def appliance_dirs(variant: Variant) -> tuple[str, ...]:
    if isinstance(variant, AptVariant):
        return APPLIANCE_DIRS
    elif isinstance(variant, RpmVariant):
        return APPLIANCE_DIRS + DNF_DIRS
    else:
        raise TypeError(f"unsupported variant: {variant!r}")


def configure_rpm(rootfs: Path) -> None:
    # Upstream repo files must not interfere with the repos an image
    # explicitly provides, and the bootstrap cache and logs aren't part
    # of the appliance.
    sudo("rm", "-rf", str(rootfs / "etc/yum.repos.d"))
    sudo("rm", "-rf", str(rootfs / "var/cache/dnf"))
    sudo("mkdir", "-p", str(rootfs / "var/cache/dnf"))
    logs = [
        str(path)
        for pattern in ("dnf*.log", "hawkey.log", "yum.log")
        for path in (rootfs / "var/log").glob(pattern)
    ]
    if logs:
        sudo("rm", "-f", *logs)

    dnf_appliance_dir = (
        Path(os.environ["GITHUB_WORKSPACE"])
        / "antlir/antlir2/package_managers/dnf/build_appliance"
    )
    sudo(
        "install",
        "-m",
        "0644",
        str(dnf_appliance_dir / "dnf.antlir.conf"),
        str(rootfs / "__antlir2__/dnf/dnf.conf"),
    )
    sudo(
        "install",
        "-m",
        "0555",
        str(dnf_appliance_dir / "empty-versionlock.json"),
        str(rootfs / "__antlir2__/dnf/versionlock.json"),
    )
    sudo(
        "ln",
        "-sfn",
        "/__antlir2__/dnf/dnf.conf",
        str(rootfs / "etc/dnf/dnf.conf"),
    )


def configure(variant: Variant, rootfs: Path) -> None:
    for directory in appliance_dirs(variant):
        sudo("mkdir", "-p", str(rootfs / directory))
    if isinstance(variant, RpmVariant):
        configure_rpm(rootfs)


def check(condition: bool, message: str) -> None:
    if not condition:
        raise SystemExit(f"::error::{message}")


def verify_common(variant: Variant, rootfs: Path) -> None:
    for directory in appliance_dirs(variant):
        check((rootfs / directory).is_dir(), f"missing dir /{directory}")
    check(
        os.access(rootfs / "bin/mount", os.X_OK)
        or os.access(rootfs / "usr/bin/mount", os.X_OK),
        "missing mount",
    )


def verify_apt(variant: AptVariant, rootfs: Path) -> None:
    verify_common(variant, rootfs)
    for package in variant.packages:
        result = subprocess.run(
            ["sudo", "chroot", str(rootfs), "/usr/bin/dpkg", "-s", package],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        check(result.returncode == 0, f"package not installed: {package}")
    sudo(
        "chroot",
        str(rootfs),
        "/usr/bin/python3",
        "-c",
        "import apt; print('python3-apt OK')",
    )
    check(os.access(rootfs / "usr/bin/apt-get", os.X_OK), "missing apt-get")


def os_release(rootfs: Path) -> dict[str, str]:
    values = {}
    for line in (rootfs / "etc/os-release").read_text().splitlines():
        if "=" in line:
            key, value = line.split("=", 1)
            values[key] = value.strip().strip('"')
    return values


def verify_rpm(variant: RpmVariant, rootfs: Path) -> None:
    verify_common(variant, rootfs)
    release = os_release(rootfs)
    check(release.get("ID") == variant.os_id, f"unexpected os-release: {release}")
    check(
        release.get("VERSION_ID") == variant.release,
        f"unexpected os-release: {release}",
    )
    check(
        (rootfs / str(variant.rpmdb_path).lstrip("/") / "rpmdb.sqlite").is_file(),
        f"missing rpmdb at {variant.rpmdb_path}",
    )
    check(not (rootfs / "etc/yum.repos.d").exists(), "upstream repos left behind")
    check(
        os.readlink(rootfs / "etc/dnf/dnf.conf") == "/__antlir2__/dnf/dnf.conf",
        "/etc/dnf/dnf.conf doesn't point at antlir's config",
    )
    packages = [p for p in variant.packages if not p.startswith("/")]
    sudo("chroot", str(rootfs), "/usr/bin/rpm", "-q", *packages)
    # This is the import set the rpm driver needs inside the appliance.
    sudo(
        "chroot",
        str(rootfs),
        "/usr/libexec/platform-python",
        "-c",
        "import dnf, hawkey, libdnf, rpm; print('dnf imports OK')",
    )
    sudo("chroot", str(rootfs), "/bin/mount", "--version")


def verify_tarball(variant: Variant, tarball: Path) -> None:
    # verify_common checks the rootfs, but the rootfs isn't what
    # ships. An earlier tar exclude dropped /dev entirely and nothing
    # noticed, because the directory really was there until packing,
    # so check the tarball itself as well.
    listing = subprocess.run(
        ["tar", "-I", "zstd", "-tf", str(tarball)],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.splitlines()
    members = set(listing)
    for directory in appliance_dirs(variant):
        check(
            f"./{directory}/" in members,
            f"tarball is missing dir /{directory}",
        )
    contents = [m for m in listing if m.startswith("./dev/") and m != "./dev/"]
    check(not contents, f"tarball ships /dev contents: {contents}")


def pack(variant: Variant, rootfs: Path, tarball: Path) -> str:
    # Archive the *contents* of the rootfs (`./`), not the directory
    # itself, so consumers can extract it straight into a root dir.
    #
    # The contents of /dev don't ship: debootstrap fills it with
    # device nodes that need privileges to extract, and isolation
    # mounts over it anyway. The empty directory itself does have to
    # ship, though, because a readonly appliance can't create the
    # mountpoint on demand. `--exclude dev` took the directory along
    # with the nodes (along with any nested directory called dev), so
    # anchor the pattern to the contents.
    sudo(
        "tar",
        "-C",
        str(rootfs),
        "--numeric-owner",
        "--xattrs",
        "--acls",
        "--exclude",
        "./dev/*",
        "-I",
        "zstd -T0 -19",
        "-cf",
        str(tarball),
        ".",
    )
    verify_tarball(variant, tarball)
    digest = hashlib.sha256()
    with tarball.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            digest.update(chunk)
    sha256 = digest.hexdigest()
    print(f"{tarball}: {tarball.stat().st_size} bytes")
    print(f"{sha256}  {tarball.name}")
    return sha256


def report(artifact_name: str, tarball: Path, sha256: str) -> None:
    if output := os.environ.get("GITHUB_OUTPUT"):
        with open(output, "a") as f:
            f.write(f"artifact_name={artifact_name}\n")
            f.write(f"tarball={tarball.name}\n")
            f.write(f"sha256={sha256}\n")
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a") as f:
            f.write("### Bootstrap build appliance\n\n")
            f.write(f"- Tarball: `{tarball.name}`\n")
            f.write(f"- SHA-256: `{sha256}`\n")


def build_appliance(
    variant: Variant,
    arch: str,
    rootfs: Path,
    output_dir: Path,
    *,
    install_tools: bool,
) -> Path:
    get_build(variant, arch)
    rootfs = rootfs.resolve()
    output_dir = output_dir.resolve()
    output_dir.mkdir(parents=True, exist_ok=True)
    artifact_name = f"build-appliance-{variant.name}-{arch}"
    tarball = output_dir / f"{artifact_name}.tar.zst"

    if install_tools:
        install_host_tools(variant)
    if isinstance(variant, AptVariant):
        bootstrap_apt(variant, arch, rootfs)
        configure(variant, rootfs)
        verify_apt(variant, rootfs)
    elif isinstance(variant, RpmVariant):
        bootstrap_rpm(variant, arch, rootfs)
        configure(variant, rootfs)
        verify_rpm(variant, rootfs)
    else:
        raise TypeError(f"unsupported variant: {variant!r}")
    sha256 = pack(variant, rootfs, tarball)
    report(artifact_name, tarball, sha256)
    return tarball


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    subcommands = parser.add_subparsers(dest="command", required=True)
    subcommands.add_parser(
        "matrix", help="print the GitHub Actions build matrix as JSON"
    )
    build = subcommands.add_parser("build", help="build one bootstrap appliance")
    build.add_argument("--variant", required=True)
    build.add_argument("--arch", required=True)
    build.add_argument("--rootfs", type=Path, required=True)
    build.add_argument("--output-dir", type=Path, required=True)
    build.add_argument(
        "--install-host-tools",
        action="store_true",
        help="install the runner tools for this variant with apt-get",
    )
    args = parser.parse_args(argv)

    if args.command == "matrix":
        print(json.dumps(matrix(), separators=(",", ":")))
        return 0
    build_appliance(
        get_variant(args.variant),
        args.arch,
        args.rootfs,
        args.output_dir,
        install_tools=args.install_host_tools,
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
