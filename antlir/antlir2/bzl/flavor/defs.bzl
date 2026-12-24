# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/bzl:platform.bzl", "rule_with_default_target_platform")
load(
    "//antlir/antlir2/bzl:types.bzl",
    "BuildAppliancePluginKind",
    "FlavorAptInfo",
    "FlavorDnfInfo",
    "FlavorInfo",
    "FlavorPackageManagerInfo",
)
# @oss-disable[end= ]: load("//antlir/antlir2/bzl/flavor/facebook:rou.bzl", fb_extract_rou = "extract_rou")
load("//antlir/antlir2/package_managers/yum:repo.bzl", "YumRepoSetInfo")
load("//antlir/bzl:build_defs.bzl", "alias")

# A rule's attrs can't carry a union, so every package manager's attrs live
# here as options. Only the `flavor.*` macros below instantiate this rule,
# and each of them sets exactly the attrs its package manager needs, so the
# implementation can trust `_package_manager` to say which ones arrived.
_flavor_attrs = {
    "apt_default_suite": attrs.option(
        # a suite or a suite_set, so there's no single provider to require
        attrs.dep(),
        default = None,
    ),
    # A plugin, not a dep: whoever depends on this flavor for its package
    # manager pulls the appliance up to the rule that runs it, which gets
    # it configured for exec (see `BuildAppliancePluginKind`). Optional
    # only because `_flavor_macro` selects it away for a layer that was
    # given an appliance of its own.
    "build_appliance": attrs.option(
        attrs.plugin_dep(kind = BuildAppliancePluginKind),
        default = None,
    ),
    "dnf_default_excluded_rpms": attrs.list(
        attrs.string(),
        default = [],
    ),
    "dnf_default_extra_repo_set": attrs.option(
        attrs.dep(providers = [YumRepoSetInfo]),
        default = None,
    ),
    "dnf_default_repo_set": attrs.option(
        attrs.dep(providers = [YumRepoSetInfo]),
        default = None,
    ),
    "dnf_default_versionlock": attrs.option(
        attrs.source(),
        default = None,
    ),
    "dnf_rpm_reflink_flavor": attrs.option(
        attrs.string(),
        default = None,
    ),
    "_package_manager": attrs.enum([
        "apt",
        "dnf",
        "none",
    ]),
}

def _impl(ctx: AnalysisContext) -> list[Provider]:
    sub_targets = {
        "default_versionlock": [DefaultInfo(ctx.attrs.dnf_default_versionlock)],
    }
    providers = []
    if ctx.attrs._package_manager == "dnf":
        package_manager_info = FlavorPackageManagerInfo(
            dnf = FlavorDnfInfo(
                default_excluded_rpms = ctx.attrs.dnf_default_excluded_rpms,
                default_extra_repo_set = ctx.attrs.dnf_default_extra_repo_set,
                default_repo_set = ctx.attrs.dnf_default_repo_set,
                default_versionlock = ctx.attrs.dnf_default_versionlock,
            ),
        )
        # @oss-disable[end= ]: providers += fb_extract_rou(ctx.attrs.dnf_default_repo_set[YumRepoSetInfo])
    elif ctx.attrs._package_manager == "apt":
        package_manager_info = FlavorPackageManagerInfo(
            apt = FlavorAptInfo(
                default_suite = ctx.attrs.apt_default_suite,
            ),
        )
        # For targets that need the flavor's suite by label, like a suite_set
        # that adds a local suite to it, rather than through FlavorInfo
        sub_targets["default_apt_suite"] = ctx.attrs.apt_default_suite.providers
    else:
        package_manager_info = FlavorPackageManagerInfo()

    return providers + [
        FlavorInfo(
            label = ctx.label,
            package_manager_info = package_manager_info,
        ),
        DefaultInfo(sub_targets = sub_targets),
    ]

# Not a configuration rule: its repos and build appliance select on
# constraints, so it can't be analysed unbound. The lean .cfg target next to
# it carries what a registry needs.
_flavor = rule(
    impl = _impl,
    attrs = _flavor_attrs,
)

_flavor_with_default_target_platform = rule_with_default_target_platform(_flavor)

def _flavor_macro(*, name: str, os: str, build_appliance: str | Select, **kwargs):
    _flavor_with_default_target_platform(
        name = name,
        # A layer that was given its own appliance must not also get this
        # one as an exec dep. For a flavor whose appliance isn't published
        # yet, that exec dep is the layer being built, so it cycles; see
        # `cfg:build_appliance`.
        build_appliance = select({
            "DEFAULT": build_appliance,
            "antlir//antlir/antlir2/cfg:build_appliance[explicit]": None,
        }),
        **kwargs,
    )
    alias(
        name = name + ".cfg",
        actual = os,
    )

def _dnf_flavor(
    *,
    name: str,
    build_appliance: str | Select,
    os: str,
    default_repo_set: str | Select,
    default_extra_repo_set: str | Select | None = None,
    default_excluded_rpms: list[str] = [],
    default_versionlock: str | None = None,
    **kwargs,
):
    """A flavor whose images install rpms with dnf, from these repos."""
    return _flavor_macro(
        name = name,
        build_appliance = build_appliance,
        _package_manager = "dnf",
        dnf_default_excluded_rpms = default_excluded_rpms,
        dnf_default_extra_repo_set = default_extra_repo_set,
        dnf_default_repo_set = default_repo_set,
        dnf_default_versionlock = default_versionlock,
        os = os,
        **kwargs,
    )

def _apt_flavor(*, name: str, build_appliance: str | Select, os: str, default_suite: str | Select, **kwargs):
    """A flavor whose images install debs with apt, from this suite.

    `default_suite` is whatever `feature.apt_install` takes as `suite`:
    a snapshot suite, or a `suite_set` to resolve across several.
    """
    return _flavor_macro(
        name = name,
        build_appliance = build_appliance,
        os = os,
        apt_default_suite = default_suite,
        _package_manager = "apt",
        **kwargs,
    )

def _none_flavor(*, name: str, build_appliance: str | Select, os: str, **kwargs):
    """A flavor with no package manager, and so no repos."""
    return _flavor_macro(name = name, build_appliance = build_appliance, _package_manager = "none", os = os, **kwargs)

flavor = struct(
    apt = _apt_flavor,
    dnf = _dnf_flavor,
    none = _none_flavor,
)
