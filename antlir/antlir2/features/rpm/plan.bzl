# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("@prelude//:paths.bzl", "paths")
load("//antlir/antlir2/bzl:layer_arg.bzl", "layer_arg")
load(
    "//antlir/antlir2/bzl:types.bzl",
    "BuildApplianceInfo",  # @unused Used as type
    "FlavorInfo",
    "LayerContents",  # @unused Used as type
)
load(
    "//antlir/antlir2/bzl/dnf:defs.bzl",
    "DnfLayerAttrs",  # @unused Used as type
    "add_repo_to_tree",
    "dnf_inputs",
    "repodata_only_local_repos",
)
load(
    "//antlir/antlir2/features:feature_info.bzl",
    "PlanInfo",
    "Planner",
    "feature_record",  # @unused Used as type
)
load("//antlir/antlir2/package_managers/snapshot:download.bzl", "download")
load("//antlir/antlir2/package_managers/yum:repo.bzl", "YumRepoInfo")

def _plan_fn(
    *,
    ctx: AnalysisContext,
    identifier: str,
    feature: feature_record | typing.Any,
    flavor: FlavorInfo,
    dnf_layer_attrs: DnfLayerAttrs,
    resolve_cmd: RunInfo,
    yum_repos: list[Dependency] | None = None,
    **kwargs,
) -> list[PlanInfo]:
    # The flavor says which repos and pins its images install from, which
    # the layer's `dnf_*` attrs may still adjust
    inputs = dnf_inputs(
        flavor = flavor,
        layer_attrs = dnf_layer_attrs,
        what = "feature '{}'".format(feature.feature_type),
    )
    items = ctx.actions.declare_output(identifier, "rpm/items.json", has_content_based_path = False)
    items = ctx.actions.write_json(items, feature.analysis.data.items, with_inputs = True)
    res = plan(
        ctx = ctx,
        identifier = identifier,
        items = items,
        dnf_available_repos = inputs.available_repos,
        dnf_versionlock = inputs.versionlock,
        dnf_versionlock_extend = inputs.versionlock_extend,
        dnf_excluded_rpms = inputs.excluded_rpms,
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
            "facts": res.facts_file,
            "repodatas": res.repodatas,
            "tx": res.tx_file,
        },
        extend_facts_json = [res.facts_file],
    )

def _build_final_repos_impl(
    actions: AnalysisActions,
    tx: ArtifactValue,
    repos: list,
    dir: OutputArtifact,
):
    """
    Build the final repos directory containing repodata + RPMs.

    Repos are keyed by their dnf-safe id. The resolver already attached
    each installed package's href and checksums to the transaction, so
    this side doesn't have to look anything up in packages.json again.
    """
    tx_content = tx.read_json()
    tree = {}
    by_repo = {repo_info.dnf_safe_id: repo_info for repo_info in repos}

    # All repodata is made available even if there are no rpms being
    # installed from that repository, because chef queries dnf at runtime.
    for repo_id, repo_i in by_repo.items():
        add_repo_to_tree(
            tree,
            repo_id = repo_id,
            repodata = repo_i.repodata,
            gpg_keys = repo_i.gpg_keys,
            dnf_conf_json = repo_i.dnf_conf_json,
        )

    # Snapshotted and local repos provide each member through the repo
    # rule, transcoded once per RPM when this configuration supports
    # reflink. Live repos have no members, so they still download from
    # the href and checksums the resolver attached to the transaction.
    for install in tx_content["install"]:
        if install["repo"] == None:
            continue
        repo_id = install["repo"]
        if repo_id not in by_repo:
            fail("transaction installs from repo {}, which wasn't available to this layer ({})".format(repo_id, sorted(by_repo)))
        repo_i = by_repo[repo_id]
        href = install.get("href")
        if not href:
            fail(
                "resolver did not provide an href for {} from repo {}, so there is no way to place it in the repos directory".format(
                    install.get("nevra", "<unknown>"),
                    repo_id,
                )
            )
        package = install["package"]
        nevra = "{}_{}:{}-{}_{}".format(package["name"], package["epoch"], package["version"], package["release"], package["arch"])
        if nevra in repo_i.members:
            rpm = repo_i.members[nevra]
        elif isinstance(repo_i.baseurl, Label):
            fail(
                "{} is a local repository and has nowhere to download from, but the transaction wants {} and the repo does not provide it".format(
                    repo_i.baseurl,
                    nevra,
                )
            )
        else:
            checksums = install.get("checksums") or {}
            size = install.get("size")
            rpm = download(
                actions = actions,
                url = repo_i.baseurl + href,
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
        "repos": dynattrs.value(list),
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
    facts = ctx.actions.declare_output(identifier, "rpm/facts.json", has_content_based_path = False)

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
            cmd_args(facts.as_output(), format = "--facts-out={}"),
        ),
        category = "rpm_plan",
        identifier = identifier,
        # local_only if the parent is only available as a subvol
        local_only = bool(parent_layer_contents and parent_layer_contents.subvol_symlink),
    )

    repos = ctx.actions.declare_output(identifier, "dnf_repos", dir = True, has_content_based_path = False)
    ctx.actions.dynamic_output_new(
        _build_final_repos(
            tx = tx,
            repos = [dep[YumRepoInfo] for dep in all_repos],
            dir = repos.as_output(),
        )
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
        facts_file = facts,
    )

def rpm_planner(
    *,
    plan: Dependency,
    resolve_cmd: RunInfo,
    flavor: Dependency,
    versionlock_hard_enforce: bool,
    yum_repos: list[Dependency] | None = None,
) -> Planner:
    return Planner(
        fn = _plan_fn,
        parent_layer_contents = True,
        build_appliance = True,
        dnf = True,
        label = True,
        target_arch = True,
        kwargs = {
            "flavor": flavor[FlavorInfo],
            "plan": plan,
            "resolve_cmd": resolve_cmd,
            "versionlock_hard_enforce": versionlock_hard_enforce,
            "yum_repos": yum_repos or [],
        },
    )
