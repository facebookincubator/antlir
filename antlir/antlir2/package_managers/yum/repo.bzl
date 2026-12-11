# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/bzl:platform.bzl", "arch_to_platform", "rule_with_default_target_platform")
load("//antlir/antlir2/package_managers/snapshot:download.bzl", "download")
load("//antlir/antlir2/package_managers/snapshot:download_from_index.bzl", "download_from_index")
load(
    "//antlir/antlir2/package_managers/snapshot:download_packages_subtargets.bzl",
    "download_members",
    "download_packages_subtargets",
)
load("//antlir/antlir2/package_managers/snapshot:members.bzl", "expand_members")
load("//antlir/antlir2/package_managers/snapshot:snapshottable.bzl", "SnapshottableInfo")
load(":repodata.bzl", "download_repodata")

# Per-snapshot-run cache buster for the nondeterministic repomd.xml
# download, set by the snapshot binary (`-c
# antlir_snapshot.cache_buster=<timestamp>`) when it invokes the
# prepare bxl. Empty in normal builds, where the download keeps its
# usual cache behaviour.
_SNAPSHOT_CACHE_BUSTER = read_config("antlir_snapshot", "cache_buster", "")

YumRepoInfo = provider(
    fields = {
        "baseurl": str,
        # GPG key artifacts this repo's packages are signed with.
        "gpg_keys": list[Artifact],
        # Member .rpm artifacts keyed by `{name}_{version}_{arch}`. This is
        # the view for the current analysis arch: only members for this
        # arch (plus arch-independent ones like `noarch`) are present.
        "members": dict[str, Artifact],
        "packages_json": Artifact,
    }
)

