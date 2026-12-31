# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/antlir2_rootless:package.bzl", "get_antlir2_rootless")
load("//antlir/antlir2/bzl:configured_alias.bzl", "antlir2_configured_alias")
load("//antlir/antlir2/bzl:platform.bzl", "rule_with_default_target_platform")
load("//antlir/antlir2/bzl:types.bzl", "LayerInfo")
load("//antlir/antlir2/bzl/feature:defs.bzl", "feature")
load("//antlir/antlir2/bzl/image:cfg.bzl", "cfg_attrs", "layer_cfg")
load("//antlir/antlir2/bzl/image:defs.bzl", "image")
load("//antlir/antlir2/os:package.bzl", "get_default_os_for_package")
load("//antlir/bzl:internal_external.bzl", "is_facebook")
load("//antlir/bzl:types.bzl", "types")

types.lint_noop()

# Every entry is a package spec in the forms `rpm -q` accepts: a name, or a
# name with as much of `-[epoch:]version-release.arch` as the test cares to
# pin down, with globs allowed (eg `nginx-1.20.*`).
expected_t = record(
    installed = field(list[str], default = []),
    userinstalled = field(list[str], default = []),
    installed_not_userinstalled = field(list[str], default = []),
    not_installed = field(list[str], default = []),
)

def _rpms_facts_test_impl(ctx: AnalysisContext) -> list[Provider]:
    expected = ctx.actions.write_json(
        "expected.json",
        {
            "installed": ctx.attrs.installed,
            "installed_not_userinstalled": ctx.attrs.installed_not_userinstalled,
            "not_installed": ctx.attrs.not_installed,
            "userinstalled": ctx.attrs.userinstalled,
        },
        has_content_based_path = False,
    )
    script = ctx.actions.write(
        "test.sh",
        cmd_args(
            "#!/bin/bash",
            "set -e",
            cmd_args(
                ctx.attrs.test_installed_rpms[RunInfo],
                cmd_args(ctx.attrs.layer[LayerInfo].facts_db, format = "--facts-db={}"),
                cmd_args(expected, format = "--expected={}"),
                cmd_args("$@"),
                delimiter = " ",
            ),
            delimiter = "\n",
        ),
        is_executable = True,
        with_inputs = True,
        has_content_based_path = False,
    )
    return [
        DefaultInfo(sub_targets = {"layer": ctx.attrs.layer.providers}),
        RunInfo(cmd_args(script)),
        ExternalRunnerTestInfo(
            type = "simple",
            command = [script],
            labels = ctx.attrs.labels,
            default_executor = CommandExecutorConfig(
                local_enabled = True,
                # Same as image_test_rpm_names: it's easier to say
                # remote_enabled=False than provide the correct RE
                # configuration that would be required if it were True
                remote_enabled = False,
            ),
        ),
    ]

_rpms_facts_test = rule(
    impl = _rpms_facts_test_impl,
    attrs = {
        "installed": attrs.list(attrs.string(), default = []),
        "installed_not_userinstalled": attrs.list(attrs.string(), default = []),
        "labels": attrs.list(attrs.string(), default = []),
        "layer": attrs.dep(providers = [LayerInfo]),
        "not_installed": attrs.list(attrs.string(), default = []),
        "test_installed_rpms": attrs.default_only(attrs.exec_dep(default = "antlir//antlir/antlir2/features/rpm/tests:test-installed-rpms")),
        "userinstalled": attrs.list(attrs.string(), default = []),
    }
    | cfg_attrs(),
    cfg = layer_cfg,
)

_rpms_facts_test_macro = rule_with_default_target_platform(_rpms_facts_test)

def test_rpms(
    name: str,
    expected: expected_t,
    features: list[typing.Any] = [],
    parent_layer: str | Select | None = None,
    dnf_additional_repos: list[str] = ["//antlir/antlir2/features/rpm/tests/repo:test-repo"],
    dnf_available_repos: str | list[str] | None = None,
    dnf_versionlock: str | None = None,
    dnf_versionlock_extend: dict[str, str] | None = None,
    dnf_excluded_rpms: list[str] | None = None,
    labels: list[str] | None = None,
    also_eln_dnf5: bool = False,
    build_appliance: str | None = None,
):
    if also_eln_dnf5 and parent_layer == None:
        # ELN's bash and glibc require each other, and the rpm in the
        # CentOS 10 build appliance (which ELN piggybacks on in OSS)
        # breaks that cycle by installing bash before glibc. A scriptlet
        # that runs in the gap, like crypto-policies' %prein, then finds
        # /bin/sh without its ELF interpreter and fails with ENOENT.
        # Installing bash in a parent layer closes the gap before any
        # scriptlet here can run.
        parent_layer = select({
            "DEFAULT": None,
            "antlir//antlir/antlir2/os:eln": "//antlir/antlir2/features/rpm/tests:bash-parent",
        })
    image.layer(
        name = name + "--layer",
        parent_layer = parent_layer,
        features = features
        + [
            feature.remove(path = "/etc/dnf/dnf.conf", must_exist = False),
            feature.install(src = "antlir//antlir:empty", dst = "/etc/dnf/dnf.conf"),
        ],
        dnf_additional_repos = dnf_additional_repos,
        dnf_versionlock = dnf_versionlock,
        dnf_versionlock_extend = dnf_versionlock_extend,
        dnf_excluded_rpms = dnf_excluded_rpms,
        dnf_available_repos = dnf_available_repos,
        build_appliance = build_appliance,
        # default_os = "centos8",
    )
    # The check itself runs on the host against the layer's facts db, so the
    # layer doesn't need dnf, rpm or a python interpreter in it. Checks that
    # really are about dnf's own view of the image (`dnf history`, modularity)
    # are one-off image tests next to the layers they care about.
    labels = list(labels or [])
    rootless = get_antlir2_rootless()
    if rootless == False:
        labels.append("uses_sudo")
    _rpms_facts_test_macro(
        name = name,
        layer = ":{}--layer".format(name),
        installed = expected.installed,
        userinstalled = expected.userinstalled,
        installed_not_userinstalled = expected.installed_not_userinstalled,
        not_installed = expected.not_installed,
        labels = labels,
        default_os = get_default_os_for_package(),
        rootless = rootless,
        exec_compatible_with = ["prelude//platforms:runs_local[may_run_local]"],
    )
    if also_eln_dnf5 and is_facebook:
        antlir2_configured_alias(
            name = name + "-dnf5",
            actual = ":" + name,
            default_os = "eln",
        )

    return ":{}--layer".format(name)
