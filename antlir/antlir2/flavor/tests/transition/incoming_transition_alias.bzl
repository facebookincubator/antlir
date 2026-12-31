# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/bzl:platform.bzl", "rule_with_default_target_platform")

def _impl(ctx: AnalysisContext) -> list[Provider]:
    return ctx.attrs.actual.providers

_incoming_transition_alias = rule(
    impl = _impl,
    attrs = {
        "actual": attrs.dep(),
    },
    supports_incoming_transition = True,
)

incoming_transition_alias = rule_with_default_target_platform(_incoming_transition_alias)
