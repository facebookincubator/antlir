# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("@prelude//:paths.bzl", "paths")
load("@prelude//dist:dist_info.bzl", "DistInfo")
load("@prelude//utils:buckconfig.bzl", "read_string")
load("@prelude//utils:expect.bzl", "expect")
load("//antlir/antlir2/bzl:binaries_require_repo.bzl", "binaries_require_repo")
load("//antlir/antlir2/bzl:build_phase.bzl", "BuildPhase")
load("//antlir/antlir2/bzl:debuginfo.bzl", "split_binary_anon")
load(
    "//antlir/antlir2/bzl:python_helpers.bzl",
    "extract_par_elfs",
    "is_inplace_python_target",
    "is_outplace_python_target",
    "is_python_target",
    "is_python_xar_target",
)
load("//antlir/antlir2/bzl:selects.bzl", "selects")
load("//antlir/antlir2/bzl:types.bzl", "FeatureInfo", "FlavorInfo", "LayerInfo")
load("//antlir/antlir2/bzl/flavor:registry.bzl", "configured_flavor_alias")
load(
    "//antlir/antlir2/features:feature_info.bzl",
    "FeatureAnalysis",
    "MultiFeatureAnalysis",
    "ParseTimeFeature",
    "new_feature_rule",
)
load("//antlir/antlir2/features/apt:apt.bzl", "apt_rule")
load("//antlir/antlir2/features/rpm:rpm.bzl", "rpms_rule")
load("//antlir/buck2/bzl:ensure_single_output.bzl", "ensure_single_output")
load("//antlir/bzl:internal_external.bzl", "internal_external")
load("//antlir/bzl:stat.bzl", "stat")
load("//antlir/bzl:types.bzl", "types")

_MAC_SIGN_KEY = read_string("builder", "macsignkey", "fbios-debug", root_cell = True, logging = False)

default_permissions = record(
    binary = field(int | None, default = None),
    file = field(int | None, default = None),
    directory = field(int | None, default = None),
)

# Which package manager resolves the distro dependencies of an installed
# binary. This is a macro-level select rather than a rule attr default because
# every feature is instantiated as an anon target, and those must pass every
# attr explicitly. Shared by every file that instantiates `install_rule`.
PACKAGE_MANAGER = select({
    "DEFAULT": "dnf",
    "antlir//antlir/antlir2/os/package_manager:package_manager[apt]": "apt",
})

transition_to_distro_platform = enum("no", "yes", "yes-without-rpm-deps")
_transition_to_distro_platform_enum = transition_to_distro_platform

