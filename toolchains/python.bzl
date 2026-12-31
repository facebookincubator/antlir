# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("@prelude//python:toolchain.bzl", "PythonPlatformInfo", "PythonToolchainInfo")
load("@prelude//toolchains:python.bzl", "python_bootstrap_toolchain")

_LINUX_TRIPLES = {
    "prelude//cpu:arm64": "aarch64-unknown-linux-gnu",
    "prelude//cpu:x86_64": "x86_64-unknown-linux-gnu",
}

def download_python_toolchain(*, name: str, version: str, release: str, checksums: dict, visibility: list[str]):
    # The prelude's remote_python_toolchain pins its own, older CPython
    # and hardcodes that version's include directory, so we are basically
    # re-implementing it.
    native.http_archive(
        name = name + "-dist",
        urls = select({
            cpu: [
                "https://github.com/astral-sh/python-build-standalone/releases/download/{}/cpython-{}+{}-{}-install_only_stripped.tar.gz".format(
                    release, version, release, triple
                )
            ]
            for cpu, triple in _LINUX_TRIPLES.items()
        }),
        sha256 = select({cpu: checksums[triple] for cpu, triple in _LINUX_TRIPLES.items()}),
        strip_prefix = "python",
        sub_targets = {
            "python": ["bin/python"],
        },
        target_compatible_with = ["prelude//os:linux"],
    )

    # The interpreter needs the standard library beside it, so the whole
    # distribution stays a hidden input of everything that runs it.
    native.command_alias(
        name = name + "-interpreter",
        exe = ":" + name + "-dist[python]",
        resources = [":" + name + "-dist"],
        target_compatible_with = ["prelude//os:linux"],
        visibility = visibility,
    )

    python_toolchain(
        name = name,
        interpreter = ":" + name + "-interpreter",
        host_interpreter = ":" + name + "-interpreter",
        target_compatible_with = ["prelude//os:linux"],
        visibility = visibility,
    )

    python_bootstrap_toolchain(
        name = "{}_bootstrap".format(name),
        visibility = visibility,
        interpreter = ":" + name + "-interpreter",
    )

def _python_toolchain_impl(ctx: AnalysisContext) -> list[Provider]:
    return [
        DefaultInfo(),
        PythonToolchainInfo(
            binary_linker_flags = [],
            compile = ctx.attrs.compile[DefaultInfo].default_outputs[0],
            host_interpreter = ctx.attrs.host_interpreter[RunInfo],
            interpreter = ctx.attrs.interpreter[RunInfo],
            linker_flags = [],
            native_link_strategy = "separate",
            package_style = "inplace",
            # What system_python_toolchain produced. The toolchain
            # provider defaults to .par, and nothing here needs that
            # rename to come along with the interpreter change.
            pex_extension = ".pex",
        ),
        PythonPlatformInfo(name = "x86_64"),
    ]

python_toolchain = rule(
    impl = _python_toolchain_impl,
    attrs = {
        # Bytecode has to come from the pinned interpreter, so compile
        # is the prelude's real script rather than the system
        # toolchain's placeholder.
        "compile": attrs.default_only(attrs.exec_dep(default = "prelude//python/tools:compile.py")),
        "host_interpreter": attrs.exec_dep(
            providers = [RunInfo],
            doc = "Interpreter used to run build-time actions, such as compiling bytecode.",
        ),
        "interpreter": attrs.dep(
            providers = [RunInfo],
            doc = "Interpreter that built Python binaries run with.",
        ),
    },
    is_toolchain_rule = True,
)
