# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("@prelude//utils:selects.bzl", "selects")
load("//antlir/antlir2/antlir2_error_handler:handler.bzl", "antlir2_error_handler")
load("//antlir/antlir2/antlir2_rootless:cfg.bzl", "rootless_cfg")
load("//antlir/antlir2/antlir2_rootless:package.bzl", "get_antlir2_rootless")
load("//antlir/antlir2/bzl:build_phase.bzl", "BuildPhase")
load("//antlir/antlir2/bzl:platform.bzl", "rule_with_default_target_platform")
load("//antlir/antlir2/bzl:types.bzl", "BuildAppliancePluginKind", "FlavorInfo", "LayerContents", "LayerInfo", "require_build_appliance")
load("//antlir/antlir2/bzl/flavor:registry.bzl", "configured_flavor_alias")
load("//antlir/antlir2/bzl/image:cfg.bzl", "attrs_selected_by_cfg", "cfg_attrs", "layer_cfg")
load("//antlir/antlir2/bzl/package:oci.bzl", "OciLayersInfo", "oci_arch")
load("//antlir/antlir2/os:oses.bzl", "OSES")
load("//antlir/bzl:internal_external.bzl", "internal_external")

PrebuiltImageInfo = provider(
    fields = [
        "format",  # format of the image file
        "source",  # source file of the image
    ]
)

def _receive_common_outputs(ctx: AnalysisContext) -> (Artifact, Artifact):
    subvol_symlink = ctx.actions.declare_output("subvol_symlink", has_content_based_path = False)
    facts_db = ctx.actions.declare_output("facts", has_content_based_path = False)
    return subvol_symlink, facts_db

# The initial-facts runnable for each package manager, if it has one. Each
# lives with its feature, because that feature's planner is what records
# package facts for everything antlir2 builds itself.
_package_facts_attr = attrs.default_only(
    attrs.option(
        attrs.exec_dep(),
        default = select({
            "//antlir/antlir2/os/package_manager:package_manager[apt]": "antlir//antlir/antlir2/features/apt:initial-facts",
            "//antlir/antlir2/os/package_manager:package_manager[dnf5]": "antlir//antlir/antlir2/features/rpm:initial-facts",
            "//antlir/antlir2/os/package_manager:package_manager[dnf]": "antlir//antlir/antlir2/features/rpm:initial-facts",
            "//antlir/antlir2/os/package_manager:package_manager[none]": None,
        }),
    )
)

# Only rpm's initial facts run an appliance, so only an rpm image pulls the
# flavor's plugin. An apt or package-manager-free image depends on none.
_build_appliance_flavor_attr = attrs.default_only(
    attrs.option(
        attrs.dep(
            providers = [FlavorInfo],
            pulls_plugins = [BuildAppliancePluginKind],
        ),
        default = select({
            "//antlir/antlir2/os/package_manager:package_manager[apt]": None,
            "//antlir/antlir2/os/package_manager:package_manager[dnf5]": configured_flavor_alias(),
            "//antlir/antlir2/os/package_manager:package_manager[dnf]": configured_flavor_alias(),
            "//antlir/antlir2/os/package_manager:package_manager[none]": None,
        }),
    )
)

def _with_package_facts(ctx: AnalysisContext, subvol_symlink: Artifact, facts_db: Artifact) -> (Artifact, dict):
    """Add the packages a received image arrived with to its facts db.

    A received image had no planner to record its transactions, so its
    package manager gets asked once, after the image is on disk. Everything
    built on top of it inherits those facts and changes them through the
    planner, exactly as it would for a layer antlir2 built.
    """
    if not ctx.attrs._package_facts:
        return facts_db, {}
    package_facts = ctx.actions.declare_output("package_facts.json", has_content_based_path = False)
    # An apt planner reads its parent from this supplement rather than from
    # the parent's subvolume, so a received image has to provide one too
    dpkg_status = ctx.actions.declare_output("dpkg_status", has_content_based_path = False) if ctx.attrs._package_manager == "apt" else None
    ctx.actions.run(
        cmd_args(
            "sudo" if not ctx.attrs._rootless else cmd_args(),
            ctx.attrs._package_facts[RunInfo],
            cmd_args(subvol_symlink, format = "--root={}"),
            cmd_args("--rootless") if ctx.attrs._rootless else cmd_args(),
            # librpm comes from the build appliance; dpkg's status file is
            # plain text and needs none
            cmd_args(require_build_appliance(ctx, "image.prebuilt").dir, format = "--build-appliance={}")
            if ctx.attrs._package_manager in ("dnf", "dnf5")
            else cmd_args(),
            cmd_args(package_facts.as_output(), format = "--out={}"),
            cmd_args(dpkg_status.as_output(), format = "--dpkg-status-out={}") if dpkg_status else cmd_args(),
        ),
        category = "antlir2_prebuilt_package_facts",
        local_only = True,
        error_handler = antlir2_error_handler,
    )
    with_package_facts = ctx.actions.declare_output("facts_with_packages", has_content_based_path = False)
    ctx.actions.run(
        cmd_args(
            ctx.attrs.antlir2[RunInfo],
            "apply-facts",
            cmd_args(facts_db, format = "--db-in={}"),
            cmd_args(with_package_facts.as_output(), format = "--db-out={}"),
            cmd_args(package_facts, format = "--update={}"),
        ),
        category = "antlir2_prebuilt_package_facts",
        identifier = "apply",
        error_handler = antlir2_error_handler,
    )
    return with_package_facts, ({"apt_dpkg_status": dpkg_status} if dpkg_status else {})