def install(
    *,
    src: str | Select,
    dst: str | Select,
    mode: int | str | Select | None = None,
    user: str | int | Select = "root",
    group: str | int | Select = "root",
    xattrs: dict[str, str] | Select = {},
    never_use_dev_binary_symlink: bool | Select = False,
    split_debuginfo: bool | Select = True,
    strip_all: bool = False,
    discard_debuginfo: bool | Select = False,
    always_use_gnu_debuglink: bool = False,
    setcap: str | None = None,
    default_permissions: default_permissions = default_permissions(),
    ignore_symlink_tree: bool | Select = False,
    transition_to_distro_platform: transition_to_distro_platform | str | bool = False,
):
    """
    Install a file or directory into the image.

    Arguments:
        src: source file or buck target
        mode: mode to set on the installed file

            In most cases this can be left unset and antlir2 will choose the
            most reasonable default based on the source.
            Buck-built binaries will automatically be marked as executable.
            These defaults can be manually overriden by `default_permissions`.

        default_permissions: Default fallback permissions when mode is unset

        user: owner of the installed contents
        group: owner of the installed contents
        xattrs: extended attributes to set on the installed contents
        never_use_dev_binary_symlink: always install a binary as a regular file

            In most cases this means that your binary will not be runnable in
            `@mode/dev` builds, but it guarantees that the binary will always be
            a regular file and never a symlink.

        split_debuginfo: strip debuginfo from the binary and place it into
            `/usr/lib/debug`

        strip_all: when True and split_debuginfo is also True, use
            `objcopy --strip-all` instead of `--strip-debug` to also remove
            `.symtab` and `.strtab` sections, producing a significantly smaller
            binary. Useful for CLI tools that don't need symbolication.

        discard_debuginfo: when True, strip debuginfo from the binary and
            discard it instead of installing it to `/usr/lib/debug`. Useful for
            initrd or other size-constrained images where debuginfo bloats the
            image, mimicking the behavior of `extract_buck_binary` which
            discards debuginfo. Implies stripping.

        setcap: add file capabilities to the installed file

            Specified in the form described in `cap_from_text(3)`.

        transition_to_distro_platform: build 'src' for the image distro

            Transition the 'src' build target platform to match the distro of
            this image, including linking against distro-provided third-party
            deps.
            If 'yes', any RPM dependencies of 'src' will be determined and
            installed automatically.
            If 'yes-without-rpm-deps', 'src' will be reconfigured for the distro
            platform, but there will be no attempt to determine and install RPM
            dependencies that 'src' may need.
    """

    # the default mode is determined later, after we know if the thing being
    # installed is a binary or not
    mode = stat.mode(mode) if mode != None else None

    if setcap:
        selects.apply(
            never_use_dev_binary_symlink,
            lambda v: None if v else fail("setcap does not work on dev mode binaries. You must set never_use_dev_binary_symlink=True"),
        )

    if always_use_gnu_debuglink:
        selects.apply(
            split_debuginfo,
            lambda v: None if v else fail("always_use_gnu_debuglink requires split_debuginfo=True"),
        )

    selects.apply(
        discard_debuginfo,
        lambda v: (
            None
            if not v
            else selects.apply(
                always_use_gnu_debuglink,
                lambda g: None if not g else fail("discard_debuginfo and always_use_gnu_debuglink are mutually exclusive"),
            )
        ),
    )

    exec_deps = {
        "_debuginfo_splitter": "antlir//antlir/antlir2/tools:debuginfo-splitter",
        "_objcopy": internal_external(
            fb = "fbsource//third-party/llvm-project:llvm-objcopy",
            oss = "toolchains//:objcopy",
        ),
    }
    is_macos = select({
        "DEFAULT": False,
        "ovr_config//os:macos": True,
    })
    deps = {}
    deps_or_srcs = {}
    distro_platform_deps = {}
    uses_plugins = {
        "_ensure_dir_exists_plugin": "antlir//antlir/antlir2/features/ensure_dir_exists:ensure_dir_exists",
        "_symlink_plugin": "antlir//antlir/antlir2/features/symlink:symlink",
    }

    if types.is_bool(transition_to_distro_platform):
        transition_to_distro_platform = _transition_to_distro_platform_enum("yes" if transition_to_distro_platform else "no")
    if types.is_string(transition_to_distro_platform):
        transition_to_distro_platform = _transition_to_distro_platform_enum(transition_to_distro_platform)

    if transition_to_distro_platform == _transition_to_distro_platform_enum("no"):
        deps_or_srcs["src"] = src
    elif transition_to_distro_platform == _transition_to_distro_platform_enum("yes"):
        distro_platform_deps["src"] = src
        # The rpm/apt feature that installs this binary's distro deps
        # resolves them against the flavor
        deps["flavor"] = configured_flavor_alias()
        exec_deps["_rpm_find_requires"] = "antlir//antlir/distro/rpm:find-requires"
        exec_deps["_rpm_find_requires_py"] = "antlir//antlir/distro/rpm:find-requires.py"
        uses_plugins["_rpm_plugin"] = "antlir//antlir/antlir2/features/rpm:rpm"
        exec_deps["_rpm_plan"] = "antlir//antlir/antlir2/features/rpm:plan"
        distro_platform_deps["_python_pex_deps"] = internal_external(
            fb = "antlir//antlir/distro/facebook/toolchain/python:pex-deps",
            oss = "antlir//antlir/distro/toolchain/python:pex-deps",
        )
        if internal_external(fb = True, oss = False):
            distro_platform_deps["_python_xar_deps"] = "antlir//antlir/distro/facebook/toolchain/python:xar-deps"
        distro_platform_deps["_rpm_driver"] = "antlir//antlir/antlir2/features/rpm:driver"
        distro_platform_deps["_rpm_resolve"] = "antlir//antlir/antlir2/features/rpm:resolve"
        # The deb equivalents. Which set is used is decided at analysis time by
        # the configured package manager; the other is only analyzed, never run.
        exec_deps["_deb_find_requires"] = "antlir//antlir/distro/deb:find-requires"
        uses_plugins["_apt_plugin"] = "antlir//antlir/antlir2/features/apt:apt"
        exec_deps["_apt_plan"] = "antlir//antlir/antlir2/features/apt:plan"
        exec_deps["_apt_metadata"] = "antlir//antlir/antlir2/package_managers/snapshot:metadata"
        distro_platform_deps["_apt_driver"] = "antlir//antlir/antlir2/features/apt:driver"
        distro_platform_deps["_apt_resolve"] = "antlir//antlir/antlir2/features/apt:resolve"
    elif transition_to_distro_platform == _transition_to_distro_platform_enum("yes-without-rpm-deps"):
        distro_platform_deps["src"] = src
    else:
        fail("impossible transition_to_distro_platform value '{}'".format(transition_to_distro_platform))

    return selects.apply(
        is_macos,
        lambda on_macos: ParseTimeFeature(
            feature_type = "install",
            plugin = "antlir//antlir/antlir2/features/install:install",
            deps_or_srcs = deps_or_srcs,
            deps = deps,
            distro_platform_deps = distro_platform_deps,
            exec_deps = exec_deps
            | (
                {
                    "_mac_signer": "fbcode//python/runtime/tools:recursive_mac_signer",
                }
                if on_macos
                else {}
            ),
            uses_plugins = uses_plugins,
            kwargs = {
                "always_use_gnu_debuglink": always_use_gnu_debuglink,
                "default_binary_mode": default_permissions.binary,
                "default_directory_mode": default_permissions.directory,
                "default_file_mode": default_permissions.file,
                "discard_debuginfo": discard_debuginfo,
                "dst": dst,
                "group": group,
                "ignore_symlink_tree": ignore_symlink_tree,
                "mode": mode,
                "never_use_dev_binary_symlink": never_use_dev_binary_symlink,
                "package_manager": PACKAGE_MANAGER,
                "setcap": setcap,
                "split_debuginfo": split_debuginfo,
                "strip_all": strip_all,
                "text": None,
                "transition_to_distro_platform": transition_to_distro_platform.value,
                "user": user,
                "xattrs": xattrs,
                "_binaries_require_repo": binaries_require_repo.select_value,
                "_is_macos": on_macos,
                "_version_release": _version_release(),
            },
        ),
    )

