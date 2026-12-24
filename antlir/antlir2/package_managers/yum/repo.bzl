# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/bzl:platform.bzl", "arch_to_platform", "rule_with_default_target_platform")
load("//antlir/antlir2/bzl/dnf:reflink.bzl", "rpm2extents", "rpm2extents_attr")
load("//antlir/antlir2/package_managers/dnf/rules:repo.bzl", "add_solv_files", "dnf_safe_id")
load("//antlir/antlir2/package_managers/snapshot:download.bzl", "download")
load(
    "//antlir/antlir2/package_managers/snapshot:download_packages_subtargets.bzl",
    "download_members",
    "download_packages_subtargets",
)
load("//antlir/antlir2/package_managers/snapshot:members.bzl", "expand_members")
load("//antlir/antlir2/package_managers/snapshot:snapshottable.bzl", "SnapshottableInfo")
load(":repo_info.bzl", _YumRepoInfo = "YumRepoInfo", _YumRepoSetInfo = "YumRepoSetInfo")
load(":repodata.bzl", "download_repodata")

# Per-snapshot-run cache buster for the nondeterministic repomd.xml
# download, set by the snapshot binary (`-c
# antlir_snapshot.cache_buster=<timestamp>`) when it invokes the
# prepare bxl. Empty in normal builds, where the download keeps its
# usual cache behaviour.
_SNAPSHOT_CACHE_BUSTER = read_config("antlir_snapshot", "cache_buster", "")

YumRepoInfo = _YumRepoInfo
YumRepoSetInfo = _YumRepoSetInfo

