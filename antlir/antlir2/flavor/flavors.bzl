# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/bzl:selects.bzl", "selects")
load("//antlir/antlir2/bzl:types.bzl", "BuildAppliancePluginKind", "FlavorInfo")

def _impl(ctx: AnalysisContext) -> list[Provider]:
    return [DefaultInfo(sub_targets = {"configured": ctx.attrs.configured.providers})]

_flavors = rule(
    impl = _impl,
    attrs = {
        "configured": attrs.dep(
            providers = [FlavorInfo],
            pulls_and_pushes_plugins = [BuildAppliancePluginKind],
        ),
        # This is not actually used anywhere as of this diff, but will serve as
        # the building block for the refactored implementation of the antlir2
        # configuration transitions
        "flavors": attrs.list(attrs.dep(providers = [FlavorInfo])),
    },
)

def flavors(*, name: str, flavors: list[str] | Select, **kwargs):
    # `flavors` has to be a single list or a single `select` of lists, not a
    # concatenation of the two. Compatibility is transitive, so a flavor that
    # only exists on x86_64 can't unconditionally be a dep of this target or
    # it'd make the target incompatible on aarch64, which is why this needs
    # to be selectable at all. But `selects.apply` maps each side of a `+`
    # separately, so a concatenation would turn `configured` into a sum of
    # selects, and a single dep can't be a sum.
    _flavors(
        name = name,
        flavors = flavors,
        configured = selects.apply(
            flavors,
            lambda flavors: select({flavor + ".cfg": flavor for flavor in flavors}),
        ),
        visibility = ["PUBLIC"],
        **kwargs,
    )
