# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("@prelude//utils:selects.bzl", "selects")
# This file mirrors the internal `antlir/bzl/build_defs_impl.bzl`, but is
# implemented on top of the standard Meta open-source shim cell instead of
# `@fbcode_macros//`. Prefer proxying to a shim macro over calling a `native.`
# rule directly: the shim wrappers apply the same dep translation and defaults
# that other Meta OSS projects get.
#
# Some rules deliberately do NOT proxy, because the shim's version is lossy for
# antlir. Each one is called out at its definition. Before switching one over,
# check the shim implementation actually forwards what antlir passes.
load("@shim//:shims.bzl", shim_cpp_binary = "cpp_binary", shim_cpp_library = "cpp_library")
load("@shim//build_defs:export_files.bzl", shim_export_file = "export_file")
load(
    "@shim//build_defs:native_rules.bzl",
    shim_buck_filegroup = "buck_filegroup",
    shim_buck_genrule = "buck_genrule",
    shim_buck_sh_binary = "buck_sh_binary",
)
load("@shim//build_defs:platform_utils.bzl", "platform_utils")
load("@shim//tools/build_defs:fb_native_wrapper.bzl", "fb_native")

def _third_party_library(project, rule = None, platform = None):
    """
    In FB land we want to find the correct build for a third-party target
    based on the current platform.

    If the platform is a python libary, use the pyfi infrastructure so
    there is no need for `external_deps` in python targets.
    """

    if not rule:
        rule = project

    # TODO: third party deps should be consumable from the cell which is calling
    # this function so that deps aren't pinned to whatever ships in antlir, but
    # while metalos has deps on some antlir rust targets, we can't do this (or
    # we get mismatched type errors with duplicate crates)
    cell = "antlir"

    if platform == "python" or platform == "pypi":
        if not rule == project:
            fail("python dependencies must omit rule or be identical to project")

        return cell + "//third-party/python:" + project

    if platform == "rust":
        if not rule == project:
            fail("rust dependencies must omit rule or be identical to project")

        return cell + "//third-party/rust:" + project

    if platform == "antlir":
        return cell + "//third-party/antlir/{project}:{rule}".format(
            project = project,
            rule = rule,
        )

    if platform == "cxx":
        return cell + "//antlir/distro/deps/{project}:{rule}".format(
            project = project,
            rule = rule,
        )

    fail("unsupported in OSS")

def _third_party_source(project, rule = "tarball"):
    """
    For FB the there is only one target flavor for third party sources,
    imported using mgt in @fbsource//third-party/antlir-build.

    Return a target path based on that.
    """
    return "antlir//third-party/source/{}:{}".format(project, rule)

def _get_visibility(visibility = None):
    """
    Antlir build outputs should not be visible outside of antlir by default.
    This helps prevent our abstractions from leaking into other codebases as
    Antlir becomes more widely adopted.
    """
    package = native.package_name()

    # packages in antlir/staging are only allowed to be used by other targets in
    # antlir/staging
    if package == "antlir/staging" or package.startswith("antlir/staging/"):
        return ["//antlir/staging/...", "//bot_generated/antlir/staging/..."]

    if visibility:
        return visibility

    # if it's a consumer of antlir macros outside of antlir, default to public
    return ["PUBLIC"]

def _wrap_internal(fn, args, kwargs):
    """
    Wrap a build target rule with some default attributes.
    """

    label_arg = "labels"

    # Callers outside of this module can specify  `label_arg`, in which
    # case it's read-only, so generate a new list with its contents.
    # We pull off both `labels` and `tags` just to make sure that we get both
    # and then recombine them into the expected arg name.
    kwargs[label_arg] = kwargs.pop("labels", []) + kwargs.pop("tags", [])

    # Antlir build outputs should not be visible outside of antlir by default. This
    # helps prevent our abstractions from leaking into other codebases as Antlir
    # becomes more widely adopted.
    kwargs["visibility"] = _get_visibility(kwargs.pop("visibility", []))

    fn(*args, **kwargs)

# NOT proxied: the shim's `buck_command_alias` is a no-op (`def
# buck_command_alias(**_): pass`), which would silently drop the target.
def _buck_command_alias(*args, **kwargs):
    _wrap_internal(fb_native.command_alias, args, kwargs)