def _repo_impl(ctx: AnalysisContext) -> list[Provider]:
    baseurl = ctx.attrs.baseurl
    if not baseurl.endswith("/"):
        baseurl += "/"
    baseurl = baseurl.format(arch = ctx.attrs._arch)

    # If index_checksums is provided (snapshotted repo), download index.json
    # and then use it to fetch all other blobs with verified checksums via
    # dynamic deps. Otherwise fall back to the old nondeterministic repomd.xml
    # path for upstream repos.
    index_json = None
    if ctx.attrs.index_checksums:
        # Download the index.json that maps relpath → {sha1, sha256}
        index_json = download(
            actions = ctx.actions,
            out_name = "index.json",
            url = baseurl + "index.json",
            checksums = ctx.attrs.index_checksums,
            allow_nondeterministic_downloads = False,
            download_run_info = ctx.attrs._download_bin[RunInfo],
        )

        # Download all metadata files we need for building the snapshot tree
        # and for generating canonical repomd.xml, using checksums from index.
        needed = [
            "packages.json",
            "repodata/primary.xml",
            "repodata/filelists.xml",
            "repodata/other.xml",
        ]
        from_index = download_from_index(
            actions = ctx.actions,
            index_json = index_json,
            baseurl = baseurl,
            relpaths = needed,
            metadata_run_info = ctx.attrs._metadata_bin[RunInfo],
            download_run_info = ctx.attrs._download_bin[RunInfo],
        )

        # For compatibility with existing generate logic, map to same struct shape
        # as download_repodata would produce.
        repodata = struct(
            packages_json = from_index["packages.json"],
            primary_xml = from_index["repodata/primary.xml"],
            filelists_xml = from_index["repodata/filelists.xml"],
            other_xml = from_index["repodata/other.xml"],
        )
    else:
        # Old path for non-snapshotted upstream repos – download repomd.xml
        # nondeterministically and parse it.
        repomd_xml = download(
            actions = ctx.actions,
            out_name = "repomd.xml",
            url = baseurl + "repodata/repomd.xml",
            metadata_run_info = ctx.attrs._metadata_bin[RunInfo],
            download_run_info = ctx.attrs._download_bin[RunInfo],
            checksums = {},
            allow_nondeterministic_downloads = True,
            cache_buster = ctx.attrs._cache_buster,
        )

        repomd_json = ctx.actions.declare_output("repomd.json")
        ctx.actions.run(
            cmd_args(
                ctx.attrs._metadata_bin[RunInfo],
                "parse",
                "yum",
                "repomd",
                repomd_xml,
                repomd_json.as_output(),
            ),
            category = "parse",
            identifier = "repomd.xml",
        )

        repodata = download_repodata(
            actions = ctx.actions,
            repomd_json = repomd_json,
            baseurl = baseurl,
            metadata_run_info = ctx.attrs._metadata_bin[RunInfo],
            download_run_info = ctx.attrs._download_bin[RunInfo],
        )

    # Generate a canonical `repomd.xml` that references the decompressed
    # repodata files with both sha1 + sha256 checksums (the upstream version
    # carries only sha256 and points at compressed `.gz` paths we don't
    # snapshot). The canonical version is what gets snapshotted, so the
    # next build sees it as repomd.xml.
    generated_repomd_xml = ctx.actions.declare_output(
        "generated-repomd.xml",
    )
    ctx.actions.run(
        cmd_args(
            ctx.attrs._metadata_bin[RunInfo],
            "generate",
            "yum",
            "repomd",
            cmd_args(repodata.primary_xml, format = "--primary-xml={}"),
            cmd_args(repodata.filelists_xml, format = "--filelists-xml={}"),
            cmd_args(repodata.other_xml, format = "--other-xml={}"),
            generated_repomd_xml.as_output(),
        ),
        category = "generate",
        identifier = "repomd.xml",
    )

    metadata_tree = ctx.actions.copied_dir(
        "snapshottable_metadata",
        {
            "packages.json": repodata.packages_json,
            "repodata/filelists.xml": repodata.filelists_xml,
            "repodata/other.xml": repodata.other_xml,
            "repodata/primary.xml": repodata.primary_xml,
            "repodata/repomd.xml": generated_repomd_xml,
        },
    )

    # Package aliases expose individual .rpms by name (first match wins),
    # using the checksum index with content based paths.
    aliases = sorted({a: True for a in ctx.attrs.package_subtargets + ctx.attrs.package_aliases_subtargets}.keys())
    alias_outputs = download_packages_subtargets(
        actions = ctx.actions,
        packages_jsons = {"packages": repodata.packages_json},
        index_json = index_json,
        baseurl = baseurl,
        names = aliases,
        extension = ".rpm",
        metadata_run_info = ctx.attrs._metadata_bin[RunInfo],
        download_run_info = ctx.attrs._download_bin[RunInfo],
    )
    alias_subtargets = {name + ".rpm": [DefaultInfo(out)] for name, out in alias_outputs.items()}

    # Members expose every package in the repo by `{name}_{version}_{arch}`.
    # This analysis only sees one arch's baseurl, so members for other repo
    # arches are filtered out (the `members` attr itself still carries the
    # global list so snapshots round-trip identically). Snapshotted repos
    # may instead carry `members_compressed`, expanded for this arch here.
    member_nevras = list(ctx.attrs.members) + expand_members(
        ctx.attrs.members_compressed,
        arch_names = ["noarch", "x86_64", "aarch64"],
        current_arch = ctx.attrs._arch,
    )
    member_outputs = download_members(
        actions = ctx.actions,
        packages_jsons = {"packages": repodata.packages_json},
        index_json = index_json,
        baseurl = baseurl,
        nevras = member_nevras,
        metadata_run_info = ctx.attrs._metadata_bin[RunInfo],
        download_run_info = ctx.attrs._download_bin[RunInfo],
    )
    member_subtargets = {nevra: [DefaultInfo(out)] for nevra, out in member_outputs.items()}

    # GPG keys are references to targets already in the repo, not
    # snapshotted blobs: carry only their labels, via the generic
    # `attrs`, so the generated target keeps referencing them.
    attrs = {}
    if ctx.attrs.gpg_keys:
        attrs["gpg_keys"] = [str(dep.label.raw_target()) for dep in ctx.attrs.gpg_keys]

    return [
        DefaultInfo(
            sub_targets = {
                "debug_only": [
                    DefaultInfo(
                        sub_targets = {
                            "packages.json": [DefaultInfo(repodata.packages_json)],
                        }
                    )
                ],
                "package_aliases_subtargets": [DefaultInfo(sub_targets = alias_subtargets)],
                "packages": [DefaultInfo(sub_targets = member_subtargets)],
            }
        ),
        YumRepoInfo(
            baseurl = baseurl,
            gpg_keys = [dep[DefaultInfo].default_outputs[0] for dep in ctx.attrs.gpg_keys],
            members = member_outputs,
            packages_json = repodata.packages_json,
        ),
        SnapshottableInfo(
            metadata_tree = metadata_tree,
            packages_indexes = [repodata.packages_json],
            packages_baseurl = baseurl,
            arches = ctx.attrs.arches,
            attrs = attrs,
            package_subtargets = aliases,
            snapshot_storage = ctx.attrs.snapshot_storage,
            snapshot_buck_file = ctx.attrs.snapshot_buck_file,
        ),
    ]

