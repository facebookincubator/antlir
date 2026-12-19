# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/bzl:layer_arg.bzl", "layer_arg")
load("//antlir/antlir2/bzl:types.bzl", "BuildApplianceInfo", "LayerInfo")
load("//antlir/antlir2/bzl/image:cfg.bzl", "attrs_selected_by_cfg")
load("//antlir/antlir2/features:defs.bzl", "FeaturePluginPluginKind")
load("//antlir/buck2/bzl:ensure_single_output.bzl", "ensure_single_output")
load("//antlir/bzl:internal_external.bzl", "internal_external")
load(":attrs.bzl", "common_attrs", "default_attrs")
load(":btrfs.bzl", "btrfs")
load(":cfg.bzl", "package_cfg")
load(":deb.bzl", "deb")
load(":disk_image.bzl", "DiskImage")
load(":dm_verity.bzl", "dm_verity")
load(":gpt.bzl", "GptPartitionSource", "gpt")
load(":macro.bzl", "package_macro")
load(":qcow2.bzl", "qcow2")
load(":rpm.bzl", "rpm")
load(":sendstream.bzl", "sendstream_v2")
load("//antlir/antlir2/toolchain:defs.bzl", "antlir2_anon_attrs")
load(":stamp_buildinfo.bzl", "stamp_buildinfo_anon_rule")
load(":unprivileged_dir.bzl", "unprivileged_dir")

def _generic_impl_with_layer(
    layer: [Dependency, ProviderCollection],
    *,
    ctx: AnalysisContext,
    format: str,
    rule_attr_keys: list[str],
    can_be_partition: bool,
    is_dir: bool,
    sudo: bool,
    force_extension: str | None,
    uses_build_appliance: bool,
) -> list[Provider]:
    build_appliance = ctx.attrs.build_appliance

    output_name = ctx.attrs.out or ctx.label.name
    if force_extension and not output_name.endswith("." + force_extension):
        output_name += "." + force_extension

    package = ctx.actions.declare_output(output_name, dir = is_dir, has_content_based_path = False)
    spec_opts = {}
    if uses_build_appliance:
        spec_opts["build_appliance"] = build_appliance[BuildApplianceInfo].dir
    for key in rule_attr_keys:
        val = getattr(ctx.attrs, key)
        if isinstance(val, Dependency):
            if RunInfo in val:
                val = val[RunInfo]
            else:
                val = ensure_single_output(val)
        spec_opts[key] = val

    spec = ctx.actions.write_json(
        "spec.json",
        {format: spec_opts},
        with_inputs = True,
        has_content_based_path = False,
    )
    ctx.actions.run(
        cmd_args(
            cmd_args("sudo", "--preserve-env=TMPDIR") if (sudo and not ctx.attrs._rootless) else cmd_args(),
            ctx.attrs._antlir2_packager[RunInfo],
            cmd_args(spec, format = "--spec={}"),
            cmd_args(ctx.attrs._working_format, format = "--working-format={}"),
            layer_arg(layer[LayerInfo].contents, ctx.attrs._working_format, "--layer"),
            "--dir" if is_dir else cmd_args(),
            cmd_args(package.as_output(), format = "--out={}"),
            "--rootless" if ctx.attrs._rootless else cmd_args(),
        ),
        local_only = ctx.attrs._working_format == "btrfs",
        category = "antlir2_package",
        identifier = format,
    )

    providers = [DefaultInfo(package)]
    if can_be_partition:
        providers.append(GptPartitionSource(src = package))
        providers.append(DiskImage(src = package))
    return providers

