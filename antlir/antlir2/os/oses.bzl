# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/bzl:config.bzl", "antlir2_config")
load("//antlir/bzl:internal_external.bzl", "internal_external", "is_facebook")

arch_t = record(
    name = str,
    select_key = str,
)

def new_arch_t(s: str) -> arch_t:
    return arch_t(
        name = s,
        select_key = {"aarch64": "ovr_config//cpu:arm64", "x86_64": "ovr_config//cpu:x86_64"}[s],
    )

python_t = record(
    version_str = str,
    constraint = str,
    interpreter = str,
)

def new_python_t(
    version_str: str | None = None,
    constraint: str | None = None,
    interpreter: str | None = None,
) -> python_t:
    return python_t(
        version_str = version_str or "CPython 3.12",
        constraint = constraint or "ovr_config//third-party/python/constraints:3.12",
        interpreter = interpreter or "python3",
    )

os_t = record(
    name = str,
    architectures = list[arch_t],
    select_key = str,
    flavor = str,
    build_appliance = str | Select,
    target = str,
    has_platform_toolchain = bool,
    python = python_t,
    # Package managers this os uses, from the repo format down to the
    # tool: yum repos are read by dnf, which installs rpms.
    package_managers = list[str],
)

# The open source operating systems whose repos can build their own
# appliance. Keep this in step with the targets in
# //antlir/antlir2/build_appliance.
_OSES_WITH_REPOS = ["centos10", "debian-trixie", "ubuntu-noble", "ubuntu-stonking"]

def _new_os(name: str, **kwargs):
    kwargs.setdefault(
        "architectures",
        internal_external(
            fb = [new_arch_t("x86_64"), new_arch_t("aarch64")],
            oss = [new_arch_t("x86_64")],
        ),
    )
    kwargs.setdefault("select_key", "antlir//antlir/antlir2/os:" + name)
    # Antlir's own flavor and appliance for this OS, unless the
    # project building the image points antlir at its own. The labels
    # are absolute because `//flavor/...` would mean the consuming
    # project's root cell once antlir is an external cell.
    config_name = name.replace("-", "_").replace(".", "_")
    kwargs.setdefault(
        "flavor",
        antlir2_config(
            config_name + "_flavor",
            internal_external(
                fb = "antlir//antlir/antlir2/facebook/flavor/",
                oss = "antlir//flavor/",
            )
            + name
            + ":"
            + name,
        ),
    )
    # An operating system with repos gets a real appliance built from
    # them, compiled by the bootstrap for its package manager. One
    # without repos yet, CentOS 9 in the open source tree, builds with
    # the bootstrap itself. A project with a prebuilt appliance it
    # trusts overrides either of them in .buckconfig.
    kwargs.setdefault(
        "build_appliance",
        antlir2_config(
            config_name + "_build_appliance",
            internal_external(
                fb = "antlir//antlir/antlir2/facebook/images/build_appliance/{}:build-appliance".format(name),
                oss = "antlir//antlir/antlir2/build_appliance:" + (
                    name if name in _OSES_WITH_REPOS else (
                        "bootstrap-deb" if "apt" in kwargs.get("package_managers", []) else "bootstrap-rpm"
                    )
                ),
            ),
        ),
    )
    # The operating systems below that name their flavor or appliance
    # outright are just as overridable as the ones that take a default.
    if isinstance(kwargs["flavor"], str):
        kwargs["flavor"] = antlir2_config(config_name + "_flavor", kwargs["flavor"])
    if isinstance(kwargs["build_appliance"], str):
        kwargs["build_appliance"] = antlir2_config(
            config_name + "_build_appliance",
            kwargs["build_appliance"],
        )
    kwargs.setdefault("target", "antlir//antlir/antlir2/os:" + name)
    kwargs.setdefault("has_platform_toolchain", True)
    kwargs.setdefault("python", new_python_t())
    return os_t(name = name, **kwargs)

OSES = [
    _new_os(
        name = "none",
        package_managers = [],
        select_key = "antlir//antlir/antlir2/os:none",
        flavor = "antlir//antlir/antlir2/flavor:none",
        # TODO: this should have its own build_appliance that doesn't have dnf
        # installed, but is not strictly necessary right now
        build_appliance = internal_external(
            fb = "antlir//antlir/antlir2/facebook/images/build_appliance/centos9:build-appliance",
            oss = "antlir//antlir/antlir2/build_appliance:bootstrap-rpm",
        ),
        has_platform_toolchain = False,
    ),
    _new_os(
        name = "debian-trixie",
        package_managers = ["apt"],
        # TODO(T256160849) the aarch64 build appliance is not snapshotted yet
        architectures = [new_arch_t("x86_64")],
        flavor = "antlir//antlir/antlir2/flavor/debian-trixie:debian-trixie",
        has_platform_toolchain = True,
        python = new_python_t(interpreter = "/usr/bin/python3"),
    ),
    _new_os(
        name = "ubuntu-noble",
        package_managers = ["apt"],
        # TODO: bootstrap aarch64 build appliance
        architectures = [new_arch_t("x86_64")],
        flavor = "antlir//antlir/antlir2/flavor/ubuntu-noble:ubuntu-noble",
        has_platform_toolchain = True,
        python = new_python_t(interpreter = "/usr/bin/python3"),
    ),
    _new_os(
        name = "ubuntu-stonking",
        package_managers = ["apt"],
        flavor = "antlir//antlir/antlir2/flavor/ubuntu-stonking:ubuntu-stonking",
        has_platform_toolchain = False,  # yikes, this will be a whole can of worms, hope we never need it...
    ),
]

