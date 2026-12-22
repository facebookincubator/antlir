# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/bzl:platform.bzl", "rule_with_default_target_platform")
load("//antlir/antlir2/package_managers/snapshot:download.bzl", "download")
load("//antlir/antlir2/package_managers/snapshot:download_packages_subtargets.bzl", "download_members", "download_packages_subtargets")
load("//antlir/antlir2/package_managers/snapshot:members.bzl", "expand_members")
load("//antlir/antlir2/package_managers/snapshot:snapshottable.bzl", "SnapshottableInfo")
load(":repodata.bzl", "download_repodata")

# Per-snapshot-run cache buster for the nondeterministic InRelease
# download, set by the snapshot binary (`-c
# antlir_snapshot.cache_buster=<timestamp>`) when it invokes the
# prepare bxl. Empty in normal builds, where the download keeps its
# usual cache behaviour.
_SNAPSHOT_CACHE_BUSTER = read_config("antlir_snapshot", "cache_buster", "")

ComponentInfo = provider(
    fields = {
        "arch": str,
        "name": str,
        "packages_json": Artifact,
    }
)

DebSuiteInfo = provider(
    fields = {
        "archive_dir": Artifact,
        "archive_url": str,
        "base_variant": str,
        "components": list[ComponentInfo],
        # Pre-built directory of .deb files keyed by Filename, used instead of
        # downloading from archive_url
        "debs_dir": provider_field(Artifact | None, default = None),
        "distribution": str,
        # Resolver for a single .deb: `(actions, pkg) -> Artifact`, where
        # `pkg` is a resolved package dict from the apt transaction. Backed
        # by `_suite_get_deb`; consumers call this instead of branching on
        # how the suite exports its .debs.
        "get_deb": provider_field(typing.Any),
        # Checksums pinning this suite's InRelease entrypoint (empty for
        # upstream suites). The snapshotter compares these against the
        # new tree's InRelease for its cheap unchanged check.
        "inrelease_checksums": dict[str, str],
        # Member .deb artifacts keyed by `{name}_{version}_{arch}`,
        # covering every package in the suite.
        "members": dict[str, Artifact],
        "suite_baseurl": str,
    }
)

def _suite_get_deb(
    actions: AnalysisActions,
    archive_url: str,
    members: dict[str, Artifact],
    pkg: dict[str, typing.Any],
    metadata_run_info: RunInfo,
    download_run_info: RunInfo,
) -> Artifact:
    """Backing implementation for the `get_deb` provider field: resolve a
    single .deb for a resolved apt transaction package.

    Suites with `members` reuse those artifacts (registered once on the
    repo target and shared by every image); suites without them download
    inline with checksum verification.
    """
    filename = pkg["filename"]
    if members:
        nevra = "{}_{}_{}".format(pkg["name"], pkg["version"], pkg["arch"])
        member = members.get(nevra)
        if member == None:
            fail(
                "package '{}' (filename '{}') is not in the suite members: the suite snapshot is stale, or the package is missing from its members_allowlist".format(
                    nevra,
                    filename,
                )
            )
        return member
    sha256 = pkg.get("sha256") or None
    sha512 = pkg.get("sha512") or None
    checksums = {}
    if sha256:
        checksums["sha256"] = sha256
    elif sha512:
        checksums["sha512"] = sha512
    return download(
        actions = actions,
        url = archive_url + filename,
        out_name = filename,
        checksums = checksums,
        allow_nondeterministic_downloads = not checksums,
        metadata_run_info = metadata_run_info,
        download_run_info = download_run_info,
    )