def _version_release() -> str | None:
    version = native.read_config("build_info", "package_version")
    release = native.read_config("build_info", "package_release")
    if not version or not release:
        return None
    return "{}-{}".format(version, release)

def install_text(
    *,
    text: str | Select,
    dst: str | Select,
    mode: int | str | Select | None = None,
    user: str | int | Select = "root",
    group: str | int | Select = "root",
    xattrs: dict[str, str] | Select = {},
):
    # the default mode is determined later, after we know if the thing being
    # installed is a binary or not
    mode = stat.mode(mode) if mode != None else None

    return ParseTimeFeature(
        feature_type = "install",
        plugin = "antlir//antlir/antlir2/features/install:install",
        kwargs = {
            "dst": dst,
            "group": group,
            "mode": mode,
            "package_manager": PACKAGE_MANAGER,
            "text": text,
            "user": user,
            "xattrs": xattrs,
        },
    )

installed_binary = record(
    debuginfo = field([Artifact, None], default = None),
    dwp = field([Artifact, None], default = None),
    metadata = field([Artifact, None], default = None),
    resources_debuginfo = field([Artifact, None], default = None),
    resources_metadata = field([Artifact, None], default = None),
)

binary_record = record(
    dev = field([bool, None], default = None),
    installed = field([installed_binary, None], default = None),
)

shared_library_record = record(
    soname = field(str),
    target = field(Artifact),
)

shared_libraries_record = record(
    so_targets = field(list[shared_library_record]),
    dir_name = field(str),
)

implicit_resources_record = record(
    resources_json = field(Artifact),
    resources_dir = field(Artifact),
    resources_dir_name = field(str),
)