def _generic_impl(
    ctx: AnalysisContext,
    format: str,
    rule_attr_keys: list[str],
    can_be_partition: bool,
    is_dir: bool,
    sudo: bool,
    force_extension: str | None,
    uses_build_appliance: bool,
):
    if ctx.attrs.dot_meta:
        return ctx.actions.anon_target(
            stamp_buildinfo_anon_rule,
            {
                "layer": ctx.attrs.layer,
                "name": str(ctx.label.raw_target()),
                "_antlir2_toolchain": ctx.attrs._antlir2_toolchain,
                "_dot_meta_feature": ctx.attrs._dot_meta_feature,
                "_plugins": ctx.attrs._plugins + (ctx.plugins[FeaturePluginPluginKind] if FeaturePluginPluginKind in ctx.plugins else []),
                "_run_container": ctx.attrs._run_container,
            }
            | {k: getattr(ctx.attrs, k) for k in attrs_selected_by_cfg if k != "build_appliance"}
            | {
                "build_appliance": ctx.attrs._layer_build_appliance,
            },
        ).promise.map(
            partial(
                _generic_impl_with_layer,
                ctx = ctx,
                format = format,
                rule_attr_keys = rule_attr_keys,
                can_be_partition = can_be_partition,
                is_dir = is_dir,
                sudo = sudo,
                force_extension = force_extension,
                uses_build_appliance = uses_build_appliance,
            )
        )
    else:
        return _generic_impl_with_layer(
            layer = ctx.attrs.layer,
            ctx = ctx,
            format = format,
            rule_attr_keys = rule_attr_keys,
            can_be_partition = can_be_partition,
            is_dir = is_dir,
            sudo = sudo,
            force_extension = force_extension,
            uses_build_appliance = uses_build_appliance,
        )

_SOURCE_DATE_EPOCH_ATTRS = {
    "source_date_epoch": attrs.option(
        attrs.int(),
        default = None,
        doc = "Clamp modification times to this, and number inodes from 1 with no device numbers",
    ),
}

# Create a new buck2 rule that implements a specific package format.
def _new_package_rule(
    *,
    format: str,
    rule_attrs: dict[str, Attr] = {},
    dot_meta: bool = True,
    can_be_partition: bool = False,
    is_dir: bool = False,
    sudo: bool = False,
    force_extension: str | None = None,
    uses_build_appliance: bool = False,
    supports_source_date_epoch: bool = False,
):
    if supports_source_date_epoch:
        rule_attrs = rule_attrs | _SOURCE_DATE_EPOCH_ATTRS
    kwargs = {
        "attrs": default_attrs
        | common_attrs
        | rule_attrs
        | {
            "dot_meta": attrs.bool(default = dot_meta),
        },
        "impl": partial(
            _generic_impl,
            format = format,
            rule_attr_keys = list(rule_attrs.keys()),
            can_be_partition = can_be_partition,
            is_dir = is_dir,
            sudo = sudo,
            force_extension = force_extension,
            uses_build_appliance = uses_build_appliance,
        ),
    }
    return (
        rule(
            cfg = package_cfg,
            # Because this can instantiate an implicit layer, it must also
            # depend on the feature plugins
            uses_plugins = [FeaturePluginPluginKind],
            **kwargs,
        ),
        anon_rule(
            artifact_promise_mappings = {
                "package": lambda x: ensure_single_output(x),
            },
            # The compressed and xar packages build their uncompressed
            # package anonymously, passing the toolchain they resolved.
            **(kwargs | {"attrs": antlir2_anon_attrs(kwargs["attrs"])}),
        ),
    )

