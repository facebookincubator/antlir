# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load(
    "@prelude//linking:shared_libraries.bzl",
    "SharedLibraryInfo",
    "create_shlib_symlink_tree",
    "traverse_shared_library_info",
)
load("@prelude//rust:link_info.bzl", "RustLinkInfo")
load("@prelude//utils:selects.bzl", "selects")
load("//antlir/antlir2/bzl:platform.bzl", "rule_with_default_target_platform")
# @oss-disable[end= ]: load("//antlir/antlir2/facebook:deps_test.bzl", "blocklist_deps_test")
load("//antlir/antlir2/toolchain:libexec.bzl", "antlir2_libexec", "antlir2_version", "copy_prebuilt_plugin")
load("//antlir/buck2/bzl:ensure_single_output.bzl", "ensure_single_output")
load("//antlir/bzl:build_defs.bzl", "rust_library")
load("//antlir/bzl:oss_shim.bzl", blocklist_deps_test = "ret_none") # @oss-enable

load("//antlir/bzl:target_helpers.bzl", "normalize_target")

FeaturePluginPluginKind = plugins.kind()

FeaturePluginInfo = provider(
    fields = [
        "plugin",
        "libs",
    ]
)

def _impl(ctx: AnalysisContext) -> list[Provider]:
    # copy plugin so that it's RPATH configured below works
    plugin_src = ensure_single_output(ctx.attrs.lib[DefaultInfo].sub_targets["shared"])
    plugin = ctx.actions.declare_output("{}.so".format(ctx.label.name), has_content_based_path = False)
    ctx.actions.copy_file(plugin, plugin_src)

    # Copy all the .so's that this plugin links against (at the time of writing,
    # this is exclusively libbtrfsutil.so). This shouldn't really be necessary,
    # but when building in @mode/opt and on RE, the dependencies get dropped and
    # we get left with only the plugin .so and none of its dependencies
    shlib_info = ctx.attrs.lib[SharedLibraryInfo]
    shared_libs = traverse_shared_library_info(shlib_info, transformation_provider = None)
    lib_dir = create_shlib_symlink_tree(
        actions = ctx.actions,
        out = "lib",
        shared_libs = shared_libs,
    )

    return [
        FeaturePluginInfo(plugin = plugin, libs = lib_dir),
        DefaultInfo(plugin, sub_targets = {"libs": [DefaultInfo(lib_dir)]}),
    ]

_feature_plugin = rule(
    impl = _impl,
    attrs = {
        "lib": attrs.dep(providers = [RustLinkInfo]),
    },
)

feature_plugin = rule_with_default_target_platform(_feature_plugin)

def _prebuilt_impl(ctx: AnalysisContext) -> list[Provider]:
    plugin, lib_dir = copy_prebuilt_plugin(ctx, ctx.label.name)
    return [
        FeaturePluginInfo(plugin = plugin, libs = lib_dir),
        DefaultInfo(plugin, sub_targets = {"libs": [DefaultInfo(lib_dir)]}),
    ]

_prebuilt_feature_plugin = rule(
    impl = _prebuilt_impl,
    attrs = {
        "path": attrs.string(),
        "version": attrs.string(default = ""),
    },
)

def _is_builtin_plugin() -> bool:
    # Antlir's own plugins ship in the package. A feature a consuming
    # project defines for itself, and antlir's test-only features, keep
    # building from source: they aren't in the installed toolchain and
    # there's no reason to pretend they are.
    return (
        native.repository_name() == "@antlir" and
        native.package_name().startswith("antlir/antlir2/features/") and
        "/test_only_features/" not in native.package_name() and
        not native.package_name().endswith("/tests")
    )

def feature_impl(
    *,
    name: str,
    src: str | None = None,
    extra_srcs: list[str] = [],
    deps: list[str] | Select = [],
    resources: dict[str, str | Select] | Select | None = None,
    unstable_features: list[str] = [],
    allow_unused_crate_dependencies: bool = False,
    lib_visibility: list[str] | None = None,
    plugin_visibility: list[str] | None = None,
    visibility: list[str] | None = None,
    rustc_flags: list[str] | Select | None = [],
    features: list[str] | Select | None = [],
    test_srcs: list[str] | Select | None = [],
    test_deps: list[str] | Select | None = [],
):
    lib_visibility = (
        lib_visibility
        or visibility
        or [
            "antlir//antlir/antlir2/...",
            "//metalos/os/facebook/classic/flavor/...",
            "//tupperware/cm/antlir2/...",
        ]
    )
    rust_library(
        name = name + ".lib",
        srcs = [src or name + ".rs"] + extra_srcs,
        crate = name,
        crate_root = src or name + ".rs",
        rustc_flags = selects.apply(rustc_flags, lambda flags: flags + ["-Zcrate-attr=feature({})".format(feat) for feat in unstable_features]),
        link_style = "static_pic",
        allow_unused_crate_dependencies = allow_unused_crate_dependencies,
        visibility = lib_visibility,
        deps = selects.apply(
            deps or [],
            lambda deps: (
                deps
                + [
                    "serde",
                    "tracing",
                    "antlir//antlir/antlir2/antlir2_compile:antlir2_compile",
                    "antlir//antlir/antlir2/antlir2_depgraph_if:antlir2_depgraph_if",
                    "antlir//antlir/antlir2/antlir2_features:antlir2_features",
                ]
            ),
        ),
        features = features,
        test_deps = test_deps,
        test_srcs = test_srcs,
    )
    rust_library(
        name = name + ".linked",
        crate = name,
        crate_root = "src/plugin_entrypoint.rs",
        mapped_srcs = {
            "antlir//antlir/antlir2/features:plugin_entrypoint.rs": "src/plugin_entrypoint.rs",
        },
        named_deps = {
            "impl": ":{}.lib".format(name),
        },
        rustc_flags = [
            # statically link rust's libstd
            "-Cprefer-dynamic=no",
        ],
        linker_flags = [
            # Set an RPATH using $ORIGIN so that we can make the feature plugins
            # more or less self-contained.
            # See feature_plugin impl above for more details.
            "-Wl,-rpath=$ORIGIN/lib",
        ],
        compile_env = {
            "LABEL": normalize_target(":" + name),
        },
        visibility = [":" + name],
        deps = [
            "serde_json",
            "static_assertions",
            "tracing",
            "tracing-core",
            "antlir//antlir/antlir2/antlir2_compile:antlir2_compile",
            "antlir//antlir/antlir2/antlir2_depgraph_if:antlir2_depgraph_if",
            "antlir//antlir/antlir2/antlir2_features:antlir2_features",
        ],
        resources = resources,
    )

    libexec = antlir2_libexec()
    if libexec and _is_builtin_plugin():
        # Every feature pulls its plugin target into the layer's graph,
        # so this target is where a prebuilt toolchain has to take over.
        # The .lib and .linked targets above stay defined, they just
        # aren't anything the image build depends on any more.
        rule_with_default_target_platform(_prebuilt_feature_plugin)(
            name = name,
            path = libexec.removesuffix("/") + "/plugins/" + name + ".so",
            version = antlir2_version(),
            visibility = plugin_visibility or visibility or ["PUBLIC"],
        )
    else:
        feature_plugin(
            name = name,
            lib = ":{}.linked".format(name),
            visibility = plugin_visibility or visibility or ["PUBLIC"],
        )

    blocklist_deps_test(
        name = name + "--test-deps",
        target = ":" + name,
    )
