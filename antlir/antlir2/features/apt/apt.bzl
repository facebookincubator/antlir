# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/bzl:build_phase.bzl", "BuildPhase")
load("//antlir/antlir2/bzl:config.bzl", "antlir2_config")
load(
    "//antlir/antlir2/features:feature_info.bzl",
    "FeatureAnalysis",
    "ParseTimeFeature",
    "feature_record",
    "new_feature_rule",
)
load("//antlir/bzl:internal_external.bzl", "internal_external")
load("//antlir/bzl:structs.bzl", "structs")
load(":plan.bzl", "apt_planner")

# Antlir's own suites are live mirrors. A project with pinned
# snapshots points these at them in its `.buckconfig` (see
# antlir2_config), rather than restating them in its toolchains cell.
TRIXIE_SUITE = antlir2_config("apt_suite_debian_trixie", internal_external(
    fb = "fbcode//bot_generated/antlir/snapshot/antlir/antlir2/package_managers/deb/trixie:trixie",
    oss = "antlir//antlir/antlir2/package_managers/deb:trixie",
))

NOBLE_SUITE = antlir2_config("apt_suite_ubuntu_noble", internal_external(
    fb = "fbcode//bot_generated/antlir/snapshot/antlir/antlir2/package_managers/deb/noble:noble",
    oss = "antlir//antlir/antlir2/package_managers/deb:noble",
))

STONKING_SUITE = antlir2_config("apt_suite_ubuntu_stonking", internal_external(
    fb = "fbcode//bot_generated/antlir/snapshot/antlir/antlir2/package_managers/deb/stonking:stonking",
    oss = "antlir//antlir/antlir2/package_managers/deb:stonking",
))

# The suite matching the configured OS
DEFAULT_SUITE = select({
    "DEFAULT": TRIXIE_SUITE,
    "antlir//antlir/antlir2/os:ubuntu-noble": NOBLE_SUITE,
    "antlir//antlir/antlir2/os:ubuntu-stonking": STONKING_SUITE,
})

def _source_date_epoch() -> int | None:
    # `-c antlir2.source_date_epoch=<seconds>`, the setting fixed_metadata
    # cpio packages and hermetic rpm installs use
    # 2004-02-04, matching the reproducible ext4 and EROFS packagers.
    epoch = read_config("antlir2", "source_date_epoch", "1075852800")
    return int(epoch) if epoch.isdigit() else None

def _common(
    action: str,
    *,
    packages: list[str | Select] | Select,
    suite: str | None = None,
    sonames_src: str | Select | None = None,
    install_recommends: bool = True,
):
    return ParseTimeFeature(
        feature_type = "apt",
        plugin = "antlir//antlir/antlir2/features/apt:apt",
        kwargs = {
            "action": action,
            "install_recommends": install_recommends,
            "sonames_src": sonames_src,
            "source_date_epoch": _source_date_epoch(),
            "subjects": packages,
        },
        deps = {
            "suite": suite or DEFAULT_SUITE,
        },
        distro_platform_deps = {
            "driver": "antlir//antlir/antlir2/features/apt:driver",
            "resolve": "antlir//antlir/antlir2/features/apt:resolve",
        },
        exec_deps = {
            "plan": "antlir//antlir/antlir2/features/apt:plan",
            "_metadata": "antlir//antlir/antlir2/package_managers/snapshot:metadata",
        },
    )

def apt_install(
    *,
    packages: list[str | Select] | Select = [],
    suite: str | None = None,
    sonames_src: str | Select | None = None,
    install_recommends: bool = True,
):
    """
    Install deb packages by name.

    Elements in `packages` are apt package names like `"bash"` or `"systemd"`,
    or `"name=version"` to install that exact version.

    `suite` overrides the default suite for the image OS, for example with a
    `local_suite` of debs built by `package.deb`, or a `suite_set` to resolve
    across several suites.

    `sonames_src` is a file of newline-separated sonames; the package that
    installs each one is looked up in the archive's Contents index at resolve
    time. See antlir/distro/deb:find-requires.

    `install_recommends = False` resolves without pulling in Recommends (like
    `apt-get install --no-install-recommends`). It applies to the whole
    transaction, so every apt feature in a layer must agree on it.
    """
    return _common("install", packages = packages, suite = suite, sonames_src = sonames_src, install_recommends = install_recommends)