def _compressed_impl(ctx: AnalysisContext, uncompressed: typing.Callable, rule_attr_keys: list[str], compressor: str) -> list[Provider]:
    src = ctx.actions.anon_target(
        uncompressed,
        {key: getattr(ctx.attrs, key) for key in default_attrs.keys()}
        | {
            "layer": ctx.attrs.layer,
            "name": str(ctx.label.raw_target()),
            "out": "uncompressed",
            "_plugins": ctx.plugins[FeaturePluginPluginKind],
        }
        | {key: getattr(ctx.attrs, key) for key in rule_attr_keys}
        | ({"dot_meta": ctx.attrs.dot_meta} if ctx.attrs.dot_meta != None else {}),
    ).artifact("package")
    package = ctx.actions.declare_output(ctx.label.name, has_content_based_path = False)

    extra_hidden = []
    if compressor == "gzip":
        compress_cmd = cmd_args(
            'compressor="$(which pigz || which gzip)"',
            cmd_args(
                "$compressor",
                cmd_args(str(ctx.attrs.compression_level), format = "-{}"),
                src,
                cmd_args(package.as_output(), format = "--stdout > {}"),
                delimiter = " \\\n",
            ),
            delimiter = " \n",
        )
    elif compressor == "zstd":
        compress_cmd = cmd_args(
            "zstd",
            "--compress",
            cmd_args(str(ctx.attrs.compression_level), format = "-{}"),
            "-T0",  # we like threads
            src,
            cmd_args(package.as_output(), format = "--stdout > {}"),
            delimiter = " \\\n",
        )
    elif compressor == "lz4":
        lz4 = ensure_single_output(ctx.attrs._lz4) if ctx.attrs._lz4 != None else "lz4"
        if ctx.attrs._lz4 != None:
            extra_hidden.append(lz4)
        compress_cmd = cmd_args(
            lz4,
            "-l",  # Linux kernel legacy format for initramfs
            "-z",
            cmd_args(str(ctx.attrs.compression_level), format = "-{}"),
            "-c",
            src,
            cmd_args(package.as_output(), format = "> {}"),
            delimiter = " \\\n",
        )
    else:
        fail("unknown compressor '{}'".format(compressor))

    script = ctx.actions.write(
        "compress.sh",
        cmd_args(
            "#!/bin/sh",
            compress_cmd,
            delimiter = "\n",
        ),
        is_executable = True,
        has_content_based_path = False,
    )
    ctx.actions.run(
        cmd_args(
            "/bin/sh",
            script,
            hidden = [package.as_output(), src] + extra_hidden,
        ),
        category = "compress",
        identifier = compressor,
    )
    return [
        DefaultInfo(
            package,
            sub_targets = {
                "uncompressed": [DefaultInfo(src)],
            },
        )
    ]

def _new_compressed_package_rule(
    compressor: str, uncompressed: typing.Callable, default_compression_level: int, rule_attrs: dict[str, Attr] = {}, supports_source_date_epoch: bool = False
):
    if supports_source_date_epoch:
        rule_attrs = rule_attrs | _SOURCE_DATE_EPOCH_ATTRS
    return rule(
        impl = partial(
            _compressed_impl,
            uncompressed = uncompressed,
            rule_attr_keys = list(rule_attrs.keys()),
            compressor = compressor,
        ),
        attrs = default_attrs
        | common_attrs
        | rule_attrs
        | {
            "compression_level": attrs.int(default = default_compression_level),
            "dot_meta": attrs.option(attrs.bool(), default = None),
        }
        | (
            {
                "_lz4": internal_external(
                    fb = attrs.default_only(attrs.exec_dep(default = "fbcode//third-party-buck/projects/lz4:bin/lz4")),
                    oss = attrs.option(attrs.exec_dep(), default = None),
                ),
            }
            if compressor == "lz4"
            else {}
        ),
        cfg = package_cfg,
        # Because this can instantiate an implicit layer, it must also
        # depend on the feature plugins
        uses_plugins = [FeaturePluginPluginKind],
    )

_cpio, _cpio_anon = _new_package_rule(
    format = "cpio",
    sudo = True,
    uses_build_appliance = True,
    supports_source_date_epoch = True,
)

_cpio_gz = _new_compressed_package_rule(
    default_compression_level = 3,
    uncompressed = _cpio_anon,
    compressor = "gzip",
    supports_source_date_epoch = True,
)

_cpio_zst = _new_compressed_package_rule(
    default_compression_level = 15,
    uncompressed = _cpio_anon,
    compressor = "zstd",
    supports_source_date_epoch = True,
)

_cpio_lz4 = _new_compressed_package_rule(
    default_compression_level = 12,
    uncompressed = _cpio_anon,
    compressor = "lz4",
    supports_source_date_epoch = True,
)

# @unused
_vfat, _vfat_anon = _new_package_rule(
    rule_attrs = {
        "fat_size": attrs.option(attrs.int(), default = None),
        "label": attrs.option(attrs.string(), default = None),
        "sector_size": attrs.int(default = 4096),
        "size_mb": attrs.int(),
    },
    format = "vfat",
    sudo = True,
    can_be_partition = True,
    uses_build_appliance = True,
)