def _repo_impl(ctx: AnalysisContext) -> list[Provider]:
    baseurl = ctx.attrs.baseurl
    if not baseurl.endswith("/"):
        baseurl += "/"
    baseurl = baseurl.format(arch = ctx.attrs._arch)

    # Repodata is the only entrypoint: download repomd.xml from the
    # baseurl, parse it, then fetch primary/filelists/other with the
    # checksums repomd.xml itself publishes. No index.json is consulted,
    # so repos snapshotted outside antlir (or plain live repos, whose
    # repomd.xml changes over time) work exactly like antlir snapshots.
    # `repomd_checksums` optionally pins the repomd.xml bytes (sha1/256
    # of repomd.xml itself); without it the entrypoint download is
    # nondeterministic and everything after it is pinned by the
    # checksums inside repomd.xml.
    repomd_checksums = ctx.attrs.repomd_checksums
    repomd_xml = download(
        actions = ctx.actions,
        out_name = "repomd.xml",
        url = baseurl + "repodata/repomd.xml",
        metadata_run_info = ctx.attrs._metadata_bin[RunInfo],
        download_run_info = ctx.attrs._download_bin[RunInfo],
        checksums = repomd_checksums,
        allow_nondeterministic_downloads = not repomd_checksums,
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
        # Input is nondeterministic curl, so not dedupe-eligible
    )

    repodata = download_repodata(
        actions = ctx.actions,
        repomd_json = repomd_json,
        repomd_xml = repomd_xml,
        baseurl = baseurl,
        metadata_run_info = ctx.attrs._metadata_bin[RunInfo],
        download_run_info = ctx.attrs._download_bin[RunInfo],
    )

    repo_id = dnf_safe_id(ctx.label.name)

    # dnf consumes the upstream repodata directory directly (it is
    # what every live yum repo serves); only the .solv files dnf
    # would otherwise build on first use are added.
    repodata_with_solv = add_solv_files(
        actions = ctx.actions,
        makecache = ctx.attrs._makecache[RunInfo],
        repo_id = repo_id,
        plain_repodata = repodata.dir,
        repodata_in_subdir = False,
    )

    # The snapshot tree stores the repo exactly as published:
    # repodata blobs at their repomd hrefs plus the parsed package
    # index the snapshotter needs to regenerate targets.
    metadata_tree = ctx.actions.copied_dir(
        "snapshottable_metadata",
        {
            "packages.json": repodata.packages_json,
            "repodata": repodata.dir,
        },
        has_content_based_path = False,
    )

    # Package aliases expose individual .rpms by name (first match wins),
    # using the checksums parsed from repodata's primary.xml.
    aliases = sorted({a: True for a in ctx.attrs.package_subtargets + ctx.attrs.package_aliases_subtargets}.keys())
    alias_outputs = download_packages_subtargets(
        actions = ctx.actions,
        packages_jsons = {"packages": repodata.packages_json},
        baseurl = baseurl,
        names = aliases,
        extension = ".rpm",
        metadata_run_info = ctx.attrs._metadata_bin[RunInfo],
        download_run_info = ctx.attrs._download_bin[RunInfo],
    )
    alias_subtargets = {name + ".rpm": [DefaultInfo(out)] for name, out in alias_outputs.items()}

    # Members are the packages this arch's repodata actually listed,
    # which isn't something the arch at the end of a NEVRA can tell us:
    # x86_64 indexes carry i686 multilib, and a shared vendor index
    # lists everything for everyone. The snapshotter records that
    # observed membership, as a plain list plus a select and as
    # membership letters in `members_compressed`, so this analysis
    # never has to guess.
    member_nevras = list(ctx.attrs.members) + expand_members(
        ctx.attrs.members_compressed,
        arch_names = ["noarch", "x86_64", "aarch64"],
        current_arch = ctx.attrs._arch,
    )
    member_outputs = download_members(
        actions = ctx.actions,
        packages_jsons = {"packages": repodata.packages_json},
        baseurl = baseurl,
        nevras = member_nevras,
        metadata_run_info = ctx.attrs._metadata_bin[RunInfo],
        download_run_info = ctx.attrs._download_bin[RunInfo],
    )
    member_subtargets = {nevra: [DefaultInfo(out)] for nevra, out in member_outputs.items()}

    # When this configuration installs with the reflink plugin, the
    # member artifact itself is the transcoded RPM. The repo rule
    # builds it once per RPM, the way `fb_rpm` did, so layers sharing
    # a package share the action.
    if ctx.attrs._rpm2extents:
        transcoded = {}
        for nevra, rpm in member_outputs.items():
            out = ctx.actions.declare_output("extents/" + nevra.replace(":", "_"))
            rpm2extents(ctx = ctx, appliance = ctx.attrs._rpm2extents, rpm = rpm, extents = out, identifier = nevra)
            transcoded[nevra] = out
        member_outputs = transcoded
        member_subtargets = {nevra: [DefaultInfo(out)] for nevra, out in member_outputs.items()}

    # GPG keys are references to targets already in the repo, not
    # snapshotted blobs: carry only their labels, via the generic
    # `attrs`, so the generated target keeps referencing them.
    attrs = {}
    if ctx.attrs.gpg_keys:
        attrs["gpg_keys"] = [str(dep.label.raw_target()) for dep in ctx.attrs.gpg_keys]
    if ctx.attrs.logical_id:
        attrs["logical_id"] = ctx.attrs.logical_id
    if ctx.attrs.dnf_conf:
        attrs["dnf_conf"] = ctx.attrs.dnf_conf

    return [
        DefaultInfo(
            sub_targets = {
                "debug_only": [
                    DefaultInfo(
                        sub_targets = {
                            "packages.json": [DefaultInfo(repodata.packages_json)],
                            "repodata": [DefaultInfo(repodata_with_solv)],
                        }
                    )
                ],
                "package_aliases_subtargets": [DefaultInfo(sub_targets = alias_subtargets)],
                "packages": [DefaultInfo(sub_targets = member_subtargets)],
                "plain_repodata": [DefaultInfo(repodata.dir)],
                "repodata": [DefaultInfo(repodata_with_solv)],
            }
        ),
        YumRepoInfo(
            dnf_safe_id = repo_id,
            baseurl = baseurl,
            dnf_conf_json = ctx.actions.write_json("dnf_conf.json", ctx.attrs.dnf_conf, has_content_based_path = False),
            gpg_keys = [dep[DefaultInfo].default_outputs[0] for dep in ctx.attrs.gpg_keys],
            logical_id = ctx.attrs.logical_id,
            members = member_outputs,
            packages_json = repodata.packages_json,
            repomd_checksums = ctx.attrs.repomd_checksums,
            repodata = repodata_with_solv,
            repodata_dir = repodata.dir,
        ),
        SnapshottableInfo(
            metadata_tree = metadata_tree,
            packages_indexes = [repodata.packages_json],
            packages_baseurl = baseurl,
            arches = ctx.attrs.arches,
            attrs = attrs,
            package_subtargets = aliases,
            snapshot_settings = ctx.attrs.snapshot_settings,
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
        "dnf_conf": attrs.dict(
            attrs.string(),
            attrs.string(),
            default = {},
            doc = 'dnf.conf key/value overrides for this repo (e.g. `{"module_hotfixes": "1"}`). Exposed via `YumRepoInfo` and preserved on generated targets via `SnapshottableInfo.attrs`.',
        ),
        "gpg_keys": attrs.list(
            attrs.dep(),
            default = [],
            doc = "GPG key targets (e.g. from `fbcode//antlir/rpm/facebook:fb_repo_gpg_keys/...`) that this repo's packages are signed with. Exposed via `YumRepoInfo` and referenced by generated targets via `SnapshottableInfo.attrs`.",
        ),
        "logical_id": attrs.option(
            attrs.string(),
            default = None,
            doc = "This repo's name in dnf.conf (e.g. `nvidia`). Layers name extra and excluded repos by it, so the sync that reads dnf.conf has to record it here; it is not recoverable from the baseurl. Preserved on generated targets via `SnapshottableInfo.attrs`.",
        ),
        "members": attrs.list(
            attrs.string(),
            default = [],
            doc = "Packages no compressed membership letter names exactly, as full `{name}_{version}_{arch}` NEVRAs: what every repo listed, plus a select for the rest. The snapshot binary emits this from the repodata it read, never from the arch in a NEVRA, and the rule downloads the members this analysis resolved to (checksums from primary.xml, via packages.json) as `packages` subtargets and in `YumRepoInfo`.",
        ),
        "members_compressed": attrs.dict(
            attrs.string(),
            attrs.list(attrs.string()),
            default = {},
            doc = "Members whose observed repodata membership a letter names exactly, emitted by the snapshot binary (see `expand_members` in `//antlir/antlir2/package_managers/snapshot:members.bzl`). Expanded here to what this arch's repodata listed and merged with `members`.",
        ),
        "package_aliases_subtargets": attrs.list(attrs.string(), default = [], doc = "List of package names to expose as `package_aliases_subtargets`"),
        "package_subtargets": attrs.list(attrs.string(), default = [], doc = "Deprecated alias for `package_aliases_subtargets`"),
        "repomd_checksums": attrs.dict(
            attrs.string(),
            attrs.string(),
            default = {},
            doc = "Checksums (sha1/sha256/sha512 hex) of `repodata/repomd.xml` itself at the baseurl, keyed by checksum type. When given, the repomd.xml entrypoint download is verified against them; when empty, it is downloaded nondeterministically and everything after it is pinned by the checksums inside repomd.xml. No index.json is ever consulted.",
        ),
        "snapshot_buck_file": attrs.option(
            attrs.string(),
            default = None,
            doc = "Optional alternate path for the generated BUCK file, relative to the snapshot root (the snapshot binary's `--snapshot-root`, by default `fbcode//bot_generated/antlir/snapshot`) or absolute under it, e.g. `kernel/6.13/BUCK`. Multiple repos can share the same path to be co-located in one BUCK file.",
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
        "_makecache": attrs.default_only(
            attrs.exec_dep(
                default = "antlir//antlir/antlir2/package_managers/dnf/rules/makecache:makecache",
            ),
        ),
        "_metadata_bin": attrs.default_only(
            attrs.exec_dep(
                providers = [RunInfo],
                default = "//antlir/antlir2/package_managers/snapshot:metadata",
            ),
        ),
        "_rpm2extents": rpm2extents_attr,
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

def _repo_set_impl(ctx: AnalysisContext) -> list[Provider]:
    repos = {}

    def _add(name, repo_dep: Dependency):
        if name in repos:
            fail("repo '{}' found twice in repo_set".format(name))
        repos[name] = repo_dep

    for dep in ctx.attrs.repos:
        _add(dep.label.name, dep)
    for dep in ctx.attrs.repo_sets:
        for name, repo_dep in dep[YumRepoSetInfo].repos.items():
            _add(name, repo_dep)

    return [
        DefaultInfo(
            sub_targets = {
                "repo": [DefaultInfo(sub_targets = {repo[YumRepoInfo].logical_id or name: repo.providers for name, repo in repos.items()})],
            },
        ),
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
        "snapshot_source": attrs.option(
            attrs.label(),
            default = None,
            doc = "The original target that defined this repo set snapshot",
        ),
    },
    doc = "Collect a set of repos into a single easy-to-use rule",
)

repo_set = rule_with_default_target_platform(_repo_set)