def apt_remove_if_exists(*, packages: list[str | Select] | Select):
    """
    Remove deb packages if they are installed.

    Elements in `packages` are apt package names. If a package is not installed,
    this feature is a no-op.
    """
    return _common("remove_if_exists", packages = packages)

def apt_remove(*, packages: list[str | Select] | Select):
    """
    Remove deb packages, fail if they are not installed.

    Elements in `packages` are apt package names. If a package is not installed,
    this feature will fail.
    """
    return _common("remove", packages = packages)

action_enum = enum(
    "install",
    "remove",
    "remove_if_exists",
)

apt_source_record = record(
    subject = [str, None],
    sonames_src = [Artifact, None],
)

apt_item_record = record(
    action = action_enum,
    apt = apt_source_record,
    feature_label = TargetLabel,
    install_recommends = bool,
)

def _impl(ctx: AnalysisContext) -> list[Provider]:
    items = [
        apt_item_record(
            action = action_enum(ctx.attrs.action),
            apt = apt_source_record(subject = pkg, sonames_src = None),
            feature_label = ctx.label.raw_target(),
            install_recommends = ctx.attrs.install_recommends,
        )
        for pkg in ctx.attrs.subjects
    ]
    required_artifacts = []
    if ctx.attrs.sonames_src:
        items.append(
            apt_item_record(
                action = action_enum(ctx.attrs.action),
                apt = apt_source_record(subject = None, sonames_src = ctx.attrs.sonames_src),
                feature_label = ctx.label.raw_target(),
                install_recommends = ctx.attrs.install_recommends,
            ),
        )
        required_artifacts.append(ctx.attrs.sonames_src)

    return [
        DefaultInfo(),
        FeatureAnalysis(
            feature_type = "apt",
            data = struct(
                items = items,
                driver_cmd = ctx.attrs.driver[RunInfo],
                source_date_epoch = ctx.attrs.source_date_epoch,
            ),
            build_phase = BuildPhase("package_manager"),
            required_artifacts = required_artifacts,
            plugin = ctx.attrs.plugin,
            reduce_fn = _reduce_apt_features,
            planner = apt_planner(
                plan = ctx.attrs.plan,
                resolve_cmd = ctx.attrs.resolve[RunInfo],
                suite = ctx.attrs.suite,
            ),
        ),
    ]

apt_rule = new_feature_rule(
    impl = _impl,
    attrs = {
        "action": attrs.enum(["install", "remove", "remove_if_exists"]),
        "driver": attrs.dep(providers = [RunInfo]),
        "install_recommends": attrs.bool(default = True),
        "plan": attrs.exec_dep(providers = [RunInfo]),
        "resolve": attrs.dep(providers = [RunInfo]),
        "sonames_src": attrs.option(attrs.source(), default = None),
        # SOURCE_DATE_EPOCH for maintainer scripts
        "source_date_epoch": attrs.option(attrs.int(), default = None),
        "subjects": attrs.list(attrs.string()),
        "suite": attrs.dep(),
        "_metadata": attrs.exec_dep(providers = [RunInfo]),
    },
)

def _reduce_apt_features(left: feature_record | typing.Any, right: feature_record | typing.Any):
    # Reduced features share one planner, so the right side's suite would
    # silently be ignored
    left_suite = left.analysis.planner.kwargs["suite"].label
    right_suite = right.analysis.planner.kwargs["suite"].label
    if left_suite != right_suite:
        fail("all apt features in a layer must use the same suite, got {} and {}".format(left_suite, right_suite))
    f = structs.to_dict(left)
    f["analysis"] = structs.to_dict(left.analysis)
    f["analysis"]["data"] = structs.to_dict(f["analysis"]["data"])
    f["analysis"]["data"]["items"] = f["analysis"]["data"]["items"] + right.analysis.data.items
    f["analysis"]["data"] = structs.from_dict(f["analysis"]["data"])
    f["analysis"] = FeatureAnalysis(**f["analysis"])
    return feature_record(**f)
