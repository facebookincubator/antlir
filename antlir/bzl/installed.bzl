# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load(":internal_external.bzl", "is_facebook")

def _external_cell_libexec() -> str:
    """The installed libexec next to the antlir external cell, if any.

    The package installs the bzl cell at <prefix>/lib/antlir -- /usr/lib/antlir
    from a deb or rpm, ~/.local/lib/antlir for a low-privilege install --
    and the binaries at <prefix>/libexec/antlir, so a project that has
    already told buck2 where the cell is shouldn't have to say where
    the binaries are as well. Buck2 lets bzl read the root config's
    external cell settings, which makes that layout enough.

    Only a file:// origin with the package's own shape counts. A cell
    fetched from GitHub has no installed binaries next to it, and a
    repository somebody copied somewhere else isn't a package either;
    both of those build from source unless [antlir2] libexec says
    otherwise.
    """
    origin = read_root_config("external_cell_antlir", "git_origin", "")
    suffix = "/lib/antlir"
    if origin.startswith("file://") and origin.endswith(suffix):
        return origin.removeprefix("file://").removesuffix(suffix) + "/libexec/antlir"
    return ""

def antlir2_libexec() -> str:
    """Where a prebuilt antlir2 is installed, or "" to build from source.

    Normally nobody configures this. A project names the installed
    package once, as the antlir external cell:

        [external_cell_antlir]
            git_origin = file:///usr/lib/antlir
            commit_hash = <the revision the binaries were built from>

    Everything antlir2 executes while building an image -- the
    `antlir2` binary, its feature plugins, the packager, the dnf and
    apt planners, the snapshot downloaders -- then comes from the
    libexec beside that repository, and the image build doesn't
    compile any Rust at all.

    [antlir2] libexec remains as an override for a layout that isn't
    the package's, ideally with [antlir2] version beside it. Inside
    fbsource the msdk archive in `toolchain/defs.bzl` is the prebuilt
    path, so this stays unset there whatever the config says.
    """
    if is_facebook:
        return ""
    return read_root_config("antlir2", "libexec", "") or _external_cell_libexec()

def antlir2_version() -> str:
    """What changes when the installed binaries do.

    The external cell's commit is exactly that, and a project already
    has to name it, so the package installs a symlink to each appliance
    under that commit as well as under its version. Copy actions and
    appliance paths carry it, which keeps buck2 from serving layers an
    older antlir2 built.
    """
    return (
        read_root_config("antlir2", "version", "") or
        read_root_config("external_cell_antlir", "commit_hash", "")
    )