def _suite_impl(ctx: AnalysisContext) -> list[Provider]:
    archive_url = ctx.attrs.archive_url
    if not archive_url.endswith("/"):
        archive_url += "/"
    distribution = ctx.attrs.distribution or ctx.label.name
    suite_baseurl = archive_url + "dists/" + distribution + "/"

    # Entrypoint-anchored, mirroring the yum repomd.xml flow: download
    # InRelease (pinned by `inrelease_checksums` for snapshotted suites)
    # and let the checksums inside it anchor the Packages indexes below.
    # No index.json is computed, saved, or read in this flow; the spec
    # guarantees every archive publishes an InRelease.
    release_file = download(
        actions = ctx.actions,
        out_name = "InRelease",
        url = suite_baseurl + "InRelease",
        metadata_run_info = ctx.attrs._metadata_bin[RunInfo],
        download_run_info = ctx.attrs._download_bin[RunInfo],
        checksums = ctx.attrs.inrelease_checksums,
        allow_nondeterministic_downloads = True,
        cache_buster = ctx.attrs._cache_buster,
    )
    inrelease_file = release_file

    release_json = ctx.actions.declare_output("release.json")
    ctx.actions.run(
        cmd_args(
            ctx.attrs._metadata_bin[RunInfo],
            "parse",
            "deb",
            "release",
            release_file,
            release_json.as_output(),
        ),
        category = "parse",
        identifier = "InRelease",
    )

    # Download every published index for every arch/component into a
    # single repodata directory artifact, using the checksums the
    # (pinned) InRelease carries for them. Rules never name an
    # individual index file again: the directory is what the local
    # archive and the snapshot tree are built from, and the parsers
    # locate the Packages/Contents variants inside it.
    repodata = download_repodata(
        actions = ctx.actions,
        architectures = ctx.attrs.architectures,
        components = ctx.attrs.components,
        suite_baseurl = suite_baseurl,
        release_json = release_json,
        metadata_run_info = ctx.attrs._metadata_bin[RunInfo],
        download_run_info = ctx.attrs._download_bin[RunInfo],
    )

    components = []
    for key, packages_json in repodata.packages_jsons.items():
        arch, cname = key.split("/", 1)
        components.append(ComponentInfo(name = cname, arch = arch, packages_json = packages_json))
    components_json = ctx.actions.write_json(
        "components.json",
        [{"arch": c.arch, "name": c.name} for c in components],
    )

    components_subtargets = {
        key: [DefaultInfo(sub_targets = {"packages.json": [DefaultInfo(packages_json)]})] for key, packages_json in repodata.packages_jsons.items()
    }

    # Generate a custom Release that only lists the components we care
    # about. It is unsigned: consumers read the archive as a trusted
    # source, and integrity is enforced by the checksums Buck pins for
    # every downloaded file, so a signature would prove nothing (the
    # only key ever used here was a dummy with its secret in-tree).
    generated_release = ctx.actions.declare_output(
        "generated-Release",
    )
    ctx.actions.run(
        cmd_args(
            ctx.attrs._metadata_bin[RunInfo],
            "generate",
            "deb",
            "release",
            cmd_args(release_json, format = "--release-json={}"),
            cmd_args(repodata.dir, format = "--repodata-dir={}"),
            cmd_args(components_json, format = "--components-json={}"),
            generated_release.as_output(),
        ),
        category = "generate",
        identifier = "Release",
    )

    dist_prefix = "dists/" + distribution + "/"

    # The local archive apt reads: the repodata directory at its
    # dists/<distribution>/ home, the generated Release listing it, and
    # the soname maps derived from Contents (apt ignores those; the
    # resolver reads them out of the same directory to answer "which
    # package provides this soname").
    archive_map = {
        "dists/" + distribution: repodata.dir,
        dist_prefix + "Release": generated_release,
    }
    for key, sonames in repodata.sonames.items():
        arch, cname = key.split("/", 1)
        archive_map[dist_prefix + cname + "/sonames-" + arch + ".json"] = sonames
    archive_dir = ctx.actions.copied_dir("archive", archive_map, has_content_based_path = False)

    # The snapshot tree stores the same files at the same paths (the
    # snapshotter uploads the tree verbatim), plus the bookkeeping
    # JSONs it needs to regenerate targets later. The upstream
    # InRelease is stored verbatim (like yum stores its repomd): it is
    # the entrypoint the snapshot generator pins with
    # `inrelease_checksums`.
    metadata_map = dict(archive_map)
    metadata_map["release.json"] = release_json
    metadata_map[dist_prefix + "InRelease"] = inrelease_file
    for key, packages_json in repodata.packages_jsons.items():
        metadata_map["components/" + key + "/packages.json"] = packages_json
    metadata_tree = ctx.actions.copied_dir("snapshottable_metadata", metadata_map, has_content_based_path = False)

    all_packages_indexes = list(repodata.packages_jsons.values())

    # Package aliases expose individual .debs by name (first match wins),
    # using the checksums parsed from the package indexes.
    aliases = sorted({a: True for a in ctx.attrs.package_subtargets + ctx.attrs.package_aliases_subtargets}.keys())
    alias_outputs = download_packages_subtargets(
        actions = ctx.actions,
        packages_jsons = repodata.packages_jsons,
        baseurl = archive_url,
        names = aliases,
        extension = ".deb",
        metadata_run_info = ctx.attrs._metadata_bin[RunInfo],
        download_run_info = ctx.attrs._download_bin[RunInfo],
    )
    alias_subtargets = {name + ".deb": [DefaultInfo(out)] for name, out in alias_outputs.items()}

    # Members are the packages this platform's indexes actually
    # listed. One suite analysis covers every architecture against a
    # single archive url, so anything in the suite would download
    # fine here, but membership still comes from the indexes the
    # snapshotter read rather than from the arch in a NEVRA. It
    # records that membership as a plain list plus a select and as
    # letters in `members_compressed`.
    member_nevras = list(ctx.attrs.members) + expand_members(
        ctx.attrs.members_compressed,
        arch_names = ["all", "amd64", "arm64"],
        current_arch = ctx.attrs._arch,
    )
    member_outputs = download_members(
        actions = ctx.actions,
        packages_jsons = repodata.packages_jsons,
        baseurl = archive_url,
        nevras = member_nevras,
        metadata_run_info = ctx.attrs._metadata_bin[RunInfo],
        download_run_info = ctx.attrs._download_bin[RunInfo],
    )
    member_subtargets = {nevra: [DefaultInfo(out)] for nevra, out in member_outputs.items()}

    return [
        DefaultInfo(
            sub_targets = {
                # TODO: remove all subtargets when I'm done using them for debugging
                "debug_only": [
                    DefaultInfo(
                        sub_targets = {
                            "Release": [DefaultInfo(release_file)],
                            "archive": [DefaultInfo(archive_dir)],
                            "components": [DefaultInfo(sub_targets = components_subtargets)],
                            "release.json": [DefaultInfo(release_json)],
                        }
                    )
                ],
                "package_aliases_subtargets": [DefaultInfo(sub_targets = alias_subtargets)],
                "packages": [DefaultInfo(sub_targets = member_subtargets)],
            }
        ),
        DebSuiteInfo(
            archive_dir = archive_dir,
            archive_url = archive_url,
            base_variant = ctx.attrs.base_variant,
            distribution = distribution,
            inrelease_checksums = ctx.attrs.inrelease_checksums,
            components = components,
            get_deb = lambda actions, pkg, _md = ctx.attrs._metadata_bin[RunInfo], _dl = ctx.attrs._download_bin[RunInfo]: _suite_get_deb(
                actions, archive_url, member_outputs, pkg, _md, _dl
            ),
            members = member_outputs,
            suite_baseurl = suite_baseurl,
        ),
        SnapshottableInfo(
            metadata_tree = metadata_tree,
            packages_indexes = all_packages_indexes,
            packages_baseurl = archive_url,
            arches = ctx.attrs.architectures,
            package_subtargets = aliases,
            snapshot_settings = ctx.attrs.snapshot_settings,
            snapshot_buck_file = ctx.attrs.snapshot_buck_file,
            members_allowlist = ctx.attrs.members_allowlist,
        ),
    ]

