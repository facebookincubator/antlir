# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

# @oss-disable[end= ]: load("@fbsource//tools/target_determinator/macros:ci.bzl", "ci")
load("@prelude//utils:expect.bzl", "expect", "expect_non_none")
load("//antlir/antlir2/antlir2_error_handler:handler.bzl", "antlir2_error_handler")
load("//antlir/antlir2/antlir2_rootless:package.bzl", "antlir2_rootless_config_set", "get_antlir2_rootless")
load("//antlir/antlir2/bzl:binaries_require_repo.bzl", "binaries_require_repo")
load("//antlir/antlir2/bzl:build_phase.bzl", "BuildPhase")
load("//antlir/antlir2/bzl:layer_arg.bzl", "layer_arg")
load("//antlir/antlir2/bzl:selects.bzl", "selects")
load(
    "//antlir/antlir2/bzl:types.bzl",
    "BuildApplianceInfo",
    "FeatureInfo",
    "FlavorDnfInfo",  # @unused Used as type
    "FlavorInfo",
    "LayerContents",
    "LayerInfo",
)
load("//antlir/antlir2/bzl/feature:feature.bzl", "feature_attrs", "feature_rule", "reduce_features", "shared_features_attrs")
load("//antlir/bzl:oss_shim.bzl", all_fbpkg_mounts = "ret_empty_list") # @oss-enable
# @oss-disable[end= ]: load("//antlir/antlir2/bzl/image/facebook:fbpkg_mount_utils.bzl", "all_fbpkg_mounts")
load("//antlir/bzl:oss_shim.bzl", fb_defaults = "empty_dict") # @oss-enable
# @oss-disable[end= ]: load("//antlir/antlir2/bzl/image/facebook:layer.bzl", "fb_defaults")
load("//antlir/antlir2/features:defs.bzl", "FeaturePluginInfo", "FeaturePluginPluginKind")
load(
    "//antlir/antlir2/features/mount:mount.bzl",
    "DefaultMountpointInfo",
)
load("//antlir/antlir2/os:package.bzl", "get_default_os_for_package")
# @oss-disable[end= ]: load("//antlir/antlir2/os/facebook:package.bzl", "get_default_rou_for_package")
load("//antlir/antlir2/package_managers/dnf/rules:repo.bzl", "RepoInfo", "RepoSetInfo")
load("//antlir/antlir2/package_managers/yum:repo.bzl", "YumRepoInfo")
load("//antlir/antlir2/toolchain:defs.bzl", "Antlir2ToolchainInfo")
load("//antlir/bzl:build_defs.bzl", "config", "get_visibility")
load("//antlir/bzl:constants.bzl", "REPO_CFG")
load("//antlir/bzl:internal_external.bzl", "is_facebook")
load("//antlir/bzl:types.bzl", "types")
load(":cfg.bzl", "attrs_selected_by_cfg", "cfg_attrs", "layer_cfg")
load(":depgraph.bzl", "build_depgraph", "feature_instances")
load(":mount_types.bzl", "mount_record")  # @unused Used as type
load(
    ":mounts.bzl",
    "all_mounts",
    "container_mount_args",
)