# package.rpm reads this to disable build-id links and own the outplace dirs
def _mark_python_outplace(container: str, supplements: dict[str, typing.Any]) -> dict[str, typing.Any]:
    containers = supplements.get("python_outplace", [])
    if container not in containers:
        supplements["python_outplace"] = containers + [container]
    return supplements

def _python_outplace_features(
    ctx: AnalysisContext,
    installed_name: str,
    mode: int,
    binary_info: binary_record | None,
    shared_libraries: shared_libraries_record | None,
    required_artifacts: list[Artifact],
    required_run_infos: list[RunInfo],
):
    # "outplace" is like "inplace" but generates a PAR with copied files instead of linked.
    # antlir needs this because otherwise the chroot ends up with a bunch of broken symlinks.
    par = ctx.attrs.src[DefaultInfo].sub_targets["outplace"]
    link_tree = par[DefaultInfo].sub_targets["link-tree"]

    # The generated par wrapper resolves its link-tree by looking for a
    # sibling directory with this exact name (its baked-in `LINKTREEDIR`), so
    # the link-tree must be installed under its original basename rather than a
    # renamed one, otherwise the installed binary cannot find its link-tree.
    link_tree_dir_name = ensure_single_output(link_tree).basename

    if ctx.attrs._is_macos:
        expect(ctx.attrs._mac_signer != None, "_mac_signer must be set when building for macOS")
        signed_link_tree = ctx.actions.declare_output("signed_link_tree", has_content_based_path = False)
        ctx.actions.run(
            cmd_args([
                ctx.attrs._mac_signer[RunInfo],
                ensure_single_output(link_tree),
                signed_link_tree.as_output(),
                cmd_args(["--sign-key", _MAC_SIGN_KEY]),
                cmd_args(["--disable-library-validation"]),
            ]),
            category = "sign",
        )
        link_tree = signed_link_tree

    outplace_package_base = paths.join(
        "/usr/local/libexec/python_outplace",
        ctx.attrs.src.label.package.replace("/", "_"),
    )
    outplace_base = paths.join(outplace_package_base, installed_name)

    # A release dir per version so upgrades never write into a running tree.
    container = outplace_base + "#outplace"
    release = ctx.attrs._version_release or "0"
    release_dir = paths.join(container, release)

    # This will fail analysis if src does not have an outplace subtarget. The
    # link-tree is installed as a sibling of the par under its original
    # basename so the par's baked-in `LINKTREEDIR` resolves correctly.
    srcs = {
        paths.join(release_dir, link_tree_dir_name): link_tree,
        paths.join(release_dir, installed_name + "-outplace#par"): par,
    }
    features = [
        FeatureAnalysis(
            buck_only_data = struct(
                original_source = ctx.attrs.src,
            ),
            feature_type = "install",
            build_phase = BuildPhase(ctx.attrs.build_phase),
            data = struct(
                src = ensure_single_output(src),
                dst = dst,
                mode = mode,
                user = ctx.attrs.user,
                group = ctx.attrs.group,
                binary_info = binary_info,
                xattrs = ctx.attrs.xattrs,
                setcap = ctx.attrs.setcap,
                always_use_gnu_debuglink = ctx.attrs.always_use_gnu_debuglink,
                shared_libraries = shared_libraries,
            ),
            required_artifacts = required_artifacts,
            required_run_infos = required_run_infos,
            plugin = ctx.attrs.plugin,
            mutate_supplements = partial(_mark_python_outplace, container),
        )
        for dst, src in srcs.items()
    ]
    features.extend(
        [
            FeatureAnalysis(
                feature_type = "ensure_dir_exists",
                data = struct(
                    dir = dir,
                    mode = 0o755,
                    user = "root",
                    group = "root",
                ),
                build_phase = BuildPhase(ctx.attrs.build_phase),
                plugin = ctx.attrs._ensure_dir_exists_plugin,
            )
            for dir in [
                release_dir,
                container,
                outplace_package_base,
                "/usr/local/libexec",
                "/usr/local/libexec/python_outplace",
            ]
        ]
        + [
            FeatureAnalysis(
                feature_type = "ensure_dir_symlink",
                data = struct(
                    link = paths.join(container, "~current"),
                    target = release,
                    is_directory = True,
                    unsafe_dangling_symlink = False,
                ),
                build_phase = BuildPhase(ctx.attrs.build_phase),
                plugin = ctx.attrs._symlink_plugin,
            ),
            FeatureAnalysis(
                feature_type = "ensure_file_symlink",
                data = struct(
                    link = outplace_base + "-outplace#par",
                    target = paths.join(installed_name + "#outplace", "~current", installed_name + "-outplace#par"),
                    is_directory = False,
                    unsafe_dangling_symlink = False,
                ),
                build_phase = BuildPhase(ctx.attrs.build_phase),
                plugin = ctx.attrs._symlink_plugin,
            ),
            FeatureAnalysis(
                feature_type = "ensure_file_symlink",
                data = struct(
                    link = ctx.attrs.dst,
                    target = outplace_base + "-outplace#par",
                    is_directory = False,
                    unsafe_dangling_symlink = False,
                ),
                build_phase = BuildPhase(ctx.attrs.build_phase),
                plugin = ctx.attrs._symlink_plugin,
            ),
        ],
    )
    return [MultiFeatureAnalysis(features = features)]

