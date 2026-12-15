# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("@prelude//cxx:cxx_toolchain_types.bzl", "CxxPlatformInfo", "CxxToolchainInfo", "cxx_toolchain_infos")

def cxx_template_placeholders(toolchain: CxxToolchainInfo, platform_name: str) -> TemplatePlaceholderInfo:
    """
    The TemplatePlaceholderInfo the prelude's cxx_toolchain gives a toolchain
    (`cxx_genrule`'s `$(cc)`, `$(cflags)`, `$(cxx)`, `$(ld)`, `$(ar)`, ...; not
    the assembler's or CUDA's), for a CxxToolchainInfo built some other way,
    such as by `system_cxx_toolchain`.
    """
    return cxx_toolchain_infos(
        platform_name = platform_name,
        c_compiler_info = toolchain.c_compiler_info,
        cxx_compiler_info = toolchain.cxx_compiler_info,
        linker_info = toolchain.linker_info,
        binary_utilities_info = toolchain.binary_utilities_info,
        header_mode = toolchain.header_mode,
        internal_tools = toolchain.internal_tools,
    )[1]

def _cxx_toolchain_with_template_placeholders_impl(ctx: AnalysisContext) -> list[Provider]:
    base = ctx.attrs.base
    if TemplatePlaceholderInfo in base:
        return base.providers
    return base.providers + [
        cxx_template_placeholders(base[CxxToolchainInfo], base[CxxPlatformInfo].name),
    ]

cxx_toolchain_with_template_placeholders = rule(
    impl = _cxx_toolchain_with_template_placeholders_impl,
    attrs = {
        "base": attrs.toolchain_dep(providers = [CxxToolchainInfo, CxxPlatformInfo]),
    },
    is_toolchain_rule = True,
    doc = "`base`, with the template placeholders `cxx_genrule` expands.",
)
