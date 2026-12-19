# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/bzl:platform.bzl", "rule_with_default_target_platform")
load("//antlir/antlir2/bzl:types.bzl", "BuildApplianceInfo")
load("//antlir/antlir2/toolchain:libexec.bzl", "antlir2_libexec", "antlir2_version")

def _impl(ctx: AnalysisContext) -> list[Provider]:
    return [
        BuildApplianceInfo(
            dir = ctx.attrs.src,
        ),
        DefaultInfo(),
    ]

_build_appliance = rule(
    impl = _impl,
    attrs = {
        "src": attrs.source(),
    },
)

build_appliance = rule_with_default_target_platform(_build_appliance)

def _installed_impl(ctx: AnalysisContext) -> list[Provider]:
    # No artifact and no action. Antlir2 bind-mounts the directory the
    # package installed, at the absolute path buckconfig named.
    return [
        BuildApplianceInfo(dir = ctx.attrs.path),
        DefaultInfo(),
    ]

_installed_build_appliance = rule(
    impl = _installed_impl,
    attrs = {
        "path": attrs.string(),
        "version": attrs.string(default = ""),
    },
)

def antlir2_appliance(*, name: str, libexec_name: str, src: str, **kwargs):
    """An appliance that ships in the installed antlir2 package.

    In this repo `src` is what builds or downloads the rootfs, the way
    it always was. A project using an installed antlir gets the plain
    directory the package installed instead, by its absolute path, so
    there's nothing to download, unpack or copy before an image can
    build. The package also installs a versioned symlink to each
    appliance and this names that one, because otherwise upgrading the
    package in place wouldn't change any action and buck2 would keep
    serving layers the old appliance built.
    """
    libexec = antlir2_libexec()
    if libexec:
        version = antlir2_version()
        installed = {
            "name": name,
            "path": libexec.removesuffix("/") + "/appliances/" + libexec_name + (("-" + version) if version else ""),
            "version": version,
        }
        for key in ("compatible_with", "target_compatible_with", "visibility"):
            if kwargs.get(key) != None:
                installed[key] = kwargs[key]
        rule_with_default_target_platform(_installed_build_appliance)(**installed)
    else:
        build_appliance(name = name, src = src, **kwargs)

# Every place isolation mounts something over an appliance. Keep this
# in step with the tmpfs and bind mounts in antlir2_isolate's callers.
APPLIANCE_MOUNTPOINTS = [
    "/__antlir2__/build_appliance",
    "/__antlir2__/clamped",
    "/__antlir2__/dnf/cache",
    "/__antlir2__/out",
    "/__antlir2__/root",
    "/__antlir2__/working_directory",
    "/__genrule_in_image__/buck_scratch_path",
    "/__genrule_in_image__/out",
    "/__genrule_in_image__/working_directory",
    "/dev",
    "/mnt/gvfs",
    "/mnt/xarfuse",
    "/proc",
    "/run",
    "/sys",
    "/tmp",
    "/usr/local/fbcode",
    "/var/log",
]

# The deb packager binds its output file here directly, rather than
# inside the tmpfs the other formats use.
APPLIANCE_FILE_MOUNTPOINTS = ["/__antlir2__/out.deb"]

def _with_mountpoints_impl(ctx: AnalysisContext) -> list[Provider]:
    out = ctx.actions.declare_output("appliance", dir = True, has_content_based_path = False)
    ctx.actions.run(
        cmd_args(
            "sh",
            "-c",
            """
set -eu
src="$1"; out="$2"; shift 2
cp -a "$src/." "$out/"
for dir in "$@"; do
    case "$dir" in
        *.deb) touch "$out$dir" ;;
        *) mkdir -p "$out$dir" ;;
    esac
done
""",
            "antlir2-appliance-mountpoints",
            ctx.attrs.src,
            out.as_output(),
            APPLIANCE_MOUNTPOINTS + APPLIANCE_FILE_MOUNTPOINTS,
        ),
        category = "antlir2_appliance_mountpoints",
        identifier = ctx.label.name,
        local_only = True,
    )
    return [DefaultInfo(out)]

_with_mountpoints = rule(
    impl = _with_mountpoints_impl,
    attrs = {"src": attrs.source()},
)

# For a rootfs antlir didn't build, the bootstrap tarballs in
# particular: the same rootfs with the mountpoints isolation needs, so
# it can be used read-only. Appliances antlir builds carry them through
# //antlir/antlir2/build_appliance:mountpoints instead, and this copy
# goes away once the bootstraps are rebuilt from those features.
appliance_with_mountpoints = rule_with_default_target_platform(_with_mountpoints)