_suite = rule(
    impl = _suite_impl,
    attrs = {
        "architectures": attrs.list(
            attrs.string(),
            default = select({
                "ovr_config//cpu:arm64": ["arm64"],
                "ovr_config//cpu:x86_64": ["amd64"],
            }),
        ),
        "archive_url": attrs.string(),
        "base_variant": attrs.enum(
            ["none", "essential", "minbase", "standard"],
            default = "minbase",
            doc = "Seed the debootstrap base set (Essential packages for essential, plus Required for minbase, plus Important for standard) into every installing transaction. Seeded packages are marked before user items (for essential: after the installs, so a requested package can satisfy a virtual package an Essential one needs), and before removals, so explicit removals still win.",
        ),
        "components": attrs.list(attrs.string()),
        "distribution": attrs.option(attrs.string(), default = None),
        "inrelease_checksums": attrs.dict(
            attrs.string(),
            attrs.string(),
            default = {},
            doc = "Checksum for the repo InRelease file that recursively has hashes for all other blobs",
        ),
        "members": attrs.list(
            attrs.string(),
            default = [],
            doc = "Packages no compressed membership letter names exactly, as full `{name}_{version}_{arch}` NEVRAs: what every index listed, plus a select for the rest. The snapshot binary emits this from the indexes it read, never from the arch in a NEVRA, and the rule downloads the members this analysis resolved to (checksums from the package indexes) as `packages` subtargets and in `DebSuiteInfo`.",
        ),
        "members_allowlist": attrs.option(
            attrs.source(),
            default = None,
            doc = "File listing the `{name}_{version}_{arch}` packages a snapshot uploads, one per line (default: all). `version` is the full Debian version, with any epoch (`foo_1:2.3-1_amd64`). Entries the suite does not have are ignored, so suites can share one list.",
        ),
        "members_compressed": attrs.dict(
            attrs.string(),
            attrs.list(attrs.string()),
            default = {},
            doc = "Members whose observed index membership a letter names exactly, emitted by the snapshot binary (see `expand_members` in `//antlir/antlir2/package_managers/snapshot:members.bzl`). Expanded here to what this platform's indexes listed and merged with `members`.",
        ),
        "package_aliases_subtargets": attrs.list(attrs.string(), default = [], doc = "List of package names to expose as `package_aliases_subtargets`"),
        "package_subtargets": attrs.list(attrs.string(), default = [], doc = "Deprecated alias for `package_aliases_subtargets`"),
        "snapshot_buck_file": attrs.option(
            attrs.string(),
            default = None,
            doc = "Optional alternate path for the generated BUCK file, relative to the snapshot root (the snapshot binary's `--snapshot-root`, by default `fbcode//bot_generated/antlir/snapshot`) or absolute under it.",
        ),
        "snapshot_settings": attrs.option(
            attrs.dict(attrs.string(), attrs.any()),
            default = None,
            doc = 'Snapshot config for `snapshot run-all`: `{"storage": {"type": "manifold", "bucket": "...", "api_key": "..."}, "missing_package_behavior": "fail"}`. `missing_package_behavior` is `"fail"` (default) or `"ignore"` (drop packages whose upstream files no longer exist instead of failing).',
        ),
        "snapshot_source": attrs.option(
            attrs.label(),
            default = None,
            doc = "The original target that defined this repo snapshot",
        ),
        "_arch": attrs.default_only(
            attrs.string(
                default = select({
                    "DEFAULT": "",
                    "ovr_config//cpu:arm64": "arm64",
                    "ovr_config//cpu:x86_64": "amd64",
                }),
            ),
        ),
        "_cache_buster": attrs.default_only(
            attrs.string(default = _SNAPSHOT_CACHE_BUSTER),
        ),
        "_download_bin": attrs.default_only(
            attrs.exec_dep(
                providers = [RunInfo],
                default = "//antlir/antlir2/package_managers/snapshot:download",
            ),
        ),
        "_metadata_bin": attrs.default_only(
            attrs.exec_dep(
                providers = [RunInfo],
                default = "//antlir/antlir2/package_managers/snapshot:metadata",
            ),
        ),
    },
)

suite = rule_with_default_target_platform(_suite)
