# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("@prelude//:paths.bzl", "paths")
load("//antlir/antlir2/bzl:layer_arg.bzl", "layer_arg")
load(
    "//antlir/antlir2/bzl:types.bzl",
    "BuildApplianceInfo",  # @unused Used as type
    "FlavorInfo",  # @unused Used as type
    "LayerContents",  # @unused Used as type
    "require_flavor_dnf_info",
)
load(
    "//antlir/antlir2/bzl/dnf:defs.bzl",
    "add_repo_to_tree",
    "best_rpm_artifact",
    "compiler_plan_to_local_repos",
    "repodata_only_local_repos",
)
load(
    "//antlir/antlir2/features:feature_info.bzl",
    "PlanInfo",
    "Planner",
    "feature_record",  # @unused Used as type
)
load("//antlir/antlir2/package_managers/dnf/rules:repo.bzl", "RepoInfo")
load("//antlir/antlir2/package_managers/dnf/rules:rpm.bzl", "package_href")
load("//antlir/antlir2/package_managers/snapshot:download.bzl", "download")
load("//antlir/antlir2/package_managers/yum:repo.bzl", "YumRepoInfo")

def _plan_fn(
    *,
    ctx: AnalysisContext,
    identifier: str,
    feature: feature_record | typing.Any,
    dnf_available_repos: list[Dependency],
    resolve_cmd: RunInfo,
    yum_repos: list[Dependency] | None = None,
    **kwargs,
) -> list[PlanInfo]:
    items = ctx.actions.declare_output(identifier, "rpm/items.json", has_content_based_path = False)
    items = ctx.actions.write_json(items, feature.analysis.data.items, with_inputs = True)
    res = plan(
        ctx = ctx,
        identifier = identifier,
        items = items,
        dnf_available_repos = dnf_available_repos,
        yum_repos = yum_repos or [],
        resolve_cmd = resolve_cmd,
        **kwargs,
    )
    return [plan_info(res)]

# Turn the result of the 'plan' function into a PlanInfo
def plan_info(res: struct) -> PlanInfo:
    return PlanInfo(
        id = "rpm",
        output = res.plan_json,
        hidden = res.hidden,
        sub_artifacts = {
            "repodatas": res.repodatas,
            "tx": res.tx_file,
        },
    )