def _compile(
    *,
    ctx: AnalysisContext,
    identifier: str,
    parent: LayerContents | typing.Any | None,
    working_format: str,
    logs: OutputArtifact,
    rootless: bool,
    target_arch: str,
    plugins: list[FeaturePluginInfo | typing.Any],
    topo_features: Artifact,
    plans: typing.Any,
    hidden_deps: typing.Any,
    parent_facts_db: Artifact | None = None,
    build_appliance: BuildApplianceInfo | Provider | None = None,
    # Struct holding the compile outputs requested by this phase's
    # features (see FeatureAnalysis.compile_output_names): a JSON artifact
    # listing, per feature instance id, the output names and the
    # artifacts declared for them in this rule's analysis. Passed to
    # the compile action only, so the compile binary can store the
    # paths in the CompilerContext for each feature.
    compile_outputs: Artifact | None = None,
    # The artifacts listed in `compile_outputs`. Binding them as outputs
    # of this action is what makes the compiler implementations' writes
    # land in buck-out as those artifacts.
    compile_output_artifacts: list[Artifact] = [],
) -> (LayerContents, Artifact):
    """
    Compile features into a new image layer
    """
    antlir2 = ctx.attrs.antlir2[Antlir2ToolchainInfo].antlir2
    parent_arg = layer_arg(parent, working_format, "--layer")
    if working_format == "btrfs":
        subvol_symlink = ctx.actions.declare_output(identifier, "subvol_symlink", has_content_based_path = False)
        cad_stack_top = None
        out_arg = cmd_args(subvol_symlink.as_output(), format = "--output={}")
        contents = LayerContents(
            subvol_symlink = subvol_symlink,
            subvol_symlink_rootless = rootless,
            configured_working_format = "btrfs",
        )
    elif working_format == "cad-stack":
        parent_stack = parent.cad_stack if parent else []
        cad_stack_top = ctx.actions.declare_output(identifier, "cad_stack")
        out_arg = cmd_args(cad_stack_top.as_output(), format = "--output={}")

        # The materialize_to_subvol action is local_only, so we can only
        # create it when the execution platform supports local execution.
        # The only case where it doesn't is "force-remote".
        # When we can't materialize locally, let consumers (like
        # image_test) create their own with a local-capable platform.
        can_materialize_locally = ctx.attrs._exec_mode != "force-remote"
        subvol_symlink = ctx.actions.declare_output(identifier, "subvol_symlink") if can_materialize_locally else None

        contents = LayerContents(
            subvol_symlink = subvol_symlink,
            subvol_symlink_rootless = rootless,
            cad_stack = [cad_stack_top] + parent_stack,
            configured_working_format = "cad-stack",
        )
    else:
        fail("unknown working format '{}'".format(working_format))

    facts_db_out = ctx.actions.declare_output(identifier, "facts", has_content_based_path = False)

    local_only = (
        # btrfs subvolumes can only exist locally
        working_format == "btrfs"
        or
        # no sudo access on remote execution
        not ctx.attrs._rootless
        or
        # aarch64 can only run remotely on aarch64 RE workers, which
        # are selected by exec_compatible_with when force-remote is set
        (target_arch == "aarch64" and ctx.attrs._exec_mode != "force-remote")
        or ctx.attrs._exec_mode == "force-local"
    )

    ctx.actions.run(
        cmd_args(
            # Preserve scratch-path env vars through sudo so that features
            # (e.g. test-only build_environment) can serialize them into the
            # image, and so the build itself can place tempdirs under
            # buck-out/ where tests can inspect them.
            cmd_args("sudo", "--preserve-env=BUCK_SCRATCH_PATH,TMPDIR") if not rootless else cmd_args(),
            antlir2,
            cmd_args(logs, format = "--logs={}"),
            "compile",
            cmd_args(str(ctx.label), format = "--label={}"),
            parent_arg,
            out_arg,
            cmd_args("--rootless") if rootless else cmd_args(),
            cmd_args(target_arch, format = "--target-arch={}"),
            cmd_args(ctx.attrs._package_manager, format = "--package-manager={}"),
            [cmd_args(plugin.plugin, format = "--plugin={}", hidden = [plugin.libs]) for plugin in plugins],
            cmd_args(topo_features, format = "--features={}"),
            cmd_args(plans, format = "--plans={}"),
            cmd_args(working_format, format = "--working-format={}"),
            cmd_args(parent_facts_db, format = "--parent-facts-db={}") if parent_facts_db else cmd_args(),
            cmd_args(facts_db_out.as_output(), format = "--facts-db-out={}"),
            cmd_args(build_appliance.dir, format = "--build-appliance={}") if build_appliance else cmd_args(),
            cmd_args(compile_outputs, format = "--compile-outputs={}") if compile_outputs else cmd_args(),
            hidden = hidden_deps + [artifact.as_output() for artifact in compile_output_artifacts],
        ),
        category = "antlir2",
        env = {
            "RUST_LOG": "antlir2=trace",
        },
        identifier = identifier,
        local_only = local_only,
        prefer_remote = not local_only and (ctx.attrs._exec_mode == "force-remote"),
        # the old output is used to clean up the local subvolume
        no_outputs_cleanup = working_format == "btrfs",
        error_handler = antlir2_error_handler,
    )

    if working_format == "cad-stack" and subvol_symlink:
        # create a local action that can be used to materialize the
        # cad-stack directory to a local subvolume for use by rules
        # that don't yet understand cad-stack natively
        ctx.actions.run(
            cmd_args(
                cmd_args("sudo") if not rootless else cmd_args(),
                antlir2,
                "cad-stack",
                "materialize",
                cmd_args("--rootless") if rootless else cmd_args(),
                layer_arg(contents, working_format, "--layer"),
                cmd_args(subvol_symlink.as_output(), format = "--subvol-symlink={}"),
            ),
            category = "materialize_to_subvol",
            env = {
                "RUST_LOG": "antlir2=trace",
            },
            identifier = identifier,
            # by definition this is a local subvolume
            local_only = True,
        )

    return contents, facts_db_out