def _alias(*args, **kwargs):
    # The shim wrapper assumes `actual` is always a string, but Buck aliases
    # also accept selects.
    _wrap_internal(fb_native.alias, args, kwargs)

def _toolchain_alias(*args, **kwargs):
    fb_native.toolchain_alias(*args, **kwargs)

def _buck_filegroup(*args, **kwargs):
    _wrap_internal(shim_buck_filegroup, args, kwargs)

def _buck_genrule(*args, **kwargs):
    # This is unused in FB
    kwargs.pop("flavor_config", None)
    if "out" not in kwargs and "outs" not in kwargs:
        kwargs["out"] = "out"
    existing_labels = kwargs.get("labels", [])

    # This hides these targets from being built by Pyre, which is beneficial as
    # the majority of genrules in Antlir are related to image compilation and
    # thus require root, which Pyre builds do not have
    if "no_pyre" not in existing_labels:
        kwargs["labels"] = existing_labels + ["no_pyre"]
    _wrap_internal(shim_buck_genrule, args, kwargs)

def _buck_sh_binary(*args, **kwargs):
    _wrap_internal(shim_buck_sh_binary, args, kwargs)

def _buck_sh_test(*args, **kwargs):
    _wrap_internal(fb_native.sh_test, args, kwargs)

# Internal builds give C/C++ targets their libc/libm/pthread/C++ runtime as
# implicit deps of the distro toolchain; the OSS system toolchain links them
# directly, and antlir/distro is not part of the OSS repo, so there are no
# implicit deps to add here.
_DISTRO_IMPLICIT_CXX_DEPS = []

def _with_implicit_cxx_deps(kwargs):
    kwargs["deps"] = kwargs.get("deps", []) + _DISTRO_IMPLICIT_CXX_DEPS

def _cpp_binary(*args, **kwargs):
    _with_implicit_cxx_deps(kwargs)
    _wrap_internal(shim_cpp_binary, args, kwargs)

def _cpp_library(*args, **kwargs):
    _with_implicit_cxx_deps(kwargs)
    _wrap_internal(shim_cpp_library, args, kwargs)

# NOT proxied: the shim's `cpp_unittest` injects `CPP_FOLLY_UNITTEST_DEPS` (or
# `CPP_UNITTEST_DEPS`) into every test. Antlir's C++ tests bring their own deps
# and do not depend on folly, so going through the shim would add a dependency
# the repo does not have.
def _cpp_unittest(*args, **kwargs):
    kwargs.pop("supports_static_listing", None)
    _with_implicit_cxx_deps(kwargs)
    _wrap_internal(fb_native.cxx_test, args, kwargs)

def _cxx_genrule(*args, **kwargs):
    _wrap_internal(fb_native.cxx_genrule, args, kwargs)

def _export_file(*args, **kwargs):
    _wrap_internal(shim_export_file, args, kwargs)

def _http_file(*args, **kwargs):
    fb_native.http_file(*args, **kwargs)

def _http_archive(*args, **kwargs):
    fb_native.http_archive(*args, **kwargs)

def _invert_dict(x):
    if type(x) != type({}):
        return x
    return {v: k for k, v in x.items()}

# NOT proxied (python_library / python_binary / python_unittest): every shim
# python wrapper takes `srcs` and discards it (`_unused = srcs`). Antlir passes
# srcs as a dict and inverts it below, so routing through the shim would produce
# python targets with no sources at all.
def _python_library(**kwargs):
    kwargs["srcs"] = _invert_dict(kwargs.pop("srcs", []))
    kwargs["resources"] = _invert_dict(kwargs.pop("resources", []))
    _wrap_internal(fb_native.python_library, [], kwargs)

def _python_binary(*, name: str, main_function: str | None = None, main_module: str | None = None, **kwargs):
    kwargs.pop("package_style", None)
    _python_library(name = name + "-library", **kwargs)

    _wrap_internal(
        fb_native.python_binary,
        [],
        {
            "deps": [":{}-library".format(name)],
            "main_function": main_function,
            "main_module": main_module,
            "name": name,
        },
    )