def _build_final_repos_impl(
    actions: AnalysisActions,
    tx: ArtifactValue,
    old_repos: list,
    new_repos: list,
    reflink_flavor: str | None,
    dir: OutputArtifact,
):
    """
    Build the final repos directory containing repodata + RPMs.
    Handles both old RepoInfo (materialized from buck artifacts) and new
    YumRepoInfo (provided by the repo rule, which transcodes members
    with rpm2extents when this configuration supports reflink).
    """
    tx_content = tx.read_json()
    tree = {}

    # Collect old repos keyed by id -> {nevras: {}, repo_info}
    by_old_repo = {}
    for repo_info in old_repos:
        by_old_repo[repo_info.id] = {"nevras": {}, "repo_info": repo_info}
        for rpm_info in repo_info.all_rpms:
            by_old_repo[repo_info.id]["nevras"][rpm_info.nevra] = rpm_info

    # New repos are keyed by their dnf-safe id; the resolver already
    # attached each installed package's download info (href + checksums)
    # to the transaction, so all this side needs is the baseurl to join
    # the href against - no packages.json or index.json re-lookup.
    new_repo_map = {}
    for repo_info in new_repos:
        repo_id = repo_info.dnf_safe_id
        new_repo_map[repo_id] = {
            "baseurl": repo_info.baseurl,
            "id": repo_id,
            "repo_info": repo_info,
        }

    # all repodata is made available even if there are no rpms being installed
    # from that repository, because chef queries dnf at runtime
    for repo_id, repo_data in by_old_repo.items():
        repo_i = repo_data["repo_info"]
        add_repo_to_tree(
            tree,
            repo_id = repo_id,
            repodata = repo_i.repodata,
            gpg_keys = repo_i.gpg_keys,
            dnf_conf_json = repo_i.dnf_conf_json,
        )

    for repo_id, repo_data in new_repo_map.items():
        repo_i = repo_data["repo_info"]
        add_repo_to_tree(
            tree,
            repo_id = repo_id,
            repodata = repo_i.repodata,
            gpg_keys = repo_i.gpg_keys,
            dnf_conf_json = repo_i.dnf_conf_json,
        )

    # Materialize old RPMs from transaction
    for install in tx_content["install"]:
        if install["repo"] == None:
            continue
        if install["repo"] in new_repo_map:
            # Will be handled by download logic below
            continue
        nevra = "{name}-{epoch}:{version}-{release}.{arch}".format(**install["package"])
        for repo_data in by_old_repo.values():
            if nevra in repo_data["nevras"]:
                repo_i = repo_data["repo_info"]
                rpm_i = repo_data["nevras"][nevra]
                artifact = best_rpm_artifact(rpm_info = rpm_i, reflink_flavor = reflink_flavor)
                tree[paths.join(repo_i.id, package_href(nevra, rpm_i.pkgid))] = artifact

    # Snapshotted and local repos provide each member through the repo
    # rule, transcoded once per RPM when this configuration supports
    # reflink. Live repos have no members, so they still download from
    # the href and checksums the resolver attached to the transaction.
    for install in tx_content["install"]:
        if install["repo"] == None:
            continue
        repo_id = install["repo"]
        if repo_id not in new_repo_map:
            continue
        repo_data = new_repo_map[repo_id]
        href = install.get("href")
        if not href:
            fail(
                "resolver did not provide a download href for {} from repo {}; new-style repos are downloaded from repodata alone, with no index.json fallback".format(
                    install.get("nevra", "<unknown>"),
                    repo_id,
                )
            )
        package = install["package"]
        nevra = "{}_{}:{}-{}_{}".format(package["name"], package["epoch"], package["version"], package["release"], package["arch"])
        repo_i = repo_data["repo_info"]
        if nevra in repo_i.members:
            rpm = repo_i.members[nevra]
        elif isinstance(repo_data["baseurl"], Label):
            fail(
                "{} is a local repository and has nowhere to download from, but the transaction wants {} and the repo does not provide it".format(
                    repo_data["baseurl"],
                    nevra,
                )
            )
        else:
            checksums = install.get("checksums") or {}
            size = install.get("size")
            rpm = download(
                actions = actions,
                url = repo_data["baseurl"] + href,
                out_name = paths.join(repo_id, href),
                checksums = checksums,
                # `read_json` may surface large sizes as floats; coerce
                # back (exact for any realistic blob size, as in
                # download_packages_subtargets).
                size_bytes = int(size) if size != None else None,
                allow_nondeterministic_downloads = not checksums,
            )
        tree[paths.join(repo_id, href)] = rpm

    actions.copied_dir(dir, tree)
    return []

_build_final_repos = dynamic_actions(
    impl = _build_final_repos_impl,
    attrs = {
        "dir": dynattrs.output(),
        "new_repos": dynattrs.value(list),
        "old_repos": dynattrs.value(list),
        "reflink_flavor": dynattrs.value(str | None),
        "tx": dynattrs.artifact_value(),
    },
)