def _compile_outputs(
    *, ctx: AnalysisContext, identifier: str, phase: BuildPhase, features: list
) -> (Artifact | None, list[Artifact], dict[str, list[Provider]]):
    """
    Build the compile-outputs struct for one phase.

    Features request compile outputs by name (see
    FeatureAnalysis.compile_output_names). Declare one artifact per
    requested output, collect them into the struct passed to the compile
    action only, and surface them as debug subtargets under
    [debug][<phase>][features]. The struct is written without inputs so
    its artifact paths are only strings here; the artifacts are bound as
    outputs of the compile action by _compile.

    Returns (struct artifact, output artifacts, debug subtargets), with
    no struct artifact when no feature requested an output.
    """
    entries = []
    artifacts = []
    sub_targets = {}
    for instance in feature_instances(features, phase):
        names = instance.feature.analysis.compile_output_names
        if not names:
            continue
        feature_sub_targets = {}
        for name in names:
            if name in feature_sub_targets:
                fail("feature '{}' in phase '{}' requests compile output '{}' more than once".format(instance.id, phase.value, name))
            artifact = ctx.actions.declare_output(
                identifier, "compile_outputs/{}/{}/{}".format(phase.value, instance.index, name), has_content_based_path = False
            )
            entries.append(
                struct(
                    id = instance.id,
                    name = name,
                    path = artifact,
                )
            )
            artifacts.append(artifact)
            feature_sub_targets[name] = [DefaultInfo(artifact)]
        sub_targets[instance.id] = [DefaultInfo(sub_targets = feature_sub_targets)]

    if not entries:
        return None, [], {}

    compile_outputs = ctx.actions.write_json(
        ctx.actions.declare_output(identifier, "compile_outputs.json", has_content_based_path = False),
        entries,
    )
    return compile_outputs, artifacts, sub_targets

def _container_sub_target(
    binary: Dependency | None, layer: LayerContents, mounts: list[mount_record], rootless: bool, binaries_require_repo: bool | None
) -> list[Provider]:
    if not binary:
        return [DefaultInfo()]
    dev_mode_args = cmd_args()
    if binaries_require_repo:
        dev_mode_args = cmd_args(
            "--artifacts-require-repo",
            cmd_args([cmd_args("--bind-mount-ro", p, p) for p in REPO_CFG.host_mounts_for_repo_artifacts]),
        )
    return [
        DefaultInfo(),
        RunInfo(
            cmd_args(
                "sudo" if not rootless else cmd_args(),
                binary[RunInfo],
                "--rootless" if rootless else cmd_args(),
                cmd_args(layer.subvol_symlink, format = "--subvol={}"),
                cmd_args([container_mount_args(mount) for mount in mounts]),
                dev_mode_args,
            )
        ),
    ]

def _impl(ctx: AnalysisContext) -> Promise:
    feature_anon_kwargs = {key.removeprefix("_feature_"): getattr(ctx.attrs, key) for key in dir(ctx.attrs) if key.startswith("_feature_")}
    feature_anon_kwargs["name"] = str(ctx.label.raw_target())
    return ctx.actions.anon_target(
        feature_rule,
        feature_anon_kwargs,
    ).promise.map(partial(_impl_with_features, ctx = ctx))

def _extra_repo_name_to_repo(repo_name: str, dnf_info: FlavorDnfInfo) -> Dependency | None:
    default_repos = dnf_info.default_repo_set[RepoSetInfo].repos
    extra_repos = dnf_info.default_extra_repo_set[RepoSetInfo].repos

    for repo in extra_repos:
        if repo[RepoInfo].logical_id == repo_name:
            return repo

    for repo in default_repos:
        if repo[RepoInfo].logical_id == repo_name:
            return None

    fail(
        "Unknown extra repo: {}. Possible choices are {}".format(
            repo_name,
            [repo[RepoInfo].logical_id for repo in extra_repos],
        )
    )