def _layer_providers(ctx: AnalysisContext, subvol_symlink: Artifact, facts_db: Artifact, supplements: dict = {}) -> list[Provider]:
    contents = LayerContents(
        subvol_symlink = subvol_symlink,
        subvol_symlink_rootless = ctx.attrs._rootless,
        configured_working_format = ctx.attrs._working_format,
    )
    return [
        LayerInfo(
            label = ctx.label,
            facts_db = facts_db,
            contents = contents,
            features = [],
            mounts = [],
            parent = None,
            flavor = ctx.attrs.flavor,
            phase_contents = [
                (
                    BuildPhase("compile"),
                    contents,
                )
            ],
            supplements = supplements,
        ),
        DefaultInfo(
            subvol_symlink,
            sub_targets = {
                "debug": [
                    DefaultInfo(
                        sub_targets = {
                            "facts": [DefaultInfo(facts_db)],
                        }
                    )
                ],
            },
        ),
    ]

def _impl(ctx: AnalysisContext) -> list[Provider]:
    format = ctx.attrs.format
    src = ctx.attrs.src
    if format == "sendstream.zst":
        format = "sendstream"
    if format == "sendstream":
        if ctx.attrs.src.basename.endswith("zst"):
            src = ctx.actions.declare_output("uncompressed", has_content_based_path = False)
            ctx.actions.run(
                cmd_args(
                    "zstd",
                    "-d",
                    "-o",
                    src.as_output(),
                    ctx.attrs.src,
                ),
                category = "decompress",
                # we absolutely need the end result locally to `btrfs receive`
                # it, and these images are often huge and spend a ton of time
                # uploading and downloading giant blobs to/from RE
                local_only = True,
            )
    elif format == "sendstream.v2":
        # antlir2-receive treats them the same
        format = "sendstream"

    if format == "tar":
        if ctx.attrs.src.basename.endswith("gz"):
            src = ctx.actions.declare_output("uncompressed", has_content_based_path = False)
            ctx.actions.run(
                cmd_args(
                    "bash",
                    "-e",
                    "-c",
                    cmd_args(
                        "zcat",
                        ctx.attrs.src,
                        cmd_args(src.as_output(), format = "> {}"),
                        delimiter = " ",
                    ),
                ),
                category = "decompress",
                # we're going to need it to be locally available to extract it
                # into an image, but it *can* be run remotely
                prefer_local = True,
            )
        if ctx.attrs.src.basename.endswith("zst"):
            src = ctx.actions.declare_output("uncompressed", has_content_based_path = False)
            ctx.actions.run(
                cmd_args(
                    "zstd",
                    "-d",
                    ctx.attrs.src,
                    "-o",
                    src.as_output(),
                ),
                category = "decompress",
                # we're going to need it to be locally available to extract it
                # into an image, but it *can* be run remotely
                prefer_local = True,
            )

    if ctx.attrs.force_root_ownership and format not in ["caf", "tar"]:
        fail("force_root_ownership is not supported for format={}".format(format))

    subvol_symlink, facts_db = _receive_common_outputs(ctx)
    ctx.actions.run(
        cmd_args(
            "sudo" if not ctx.attrs._rootless else cmd_args(),
            ctx.attrs.antlir2_receive[RunInfo],
            cmd_args(src, format = "--source={}"),
            cmd_args("--rootless") if ctx.attrs._rootless else cmd_args(),
            "--force-root-ownership" if ctx.attrs.force_root_ownership else cmd_args(),
            cmd_args(subvol_symlink.as_output(), format = "--output={}"),
            cmd_args(facts_db.as_output(), format = "--facts-db-out={}"),
            format,
            cmd_args(ctx.attrs._btrfs[RunInfo], format = "--btrfs={}") if format == "sendstream" and ctx.attrs._btrfs else cmd_args(),
        ),
        category = "antlir2_prebuilt_layer",
        identifier = format,
        # needs to create a local subvolume
        local_only = True,
        # the old output is used to clean up the local subvolume
        no_outputs_cleanup = True,
        env = {
            "RUST_LOG": "antlir2=trace",
        },
        error_handler = antlir2_error_handler,
    )

    facts_db, supplements = _with_package_facts(ctx, subvol_symlink, facts_db)
    return _layer_providers(ctx, subvol_symlink, facts_db, supplements)

