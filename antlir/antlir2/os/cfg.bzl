# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/bzl/flavor:registry.bzl", "flavors_registry")
load("//antlir/bzl:internal_external.bzl", "internal_external", "is_facebook")
load(":defs.bzl", "OsVersionInfo")
load(":oses.bzl", "OSES")

_OS_REFS = (
    {"os." + os.name: os.target for os in OSES}
    | {
        "flavors": flavors_registry(),
        "os_constraint": "antlir//antlir/antlir2/os:os",
        "os_family_constraint": "antlir//antlir/antlir2/os/family:family",
        "package_manager_constraint": "antlir//antlir/antlir2/os/package_manager:package_manager",
    }
    | internal_external(
        fb = {
            "rou_constraint": "antlir//antlir/antlir2/os/facebook:rou",  # @
        },
        oss = {},
    )
)

def os_transition_refs():
    return _OS_REFS

def _set_flavor(constraints, registry, name: str):
    # A bridge while the old transitions still configure images: the
    # registry the repo configured may not carry this OS at all, in which
    # case the flavor stays none rather than failing the transition.
    flavor = registry[DefaultInfo].sub_targets.get(name)
    if flavor:
        value = flavor[ConstraintValueInfo]
        constraints[value.setting.label] = value

def flavor_transition(*, default_flavor: str, constraints, refs: struct, overwrite: bool = False):
    """Configure for a flavor in this repo's registry, by registry name.

    Core doesn't know these names in advance, so an unknown one fails here
    with the registry it was looked up in rather than silently building
    with none.
    """
    registry = refs.flavors
    configuration = registry[DefaultInfo].sub_targets.get(default_flavor + "/configuration")
    if not configuration:
        fail("flavor '{}' is not in the registry at {}".format(default_flavor, registry.label.raw_target()))
    setting = registry[ConstraintSettingInfo]
    if overwrite or setting.label not in constraints:
        constraints.update(configuration[ConfigurationInfo].constraints)
    return constraints

def os_transition(*, default_os: str, constraints, refs: struct, overwrite: bool = False):
    os = getattr(refs, "os." + default_os)[OsVersionInfo]
    os_constraint = os.constraint[ConstraintValueInfo]
    family = os.family[ConstraintValueInfo]
    package_manager = os.package_manager[ConstraintValueInfo]

    if overwrite or os_constraint.setting.label not in constraints:
        constraints[os_constraint.setting.label] = os_constraint
        constraints[family.setting.label] = family
        constraints[package_manager.setting.label] = package_manager
        _set_flavor(constraints, refs.flavors, default_os)

    return constraints

def _remove_os_transition_impl(platform, refs):
    constraints = platform.configuration.constraints
    constraints.pop(refs.os_constraint[ConstraintSettingInfo].label, None)
    constraints.pop(refs.os_family_constraint[ConstraintSettingInfo].label, None)
    constraints.pop(refs.flavors[ConstraintSettingInfo].label, None)
    if is_facebook:
        constraints.pop(refs.rou_constraint[ConstraintSettingInfo].label, None)
    return PlatformInfo(
        label = platform.label,
        configuration = ConfigurationInfo(
            constraints = constraints,
            values = platform.configuration.values,
        ),
    )

remove_os_transition = transition(
    impl = _remove_os_transition_impl,
    refs = _OS_REFS,
)

def _set_default_os_if_unconfigured(ctx: AnalysisContext) -> list[Provider]:
    default_os = ctx.attrs.default_os
    registry = ctx.attrs._flavors

    def _transition_impl_with_refs(platform: PlatformInfo) -> PlatformInfo:
        os = default_os[OsVersionInfo]
        os_constraint = os.constraint[ConstraintValueInfo]
        family = os.family[ConstraintValueInfo]
        package_manager = os.package_manager[ConstraintValueInfo]

        constraints = platform.configuration.constraints

        if os_constraint.setting.label not in constraints:
            constraints[os_constraint.setting.label] = os_constraint
            constraints[family.setting.label] = family
            constraints[package_manager.setting.label] = package_manager
            _set_flavor(constraints, registry, default_os.label.name)

        return PlatformInfo(
            label = platform.label,
            configuration = ConfigurationInfo(
                constraints = constraints,
                values = platform.configuration.values,
            ),
        )

    return [
        DefaultInfo(),
        TransitionInfo(
            impl = _transition_impl_with_refs,
        ),
    ]

set_default_os_if_unconfigured = rule(
    impl = _set_default_os_if_unconfigured,
    attrs = {
        "default_os": attrs.dep(),
        "_flavors": attrs.default_only(attrs.dep(default = flavors_registry())),
    },
    is_configuration_rule = True,
)