def _dnf_inputs(ctx: AnalysisContext, dnf_info: FlavorDnfInfo | None) -> struct | None:
    """The repos and pins dnf planners get: the flavor's defaults, as this
    layer's `dnf_*` attrs adjust them. None when the flavor isn't a dnf
    flavor, since then there's nothing for those attrs to adjust."""
    if not dnf_info:
        return None

    dnf_available_repos = []
    if types.is_list(ctx.attrs.dnf_available_repos):
        dnf_available_repos = ctx.attrs.dnf_available_repos
    elif ctx.attrs.dnf_available_repos != None:
        dnf_available_repos = list(ctx.attrs.dnf_available_repos[RepoSetInfo].repos)
    else:
        dnf_available_repos = list(dnf_info.default_repo_set[RepoSetInfo].repos)

    dnf_additional_repos = ctx.attrs.dnf_additional_repos or []
    if not types.is_list(dnf_additional_repos):
        dnf_additional_repos = [dnf_additional_repos]

    dnf_additional_repos = dnf_additional_repos + ctx.attrs._dnf_auto_additional_repos

    for repo in dnf_additional_repos:
        if types.is_string(repo):
            extra_repo = _extra_repo_name_to_repo(repo, dnf_info)
            if extra_repo != None:
                dnf_available_repos.append(extra_repo)
        elif RepoSetInfo in repo:
            dnf_available_repos.extend(repo[RepoSetInfo].repos)
        elif RepoInfo in repo or YumRepoInfo in repo:
            dnf_available_repos.append(repo)
        else:
            fail("Unknown type for repo {} in dnf_additional_repos: ".format(repo))

    for logical_id in ctx.attrs.dnf_exclude_repos:
        to_remove = None
        for repo in dnf_available_repos:
            if RepoInfo in repo and repo[RepoInfo].logical_id == logical_id:
                to_remove = repo
                break
            # YumRepoInfo no longer has logical_id, so we don't support excluding it by logical_id
            # (it will be matched via feature-level repos instead)
        if not to_remove:
            fail(
                "Logical id '{}' does not match any repo ({}), remove it".format(
                    logical_id,
                    [r[RepoInfo].logical_id for r in dnf_available_repos if RepoInfo in r],
                )
            )
        dnf_available_repos.remove(to_remove)

    dnf_versionlock = ctx.attrs.dnf_versionlock or dnf_info.default_versionlock
    dnf_excluded_rpms = list(ctx.attrs.dnf_excluded_rpms) if ctx.attrs.dnf_excluded_rpms != None else list(dnf_info.default_excluded_rpms)

    # rpmsign is missing a dependency: /usr/lib64/libtss2-rc.so.0
    # (P557719932). This failure occurss because tpm2-tss provides
    # /usr/lib64/libtss2-rc.so.0, but aziot-identity-service contains
    # /usr/lib64/aziot-identity-service/libtss2-rc.so.0 and dnf will happily
    # install that to satisfy the rpmsign dependency, even though it doesn't
    # actually do that. Since aziot-identity-service isn't actually used
    # anywhere, just exclude it
    if "aziot-identity-service" not in dnf_excluded_rpms:
        dnf_excluded_rpms.append("aziot-identity-service")

    return struct(
        available_repos = dnf_available_repos,
        excluded_rpms = dnf_excluded_rpms,
        versionlock = dnf_versionlock,
    )