def _impl(ctx: AnalysisContext) -> list[Provider] | Promise:
    binary_info = None
    required_run_infos = []
    required_artifacts = []
    shared_libraries = None
    implicit_resources = None
    if not ctx.attrs.src and ctx.attrs.text == None:
        fail("src or text must be set")
    src = ctx.attrs.src
    mode = ctx.attrs.mode
    if ctx.attrs.text != None:
        src = ctx.actions.write("install_text", ctx.attrs.text, has_content_based_path = False)

    # If the user is installing a directory, we require they include a trailing
    # '/' in `dst` because there is otherwise no way to tell
    dst_is_dir = ctx.attrs.dst.endswith("/")

    src_is_python = False
    is_outplace = False
    if isinstance(src, Dependency):
        is_executable = RunInfo in src
        expect(LayerInfo not in src, "Layers ({}) cannot be used as install `src`, consider using feature.mount instead".format(src.label))
        if mode == None:
            if is_executable:
                # There is no need for the old buck1 `install_buck_runnable` stuff
                # in buck2, since we put a dep on the binary directly onto the layer
                # itself, which forces a rebuild when appropriate.
                mode = ctx.attrs.default_binary_mode or 0o555
            elif dst_is_dir:
                mode = ctx.attrs.default_directory_mode or 0o755
            else:
                mode = ctx.attrs.default_file_mode or 0o444

        if is_executable:
            # depending on the RunInfo ensures that all the dynamic library
            # dependencies of this binary are made available on the local
            # machine
            required_run_infos.append(src[RunInfo])

        src_is_python = is_python_target(ctx.attrs.src)
        is_outplace = src_is_python and is_outplace_python_target(ctx.attrs.src)

        src_subtargets = ctx.attrs.src[DefaultInfo].sub_targets
        if "rpath-tree" in src_subtargets and not ctx.attrs.ignore_symlink_tree:
            rpath_tree_info = src_subtargets["rpath-tree"][DefaultInfo]
            rpath_tree_out = ensure_single_output(rpath_tree_info)
            required_artifacts.append(rpath_tree_out)

            so_targets = []
            for soname, so_subtarget in src_subtargets["shared-libraries"][DefaultInfo].sub_targets.items():
                so_info = so_subtarget[DefaultInfo]
                so_out = ensure_single_output(so_info)
                so_targets.append(
                    shared_library_record(
                        soname = soname,
                        target = so_out,
                    )
                )
                required_artifacts.append(so_out)

            shared_libraries = shared_libraries_record(
                so_targets = so_targets,
                dir_name = rpath_tree_out.basename,
            )

        # If source is a binary that set `resources = {...}`, we want to implicitly
        # include those as well
        maybe_dist_info = ctx.attrs.src.get(DistInfo)
        if maybe_dist_info and maybe_dist_info.relocatable_resources_json and maybe_dist_info.relocatable_resources_contents:
            implicit_resources = implicit_resources_record(
                resources_json = maybe_dist_info.relocatable_resources_json,
                resources_dir = maybe_dist_info.relocatable_resources_contents,
                resources_dir_name = maybe_dist_info.relocatable_resources_contents.basename,
            )

        # Determining if a binary is standalone or not is surprisingly hard:
        #
        # Default to whatever we know about the entire build mode (opt or dev).
        # If we can't tell from the build mode, assume that binaries are not
        # standalone to be safe.
        standalone = not ctx.attrs._binaries_require_repo if ctx.attrs._binaries_require_repo != None else False

        # However, an individual binary may still be standalone, so let's check
        # the binary instead of solely relying on the mode of the entire build.
        # We trust the build mode more than inspecting individual binaries, so
        # we never want to "downgrade" a binary to non-standalone status if the
        # build mode indicates that every binary is in fact standalone
        if not standalone:
            standalone = binaries_require_repo.is_standalone(src)

        # A python binary can still be built in place when the build mode makes
        # binaries standalone. Its launcher runs only next to its link-tree in
        # buck-out, so install its standalone par instead.
        if standalone and src_is_python and is_inplace_python_target(ctx.attrs.src) and "standalone" in src_subtargets:
            src = ctx.attrs.src.sub_target("standalone")

        # Non-standalone (aka dev-mode) binaries don't get stripped, they just
        # get symlinked. The split action does not (currently) support directory
        # sources, so just skip it
        should_split_for_install = not dst_is_dir and not is_outplace and ctx.attrs.split_debuginfo and (standalone or ctx.attrs.never_use_dev_binary_symlink)
        should_strip_and_discard = not dst_is_dir and not is_outplace and ctx.attrs.discard_debuginfo and (standalone or ctx.attrs.never_use_dev_binary_symlink)
        if should_split_for_install or should_strip_and_discard:
            split_anon_target = split_binary_anon(
                ctx = ctx,
                src = src,
                objcopy = ctx.attrs._objcopy,
                debuginfo_splitter = ctx.attrs._debuginfo_splitter,
                strip_all = ctx.attrs.strip_all,
                resources_dir = implicit_resources.resources_dir if implicit_resources else None,
            )
            if ctx.attrs.discard_debuginfo:
                # Strip the binary but discard debuginfo entirely, mimicking
                # extract_buck_binary's behavior which does not place debuginfo
                # into /usr/lib/debug. This saves significant space in initrd.
                binary_info = None
                if implicit_resources:
                    resources_stripped = split_anon_target.artifact("resources_stripped")
                    required_artifacts.extend([resources_stripped])
                    implicit_resources = implicit_resources_record(
                        resources_json = implicit_resources.resources_json,
                        resources_dir = resources_stripped,
                        resources_dir_name = implicit_resources.resources_dir_name,
                    )
                src = split_anon_target.artifact("src")
            else:
                binary_info = binary_record(
                    installed = installed_binary(
                        debuginfo = split_anon_target.artifact("debuginfo"),
                        metadata = split_anon_target.artifact("metadata"),
                        dwp = split_anon_target.artifact("dwp"),
                        resources_debuginfo = split_anon_target.artifact("resources_debuginfo") if implicit_resources else None,
                        resources_metadata = split_anon_target.artifact("resources_metadata") if implicit_resources else None,
                    ),
                )
                required_artifacts.extend([
                    binary_info.installed.debuginfo,
                    binary_info.installed.metadata,
                    binary_info.installed.dwp,
                ])
                if implicit_resources:
                    resources_stripped = split_anon_target.artifact("resources_stripped")
                    required_artifacts.extend([
                        resources_stripped,
                        binary_info.installed.resources_debuginfo,
                        binary_info.installed.resources_metadata,
                    ])
                    implicit_resources = implicit_resources_record(
                        resources_json = implicit_resources.resources_json,
                        resources_dir = resources_stripped,
                        resources_dir_name = implicit_resources.resources_dir_name,
                    )
                src = split_anon_target.artifact("src")
        else:
            src = ensure_single_output(src)
            binary_info = None
            if is_executable:
                if not standalone and not is_outplace:
                    binary_info = binary_record(dev = True)
                if ctx.attrs.never_use_dev_binary_symlink:
                    binary_info = None
            elif ctx.attrs.setcap:
                fail("install src {} is not a binary, setcap should not be used".format(ctx.attrs.src))
    elif isinstance(src, Artifact):
        # If the source is an artifact, that means it was given as an
        # `attrs.source()`, and is thus not a dependency.
        # Buck2 does not allow a user to pass a raw directory as an
        # `attrs.source()`, then we can default the mode to 444
        if mode == None:
            mode = 0o444

    features = None
    if is_outplace:
        features = _python_outplace_features(
            ctx,
            paths.basename(ctx.attrs.dst),
            mode,
            binary_info,
            shared_libraries,
            required_artifacts,
            required_run_infos,
        )
    if features == None:
        features = [
            FeatureAnalysis(
                buck_only_data = struct(
                    original_source = ctx.attrs.src,
                ),
                feature_type = "install",
                build_phase = BuildPhase(ctx.attrs.build_phase),
                data = struct(
                    src = src,
                    dst = ctx.attrs.dst,
                    mode = mode,
                    user = ctx.attrs.user,
                    group = ctx.attrs.group,
                    binary_info = binary_info,
                    xattrs = ctx.attrs.xattrs,
                    setcap = ctx.attrs.setcap,
                    always_use_gnu_debuglink = ctx.attrs.always_use_gnu_debuglink,
                    shared_libraries = shared_libraries,
                    implicit_resources = implicit_resources,
                ),
                required_artifacts = [src] + required_artifacts,
                required_run_infos = required_run_infos,
                plugin = ctx.attrs.plugin,
            ),
        ]

    if ctx.attrs.transition_to_distro_platform != "yes":
        return [DefaultInfo()] + features

    # find-requires only understands singular ELF files, so we need to find
    # the bits in a python executable we want to run find-requires on. That is:
    # * The executable itself
    # * The shared libraries coming from the distro
    #
    # We should ignore any first-party shared libs since they'll be bundled with
    # the PAR.
    is_apt = ctx.attrs.package_manager == "apt"

    # First-party shared libs (e.g. a prebuilt from a wheel) are installed with
    # the binary from its rpath tree, so no distro package provides them. Every
    # distro-backed shared lib is produced by a rule in antlir/distro/deps/;
    # first-party libs live anywhere else.
    bundled = [
        so.target
        for so in (shared_libraries.so_targets if shared_libraries else [])
        if not (so.target.owner and so.target.owner.package.startswith("antlir/distro/deps/"))
    ]
    if src_is_python:
        features.extend([f.analysis for f in ctx.attrs._python_pex_deps[FeatureInfo].features])
        if is_python_xar_target(ctx.attrs.src):
            features.extend([f.analysis for f in ctx.attrs._python_xar_deps[FeatureInfo].features])
        elfs = extract_par_elfs(ctx.attrs.src)
    else:
        elfs = [src] + bundled

    if is_apt:
        # Unlike rpmdeps, this emits bare sonames; the apt resolver maps them
        # onto packages, since debian has no soname -> package metadata.
        sonames = ctx.actions.declare_output("deb_requires.txt", has_content_based_path = False)
        ctx.actions.run(
            cmd_args(
                ctx.attrs._deb_find_requires[RunInfo],
                cmd_args() if src_is_python else "--require-first-elf",
                sonames.as_output(),
                elfs,
            ),
            category = "deb_find_requires",
        )
        anon_target = ctx.actions.anon_target(
            apt_rule,
            {
                "action": "install",
                "driver": ctx.attrs._apt_driver,
                "flavor": ctx.attrs.flavor,
                "plan": ctx.attrs._apt_plan,
                "plugin": ctx.attrs._apt_plugin,
                "resolve": ctx.attrs._apt_resolve,
                "sonames_src": sonames,
                "subjects": [],
                # no suite: the planner takes the flavor's default
                "_metadata": ctx.attrs._apt_metadata,
            },
        )
    else:
        rpm_subjects = ctx.actions.declare_output("rpm_requires.txt", has_content_based_path = False)
        if src_is_python:
            ctx.actions.run(
                cmd_args(ctx.attrs._rpm_find_requires_py[RunInfo], rpm_subjects.as_output(), elfs),
                category = "rpm_find_requires",
            )
        else:
            ctx.actions.run(
                cmd_args(ctx.attrs._rpm_find_requires[RunInfo], rpm_subjects.as_output(), src, bundled),
                category = "rpm_find_requires",
            )
        anon_target = ctx.actions.anon_target(
            rpms_rule,
            {
                "action": "install",
                "driver": ctx.attrs._rpm_driver,
                "flavor": ctx.attrs.flavor,
                "plan": ctx.attrs._rpm_plan,
                "plugin": ctx.attrs._rpm_plugin,
                "resolve": ctx.attrs._rpm_resolve,
                "subjects": [],
                "subjects_src": rpm_subjects,
            },
        )

    def _map(package_feature_providers):
        return [
            DefaultInfo(),
            MultiFeatureAnalysis(
                features = features + [package_feature_providers[FeatureAnalysis]],
            ),
        ]

    return anon_target.promise.map(_map)

