# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/bzl:selects.bzl", "selects")
load("//antlir/antlir2/os:oses.bzl", "OSES")
load("//antlir/bzl:internal_external.bzl", "is_facebook")

REFLINK_FLAVORS = {
    # @oss-disable[end= ]: "centos10": "antlir//antlir/antlir2/facebook/images/build_appliance/centos10:rpm2extents",
    # @oss-disable[end= ]: "centos9": "antlir//antlir/antlir2/facebook/images/build_appliance/centos9:rpm2extents",
}

def rpm2extents(*, ctx: AnalysisContext, appliance: Dependency, rpm: Artifact, extents: Artifact, identifier: str | None = None):
    ctx.actions.run(
        cmd_args(
            appliance[RunInfo],
            rpm,
            extents.as_output(),
        ),
        env = {"RUST_LOG": "trace"},
        category = "rpm2extents",
        identifier = identifier,
    )

def _reflink_flavor():
    if not is_facebook:
        return None
    return selects.apply(
        selects.join(
            os_name = select({"DEFAULT": None} | {os.select_key: os.name for os in OSES}),
            sub_flavor = select(
                {"DEFAULT": "default"} | {"antlir//antlir/antlir2/facebook/flavor:sub-flavor[{}]".format(sf): sf for sf in ["default", "corp", "public-only"]}
            ),
        ),
        lambda sels: sels.os_name if sels.os_name in REFLINK_FLAVORS and sels.sub_flavor != "corp" else None,
    )

# The reflink flavor this configuration installs with, if any. Corp
# appliances don't carry the plugin, and neither do the other oses.
rpm_reflink_flavor_attr = attrs.default_only(attrs.option(attrs.string(), default = _reflink_flavor()))

rpm2extents_attr = attrs.default_only(
    attrs.option(
        attrs.exec_dep(),
        default = selects.apply(_reflink_flavor(), lambda flavor: REFLINK_FLAVORS[flavor] if flavor else None) if is_facebook else None,
    )
)
