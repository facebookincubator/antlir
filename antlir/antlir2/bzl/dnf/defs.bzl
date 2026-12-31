# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("@prelude//:paths.bzl", "paths")
load(
    "//antlir/antlir2/bzl:types.bzl",
    "FlavorDnfInfo",  # @unused Used as type
    "FlavorInfo",  # @unused Used as type
    "require_flavor_dnf_info",
)
load("//antlir/antlir2/package_managers/yum:repo.bzl", "YumRepoInfo", "YumRepoSetInfo")
load("//antlir/bzl:types.bzl", "types")

LocalReposInfo = provider(
    fields = {
        "repos_dir": Artifact,
    }
)

def add_repo_to_tree(
    tree: dict[str, typing.Any],
    *,
    repo_id: str,
    repodata: typing.Any,
    gpg_keys: list[typing.Any],
    dnf_conf_json: typing.Any,
) -> None:
    tree[paths.join(repo_id, "repodata")] = repodata
    for key in gpg_keys:
        tree[paths.join(repo_id, "gpg-keys", key.basename)] = key
    tree[paths.join(repo_id, "dnf_conf.json")] = dnf_conf_json

def _repodata_only_local_repos_impl(ctx: AnalysisContext) -> list[Provider]:
    """
    Produce a directory that contains a local copy of the available RPM repo's
    repodata directories.
    This directory is used during dnf resolution while forming the compiler
    plan, so it's ok that the Packages/ directory will be missing.
    """

    tree = {}
    for repo in ctx.attrs.repos:
        repo_info = repo[YumRepoInfo]
        add_repo_to_tree(
            tree,
            repo_id = repo_info.dnf_safe_id,
            repodata = repo_info.repodata,
            gpg_keys = repo_info.gpg_keys,
            dnf_conf_json = repo_info.dnf_conf_json,
        )

    # copied_dir instead of symlink_dir so that this can be directly bind
    # mounted into the container
    repos_dir = ctx.actions.copied_dir("repodatas", tree, has_content_based_path = False)
    return [
        DefaultInfo(repos_dir),
        LocalReposInfo(repos_dir = repos_dir),
    ]

repodata_only_local_repos = anon_rule(
    impl = _repodata_only_local_repos_impl,
    attrs = {
        "repos": attrs.list(attrs.dep(providers = [YumRepoInfo])),
    },
    artifact_promise_mappings = {
        "repodatas": lambda x: x[LocalReposInfo].repos_dir,
    },
)

# A layer's `dnf_*` attrs, as written. The layer hands these to dnf planners
# untouched: they're adjustments to the flavor's defaults, and only the
# feature that depends on the flavor can turn them into actual inputs. The
# polymorphic attrs keep the layer rule's shapes (a repo_set, a list of
# repos, a repo's logical_id as a string, and so on).
DnfLayerAttrs = record(
    available_repos = field(typing.Any, default = None),
    additional_repos = field(typing.Any, default = None),
    auto_additional_repos = field(list[Dependency], default = []),
    exclude_repos = field(list[str], default = []),
    excluded_rpms = field(list[str] | None, default = None),
    versionlock = field(Artifact | None, default = None),
    versionlock_extend = field(dict[str, str], default = {}),
)

DnfInputs = record(
    available_repos = list[Dependency],
    excluded_rpms = list[str],
    versionlock = Artifact | None,
    versionlock_extend = dict[str, str],
)

def _extra_repo_name_to_repo(repo_name: str, dnf_info: FlavorDnfInfo) -> Dependency | None:
    default_repos = list(dnf_info.default_repo_set[YumRepoSetInfo].repos.values())
    extra_repos = list(dnf_info.default_extra_repo_set[YumRepoSetInfo].repos.values())

    for repo in extra_repos:
        if repo[YumRepoInfo].logical_id == repo_name:
            return repo

    for repo in default_repos:
        if repo[YumRepoInfo].logical_id == repo_name:
            return None

    fail(
        "Unknown extra repo: {}. Possible choices are {}".format(
            repo_name,
            [repo[YumRepoInfo].logical_id for repo in extra_repos],
        )
    )

def dnf_inputs(*, flavor: FlavorInfo, layer_attrs: DnfLayerAttrs, what: str) -> DnfInputs:
    """The repos and pins a dnf planner gets: the flavor's defaults, as the
    layer's `dnf_*` attrs adjust them."""
    dnf_info = require_flavor_dnf_info(flavor, what)

    # Copy the lists this mutates, since every dnf planner in a layer
    # resolves the same layer attrs
    dnf_available_repos = []
    if types.is_list(layer_attrs.available_repos):
        dnf_available_repos = list(layer_attrs.available_repos)
    elif layer_attrs.available_repos != None:
        dnf_available_repos = list(layer_attrs.available_repos[YumRepoSetInfo].repos.values())
    else:
        dnf_available_repos = list(dnf_info.default_repo_set[YumRepoSetInfo].repos.values())

    dnf_additional_repos = layer_attrs.additional_repos or []
    if not types.is_list(dnf_additional_repos):
        dnf_additional_repos = [dnf_additional_repos]

    dnf_additional_repos = dnf_additional_repos + layer_attrs.auto_additional_repos

    for repo in dnf_additional_repos:
        if types.is_string(repo):
            extra_repo = _extra_repo_name_to_repo(repo, dnf_info)
            if extra_repo != None:
                dnf_available_repos.append(extra_repo)
        elif YumRepoSetInfo in repo:
            dnf_available_repos.extend(repo[YumRepoSetInfo].repos.values())
        elif YumRepoInfo in repo:
            dnf_available_repos.append(repo)
        else:
            fail("Unknown type for repo {} in dnf_additional_repos: ".format(repo))

    for logical_id in layer_attrs.exclude_repos:
        to_remove = None
        for repo in dnf_available_repos:
            if repo[YumRepoInfo].logical_id == logical_id:
                to_remove = repo
                break
        if not to_remove:
            fail(
                "Logical id '{}' does not match any repo ({}), remove it".format(
                    logical_id,
                    [r[YumRepoInfo].logical_id for r in dnf_available_repos],
                )
            )
        dnf_available_repos.remove(to_remove)

    dnf_versionlock = layer_attrs.versionlock or dnf_info.default_versionlock
    dnf_excluded_rpms = list(layer_attrs.excluded_rpms) if layer_attrs.excluded_rpms != None else list(dnf_info.default_excluded_rpms)

    # rpmsign is missing a dependency: /usr/lib64/libtss2-rc.so.0
    # (P557719932). This failure occurss because tpm2-tss provides
    # /usr/lib64/libtss2-rc.so.0, but aziot-identity-service contains
    # /usr/lib64/aziot-identity-service/libtss2-rc.so.0 and dnf will happily
    # install that to satisfy the rpmsign dependency, even though it doesn't
    # actually do that. Since aziot-identity-service isn't actually used
    # anywhere, just exclude it
    if "aziot-identity-service" not in dnf_excluded_rpms:
        dnf_excluded_rpms.append("aziot-identity-service")

    return DnfInputs(
        available_repos = dnf_available_repos,
        excluded_rpms = dnf_excluded_rpms,
        versionlock = dnf_versionlock,
        versionlock_extend = layer_attrs.versionlock_extend,
    )