def plan(
    *,
    ctx: AnalysisContext,
    identifier: str,
    rootless: bool,
    items: Artifact | typing.Any,
    label: Label,
    flavor: FlavorInfo | typing.Any,
    build_appliance: BuildApplianceInfo | typing.Any,
    parent_layer_contents: LayerContents | None | typing.Any,
    dnf_available_repos: list[Dependency],
    yum_repos: list[Dependency] | None = None,
    dnf_versionlock: Artifact | None,
    dnf_versionlock_extend: dict[str, str],
    dnf_excluded_rpms: list[str],
    target_arch: str,
    resolve_cmd: RunInfo,
    plan: Dependency,
    versionlock_hard_enforce: bool,
) -> struct:
    tx = ctx.actions.declare_output(identifier, "rpm/transaction.json", has_content_based_path = False)

    # Merge layer repos and feature-attached yum repos
    all_repos = dnf_available_repos + (yum_repos or [])

    dnf_repodatas = ctx.actions.anon_target(
        repodata_only_local_repos,
        {
            "repos": all_repos,
        },
    ).artifact("repodatas")

    # Run without root if either explicitly configured to do so, or there is no
    # parent layer that we may need permission to read from
    rootless = rootless or not parent_layer_contents

    ctx.actions.run(
        cmd_args(
            "sudo" if not rootless else cmd_args(),
            plan[RunInfo],
            cmd_args(label, format = "--label={}"),
            "--rootless" if rootless else cmd_args(),
            layer_arg(parent_layer_contents, parent_layer_contents.configured_working_format, "--layer") if parent_layer_contents else cmd_args(),
            cmd_args(build_appliance.dir, format = "--build-appliance={}"),
            cmd_args(dnf_repodatas, format = "--repodatas={}"),
            cmd_args(dnf_versionlock, format = "--versionlock={}") if dnf_versionlock else cmd_args(),
            cmd_args(json.encode(dnf_versionlock_extend), format = "--versionlock-extend={}"),
            cmd_args(dnf_excluded_rpms, format = "--exclude-rpm={}"),
            cmd_args(target_arch, format = "--target-arch={}"),
            cmd_args(items, format = "--items={}"),
            cmd_args(resolve_cmd, format = "--resolve-cmd={}"),
            "--versionlock-hard-enforce" if versionlock_hard_enforce else cmd_args(),
            cmd_args(tx.as_output(), format = "--out={}"),
        ),
        category = "rpm_plan",
        identifier = identifier,
        # local_only if the parent is only available as a subvol
        local_only = bool(parent_layer_contents and parent_layer_contents.subvol_symlink),
    )

    # Separate old and new repos for final repos dir building. A local
    # repository provides both, and dnf resolved against its new repodata
    # above, so it has to be materialized through that provider too.
    old_repo_infos = []
    new_repo_infos = []
    for dep in all_repos:
        if YumRepoInfo in dep:
            new_repo_infos.append(dep[YumRepoInfo])
        elif RepoInfo in dep:
            old_repo_infos.append(dep[RepoInfo])

    # If there are any YumRepoInfo repos, use the mixed builder that downloads RPMs
    if new_repo_infos:
        repos_dir = ctx.actions.declare_output(identifier, "dnf_repos", dir = True, has_content_based_path = False)

        reflink_flavor = require_flavor_dnf_info(flavor, "feature 'rpm'").reflink_flavor

        ctx.actions.dynamic_output_new(
            _build_final_repos(
                tx = tx,
                old_repos = old_repo_infos,
                new_repos = new_repo_infos,
                reflink_flavor = reflink_flavor,
                dir = repos_dir.as_output(),
            )
        )
        repos = repos_dir
    else:
        # Old path: only RepoInfo repos
        repos = compiler_plan_to_local_repos(
            ctx = ctx,
            identifier = identifier,
            dnf_available_repos = old_repo_infos,
            tx = tx,
            reflink_flavor = require_flavor_dnf_info(flavor, "feature 'rpm'").reflink_flavor,
        )

    plan_json = ctx.actions.declare_output(identifier, "rpm/plan.json", has_content_based_path = False)
    out = ctx.actions.write_json(
        plan_json,
        struct(
            tx_file = tx,
            build_appliance = build_appliance.dir,
            repos = repos,
            versionlock = dnf_versionlock,
            versionlock_extend = dnf_versionlock_extend,
            excluded_rpms = dnf_excluded_rpms,
        ),
        with_inputs = True,
    )

    return struct(
        repodatas = dnf_repodatas,
        repos = repos,
        plan_json = plan_json,
        hidden = [out],
        tx_file = tx,
    )

def rpm_planner(
    *,
    plan: Dependency,
    resolve_cmd: RunInfo,
    versionlock_hard_enforce: bool,
    yum_repos: list[Dependency] | None = None,
) -> Planner:
    return Planner(
        fn = _plan_fn,
        parent_layer_contents = True,
        build_appliance = True,
        dnf = True,
        label = True,
        flavor = True,
        target_arch = True,
        kwargs = {
            "plan": plan,
            "resolve_cmd": resolve_cmd,
            "versionlock_hard_enforce": versionlock_hard_enforce,
            "yum_repos": yum_repos or [],
        },
    )
