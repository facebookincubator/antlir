# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load(
    "//antlir/antlir2/bzl:build_phase.bzl",
    "BuildPhase",  # @unused Used as type
)
load(
    "//antlir/antlir2/bzl:types.bzl",
    "LayerContents",  # @unused Used as type
    "LayerInfo",  # @unused Used as type
)
load("//antlir/antlir2/bzl/feature:feature.bzl", "as_json_for_depgraph")
load(
    "//antlir/antlir2/features:defs.bzl",
    "FeaturePluginInfo",  # @unused Used as type
)
load(
    "//antlir/antlir2/features:feature_info.bzl",
    "feature_record",  # @unused Used as type
)

def feature_instances(features: list[feature_record | typing.Any], phase: BuildPhase) -> list[struct]:
    """
    Return the deduped features in one phase, each with its instance id.

    The id is the feature's position in the phase's feature list (for
    example "compile/0"). It is the one identity both the depgraph and the
    layer rule use for a feature instance, so per-instance data (such
    as requested compile outputs) can be matched back to the exact
    feature that declared it, even when several features share a type
    or only some of them declare outputs.
    """
    instances = []
    seen = []
    for idx, feature in enumerate(features):
        # TODO(T177933397) completely identical features really should be banned
        # from a readability perspective, but for now we'll just dedupe them
        # here, before any analysis actions
        if feature in seen:
            continue
        seen.append(feature)
        instances.append(
            struct(
                feature = feature,
                id = "{}/{}".format(phase.value, idx),
                index = idx,
            )
        )
    return instances

def analyze_features(
    *,
    ctx: AnalysisContext,
    analyze_feature: RunInfo,
    bundled: bool,
    plugins: dict[str, FeaturePluginInfo | typing.Any],
    features: list[feature_record | typing.Any],
    identifier: str,
    phase: BuildPhase,
) -> list[Artifact]:
    analyzed_features = []
    for instance in feature_instances(features, phase):
        feature = instance.feature
        idx = instance.index

        # TODO: figure out how to make regrouped features (aka rpm) more general
        # / sane and move this analysis into the feature anon targets instead of
        # having to do it as part of the layer
        input = ctx.actions.write_json(
            ctx.actions.declare_output(
                identifier + "/features/" + phase.value,
                "{}[{}].json".format(feature.feature_type, idx),
                has_content_based_path = False,
            ),
            as_json_for_depgraph(feature, instance.id),
            with_inputs = True,
        )
        out = ctx.actions.declare_output(
            identifier + "/features/" + phase.value,
            "{}[{}].analyzed.json".format(feature.feature_type, idx),
            has_content_based_path = False,
        )

        if bundled:
            plugin_args = cmd_args()
        else:
            plugin = plugins[str(feature.plugin)]
            plugin_args = cmd_args(plugin.plugin, format = "--plugin={}", hidden = [plugin.libs])

        ctx.actions.run(
            cmd_args(
                analyze_feature,
                plugin_args,
                cmd_args(input, format = "--feature={}"),
                cmd_args(out.as_output(), format = "--out={}"),
            ),
            category = "antlir2_feature_analyze",
            identifier = "{}/{}[{}]".format(phase.value, feature.feature_type, idx),
        )
        analyzed_features.append(out)
    return analyzed_features

def build_depgraph(
    *,
    ctx: AnalysisContext,
    antlir2: RunInfo,
    analyze_feature: RunInfo,
    bundled: bool,
    plugins: dict[str, FeaturePluginInfo | typing.Any],
    parent: Artifact | None,
    features: list[feature_record | typing.Any],
    extend_facts: list[Artifact],
    identifier: str,
    phase: BuildPhase,
) -> (Artifact, Artifact):
    db_output = ctx.actions.declare_output(identifier, "depgraph", has_content_based_path = False)
    topo_features = ctx.actions.declare_output(identifier, "topo_features.json", has_content_based_path = False)

    analyzed_features = analyze_features(
        ctx = ctx,
        analyze_feature = analyze_feature,
        bundled = bundled,
        plugins = plugins,
        features = features,
        identifier = identifier,
        phase = phase,
    )

    analyzed_features_json = ctx.actions.declare_output(identifier, "analyzed_features.json", has_content_based_path = False)
    analyzed_features_json = ctx.actions.write_json(
        analyzed_features_json,
        analyzed_features,
        with_inputs = True,
    )

    ctx.actions.run(
        cmd_args(
            antlir2,
            "depgraph",
            cmd_args(analyzed_features_json, format = "--features={}"),
            cmd_args(parent, format = "--parent={}") if parent else cmd_args(),
            cmd_args(extend_facts, format = "--extend-facts={}"),
            cmd_args(db_output.as_output(), format = "--db-out={}"),
            cmd_args(topo_features.as_output(), format = "--topo-features-out={}"),
        ),
        category = "antlir2_depgraph",
        identifier = identifier,
        env = {
            "RUST_LOG": "antlir2=trace",
        },
    )
    return db_output, topo_features
