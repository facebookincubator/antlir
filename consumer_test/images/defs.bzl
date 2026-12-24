# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("@antlir//antlir/antlir2/bzl:types.bzl", "FlavorInfo")

def _configured_flavor_impl(ctx: AnalysisContext) -> list[Provider]:
    out = ctx.actions.write(
        "flavor.txt",
        "{}\n{}\n".format(ctx.attrs.selected, ctx.attrs._flavor[FlavorInfo].label.raw_target()),
        has_content_based_path = False,
    )
    return [DefaultInfo(out)]

# Stands in for an image rule until default_flavor reaches image.layer:
# the select and the configured flavor dependency both have to agree with
# whichever transition configured this target.
configured_flavor = rule(
    impl = _configured_flavor_impl,
    attrs = {
        "selected": attrs.string(),
        "_flavor": attrs.default_only(attrs.dep(default = "//flavor:flavors.configured", providers = [FlavorInfo])),
    },
    supports_incoming_transition = True,
)
