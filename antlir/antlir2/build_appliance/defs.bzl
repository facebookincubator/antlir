# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/bzl/image:build_appliance.bzl", "build_appliance")
load("//antlir/antlir2/bzl/image:defs.bzl", "image")
load("//antlir/antlir2/bzl/package:defs.bzl", "package")

def build_appliance_from_repos(
        *,
        name: str,
        bootstrap: str,
        default_os: str | None = None,
        extra_features = [],
        visibility: list[str] | None = None,
        **kwargs):
    """Build this operating system's real build appliance from its repos.

    The installed package can't ship this appliance, because what goes
    in it depends on the flavor, suites and snapshots the project
    building images chose. What the package can ship is a bootstrap
    appliance for each package manager, and that's all this needs: the
    bootstrap compiles a layer with the usual build appliance features,
    resolving every package from the configured repos, and images then
    build with the result.

    A project that already has a prebuilt appliance it trusts should
    point `[antlir2] <os>_build_appliance` at that instead, and this
    target simply never builds. Extra features are for the tools a
    project's own features expect to find in their appliance.

    Both the layer and its directory name the bootstrap explicitly.
    The directory would otherwise select this very appliance for its
    operating system, which is a cycle rather than a subtle bug.
    """
    image.layer(
        name = name + ".layer",
        build_appliance = bootstrap,
        default_os = default_os or name,
        features = ["antlir//antlir/antlir2/build_appliance:features"] + extra_features,
        visibility = [],
        **kwargs
    )
    package.unprivileged_dir(
        name = name + ".dir",
        build_appliance = bootstrap,
        default_os = default_os or name,
        layer = ":" + name + ".layer",
        visibility = [],
    )
    build_appliance(
        name = name,
        src = ":" + name + ".dir",
        visibility = visibility or ["PUBLIC"],
    )