def _python_unittest(*args, **kwargs):
    env = kwargs.get("env", {})
    kwargs["env"] = env

    # tests setting `resources` are very likely to be taking a dep on a layer, so just
    # unconditionally skip Pyre in this case. We can't query whether or not this is the
    # case from this context, and having an Antlir target take a dep on a layer
    # otherwise breaks Pyre.
    if "resources" in kwargs and "no_pyre" not in kwargs.setdefault("labels", []):
        kwargs["labels"].append("no_pyre")

    kwargs["srcs"] = _invert_dict(kwargs.pop("srcs", []))
    kwargs["resources"] = _invert_dict(kwargs.pop("resources", []))

    kwargs.pop("supports_static_listing", None)

    _wrap_internal(fb_native.python_test, args, kwargs)

def _cpp_python_extension(name: str, **_kwargs):
    fb_native.alias(
        name = name,
        actual = "antlir//antlir:empty",
    )

# NOT proxied (rust_library / rust_binary / rust_unittest): the shim's
# `rust_library` swallows `named_deps`, `cpp_deps` and `cxx_bridge`
# (`_unused = (...)`), and antlir/bzl/build_defs.bzl passes `named_deps` to
# every rust rule. Antlir also generates its own implicit `-unittests` targets,
# which the shim has no equivalent for.
def _merge_env(env, extra):
    return selects.apply(env, lambda env: selects.apply(extra, lambda extra: (env or {}) | (extra or {})))

# This file only ever runs in the OSS repo, where the prelude Rust rules
# have no compile_env (and no run_env outside rust_test). Fold the internal
# split attrs back into the single `env` here so internal usage of
# compile_env/run_env stays strictly separated.
def _fold_split_env(kwargs, is_test: bool):
    compile_env = kwargs.pop("compile_env", None)
    if compile_env != None:
        kwargs["env"] = _merge_env(kwargs.get("env", {}), compile_env)
    if not is_test:
        run_env = kwargs.pop("run_env", None)
        if run_env != None:
            kwargs["env"] = _merge_env(kwargs.get("env", {}), run_env)

def _rust_unittest(*args, **kwargs):
    kwargs.pop("nodefaultlibs", None)
    kwargs.pop("allocator", None)
    _fold_split_env(kwargs, is_test = True)
    _wrap_internal(fb_native.rust_test, args, kwargs)

def _rust_binary(*, name: str, **kwargs):
    unittests = kwargs.pop("unittests", True)
    if unittests:
        # Forward the split attrs unfolded so the generated test folds them
        # as a test (compile_env -> env, run_env stays run-only).
        _rust_unittest(name = name + "-unittests", **kwargs)
    _fold_split_env(kwargs, is_test = False)
    kwargs["name"] = name
    kwargs.pop("allocator", None)
    kwargs.pop("nodefaultlibs", None)
    _wrap_internal(fb_native.rust_binary, [], kwargs)

def _rust_library(*, name: str, **kwargs):
    unittests = kwargs.pop("unittests", True)
    if unittests:
        # Forward the split attrs unfolded so the generated test folds them
        # as a test (compile_env -> env, run_env stays run-only).
        _rust_unittest(name = name + "-unittests", **kwargs)
    _fold_split_env(kwargs, is_test = False)
    kwargs["name"] = name
    kwargs.pop("autocargo", None)
    kwargs.pop("link_style", None)
    _wrap_internal(fb_native.rust_library, [], kwargs)

# NOT proxied: the shim's `rust_bindgen_library` is a no-op (`def
# rust_bindgen_library(**kwargs): pass`).
def _rust_bindgen_library(name: str, header: str, **kwargs):
    cpp_deps = kwargs.pop("cpp_deps", [])

    # The header's includes resolve against the cpp_deps' exported headers.
    # bindgen comes from toolchains//:bindgen, so a repo can choose the libclang
    # it loads.
    _cxx_genrule(
        name = name + "--bindings.rs",
        out = "bindings.rs",
        bash = """
            $(exe toolchains//:bindgen) --header "$SRCS" --out $OUT -- {}
        """.format(" ".join(["$(cppflags {})".format(dep) for dep in cpp_deps])),
        srcs = [header],
        visibility = [],
    )
    _rust_library(
        name = name,
        mapped_srcs = {
            ":{}--bindings.rs".format(name): "src/lib.rs",
        },
        deps = cpp_deps,
        visibility = kwargs.pop("visibility", []),
    )

