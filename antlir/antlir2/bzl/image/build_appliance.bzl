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
    it always was. A project that sets [antlir2] libexec gets the plain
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
