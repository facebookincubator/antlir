# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/antlir2_rootless:cfg.bzl", "rootless_cfg")
load("//antlir/antlir2/bzl:types.bzl", "LayerInfo")
load("//antlir/antlir2/bzl/image:cfg.bzl", "build_appliance_refs", "build_appliance_transition", "cfg_attrs")
load("//antlir/bzl:oss_shim.bzl", fb_cfg_attrs = "empty_dict", fb_refs = "empty_dict", fb_transition = "ret_none") # @oss-enable
# @oss-disable[end= ]: load("//antlir/antlir2/bzl/image/facebook:fb_cfg.bzl", "fb_refs", "fb_transition")
load("//antlir/antlir2/cfg/systemd:defs.bzl", "systemd_cfg")
load("//antlir/antlir2/os:cfg.bzl", "flavor_transition", "os_transition", "os_transition_refs")
load("//antlir/bzl:internal_external.bzl", "is_facebook")

# Let the layer be configured by the same configuration attrs in image.layer
layer_attrs = {
    "layer": attrs.dep(providers = [LayerInfo]),
} | cfg_attrs()

def _package_cfg_impl(platform: PlatformInfo, refs: struct, attrs: struct) -> PlatformInfo:
    constraints = platform.configuration.constraints

    if attrs.default_flavor:
        constraints = flavor_transition(
            default_flavor = attrs.default_flavor,
            refs = refs,
            constraints = constraints,
            overwrite = False,
        )
    elif attrs.default_os:
        constraints = os_transition(
            default_os = attrs.default_os,
            refs = refs,
            constraints = constraints,
        )

    constraints = rootless_cfg.transition(
        refs = refs,
        attrs = attrs,
        constraints = constraints,
        overwrite = True,
    )
    constraints = systemd_cfg.transition(
        constraints = constraints,
        refs = refs,
        attrs = attrs,
    )

    if is_facebook:
        constraints = fb_transition(
            refs,
            attrs,
            constraints,
            set_rou_if_missing = False,
        )

    # A package never inherits a layer's explicit appliance: `package.deb`
    # runs the flavor's, even when a bootstrapping layer installs the deb
    constraints = build_appliance_transition(constraints = constraints, refs = refs, explicit = False)

    working_format_setting = refs.working_format[ConstraintSettingInfo]
    if attrs.working_format:
        constraint = refs.working_format[DefaultInfo].sub_targets.get(attrs.working_format)
        if not constraint:
            fail("Invalid working_format: " + attrs.working_format)
        constraints[working_format_setting.label] = constraint[ConstraintValueInfo]

    exec_mode_setting = refs.exec_mode[ConstraintSettingInfo]
    if attrs.exec_mode and exec_mode_setting.label not in constraints:
        constraint = refs.exec_mode[DefaultInfo].sub_targets.get(attrs.exec_mode)
        if not constraint:
            fail("Invalid exec_mode: " + attrs.exec_mode)
        constraints[exec_mode_setting.label] = constraint[ConstraintValueInfo]

    label = platform.label

    # if we made any changes, change the label
    if constraints != platform.configuration.constraints:
        label = "antlir2//packaged_transitioned_platform"

    return PlatformInfo(
        label = label,
        configuration = ConfigurationInfo(
            constraints = constraints,
            values = platform.configuration.values,
        ),
    )

package_cfg = transition(
    impl = _package_cfg_impl,
    refs = os_transition_refs()
    | build_appliance_refs
    | {
        "arch.aarch64": "ovr_config//cpu/constraints:arm64",
        "arch.x86_64": "ovr_config//cpu/constraints:x86_64",
        "exec_mode": "antlir//antlir/antlir2/cfg:exec_mode",
        "working_format": "antlir//antlir/antlir2/cfg:working_format",
    }
    | (
        # @oss-disable[end= ]: fb_refs
        {} # @oss-enable
    )
    | rootless_cfg.refs
    | systemd_cfg.refs,
    attrs = cfg_attrs().keys(),
)
