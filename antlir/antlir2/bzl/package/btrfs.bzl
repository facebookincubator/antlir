# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/appliance_vm:defs.bzl", "ApplianceVmInfo")
load("//antlir/antlir2/bzl:types.bzl", "BuildApplianceInfo", "LayerInfo")
load("//antlir/antlir2/bzl/image:cfg.bzl", "cfg_attrs")
load("//antlir/antlir2/bzl/package:cfg.bzl", "package_cfg")
load(":attrs.bzl", "default_attrs")
load(":disk_image.bzl", "DiskImage")
load(":gpt.bzl", "GptPartitionSource")
load(":macro.bzl", "package_macro")

def _impl(ctx: AnalysisContext) -> list[Provider]:
    package = ctx.actions.declare_output("image.btrfs", has_content_based_path = False)
    build_appliance = ctx.attrs.build_appliance

    spec_file = ctx.actions.declare_output("spec.json", has_content_based_path = False)
    spec = ctx.actions.write_json(
        spec_file,
        {
            "btrfs": {
                "build_appliance": build_appliance[BuildApplianceInfo].dir,
                "compression_level": ctx.attrs.compression_level,
                "default_subvol": ctx.attrs.default_subvol,
                "free_mb": ctx.attrs.free_mb,
                "label": ctx.attrs.label,
                "metadata_profile": ctx.attrs.metadata_profile,
                "seed_device": ctx.attrs.seed_device,
                "size_mb": ctx.attrs.size_mb,
                "subvols": {
                    path: {
                        "layers": [subvol["layer"][LayerInfo].contents.subvol_symlink]
                        if ctx.attrs._working_format == "btrfs"
                        else subvol["layer"][LayerInfo].contents.cad_stack,
                        "writable": subvol.get("writable") or False,
                    }
                    for path, subvol in ctx.attrs.subvols.items()
                },
            }
        },
        with_inputs = True,
        has_content_based_path = False,
    )

    ctx.actions.run(
        cmd_args(
            "sudo" if not ctx.attrs._rootless else cmd_args(),
            ctx.attrs._antlir2_packager[RunInfo],
            cmd_args(spec, format = "--spec={}"),
            cmd_args(ctx.attrs._working_format, format = "--working-format={}"),
            cmd_args(package.as_output(), format = "--out={}"),
            "--rootless" if ctx.attrs._rootless else cmd_args(),
        ),
        # btrfs subvolumes can only exist locally, and there is no sudo on RE
        local_only = (ctx.attrs._working_format == "btrfs") or (not ctx.attrs._rootless),
        category = "antlir2_package",
        identifier = "btrfs",
    )

    return [
        DefaultInfo(package, sub_targets = {"spec": [DefaultInfo(spec_file, other_outputs = [spec])]}),
        GptPartitionSource(src = package),
        DiskImage(src = package),
    ]

_btrfs = rule(
    impl = _impl,
    attrs = {
        "appliance_vm": attrs.default_only(attrs.exec_dep(providers = [ApplianceVmInfo], default = "antlir//antlir/antlir2/appliance_vm:appliance_vm")),
        "compression_level": attrs.int(default = 3),
        # used by transition
        "default_subvol": attrs.option(attrs.string(), default = None),
        "free_mb": attrs.option(attrs.int(), default = None),
        "label": attrs.option(attrs.string(), default = None),
        "labels": attrs.list(attrs.string(), default = []),
        "metadata_profile": attrs.option(
            attrs.enum(["single", "dup"]),
            default = None,
            doc = "Metadata block group profile. Defaults to mkfs.btrfs's choice (dup on a single device).",
        ),
        "seed_device": attrs.bool(default = False),
        "size_mb": attrs.option(
            attrs.int(),
            default = None,
            doc = "Total filesystem size; the free space is whatever the contents leave. The build fails if the contents don't fit. Mutually exclusive with free_mb.",
        ),
        "subvols": attrs.option(
            attrs.dict(
                attrs.string(doc = "subvol name"),
                attrs.dict(
                    attrs.string(),
                    attrs.option(
                        attrs.one_of(
                            attrs.dep(providers = [LayerInfo]),
                            attrs.bool(),
                        ),
                    ),
                    doc = "BtrfsSubvol()",
                ),
            ),
            default = None,
        ),
    }
    | cfg_attrs()
    | default_attrs,
    cfg = package_cfg,
)

btrfs = package_macro(_btrfs)

def BtrfsSubvol(layer: str | Select, writable: bool | None = None):
    return {
        "layer": layer,
        "writable": writable,
    }
