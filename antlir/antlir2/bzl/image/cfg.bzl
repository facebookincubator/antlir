# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

"""
This is a buck2 configuration transition that allows us to reconfigure the
target platform for an image based on user-provided attributes, possibly
distinct from the default target platform used by the `buck2 build`.
"""

load("//antlir/antlir2/antlir2_rootless:cfg.bzl", "rootless_cfg")
load("//antlir/antlir2/bzl:platform.bzl", "arch_select")
load("//antlir/antlir2/bzl:types.bzl", "BuildApplianceInfo", "FlavorInfo")
# @oss-disable[end= ]: load("//antlir/antlir2/bzl/image/facebook:fb_cfg.bzl", "fb_cfg_attrs", "fb_refs", "fb_transition")
load("//antlir/antlir2/cfg/llvm:defs.bzl", "llvm_cfg")
load("//antlir/antlir2/cfg/systemd:defs.bzl", "systemd_cfg")
load("//antlir/antlir2/os:cfg.bzl", "os_transition", "os_transition_refs")
load("//antlir/antlir2/os:oses.bzl", "OSES")
load("//antlir/antlir2/os/package_manager:defs.bzl", "package_manager_selected_attr")
load("//antlir/bzl:internal_external.bzl", "is_facebook")
load("//antlir/bzl:oss_shim.bzl", fb_cfg_attrs = "empty_dict", fb_refs = "empty_dict", fb_transition = "ret_none") # @oss-enable

def cfg_attrs():
    return (
        {
            "default_os": attrs.option(
                attrs.string(),
                default = None,
                doc = """
            Reconfigure the layer when no antlir2 os has been set yet, so that
            each intermediate layer can be passed to `buck build` and give a
            reasonable default.
            For more details, see:
            https://www.internalfb.com/intern/staticdocs/antlir2/docs/recipes/multi-os-images/
        """,
            ),
            "exec_mode": attrs.option(
                attrs.enum(["force-local", "force-remote", "prefer-local"]),
                default = None,
            ),
            "working_format": attrs.option(
                attrs.enum(["btrfs", "cad-stack"]),
                default = None,
                doc = "Underlying on-disk format for the layer build",
            ),
        }
        | (
            # @oss-disable[end= ]: fb_cfg_attrs
            {} # @oss-enable
        )
        | rootless_cfg.attrs
        | systemd_cfg.attrs
        | llvm_cfg.attrs
    )

attrs_selected_by_cfg = {
    "build_appliance": attrs.exec_dep(
        providers = [BuildApplianceInfo],
        default = select({os.select_key: os.build_appliance for os in OSES}),
    ),
    "flavor": attrs.dep(
        providers = [FlavorInfo],
        default = "antlir//antlir/antlir2/flavor:flavors[configured]",
    ),
    "_exec_mode": attrs.default_only(
        attrs.string(
            default = select({
                "DEFAULT": "prefer-local",
                "antlir//antlir/antlir2/cfg:exec_mode[force-local]": "force-local",
                "antlir//antlir/antlir2/cfg:exec_mode[force-remote]": "force-remote",
                "antlir//antlir/antlir2/cfg:exec_mode[prefer-local]": "prefer-local",
            }),
        )
    ),
    "_package_manager": package_manager_selected_attr,
    "_rootless": rootless_cfg.is_rootless_attr,
    "_selected_target_arch": attrs.default_only(
        attrs.string(
            default = arch_select(aarch64 = "aarch64", x86_64 = "x86_64"),
        )
    ),
    "_working_format": attrs.string(
        default = select({
            "DEFAULT": "btrfs",
            "antlir//antlir/antlir2/cfg:working_format[btrfs]": "btrfs",
            "antlir//antlir/antlir2/cfg:working_format[cad-stack]": "cad-stack",
        }),
    ),
}

def _impl(platform: PlatformInfo, refs: struct, attrs: struct) -> PlatformInfo:
    constraints = platform.configuration.constraints

    if attrs.default_os:
        # The rule transition to set the default antlir2 OS only happens if the
        # target has not been configured for a specific OS yet. This way the dep
        # transition takes precedence - in other words, the default_os attribute
        # of the leaf image being built is always respected and reconfigures all
        # layers along the parent_layer chain
        constraints = os_transition(
            default_os = attrs.default_os,
            refs = refs,
            constraints = constraints,
            overwrite = False,
        )

    # If there is still no package manager configuration, this means we're using
    # the old-style flavor inheritance mechanism which implies dnf
    package_manager_dnf = refs.package_manager_dnf[ConstraintValueInfo]
    if package_manager_dnf.setting.label not in constraints:
        constraints[package_manager_dnf.setting.label] = package_manager_dnf

    constraints = rootless_cfg.transition(refs = refs, attrs = attrs, constraints = constraints)
    constraints = systemd_cfg.transition(constraints = constraints, refs = refs, attrs = attrs, overwrite = False)
    constraints = llvm_cfg.transition(constraints = constraints, refs = refs, attrs = attrs, overwrite = True)

    if is_facebook:
        constraints = fb_transition(refs, attrs, constraints)

    working_format_setting = refs.working_format[ConstraintSettingInfo]
    if attrs.working_format and working_format_setting.label not in constraints:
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
        label = "antlir2//layer_transitioned_platform"

    return PlatformInfo(
        label = label,
        configuration = ConfigurationInfo(
            constraints = constraints,
            values = platform.configuration.values,
        ),
    )

layer_cfg = transition(
    impl = _impl,
    refs = {
        "exec_mode": "antlir//antlir/antlir2/cfg:exec_mode",
        "package_manager_constraint": "antlir//antlir/antlir2/os/package_manager:package_manager",
        "package_manager_dnf": "antlir//antlir/antlir2/os/package_manager:package_manager[dnf]",
        "working_format": "antlir//antlir/antlir2/cfg:working_format",
    }
    | (
        # @oss-disable[end= ]: fb_refs
        {} # @oss-enable
    )
    | os_transition_refs()
    | rootless_cfg.refs
    | systemd_cfg.refs
    | llvm_cfg.refs,
    attrs = cfg_attrs().keys(),
)