def _impl_with_features(features: ProviderCollection, *, ctx: AnalysisContext) -> list[Provider]:
    flavor = None
    if ctx.attrs.parent_layer and ctx.attrs.flavor:
        parent_flavor = ctx.attrs.parent_layer[LayerInfo].flavor
        if parent_flavor:
            expect(
                ctx.attrs.flavor[FlavorInfo].label.raw_target() == parent_flavor[FlavorInfo].label.raw_target(),
                "{}: flavor ({}) was different from parent_layer's ({}) flavor ({})",
                ctx.label.raw_target(),
                ctx.attrs.flavor[FlavorInfo].label.raw_target(),
                ctx.attrs.parent_layer.label.raw_target(),
                parent_flavor[FlavorInfo].label.raw_target(),
            )
    if ctx.attrs.parent_layer:
        flavor = ctx.attrs.parent_layer[LayerInfo].flavor
    if not flavor:
        flavor = ctx.attrs.flavor
    flavor_info = flavor[FlavorInfo] if flavor else None
    build_appliance = ctx.attrs.build_appliance

    # Expose a number of things as sub-targets for both humans doing `buck
    # build` and cases where we must access a specific output from the macro
    # layer where we don't have proper rules and access to providers
    sub_targets = {
        "features": [features[FeatureInfo], features[DefaultInfo]],
    }
    if ctx.attrs.parent_layer:
        sub_targets["parent_layer"] = ctx.attrs.parent_layer.providers

    if flavor:
        sub_targets["flavor"] = flavor.providers

    all_features = features[FeatureInfo].features

    toolchain = ctx.attrs.antlir2[Antlir2ToolchainInfo]
    plugin_list = (ctx.attrs._plugins or []) + (ctx.plugins[FeaturePluginPluginKind] if FeaturePluginPluginKind in ctx.plugins else [])
    all_plugins = dict(toolchain.feature_plugins)
    for plugin in plugin_list:
        all_plugins[str(plugin.label.raw_target())] = plugin[FeaturePluginInfo]

    dnf_inputs = _dnf_inputs(ctx, flavor_info.package_manager_info.dnf if flavor_info else None)

    # The image build is split into phases based on features' `build_phase`
    # property.
    # This gets us some caching benefits (for example, if a feature in a layer
    # changed but does not change the rpm installations, that intermediate layer
    # can still be cached and not have to re-install rpms).
    #
    # Equally importantly, this enables more correctness in the dependency
    # graph, since the depgraph will immediately recognize any rpm-installed
    # files in the layer, users created by package installation, etc.
    #
    # Effectively, this is the same as if image authors separated their layer
    # rules into a layer that installs rpms, then an immediate child layer that
    # contains all the other features. In practice that's really hard and
    # inconvenient for image authors, but is incredibly useful for everyone
    # involved, so we can do it for them implicitly.

    working_format = ctx.attrs._working_format
    if ctx.attrs._working_format == "inherited":
        working_format = ctx.attrs.parent_layer[LayerInfo].contents.configured_working_format

    layer = ctx.attrs.parent_layer[LayerInfo].contents if ctx.attrs.parent_layer else None
    facts_db = ctx.attrs.parent_layer[LayerInfo].facts_db if ctx.attrs.parent_layer else None
    supplements = dict(ctx.attrs.parent_layer[LayerInfo].supplements) if ctx.attrs.parent_layer else {}
    debug_sub_targets = {}
    phase_contents = []

    # See Planner.previous_phase_plans for rationale
    previous_phase_plans = {}

    for phase in BuildPhase.values():
        phase = BuildPhase(phase)
        logs = {}
        phase_sub_targets = {}

        identifier = phase.value

        features = [
            feat
            for feat in all_features
            # Cross-cell enum type comparisons with bare == can fail, so compare
            # .value explicitly
            if feat.analysis.build_phase.value == phase.value
        ]

        # Build phase can be skipped if it doesn't contain any features, but if
        # this is the final phase and nothing has been built yet, we need to
        # fall through and produce an empty subvolume so it can still be used as
        # a parent_layer and/or snapshot its own parent's contents
        if not features and not (phase == BuildPhase("compile") and layer == None):
            continue

        # Some feature types must be reduced to one instance per phase (eg
        # package managers)
        features = reduce_features(features)

        # this could be ever-so-slightly more optimal by loading only the
        # plugins that are needed for this phase, but that's not a huge win
        # Bundled toolchains link the implementations into the binary, so
        # there are no plugin files to resolve or pass.
        phase_plugins = {}
        if not toolchain.bundled:
            for feat in features:
                plugin = str(feat.plugin)
                if plugin not in all_plugins:
                    fail(
                        "{}: '{}' was not found in the list of plugins ({}), but it was used - this should be impossible".format(
                            ctx.label, plugin, all_plugins.keys()
                        )
                    )
                phase_plugins[plugin] = all_plugins[plugin]

        target_arch = ctx.attrs._selected_target_arch

        # All deps that are needed for *compiling* the features (but not
        # depgraph analysis)
        compile_feature_hidden_deps = [
            [feat.analysis.required_artifacts for feat in features],
            [feat.analysis.required_run_infos for feat in features],
        ]

        # Cover all the other inputs needed for compiling a feature by writing
        # it to a json file. This is just an easy way to just traverse the
        # structure to find any artifacts, but this json file is not directly
        # read anywhere
        compile_feature_hidden_deps.append(
            ctx.actions.write_json(
                ctx.actions.declare_output(identifier, "features.json", has_content_based_path = False),
                [f.analysis.data for f in features],
                with_inputs = True,
            ),
        )

        extend_facts = []

        plans = {}
        plan_sub_targets = {}
        for feature in features:
            extend_facts.extend(feature.analysis.extend_facts_json)
            planner = feature.analysis.planner
            if planner:
                kwargs = {}
                if planner.label:
                    kwargs["label"] = ctx.label
                if planner.flavor:
                    kwargs["flavor"] = flavor_info
                if planner.build_appliance:
                    kwargs["build_appliance"] = build_appliance[BuildApplianceInfo]
                if planner.target_arch:
                    kwargs["target_arch"] = target_arch
                if planner.parent_layer_contents:
                    kwargs["parent_layer_contents"] = layer
                if planner.dnf:
                    if not dnf_inputs:
                        fail(
                            "feature '{}' requires a dnf flavor, but this layer's flavor is {}".format(
                                feature.feature_type,
                                flavor_info.label.raw_target() if flavor_info else "not set",
                            )
                        )
                    kwargs |= {
                        "dnf_available_repos": dnf_inputs.available_repos,
                        "dnf_excluded_rpms": dnf_inputs.excluded_rpms,
                        "dnf_versionlock": dnf_inputs.versionlock,
                        "dnf_versionlock_extend": ctx.attrs.dnf_versionlock_extend,
                    }
                for id in planner.previous_phase_plans:
                    if id not in previous_phase_plans:
                        fail("previous_phase_plan '{}' does not exist".format(id))
                    kwargs["previous_phase_plan_{}".format(id)] = previous_phase_plans[id]

                plan_infos = planner.fn(ctx = ctx, identifier = identifier, rootless = ctx.attrs._rootless, feature = feature, **(kwargs | planner.kwargs))
                for pi in plan_infos:
                    if pi.id in plans:
                        fail("plan ids should be unique, but got '{}' multiple times".format(pi.id))
                    plans[pi.id] = pi
                    compile_feature_hidden_deps.append(pi.hidden)
                    if pi.sub_artifacts:
                        plan_sub_targets[pi.id] = [
                            DefaultInfo(
                                pi.output,
                                sub_targets = {key: [DefaultInfo(artifact)] for key, artifact in pi.sub_artifacts.items()},
                            )
                        ]
                    extend_facts.extend(pi.extend_facts_json)
                    if pi.mutate_supplements:
                        supplements = pi.mutate_supplements(supplements)

            if feature.analysis.mutate_supplements:
                supplements = feature.analysis.mutate_supplements(supplements)
        previous_phase_plans = plans

        phase_sub_targets["plan"] = [DefaultInfo(sub_targets = plan_sub_targets)]

        plans = ctx.actions.write_json(
            ctx.actions.declare_output(identifier, "plans.json", has_content_based_path = False),
            {id: pi.output for id, pi in plans.items() if pi.output != None},
            with_inputs = True,
        )

        # facts_db also holds the depgraph
        facts_db, topo_features = build_depgraph(
            ctx = ctx,
            antlir2 = toolchain.antlir2,
            analyze_feature = toolchain.analyze_feature,
            bundled = toolchain.bundled,
            plugins = phase_plugins,
            features = features,
            extend_facts = extend_facts,
            identifier = identifier,
            parent = facts_db,
            phase = phase,
        )
        phase_sub_targets["depgraph"] = [DefaultInfo(facts_db)]
        phase_sub_targets["topo_features.json"] = [DefaultInfo(topo_features)]

        compile_outputs, compile_output_artifacts, phase_feature_debug_sub_targets = _compile_outputs(
            ctx = ctx,
            identifier = identifier,
            phase = phase,
            features = features,
        )

        logs["compile"] = ctx.actions.declare_output(identifier, "compile.log", has_content_based_path = False)
        layer, facts_db = _compile(
            ctx = ctx,
            identifier = identifier,
            parent = layer,
            working_format = working_format,
            logs = logs["compile"].as_output(),
            rootless = ctx.attrs._rootless,
            target_arch = ctx.attrs._selected_target_arch,
            plugins = phase_plugins.values(),
            topo_features = topo_features,
            plans = plans,
            hidden_deps = compile_feature_hidden_deps,
            parent_facts_db = facts_db,
            build_appliance = build_appliance[BuildApplianceInfo],
            compile_outputs = compile_outputs,
            compile_output_artifacts = compile_output_artifacts,
        )
        phase_contents.append((phase, layer))

        all_logs = ctx.actions.declare_output(identifier, "logs", dir = True, has_content_based_path = False)
        ctx.actions.symlinked_dir(all_logs, {key + ".log": artifact for key, artifact in logs.items()})
        if layer.subvol_symlink:
            phase_sub_targets["subvol_symlink"] = [DefaultInfo(layer.subvol_symlink)]
            phase_sub_targets["container"] = _container_sub_target(
                ctx.attrs._run_container,
                layer,
                mounts = all_mounts(
                    features = features,
                    parent_layer = ctx.attrs.parent_layer[LayerInfo] if ctx.attrs.parent_layer else None,
                ),
                rootless = ctx.attrs._rootless,
                binaries_require_repo = ctx.attrs._binaries_require_repo,
            )
        if layer.cad_stack:
            phase_sub_targets["cad_stack"] = [DefaultInfo(layer.cad_stack[0])]

        phase_debug_sub_targets = {
            "facts": [DefaultInfo(facts_db)],
            "logs": [DefaultInfo(all_logs, sub_targets = {key: [DefaultInfo(artifact)] for key, artifact in logs.items()})],
        }
        if phase_feature_debug_sub_targets:
            phase_debug_sub_targets["features"] = [DefaultInfo(sub_targets = phase_feature_debug_sub_targets)]

        debug_sub_targets[phase.value] = [
            DefaultInfo(
                sub_targets = phase_sub_targets | phase_debug_sub_targets,
            ),
        ]

    debug_sub_targets["facts"] = [DefaultInfo(facts_db)]

    parent_layer_info = ctx.attrs.parent_layer[LayerInfo] if ctx.attrs.parent_layer else None
    mounts = all_mounts(features = all_features, parent_layer = parent_layer_info)
    # @oss-disable[end= ]: mounts += all_fbpkg_mounts(features = all_features, parent_layer = parent_layer_info)

    sub_targets["debug"] = [DefaultInfo(sub_targets = debug_sub_targets)]

    if layer.subvol_symlink:
        sub_targets["container"] = _container_sub_target(
            ctx.attrs._run_container,
            layer,
            mounts,
            ctx.attrs._rootless,
            binaries_require_repo = ctx.attrs._binaries_require_repo,
        )

        sub_targets["subvol_symlink"] = [DefaultInfo(layer.subvol_symlink)]
    if layer.cad_stack:
        sub_targets["cad_stack"] = [DefaultInfo(layer.cad_stack[0])]

    providers = [
        DefaultInfo(
            layer.subvol_symlink,
            sub_targets = sub_targets,
        ),
        LayerInfo(
            facts_db = facts_db,
            flavor = flavor,
            label = ctx.label,
            mounts = mounts,
            parent = ctx.attrs.parent_layer,
            features = all_features,
            contents = layer,
            phase_contents = phase_contents,
            supplements = supplements,
        ),
    ]

    if ctx.attrs.default_mountpoint:
        providers.append(DefaultMountpointInfo(default_mountpoint = ctx.attrs.default_mountpoint))

    return providers

