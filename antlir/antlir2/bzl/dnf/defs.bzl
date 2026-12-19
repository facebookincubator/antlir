# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("@prelude//:paths.bzl", "paths")
load("//antlir/antlir2/package_managers/yum:repo.bzl", "YumRepoInfo")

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