_squashfs, squashfs_anon = _new_package_rule(
    rule_attrs = {
        "align_bytes": attrs.option(
            attrs.int(), default = None, doc = "Round final image size up to nearest multiple of this many bytes, e.g. 0x200000 for pmem 2MiB alignment"
        ),
        "compressor": attrs.enum(["zstd", "gzip"], default = "zstd"),
        "force_gid": attrs.option(attrs.int(), default = None),
        "force_uid": attrs.option(attrs.int(), default = None),
    },
    format = "squashfs",
    can_be_partition = True,
    sudo = True,
    uses_build_appliance = True,
)

_tar, tar_anon = _new_package_rule(
    format = "tar",
    sudo = True,
    uses_build_appliance = True,
    force_extension = "tar",
    rule_attrs = {
        "preserve_xattrs": attrs.bool(default = True),
    },
)

_tar_gz = _new_compressed_package_rule(
    default_compression_level = 3,
    uncompressed = tar_anon,
    compressor = "gzip",
)

tar_zst_rule = _new_compressed_package_rule(
    default_compression_level = 15,
    uncompressed = tar_anon,
    compressor = "zstd",
)

# @unused
_ext3, _ext3_anon = _new_package_rule(
    format = "ext3",
    rule_attrs = {
        "align_bytes": attrs.option(
            attrs.int(), default = None, doc = "Round final image size up to nearest multiple of this many bytes, e.g. 0x200000 for pmem 2MiB alignment"
        ),
        "free_mb": attrs.int(
            default = 0,
            doc = "include at least this much free space in the image",
        ),
        "label": attrs.option(attrs.string(), default = None),
        "size_mb": attrs.option(
            attrs.int(),
            default = None,
            doc = "absolute size of the image",
        ),
    },
    can_be_partition = True,
    sudo = True,
    uses_build_appliance = True,
)

# @unused
_ext4, _ext4_anon = _new_package_rule(
    format = "ext4",
    rule_attrs = {
        "align_bytes": attrs.option(
            attrs.int(), default = None, doc = "Round final image size up to nearest multiple of this many bytes, e.g. 0x200000 for pmem 2MiB alignment"
        ),
        "fixed_metadata": attrs.bool(default = False, doc = "use a fixed timestamp and UUID for the image"),
        "free_mb": attrs.int(
            default = 0,
            doc = "include at least this much free space in the image",
        ),
        "label": attrs.option(attrs.string(), default = None),
        "size_mb": attrs.option(
            attrs.int(),
            default = None,
            doc = "absolute size of the image",
        ),
    },
    can_be_partition = True,
    sudo = True,
    uses_build_appliance = True,
)

# @unused
_erofs, _erofs_anon = _new_package_rule(
    format = "erofs",
    sudo = True,
    rule_attrs = {
        "compression": attrs.option(attrs.string(), default = None),
        "fixed_metadata": attrs.bool(default = False, doc = "use a fixed timestamp and UUID for the image"),
        "label": attrs.option(attrs.string(), default = None),
    },
    uses_build_appliance = True,
    can_be_partition = True,
)

# @unused
_cad_stack, _cad_stack_anon = _new_package_rule(
    format = "cad_stack",
    is_dir = True,
)

package = struct(
    btrfs = btrfs,
    cad_stack = package_macro(_cad_stack, always_rootless = True),
    cpio = package_macro(_cpio, supports_source_date_epoch = True),
    cpio_gz = package_macro(_cpio_gz, supports_source_date_epoch = True),
    cpio_lz4 = package_macro(_cpio_lz4, supports_source_date_epoch = True),
    cpio_zst = package_macro(_cpio_zst, supports_source_date_epoch = True),
    deb = deb,
    dm_verity = dm_verity,
    erofs = package_macro(_erofs),
    ext3 = package_macro(_ext3),
    ext4 = package_macro(_ext4),
    gpt = gpt,
    qcow2 = qcow2,
    rpm = rpm,
    sendstream_v2 = sendstream_v2,
    squashfs = package_macro(_squashfs),
    tar = package_macro(_tar),
    tar_gz = package_macro(_tar_gz),
    tar_zst = package_macro(tar_zst_rule),
    unprivileged_dir = unprivileged_dir,
    vfat = package_macro(_vfat),
)