install_rule = new_feature_rule(
    impl = _impl,
    attrs = {
        "always_use_gnu_debuglink": attrs.bool(default = True),
        "build_phase": attrs.enum(BuildPhase.values(), default = "compile"),
        "default_binary_mode": attrs.option(attrs.int(), default = None),
        "default_directory_mode": attrs.option(attrs.int(), default = None),
        "default_file_mode": attrs.option(attrs.int(), default = None),
        "discard_debuginfo": attrs.bool(default = False),
        "dst": attrs.string(),
        "flavor": attrs.option(attrs.dep(providers = [FlavorInfo]), default = None),
        "group": attrs.one_of(
            attrs.string(),
            attrs.int(),
            default = "root",
        ),
        "ignore_symlink_tree": attrs.bool(default = False),
        "mode": attrs.option(attrs.int(), default = None),
        "never_use_dev_binary_symlink": attrs.bool(
            default = False,
            doc = "Always install as a regular file, even in @mode/dev",
        ),
        "package_manager": attrs.string(),
        "setcap": attrs.option(attrs.string(), default = None),
        "split_debuginfo": attrs.bool(default = True),
        "src": attrs.option(
            attrs.one_of(
                attrs.dep(),
                attrs.source(),
            ),
            default = None,
        ),
        "strip_all": attrs.bool(default = False),
        "text": attrs.option(attrs.string(), default = None),
        "transition_to_distro_platform": attrs.enum(transition_to_distro_platform.values(), default = "no"),
        "user": attrs.one_of(
            attrs.string(),
            attrs.int(),
            default = "root",
        ),
        "xattrs": attrs.dict(attrs.string(), attrs.string(), default = {}),
        "_apt_driver": attrs.option(attrs.dep(providers = [RunInfo]), default = None),
        "_apt_metadata": attrs.option(attrs.exec_dep(providers = [RunInfo]), default = None),
        "_apt_plan": attrs.option(attrs.exec_dep(providers = [RunInfo]), default = None),
        "_apt_plugin": attrs.option(attrs.label(), default = None),
        "_apt_resolve": attrs.option(attrs.dep(providers = [RunInfo]), default = None),
        "_binaries_require_repo": binaries_require_repo.optional_attr,
        "_deb_find_requires": attrs.option(attrs.exec_dep(providers = [RunInfo]), default = None),
        "_debuginfo_splitter": attrs.option(attrs.exec_dep(), default = None),
        "_ensure_dir_exists_plugin": attrs.option(attrs.label(), default = None),
        "_is_macos": attrs.option(attrs.bool(), default = None),
        "_mac_signer": attrs.option(attrs.exec_dep(), default = None),
        "_objcopy": attrs.option(attrs.exec_dep(), default = None),
        "_python_pex_deps": attrs.option(attrs.dep(providers = [FeatureInfo]), default = None),
        "_python_xar_deps": attrs.option(attrs.dep(providers = [FeatureInfo]), default = None),
        "_rpm_driver": attrs.option(attrs.dep(providers = [RunInfo]), default = None),
        "_rpm_find_requires": attrs.option(attrs.exec_dep(providers = [RunInfo]), default = None),
        "_rpm_find_requires_py": attrs.option(attrs.exec_dep(providers = [RunInfo]), default = None),
        "_rpm_plan": attrs.option(attrs.exec_dep(providers = [RunInfo]), default = None),
        "_rpm_plugin": attrs.option(attrs.label(), default = None),
        "_rpm_resolve": attrs.option(attrs.dep(providers = [RunInfo]), default = None),
        "_symlink_plugin": attrs.option(attrs.label(), default = None),
        "_version_release": attrs.option(attrs.string(), default = None),
    },
)