if is_facebook:
    OSES.extend([
        _new_os(
            name = "centos9",
            package_managers = ["yum", "rpm", "dnf"],
            build_appliance = select({
                "DEFAULT": "antlir//antlir/antlir2/facebook/images/build_appliance/centos9:build-appliance",
                "antlir//antlir/antlir2/facebook/flavor/centos9:corp": "antlir//antlir/antlir2/facebook/images/build_appliance/centos9_corp:build-appliance",
            }),
            # This points to the Meta-built third-party/python interpreter.
            python = new_python_t(interpreter = "/usr/local/bin/python3.12"),
        ),
        _new_os(
            name = "centos10",
            package_managers = ["yum", "rpm", "dnf"],
            build_appliance = select({
                "DEFAULT": "antlir//antlir/antlir2/facebook/images/build_appliance/centos10:build-appliance",
                "antlir//antlir/antlir2/facebook/flavor/centos10:corp": "antlir//antlir/antlir2/facebook/images/build_appliance/centos10_corp:build-appliance",
            }),
            # TODO(T238134086): This should point to the third-party/python interpreter when we've verified this correctness.
            python = new_python_t(interpreter = "/usr/bin/python3"),
        ),
        _new_os(
            name = "eln",
            package_managers = ["yum", "rpm", "dnf5"],
            has_platform_toolchain = False,
        ),
        # centos8 builds are flaky but it's effectively dead in prod so we don't
        # care and don't need a system toolchain for it (or its rhel8(.8)
        # cousins)
        _new_os(
            name = "centos8",
            package_managers = ["yum", "rpm", "dnf"],
            architectures = [new_arch_t("x86_64")],
            has_platform_toolchain = False,
        ),
        _new_os(
            name = "rhel8",
            package_managers = ["yum", "rpm", "dnf"],
            architectures = [new_arch_t("x86_64")],
            has_platform_toolchain = False,
        ),
        _new_os(
            name = "rhel8.8",
            package_managers = ["yum", "rpm", "dnf"],
            architectures = [new_arch_t("x86_64")],
            has_platform_toolchain = False,
        ),
        _new_os(
            name = "rhel9",
            package_managers = ["yum", "rpm", "dnf"],
            architectures = [new_arch_t("x86_64")],
            has_platform_toolchain = False,
        ),
        _new_os(
            name = "rhel9.2",
            package_managers = ["yum", "rpm", "dnf"],
            architectures = [new_arch_t("x86_64")],
            has_platform_toolchain = False,
        ),
        _new_os(
            name = "almalinux9",
            package_managers = ["yum", "rpm", "dnf"],
            architectures = [new_arch_t("x86_64")],
            build_appliance = "antlir//antlir/antlir2/facebook/images/build_appliance/centos9:build-appliance",
            has_platform_toolchain = False,
        ),
        _new_os(
            name = "almalinux10",
            package_managers = ["yum", "rpm", "dnf"],
            architectures = [new_arch_t("x86_64")],
            build_appliance = "antlir//antlir/antlir2/facebook/images/build_appliance/centos10:build-appliance",
            has_platform_toolchain = False,
        ),
    ])
# TODO: come up with a better way to manage this oss/internal split
else:
    OSES.extend([
        _new_os(
            name = "centos9",
            package_managers = ["yum", "rpm", "dnf"],
        ),
        _new_os(
            name = "centos10",
            package_managers = ["yum", "rpm", "dnf"],
        ),
    ])

# Syntax `tuple[str, ...]` is erroneously declared invalid
# @lint-ignore BUCKFORMAT
def _at_least_centos(release: int, include_eln: bool = True) -> tuple[str, ...]:
    match = []
    for os in OSES:
        if os.name == "eln" and include_eln:
            # ELN is logically the newest centos
            match.append(os.select_key)
        if os.name.startswith("centos"):
            this = int(os.name.removeprefix("centos"))
            if this >= release:
                match.append(os.select_key)

    return tuple(match)

os_matchers = struct(
    at_least_centos = _at_least_centos,
)

def os_by_name(name: str) -> os_t | None:
    for os in OSES:
        if os.name == name:
            return os
    return None
