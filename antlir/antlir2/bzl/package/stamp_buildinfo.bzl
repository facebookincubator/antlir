# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/bzl:platform.bzl", "rule_with_default_target_platform")
load("//antlir/antlir2/bzl:types.bzl", "LayerInfo")
load("//antlir/antlir2/bzl/feature:feature.bzl", "shared_features_attrs")
load("//antlir/antlir2/bzl/image:cfg.bzl", "attrs_selected_by_cfg")
load("//antlir/antlir2/bzl/image:layer.bzl", "layer_anon_rule")
load("//antlir/antlir2/features:defs.bzl", "FeaturePluginInfo", "FeaturePluginPluginKind")
load("//antlir/antlir2/toolchain:defs.bzl", "Antlir2ToolchainInfo", "antlir2_anon_attrs")

def _impl(ctx: AnalysisContext) -> Promise:
    return ctx.actions.anon_target(
        layer_anon_rule,
        {
            "antlir2": ctx.attrs._antlir2_toolchain,
            "name": str(ctx.label.raw_target()),
            "parent_layer": ctx.attrs.layer,
            "_feature_features": [ctx.attrs._dot_meta_feature],
            "_plugins": ctx.attrs._plugins,
            "_run_container": ctx.attrs._run_container,
        }
        | {k: getattr(ctx.attrs, k) for k in attrs_selected_by_cfg},
    ).promise.map(lambda l: [l[LayerInfo], l[DefaultInfo]])

_attrs = (
    {
        "layer": attrs.dep(providers = [LayerInfo]),
        "_antlir2_toolchain": attrs.toolchain_dep(default = "antlir//antlir/antlir2/toolchain:antlir2", providers = [Antlir2ToolchainInfo]),
        "_dot_meta_feature": attrs.dep(default = "antlir//antlir/antlir2/bzl/package:dot-meta", pulls_plugins = [FeaturePluginPluginKind]),
        "_plugins": attrs.list(
            attrs.dep(providers = [FeaturePluginInfo]),
            default = [],
            doc = "Used as a way to pass plugins to anon layer targets",
        ),
        "_run_container": attrs.exec_dep(default = "antlir//antlir/antlir2/container_subtarget:run"),
    }
    | {"_feature_" + key: val for key, val in shared_features_attrs.items()}
    | attrs_selected_by_cfg
)

stamp_buildinfo_rule = rule(
    impl = _impl,
    attrs = _attrs,
    doc = """
    Stamp build info into a layer that is about to be packaged up.
    """,
    # Because this can instantiate an implicit layer, it must also
    # depend on the feature plugins
    uses_plugins = [FeaturePluginPluginKind],
)

# Packages stamp build info anonymously, so they need a variant whose
# toolchain arrives already resolved. See antlir2_anon_attrs.
stamp_buildinfo_anon_rule = rule(
    impl = _impl,
    attrs = antlir2_anon_attrs(_attrs),
    uses_plugins = [FeaturePluginPluginKind],
)

stamp_buildinfo = rule_with_default_target_platform(stamp_buildinfo_rule)