_layer_attrs = {
    "antlir2": attrs.toolchain_dep(default = "antlir//antlir/antlir2/toolchain:antlir2", providers = [Antlir2ToolchainInfo]),
    "default_mountpoint": attrs.option(attrs.string(), default = None),
    "dnf_additional_repos": attrs.option(
        attrs.one_of(
            attrs.dep(providers = [RepoSetInfo]),
            attrs.list(
                attrs.one_of(
                    # TODO: bring back providers when we only have YumRepoInfo,
                    # right now one_of doesn't let us express X or Y provider
                    attrs.dep(),
                    attrs.string(),
                ),
            ),
        ),
        default = None,
        doc = """
            Make more dnf repos available while building this layer.
        """,
    ),
    "dnf_available_repos": attrs.option(
        attrs.one_of(
            # TODO: bring back providers when we only have YumRepoInfo,
            # right now one_of doesn't let us express X or Y provider
            attrs.list(attrs.dep()),
            attrs.dep(providers = [RepoSetInfo]),
        ),
        default = None,
        doc = """
            Restrict the available dnf repos while building this layer to this
            repo_set and anything in dnf_additional_repos
        """,
    ),
    "dnf_exclude_repos": attrs.list(
        attrs.string(doc = "RepoInfo logical_id to exclude from the otherwise available repos"),
        default = [],
        doc = """
            Hide some repos from dnf resolution
        """,
    ),
    "dnf_excluded_rpms": attrs.option(
        attrs.list(attrs.string()),
        default = None,
    ),
    "dnf_versionlock": attrs.option(
        attrs.source(),
        default = None,
    ),
    "dnf_versionlock_extend": attrs.dict(
        attrs.string(doc = "rpm name"),
        attrs.string(doc = "rpm evra"),
        default = {},
    ),
    "labels": attrs.list(attrs.string(), default = []),
    "parent_layer": attrs.option(
        attrs.dep(providers = [LayerInfo]),
        default = None,
    ),
    "_binaries_require_repo": binaries_require_repo.optional_attr,
    "_dnf_auto_additional_repos": attrs.list(
        attrs.one_of(
            attrs.dep(providers = [RepoInfo]),
            attrs.dep(providers = [RepoSetInfo]),
            attrs.dep(providers = [YumRepoInfo]),
        ),
        # the true default is populated at the macro level
        default = [],
        doc = """
            Equivalent to 'dnf_additional_repos' but selected only by internal
            configurations (like systemd-cd).
        """,
    ),
    "_plugins": attrs.list(
        attrs.dep(providers = [FeaturePluginInfo]),
        default = [],
        doc = "Used as a way to pass plugins to anon layer targets",
    ),
    "_run_container": attrs.option(attrs.exec_dep(), default = None),
}

