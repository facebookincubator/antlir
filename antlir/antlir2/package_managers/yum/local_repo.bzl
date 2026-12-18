# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/bzl:platform.bzl", "rule_with_default_target_platform")
load("//antlir/antlir2/bzl/dnf:reflink.bzl", "rpm_reflink_flavor_attr")
load(
    "//antlir/antlir2/package_managers/dnf/rules:repo.bzl",
    "add_solv_files",
    "dnf_safe_id",
    "repo_info_from_rpms",
    "repo_sub_targets",
)
load("//antlir/antlir2/package_managers/dnf/rules:rpm.bzl", "RpmInfo")
load(":repo_info.bzl", "YumRepoInfo")

def _member_key(rpm: RpmInfo | Provider) -> str:
    # `YumRepoInfo.members` is keyed by `{name}_{epoch}:{version}-{release}_{arch}`,
    # while an rpm target spells the same thing as a NEVRA. The name is known,
    # so only the arch has to come off the end, which stays correct for
    # releases and versions that contain dots of their own.
    evra = rpm.nevra.removeprefix(rpm.name + "-")
    evr, arch = evra.rsplit(".", 1)
    return "{}_{}_{}".format(rpm.name, evr, arch)

def _member_artifact(rpm: RpmInfo | Provider, reflink_flavor: str | None) -> Artifact:
    if not reflink_flavor:
        return rpm.raw_rpm
    if reflink_flavor not in rpm.extents:
        # Silently falling back to the raw rpm would hide a reflink
        # regression behind a build that still passes, just much slower.
        fail("{} does not have a reflinkable artifact for {}".format(rpm.nevra, reflink_flavor))
    return rpm.extents[reflink_flavor]

def _impl(ctx: AnalysisContext) -> list[Provider]:
    rpm_infos = [rpm[RpmInfo] for rpm in ctx.attrs.rpms]
    repo_id = dnf_safe_id(ctx.label.name)

    members = {}
    tree = {}
    for rpm in rpm_infos:
        href = "Packages/{}.rpm".format(rpm.nevra)
        if href in tree:
            fail("'{}' appears twice in local repository '{}'".format(rpm.nevra, ctx.label))
        tree[href] = rpm.raw_rpm
        members[_member_key(rpm)] = _member_artifact(rpm, ctx.attrs._reflink_flavor)

    # dnf is handed a repository that really is on disk: every rpm is
    # populated first and createrepo_c describes what it finds there, so
    # nothing about this side knows how to download a package. The old
    # provider below composes its repodata from xml chunks instead, since
    # that is the only shape a snapshot can take.
    rpms_tree = ctx.actions.copied_dir("yum_rpms", tree, has_content_based_path = False)
    repo_root = ctx.actions.declare_output("yum_repo", dir = True, has_content_based_path = False)
    ctx.actions.run(
        cmd_args(
            ctx.attrs._createrepo[RunInfo],
            cmd_args(rpms_tree, format = "--tree={}"),
            cmd_args(repo_root.as_output(), format = "--out={}"),
        ),
        category = "createrepo",
    )
    repodata_dir = repo_root.project("repodata")

    packages_json = ctx.actions.declare_output("packages.json", has_content_based_path = False)
    ctx.actions.run(
        cmd_args(
            ctx.attrs._metadata_bin[RunInfo],
            "parse",
            "yum",
            "primary",
            repodata_dir,
            cmd_args(packages_json.as_output(), format = "--basic-out={}"),
        ),
        category = "parse",
        identifier = "primary.xml",
    )

    repodata = add_solv_files(
        actions = ctx.actions,
        makecache = ctx.attrs.makecache[RunInfo],
        repo_id = repo_id,
        plain_repodata = repodata_dir,
        out_name = "yum_repodata_with_solv",
    )

    old = repo_info_from_rpms(
        actions = ctx.actions,
        repo_id = repo_id,
        rpm_infos = rpm_infos,
        makecache = ctx.attrs.makecache[RunInfo],
        makerepo = ctx.attrs.makerepo[RunInfo],
        compress = ctx.attrs.compress,
        dnf_conf = ctx.attrs.dnf_conf,
        gpg_keys = ctx.attrs.gpg_keys,
        logical_id = ctx.attrs.logical_id,
    )

    return [
        DefaultInfo(
            default_outputs = [old.repodata],
            sub_targets = repo_sub_targets(old)
            | {
                "debug_only": [
                    DefaultInfo(
                        sub_targets = {
                            "packages.json": [DefaultInfo(packages_json)],
                            "repodata": [DefaultInfo(repodata)],
                        }
                    )
                ],
                "packages": [DefaultInfo(sub_targets = {key: [DefaultInfo(artifact)] for key, artifact in members.items()})],
            },
        ),
        old.info,
        YumRepoInfo(
            baseurl = ctx.label,
            dnf_safe_id = repo_id,
            dnf_conf_json = old.info.dnf_conf_json,
            gpg_keys = ctx.attrs.gpg_keys,
            logical_id = ctx.attrs.logical_id,
            members = members,
            packages_json = packages_json,
            repomd_checksums = {},
            repodata = repodata,
            repodata_dir = repodata_dir,
        ),
    ]

_local_repo = rule(
    impl = _impl,
    attrs = {
        # Only the old provider's repodata is compressed on request. The
        # createrepo_c metadata stays plain, since these repositories are
        # small and every dnf version can read it that way.
        "compress": attrs.enum(["none", "gzip"], default = "gzip"),
        "dnf_conf": attrs.dict(attrs.string(), attrs.string(), default = {}),
        "gpg_keys": attrs.list(attrs.source(doc = "GPG keys that packages are signed with"), default = []),
        "logical_id": attrs.option(attrs.string(), doc = "repo name as in dnf.conf", default = None),
        "makecache": attrs.default_only(attrs.exec_dep(default = "antlir//antlir/antlir2/package_managers/dnf/rules/makecache:makecache")),
        "makerepo": attrs.default_only(attrs.exec_dep(default = "antlir//antlir/antlir2/package_managers/dnf/rules/makerepo:makerepo")),
        "rpms": attrs.list(
            attrs.dep(providers = [RpmInfo]),
            doc = "All RPMs that should be included in this repo",
        ),
        "_createrepo": attrs.default_only(
            attrs.exec_dep(
                providers = [RunInfo],
                default = "//antlir/antlir2/package_managers/yum:createrepo",
            )
        ),
        "_metadata_bin": attrs.default_only(
            attrs.exec_dep(
                providers = [RunInfo],
                default = "//antlir/antlir2/package_managers/snapshot:metadata",
            )
        ),
        "_reflink_flavor": rpm_reflink_flavor_attr,
    },
    doc = """
        A yum repository built from rpm targets in this repo, rather than
        downloaded from somewhere that serves one.

        This provides both `YumRepoInfo` and the fast_snapshot-era
        `RepoInfo`, because layers are still moving from the second to the
        first and a local repository routinely sits in a repo set beside
        snapshotted ones. The old provider should go away with the rest of
        fast_snapshot.
    """,
    supports_incoming_transition = True,
)

local_repo = rule_with_default_target_platform(_local_repo)
