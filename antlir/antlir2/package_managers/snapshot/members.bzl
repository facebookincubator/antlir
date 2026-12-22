# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

def expand_members(
    groups: dict[str, list[str]],
    *,
    arch_names: list[str],
    current_arch: str,
) -> list[str]:
    """Expand `members_compressed` groups into `{name}_{version}_{arch}` NEVRAs.

    The encoder is `compress_members` in the snapshot binary
    (`snapshot/src/snapshot/buck_target.rs`); keep the two in sync.
    `groups` maps a shared stem prefix (e.g.
    `asterisk-core-sounds-en-`, `wobble_0:` for every version of one
    package, or `""` for ungrouped stems) to one
    `{rest}|{membership}` entry per stem, where the full stem is
    `prefix + rest` and each letter records the repodata one package
    under that stem was actually observed in. `a` is an
    arch-independent package both binary repos listed, `b` and `c`
    are one only the x86 or only the arm repo listed, and `x` and `r`
    are a package only the x86 or only the arm repo listed under that
    repo's own suffix. Nothing here infers membership from the arch
    at the end of a NEVRA; the suffix only rebuilds the package's
    name, and packages no letter names exactly stay in the plain
    `members` list instead.

    `arch_names` gives that arch-independent suffix and the two
    repository architectures. This returns the packages
    `current_arch`'s repodata listed, mirroring what the plain
    `members` list plus `select()` resolved to, and a platform
    matching neither repo still sees what both of them listed.
    """
    out: list[str] = []
    for prefix, entries in groups.items():
        for entry in entries:
            rest, membership = entry.split("|")
            stem = prefix + rest
            if "a" in membership or ("b" in membership and current_arch == arch_names[1]) or ("c" in membership and current_arch == arch_names[2]):
                out.append(stem + "_" + arch_names[0])
            if "x" in membership and current_arch == arch_names[1]:
                out.append(stem + "_" + arch_names[1])
            if "r" in membership and current_arch == arch_names[2]:
                out.append(stem + "_" + arch_names[2])
    return out