_prebuilt = rule(
    impl = _impl,
    attrs = {
        "antlir2": attrs.exec_dep(default = "antlir//antlir/antlir2/antlir2:antlir2"),
        "antlir2_receive": attrs.default_only(attrs.exec_dep(default = "antlir//antlir/antlir2/antlir2_receive:antlir2-receive")),
        "flavor": attrs.option(attrs.dep(providers = [FlavorInfo]), default = None),
        "force_root_ownership": attrs.bool(default = False),
        "format": attrs.enum(["sendstream.v2", "sendstream", "sendstream.zst", "tar", "caf"]),
        "labels": attrs.list(attrs.string(), default = []),
        "src": attrs.source(doc = "source file of the image"),
        "_btrfs": attrs.option(attrs.exec_dep(), default = None),
        "_build_appliance_flavor": _build_appliance_flavor_attr,
        "_package_facts": _package_facts_attr,
        "_rootless": rootless_cfg.is_rootless_attr,
    }
    | cfg_attrs()
    | attrs_selected_by_cfg,
    cfg = layer_cfg,
    uses_plugins = [BuildAppliancePluginKind],
)

_prebuilt_macro = rule_with_default_target_platform(_prebuilt)

def _oci_impl(ctx: AnalysisContext) -> list[Provider]:
    subvol_symlink, facts_db = _receive_common_outputs(ctx)
    oci_layers_dir = ctx.actions.declare_output("oci_layers", dir = True, has_content_based_path = False)
    ctx.actions.run(
        cmd_args(
            "sudo" if not ctx.attrs._rootless else cmd_args(),
            ctx.attrs.antlir2_receive[RunInfo],
            cmd_args(ctx.attrs.src, format = "--source={}"),
            cmd_args("--rootless") if ctx.attrs._rootless else cmd_args(),
            cmd_args(subvol_symlink.as_output(), format = "--output={}"),
            cmd_args(facts_db.as_output(), format = "--facts-db-out={}"),
            "oci",
            cmd_args(ctx.attrs.oci_ref, format = "--ref={}") if ctx.attrs.oci_ref else cmd_args(),
            cmd_args(oci_arch(ctx.attrs._selected_target_arch), format = "--arch={}"),
            cmd_args(oci_layers_dir.as_output(), format = "--oci-layers-out={}"),
        ),
        category = "antlir2_prebuilt_layer",
        identifier = "oci",
        # needs to create a local subvolume
        local_only = True,
        # the old output is used to clean up the local subvolume
        no_outputs_cleanup = True,
        env = {
            "RUST_LOG": "antlir2=trace",
        },
        error_handler = antlir2_error_handler,
    )

    facts_db, supplements = _with_package_facts(ctx, subvol_symlink, facts_db)
    return _layer_providers(ctx, subvol_symlink, facts_db, supplements) + [
        OciLayersInfo(
            layers = [],
            oci_layers_dir = oci_layers_dir,
        ),
    ]

_oci_prebuilt = rule(
    impl = _oci_impl,
    attrs = {
        "antlir2": attrs.exec_dep(default = "antlir//antlir/antlir2/antlir2:antlir2"),
        "antlir2_receive": attrs.default_only(attrs.exec_dep(default = "antlir//antlir/antlir2/antlir2_receive:antlir2-receive")),
        "flavor": attrs.option(attrs.dep(providers = [FlavorInfo]), default = None),
        "labels": attrs.list(attrs.string(), default = []),
        "oci_ref": attrs.option(attrs.string(), default = None),
        "src": attrs.source(doc = "source file of the OCI layout"),
        "_build_appliance_flavor": _build_appliance_flavor_attr,
        "_package_facts": _package_facts_attr,
        "_rootless": rootless_cfg.is_rootless_attr,
    }
    | cfg_attrs()
    | attrs_selected_by_cfg,
    cfg = layer_cfg,
    uses_plugins = [BuildAppliancePluginKind],
)

_oci_prebuilt_macro = rule_with_default_target_platform(_oci_prebuilt)

def prebuilt(*args, **kwargs):
    format = kwargs.pop("format")
    rootless = kwargs.pop("rootless", get_antlir2_rootless())

    kwargs["rootless"] = rootless

    if not rootless:
        kwargs["labels"] = selects.apply(kwargs.pop("labels", []), lambda labels: labels + ["uses_sudo"])

    # prebuilt layers are basically useless on their own, so let's just force
    # that an os is configured for them by an rdep
    kwargs.setdefault("compatible_with", [os.select_key for os in OSES])
    kwargs.setdefault(
        "exec_compatible_with",
        [
            "prelude//platforms:may_run_local",
        ],
    )

    if format == "oci":
        _oci_prebuilt_macro(*args, **kwargs)
    else:
        _prebuilt_macro(
            format = format,
            _btrfs = internal_external(
                fb = "fbsource//third-party/btrfs-progs:btrfs",
                oss = None,
            ),
            *args,
            **kwargs,
        )
