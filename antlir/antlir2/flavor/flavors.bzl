# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

"""
A repo's flavor registry.

`flavors()` makes one configuration target that is the flavor constraint
for the repo, with a transition for each flavor, plus a bare `<registry>.configured`
alias that selects the flavor a target was configured with. Antlir core
finds the registry through `[antlir2] flavors` in the root .buckconfig, so
a consumer repo can register flavors antlir has never heard of.
"""

load("@prelude//cfg/exec_platform:marker.bzl", "get_exec_platform_marker")
load("@prelude//cfg/modifier:constraint_modifier_info.bzl", "make_constraint_modifier_info")
load("//antlir/bzl:build_defs.bzl", "alias")

def _transitions(flavor, configuration):
    transition_constraints = dict(configuration.constraints)
    transition_constraints[flavor.setting.label] = flavor

    def _apply(platform: PlatformInfo, *, overwrite: bool) -> PlatformInfo:
        constraints = dict(platform.configuration.constraints)

        # An absent flavor and an explicit none look the same to a select,
        # but not here: only the explicit one is in the dict, so a default
        # fills the first and leaves the second alone.
        if overwrite or flavor.setting.label not in constraints:
            constraints.update(transition_constraints)
        return PlatformInfo(
            label = platform.label,
            configuration = ConfigurationInfo(
                constraints = constraints,
                values = platform.configuration.values,
            ),
        )

    return struct(
        alias = lambda platform: _apply(platform, overwrite = True),
        layer = lambda platform: _apply(platform, overwrite = False),
    )

def _impl(ctx: AnalysisContext) -> list[Provider]:
    label = ctx.label.raw_target()

    # The same providers prelude constraint() gives, built from this
    # target's own attributes so the set stays closed where buck2 sees it.
    # constraint() itself can't do this, because its values are strings a
    # macro has to spell, while these come from resolved dependency labels.
    setting = ConstraintSettingInfo(
        label = label,
        default = ctx.attrs.flavor_labels["none"].raw_target().with_sub_target(),
    )
    exec_marker = ctx.attrs._exec_platform_marker[ConfigurationInfo]

    def _constraint_providers(flavor: ConstraintValueInfo) -> list[Provider]:
        return [
            DefaultInfo(),
            flavor,
            ConfigurationInfo(constraints = {label: flavor}, values = {}),
            make_constraint_modifier_info(
                constraint_value = flavor,
                key = label,
                execution_modifier = False,
                exec_platform_marker_configuration_info = exec_marker,
            ),
        ]

    sub_targets = {}
    for name, configuration in ctx.attrs.configurations.items():
        # Subtargets keep the short registry name that macros can spell,
        # while the value itself is the flavor's resolved label, however
        # the macro was given it.
        flavor = ConstraintValueInfo(
            setting = setting,
            label = ctx.attrs.flavor_labels[name].raw_target(),
        )
        transitions = _transitions(flavor, configuration[ConfigurationInfo])
        sub_targets[name] = _constraint_providers(flavor) + [TransitionInfo(impl = transitions.alias)]
        sub_targets[name + "/transition/alias"] = [TransitionInfo(impl = transitions.alias)]
        sub_targets[name + "/transition/layer"] = [TransitionInfo(impl = transitions.layer)]

        # Everything configuring a target for this flavor sets, for the
        # old cfg transitions that still read a default_flavor name. The
        # flavor subtarget above stays flavor-only, so selects on it
        # don't also have to match family or package manager.
        full = dict(configuration[ConfigurationInfo].constraints)
        full[label] = flavor
        sub_targets[name + "/configuration"] = [
            DefaultInfo(),
            ConfigurationInfo(constraints = full, values = {}),
        ]
    sub_targets["default"] = sub_targets["none"]
    return [
        DefaultInfo(sub_targets = sub_targets),
        setting,
    ]

_flavors = rule(
    impl = _impl,
    attrs = {
        "configurations": attrs.dict(attrs.string(), attrs.dep(providers = [ConfigurationInfo])),
        "flavor_labels": attrs.dict(attrs.string(), attrs.label()),
        "_exec_platform_marker": attrs.default_only(attrs.dep(default = get_exec_platform_marker(), providers = [ConfigurationInfo])),
    },
    is_configuration_rule = True,
)

def flavors(*, name: str, flavors: dict[str, str], **kwargs):
    """Register this repo's flavors by name.

    Each flavor needs the lean `<flavor>.cfg` target its macro creates,
    because a real flavor can't be analysed unbound: its repos and build
    appliance select on constraints that don't exist yet at that point.
    """
    if "none" in flavors:
        fail("`none` is reserved: antlir2's standard :none flavor is always in the registry")
    flavors = {"none": "antlir//antlir/antlir2/flavor:none"} | flavors
    _flavors(
        name = name,
        configurations = {flavor_name: label + ".cfg" for flavor_name, label in flavors.items()},
        flavor_labels = flavors,
        visibility = ["PUBLIC"],
        **kwargs,
    )

    # A bare alias rather than a subtarget, so the configured flavor keeps
    # its own providers and plugins instead of passing through a rule. A
    # branch that isn't chosen won't drag an x86_64-only flavor into an
    # aarch64 build, which is why the registry needs no architecture lists.
    alias(
        name = name + ".configured",
        actual = select({":{}[{}]".format(name, flavor_name): label for flavor_name, label in flavors.items()}),
        visibility = ["PUBLIC"],
    )
