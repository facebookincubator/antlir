# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/features:defs.bzl", "FeaturePluginInfo")
load("//antlir/bzl:build_defs.bzl", "toolchain_alias")
load("//antlir/bzl:internal_external.bzl", "is_facebook")

Antlir2ToolchainInfo = provider(
    fields = {
        # `antlir2 depgraph` / `analyze`-style entry point that runs
        # RequiresProvides analysis for a single feature. In dynamic mode
        # this is the standalone `analyze` binary; in bundled mode it is
        # the `antlir2` binary itself.
        "analyze_feature": provider_field(RunInfo),
        # Main `antlir2` binary (`compile`, `depgraph`, `cad-stack`, ...).
        "antlir2": provider_field(RunInfo),
        # True when feature implementations are statically linked into
        # `antlir2` and no `--plugin` arguments should be passed.
        "bundled": provider_field(bool, default = False),
        # Feature plugin implementations keyed by plugin target, in the
        # same string form the layer rule uses to look a feature's plugin
        # up (`str(plugin.label.raw_target())`). Empty in bundled mode.
        "feature_plugins": provider_field(dict[str, FeaturePluginInfo]),
    },
)

def _impl(ctx: AnalysisContext) -> list[Provider]:
    if ctx.attrs.bundled:
        # Bundled toolchains analyze features with the `antlir2` binary
        # itself; there are no plugin files to load.
        analyze_feature = RunInfo(args = cmd_args(ctx.attrs.antlir2[RunInfo], "analyze-feature"))
    else:
        analyze_feature = ctx.attrs.analyze_feature[RunInfo]
    feature_plugins = {str(plugin.label.raw_target()): plugin[FeaturePluginInfo] for plugin in ctx.attrs.feature_plugins}
    sub_targets = {
        "analyze": [ctx.attrs.analyze_feature[DefaultInfo], ctx.attrs.analyze_feature[RunInfo]],
        "antlir2": [ctx.attrs.antlir2[DefaultInfo], ctx.attrs.antlir2[RunInfo]],
    }
    for label, info in feature_plugins.items():
        sub_targets["plugins/" + label] = [DefaultInfo(info.plugin, sub_targets = {"libs": [DefaultInfo(info.libs)]})]
    return [
        DefaultInfo(sub_targets = sub_targets),
        ctx.attrs.antlir2[RunInfo],
        Antlir2ToolchainInfo(
            analyze_feature = analyze_feature,
            antlir2 = ctx.attrs.antlir2[RunInfo],
            bundled = ctx.attrs.bundled,
            feature_plugins = feature_plugins,
        ),
    ]

antlir2_toolchain = rule(
    impl = _impl,
    attrs = {
        "analyze_feature": attrs.exec_dep(providers = [RunInfo]),
        "antlir2": attrs.exec_dep(providers = [RunInfo]),
        "bundled": attrs.bool(default = False),
        "feature_plugins": attrs.list(attrs.exec_dep(providers = [FeaturePluginInfo]), default = []),
    },
    is_toolchain_rule = True,
    doc = "An antlir2 toolchain: the `antlir2` binary, the feature-analysis binary and the feature plugin implementations.",
)

# Builtin feature plugins shipped with antlir2 itself. Third-party and
# test-only features keep flowing to layers through
# `FeaturePluginPluginKind`; only the plugins the toolchain owns live here.
_OSS_PLUGINS = [
    "antlir//antlir/antlir2/features/apt:apt",
    "antlir//antlir/antlir2/features/clone:clone",
    "antlir//antlir/antlir2/features/dot_meta:dot_meta",
    "antlir//antlir/antlir2/features/ensure_dir_exists:ensure_dir_exists",
    "antlir//antlir/antlir2/features/extract:extract",
    "antlir//antlir/antlir2/features/genrule:genrule",
    "antlir//antlir/antlir2/features/group:group",
    "antlir//antlir/antlir2/features/hardlink:hardlink",
    "antlir//antlir/antlir2/features/install:install",
    "antlir//antlir/antlir2/features/mount:mount",
    "antlir//antlir/antlir2/features/oci/oci_cmd:oci_cmd",
    "antlir//antlir/antlir2/features/oci/oci_env:oci_env",
    "antlir//antlir/antlir2/features/oci/oci_exposed_port:oci_exposed_port",
    "antlir//antlir/antlir2/features/oci/oci_label:oci_label",
    "antlir//antlir/antlir2/features/oci/oci_stop_signal:oci_stop_signal",
    "antlir//antlir/antlir2/features/oci/oci_user:oci_user",
    "antlir//antlir/antlir2/features/oci/oci_volume:oci_volume",
    "antlir//antlir/antlir2/features/oci/oci_working_dir:oci_working_dir",
    "antlir//antlir/antlir2/features/remove:remove",
    "antlir//antlir/antlir2/features/requires:requires",
    "antlir//antlir/antlir2/features/rpm:rpm",
    "antlir//antlir/antlir2/features/symlink:symlink",
    "antlir//antlir/antlir2/features/tarball:tarball",
    "antlir//antlir/antlir2/features/user:user",
    "antlir//antlir/antlir2/features/usermod:usermod",
]

_FB_PLUGINS = (
    [
        "antlir//antlir/antlir2/features/facebook/chef_solo:bootstrap",
        "antlir//antlir/antlir2/features/facebook/chef_solo:chef_solo",
        "antlir//antlir/antlir2/features/facebook/chef_solo:package_manager",
        "antlir//antlir/antlir2/features/facebook/chef_solo/json_recipes:json_recipes",
        "antlir//antlir/antlir2/features/facebook/container:buck_only_feature",
        "antlir//antlir/antlir2/features/facebook/fbpkg_builder:fbpkg_builder",
        "antlir//antlir/antlir2/features/facebook/fbpkg_install:fbpkg_install",
        "antlir//antlir/antlir2/features/facebook/fetch_fbpkg_mount:fetch_fbpkg_mount",
    ]
    if is_facebook
    else []
)

# Every builtin plugin target, for consumers that need the plugin
# files themselves (the source toolchain above, the msdk archive).
ANTLIR2_PLUGIN_TARGETS = _OSS_PLUGINS + _FB_PLUGINS

def antlir2_toolchains():
    """Define the `antlir2` toolchain alias and its source-built toolchain."""
    antlir2_toolchain(
        name = "antlir2-source",
        analyze_feature = select({
            "DEFAULT": "antlir//antlir/antlir2/antlir2_depgraph_if:analyze",
            "antlir//antlir/antlir2/cfg:feature_plugins[bundled]": "antlir//antlir/antlir2/antlir2:antlir2",
        }),
        antlir2 = "antlir//antlir/antlir2/antlir2:antlir2",
        bundled = select({
            "DEFAULT": False,
            "antlir//antlir/antlir2/cfg:feature_plugins[bundled]": True,
        }),
        feature_plugins = select({
            "DEFAULT": _OSS_PLUGINS + _FB_PLUGINS,
            "antlir//antlir/antlir2/cfg:feature_plugins[bundled]": [],
        }),
        visibility = ["PUBLIC"],
    )
    toolchain_alias(
        name = "antlir2",
        actual = ":antlir2-source",
        visibility = ["PUBLIC"],
    )
