# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/bzl:build_phase.bzl", "BuildPhase")
load("//antlir/antlir2/bzl:layer_contents.bzl", _LayerContents = "LayerContents")
load("//antlir/antlir2/bzl/image:mount_types.bzl", "mount_record")
load("//antlir/antlir2/features:feature_info.bzl", "feature_record")

FeatureInfo = provider(
    fields = [
        # Transitive set of feature records deserializable by Antlir tools
        "features",
    ]
)

FlavorInfo = provider(
    fields = [
        "label",  # The buck label for this flavor
        "package_manager_info",  # FlavorPackageManagerInfo: the flavor's package manager, if it has one
    ]
)

FlavorDnfInfo = provider(
    fields = [
        "default_excluded_rpms",  # The default set of rpms to exclude from all operations
        "default_extra_repo_set",  # The default set of extra dnf repos available to images of this flavor
        "default_repo_set",  # The default set of main dnf repos available to images of this flavor
        "default_versionlock",  # JSON file mapping package name -> EVRA
    ]
)

FlavorAptInfo = provider(
    fields = [
        "default_suite",  # Dependency providing DebSuiteInfo or DebSuiteSetInfo, as apt features take a suite
    ]
)

# Starlark's version of a union. The flavor rule sets the field for the
# flavor's package manager and leaves the others None, so at most one field
# is ever set. A flavor with no package manager, like `none`, leaves them
# all None.
FlavorPackageManagerInfo = record(
    dnf = field(FlavorDnfInfo | None, default = None),
    apt = field(FlavorAptInfo | None, default = None),
)

def require_flavor_dnf_info(flavor_info: FlavorInfo | None, what: str) -> FlavorDnfInfo:
    if flavor_info and flavor_info.package_manager_info.dnf:
        return flavor_info.package_manager_info.dnf
    fail(
        "{} requires a dnf flavor, but this layer's flavor is {}".format(
            what,
            flavor_info.label.raw_target() if flavor_info else "not set",
        )
    )

def require_flavor_apt_info(flavor_info: FlavorInfo | None, what: str) -> FlavorAptInfo:
    if flavor_info and flavor_info.package_manager_info.apt:
        return flavor_info.package_manager_info.apt
    fail(
        "{} requires an apt flavor, but this layer's flavor is {}".format(
            what,
            flavor_info.label.raw_target() if flavor_info else "not set",
        )
    )

# defined apart so that mount_types.bzl, which this loads, can use it too
LayerContents = _LayerContents

LayerInfo = provider(
    fields = {
        "contents": LayerContents,
        # Database managed by antlir2_facts
        "facts_db": Artifact,
        # List of all feature analyses
        "features": list[feature_record | typing.Any],
        # dep on the flavor this layer was built with
        "flavor": Dependency,
        # Label that originally created this layer
        "label": Label,
        # List of mount features
        "mounts": list[mount_record | typing.Any],
        # Dependency for the parent of the layer, if one exists
        "parent": Dependency | None,
        # LayerContents broken out by all the internal phases (for packages that
        # support incremental outputs)
        "phase_contents": list[(BuildPhase | typing.Any, LayerContents | typing.Any)],
        # Extra data that can be added by individual features and gets carried
        # across the dependency chain to child layers
        "supplements": dict[str, typing.Any],
    },
)

BuildApplianceInfo = provider(
    fields = {
        # For Build Appliance images, exact ownership and other fs metadata (aside
        # from executable bits, which RE will preserve) doesn't matter, so we can
        # directly use a plain directory as the build appliance.
        "dir": Artifact,
    }
)

# The flavor's build appliance travels as a buck plugin, like the feature
# implementations: the flavor declares it with `attrs.plugin_dep()`, deps on
# the flavor pull it up the configured graph, and a rule that sets
# `uses_plugins = [BuildAppliancePluginKind]` gets it back as an exec dep of
# its own. An `attrs.exec_dep()` can't do this, because the exec
# configuration it resolves the flavor in doesn't carry the OS constraints
# that the flavor `select`s need.
BuildAppliancePluginKind = plugins.kind()

def build_appliance_from_plugins(ctx: AnalysisContext) -> BuildApplianceInfo | None:
    """The one build appliance this target's deps brought it, if any."""
    appliances = ctx.plugins[BuildAppliancePluginKind] if BuildAppliancePluginKind in ctx.plugins else []
    if not appliances:
        return None
    if len(appliances) > 1:
        fail(
            "{}: deps brought more than one build appliance ({})".format(
                ctx.label.raw_target(),
                [str(appliance.label.raw_target()) for appliance in appliances],
            )
        )
    return appliances[0][BuildApplianceInfo]

def require_build_appliance(ctx: AnalysisContext, what: str) -> BuildApplianceInfo:
    build_appliance = build_appliance_from_plugins(ctx)
    if not build_appliance:
        fail("{}: {} requires a build appliance, but no dep brought one".format(ctx.label.raw_target(), what))
    return build_appliance