_repo = rule(
    impl = _repo_impl,
    attrs = {
        "arches": attrs.list(
            attrs.string(),
            default = ["aarch64", "x86_64"],
            doc = "Architectures this repo supports (used as `{arch}` placeholder values).",
        ),
        "baseurl": attrs.string(),
        "gpg_keys": attrs.list(
            attrs.dep(),
            default = [],
            doc = "GPG key targets (e.g. from `fbcode//antlir/rpm/facebook:fb_repo_gpg_keys/...`) that this repo's packages are signed with. Exposed via `YumRepoInfo` and referenced by generated targets via `SnapshottableInfo.attrs`.",
        ),
        "index_checksums": attrs.dict(
            attrs.string(),
            attrs.string(),
            default = {},
            doc = "Checksum for the index file (repomd.xml) that contains sha1+sha256 of other blobs",
        ),
        "members": attrs.list(
            attrs.string(),
            default = [],
            doc = "`{name}_{version}_{arch}` identifiers of every package in the repo. The snapshot binary emits this; the rule downloads all applicable members (via the index) and exposes them as `packages` subtargets and in `YumRepoInfo`. Only members for the current analysis arch are materialized.",
        ),
        "members_compressed": attrs.dict(
            attrs.string(),
            attrs.list(attrs.string()),
            default = {},
            doc = "Compressed form of `members` emitted by the snapshot binary for multi-arch repos (see `expand_members` in `//antlir/antlir2/package_managers/snapshot:members.bzl`). Expanded in the rule impl for the current arch and merged with `members`.",
        ),
        "package_aliases_subtargets": attrs.list(attrs.string(), default = [], doc = "List of package names to expose as `package_aliases_subtargets`"),
        "package_subtargets": attrs.list(attrs.string(), default = [], doc = "Deprecated alias for `package_aliases_subtargets`"),
        "snapshot_buck_file": attrs.option(
            attrs.string(),
            default = None,
            doc = "Optional alternate path for the generated BUCK file, relative to the snapshot root (the snapshot binary's `--snapshot-root`, by default `fbcode//bot_generated/antlir/snapshot`) or absolute under it, e.g. `kernel/6.13/BUCK`. Multiple repos can share the same path to be co-located in one BUCK file.",
        ),
        "snapshot_source": attrs.option(
            attrs.label(),
            default = None,
            doc = "The original target that defined this repo snapshot",
        ),
        "snapshot_storage": attrs.option(
            attrs.dict(attrs.string(), attrs.string()),
            default = None,
            doc = 'Storage config for `snapshot run-all` (e.g. `{"type": "manifold", "bucket": "...", "api_key": "..."}`).',
        ),
        "_arch": attrs.default_only(
            attrs.string(
                default = select({
                    "ovr_config//cpu:arm64": "aarch64",
                    "ovr_config//cpu:x86_64": "x86_64",
                })
            )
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

_repo_with_default_target_platform = rule_with_default_target_platform(_repo)

def repo(name, arches = None, **kwargs):
    """Wrap `_repo`, deriving `compatible_with` from `arches`.

    Repos that only exist for one arch (e.g. a one-branch `baseurl`
    `select()`) are skipped on other arches instead of failing
    their analysis there. An explicit `compatible_with` is left
    alone, and `arches` given as a `select()` keeps the target
    compatible everywhere.
    """
    if type(arches) == "list" and "compatible_with" not in kwargs:
        constraints = []
        for arch in arches:
            if arch in ("aarch64", "x86_64"):
                constraints.append(arch_to_platform(arch))
            else:
                constraints = []
                break
        if constraints:
            kwargs["compatible_with"] = constraints
    if arches == None:
        _repo_with_default_target_platform(name = name, **kwargs)
    else:
        _repo_with_default_target_platform(name = name, arches = arches, **kwargs)

YumRepoSetInfo = provider(
    fields = {
        # Member repos keyed by target name.
        "repos": dict[str, YumRepoInfo],
    }
)

def _repo_set_impl(ctx: AnalysisContext) -> list[Provider]:
    repos = {}

    def _add(name, info):
        if name in repos:
            fail("repo '{}' found twice in repo_set".format(name))
        repos[name] = info

    for dep in ctx.attrs.repos:
        _add(dep.label.name, dep[YumRepoInfo])
    for dep in ctx.attrs.repo_sets:
        for name, info in dep[YumRepoSetInfo].repos.items():
            _add(name, info)
    return [
        DefaultInfo(),
        YumRepoSetInfo(repos = repos),
    ]

_repo_set = rule(
    impl = _repo_set_impl,
    attrs = {
        "repo_sets": attrs.list(
            attrs.dep(providers = [YumRepoSetInfo]),
            default = [],
            doc = "Other repo_sets whose members are folded into this one.",
        ),
        "repos": attrs.list(
            attrs.dep(providers = [YumRepoInfo]),
            default = [],
            doc = "The `repo()` targets in this set.",
        ),
    },
    doc = "Collect a set of repos into a single easy-to-use rule",
)

repo_set = rule_with_default_target_platform(_repo_set)
