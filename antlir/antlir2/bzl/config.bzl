# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/bzl:internal_external.bzl", "is_facebook")

def antlir2_config(key: str, default: str) -> str:
    """A target the consuming project can point somewhere else.

    Antlir ships flavors, build appliances and package repo sets for
    the operating systems it knows about, and a project that uses it
    as an external cell gets those by default. A project with its own
    pinned snapshots says so in its `.buckconfig` instead of having
    to restate antlir's targets in a cell of its own:

        [antlir2]
            centos10_flavor = root//flavor/centos10:centos10
            centos10_build_appliance = root//flavor/centos10:build-appliance
            apt_suite_debian_trixie = root//snapshots/debian:trixie

    This isn't yet a way to define a whole new operating system -- the
    list of them still lives in `os/oses.bzl` -- but it is the seam
    that work will widen, and it keeps antlir's own choices out of the
    `toolchains//` cell, which belongs to the consuming project and
    the compilers it builds its own binaries with.
    """
    if is_facebook:
        return default
    return read_root_config("antlir2", key, "") or default