def _rust_python_extension(name: str, **_kwargs):
    fb_native.alias(
        name = name,
        actual = "antlir//antlir:empty",
    )

    # buildifier: disable=print
    print("TODO: rust_python_extension")

def _write_file(*args, **kwargs):
    _wrap_internal(fb_native.write_file, args, kwargs)

### BEGIN COPY-PASTA (@fbcode_macros//build_defs/lib:target_utils.bzl)
def _parse_target(target, default_repo = None, default_base_path = None):
    if target.count(":") != 1:
        fail('rule name must contain exactly one ":": "{}"'.format(target))

    repo_and_base_path, name = target.split(":")

    # Parse relative target.
    if not repo_and_base_path:
        return struct(repo = default_repo, base_path = default_base_path, name = name)

    # Parse absolute targets.
    if repo_and_base_path.count("//") != 1:
        fail('absolute rule name must contain one "//" before ":": "{}"'.format(target))
    repo, base_path = repo_and_base_path.split("//", 1)
    repo = repo or default_repo

    return struct(repo = repo, base_path = base_path, name = name)

def _to_label(repo, path, name):
    return "{}//{}:{}".format(repo, path, name)

### END COPY-PASTA

tpx_labels = struct(
    run_as_bundle = "OSS_NO_OP",
    enable_artifact_reporting = "OSS_NO_OP",
    disabled = "disabled",
    test_is_invisible_to_testpilot = "OSS_NO_OP",
)

network_access_utils = struct(
    all = lambda: "all",
)

# Please keep each section lexicographically sorted.
shim = struct(
    #
    # Rules -- IMPORTANT -- wrap **ALL** rules with `_wrap_internal`
    #
    alias = _alias,
    toolchain_alias = _toolchain_alias,
    buck_command_alias = _buck_command_alias,
    buck_filegroup = _buck_filegroup,
    buck_genrule = _buck_genrule,
    buck_sh_binary = _buck_sh_binary,
    buck_sh_test = _buck_sh_test,
    cpp_binary = _cpp_binary,
    cpp_library = _cpp_library,
    cpp_unittest = _cpp_unittest,
    cxx_genrule = _cxx_genrule,
    export_file = _export_file,
    http_file = _http_file,
    http_archive = _http_archive,
    python_binary = _python_binary,
    python_library = _python_library,
    python_unittest = _python_unittest,
    cpp_python_extension = _cpp_python_extension,
    rust_binary = _rust_binary,
    rust_bindgen_library = _rust_bindgen_library,
    rust_library = _rust_library,
    rust_python_extension = _rust_python_extension,
    rust_unittest = _rust_unittest,
    write_file = _write_file,
    #
    # Utility functions
    #
    add_test_framework_label = lambda labels, add: labels + [add],
    config = struct(
        get_platform_for_current_buildfile = lambda: platform_utils.get_cxx_platform_for_base_path(native.package_name()),
    ),
    fb_native = fb_native,
    get_visibility = _get_visibility,
    network_access_utils = network_access_utils,
    target_utils = struct(
        parse_target = _parse_target,
        to_label = _to_label,
    ),
    third_party = struct(
        library = _third_party_library,
        source = _third_party_source,
    ),
    tpx_labels = tpx_labels,
    # Access these via `constants.bzl`, do not use this dict directly.
    #
    # IMPORTANT: Before changing a config, please review the corresponding
    # docblock in `constants.bzl`, many of these are sensitive.
    #
    # Keep in mind that this should be a `Dict[str, Optional[str]]` to allow
    # overrides via Buck's `-c` CLI option.
    #
    # These `fbcode`-specific configs are not in `.buckconfig` because of
    # https://fb.prod.workplace.com/groups/fbcode/permalink/3264530036917146/
    do_not_use_repo_cfg = {
        "host_mounts_for_repo_artifacts": "",
    },
)