_layer_attrs.update(cfg_attrs())
_layer_attrs.update(attrs_selected_by_cfg)

_layer_attrs.update(
    {"_feature_" + key: val for key, val in shared_features_attrs.items()},
)

layer_rule = rule(
    impl = _impl,
    attrs = _layer_attrs,
    cfg = layer_cfg,
    uses_plugins = [FeaturePluginPluginKind],
)

def layer(
    *,
    name: str,
    # Features does not have a direct type hint, but it is still validated
    # by a type hint inside feature.bzl. Feature targets or
    # InlineFeatureInfo providers are accepted, at any level of nesting
    features = [],
    parent_layer: str | Select | None = None,
    default_os: str | None = None,
    default_rou: str | None = None,
    rootless: bool | None = None,
    compatible_with_os: list[str] | Select | None = None,
    visibility: list[str] | None = None,
    compatible_with = None,
    # mark whether or not this was an implicit layer that must inherit its
    # parent flavor configuration
    implicit_layer_reason: str | None = None,
    exec_compatible_with = None,
    **kwargs,
):
    """
    Create a new image layer

    Build a new image layer from the given `features` and `parent_layer`.
    """

    if "flavor" in kwargs:
        fail("flavor cannot be manually set on layer targets")
    if "_working_format" in kwargs:
        fail("_working_format cannot be manually set on layer targets")

    # exec_mode should only be set on package and test targets, not layers
    kwargs.pop("exec_mode", None)

    # Some layers must inherit their parent flavor and not the package setting,
    # but this should be a narrow use case mainly limited to antlir-owned macros.
    if implicit_layer_reason:
        kwargs["labels"] = kwargs.pop("labels", []) + ["antlir2-implicit-layer=" + implicit_layer_reason]
        if default_os or default_rou:
            fail("implicit layers must not set default_os or default_rou")
        kwargs["flavor"] = selects.apply(
            expect_non_none(parent_layer, msg = "parent_layer required for implicit layers"),
            lambda parent_layer: parent_layer + "[flavor]",
        )
        kwargs["_working_format"] = "inherited"

    force_flavor = kwargs.pop("force_flavor", None)
    if force_flavor:
        kwargs["flavor"] = force_flavor
        if default_os or default_rou:
            fail("force_flavor layers must not set default_os or default_rou")

    default_os = default_os or get_default_os_for_package()

    kwargs.update({"_feature_" + key: val for key, val in feature_attrs(features).items()})

    if is_facebook:
        # Set this as a default in the macro layer so that it doesn't need to be
        # set for anon layers
        kwargs.setdefault(
            "_dnf_auto_additional_repos",
            fb_defaults["_dnf_auto_additional_repos"],
        )

    kwargs["default_target_platform"] = config.get_platform_for_current_buildfile().target_platform

    # If the user didn't configure the rootless setting, default to True
    # NOTE: this only affects builds that `buck2 build` the layer directly, it
    # does *NOT* affect builds that use this layer as a dependency (packages,
    # container tests, vm tests).
    #
    # Why does it matter then?
    # Automated bisect services will `buck2 build` layer targets directly when
    # they are broken, and that does not support `sudo`.
    if not antlir2_rootless_config_set() and rootless == None:
        rootless = True
    elif rootless == None:
        rootless = get_antlir2_rootless()

    additional_labels = []
    # @oss-disable[end= ]: additional_labels += ci.labels(ci.remove(ci.windows()))
    if not rootless:
        additional_labels += ["uses_sudo"]
    kwargs["labels"] = selects.apply(
        kwargs.pop("labels", []),
        lambda labels: additional_labels + labels,
    )

    # Annoyingly, we can only accept target_compatible_with because we need to
    # indicate a *HARD* requirement for `os:linux`, which is impossible with
    # compatible_with, and the two cannot be mixed
    if compatible_with:
        fail("compatible_with cannot be used on image layers, use target_compatible_with instead")
    target_compatible_with = selects.apply(
        selects.join(
            user = kwargs.pop("target_compatible_with", []),
            os = select({
                "DEFAULT": ["ovr_config//os:linux"],
                "ovr_config//os:macos": ["ovr_config//os:macos"],
            }),
        ),
        lambda sels: (sels.user or []) + sels.os,
    )
    if compatible_with_os:
        target_compatible_with = selects.apply(
            selects.join(
                tcw = target_compatible_with,
                oses = select({"//antlir/antlir2/os:" + os: ["//antlir/antlir2/os:" + os] for os in compatible_with_os}),
            ),
            lambda sels: sels.tcw,
        )

    # We can assume that if the caller is passing this, they know what they're
    # doing and are voiding the antlir2 limited warranty
    if not exec_compatible_with:
        exec_compatible_with = (
            select({
                "DEFAULT": ["prelude//platforms:may_run_local"],
                "antlir//antlir/antlir2/cfg:exec_mode[force-local]": ["prelude//platforms:runs_only_local"],
                "antlir//antlir/antlir2/cfg:exec_mode[force-remote]": ["prelude//platforms:runs_only_remote"],
            })
            + select({
                "DEFAULT": [],
                # When force-remote, the RE worker must match the target
                # architecture since there is no cross-arch emulation on
                # RE workers.
                "antlir//antlir/antlir2/cfg:exec_mode[force-remote]": select({
                    "ovr_config//cpu:arm64": ["ovr_config//cpu:arm64"],
                    "ovr_config//cpu:x86_64": ["ovr_config//cpu:x86_64"],
                }),
            })
            # Local builds cross-emulate in either direction through the
            # qemu-user binfmt handler, so no CPU constraint is needed here.
            # RE workers have no such handler, which is why the force-remote
            # branch above still pins the CPU to the target architecture.
            + ["ovr_config//os:linux"]
        )

    return layer_rule(
        name = name,
        parent_layer = parent_layer,
        default_os = default_os,
        # @oss-disable[end= ]: default_rou = default_rou or get_default_rou_for_package(),
        rootless = rootless,
        visibility = get_visibility(visibility),
        target_compatible_with = target_compatible_with,
        _run_container = "antlir//antlir/antlir2/container_subtarget:run",
        _binaries_require_repo = binaries_require_repo.select_value,
        exec_compatible_with = exec_compatible_with,
        **kwargs,
    )
