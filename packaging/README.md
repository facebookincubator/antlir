# Antlir2 as an installed package

Antlir2 used to be something every image build compiled for itself.
This directory builds it once instead, on its own, and packages the
binaries next to the bzl files they came from. A project can then
build images with an antlir somebody else built, checked, and
eventually signed, and it doesn't need a Rust compiler to do it.

## Building the package

```bash
python3 packaging/build_package.py --format rpm --format deb --format tar
```

Buck2 compiles the `antlir2` binary, all 25 feature plugins and every
helper the image rules execute, from the packager down to the snapshot
downloaders. It also builds the packager appliances, which does mean
building images here, because a project that installs the package
then doesn't have to. The script then stages what a build system
installs:

| Path | Contents |
|---|---|
| `/usr/libexec/antlir/` | antlir2, its plugins in `plugins/`, its helpers |
| `/usr/libexec/antlir/appliances/` | bootstrap and packager rootfs directories |
| `/usr/lib/antlir/` | the bzl cell, as a git working tree |
| `/usr/lib/buck2-shims-meta.git` | the pinned buck2 shims |
| `/usr/share/antlir/example/` | a project that builds images with it |
| `/usr/share/antlir/antlir.buckconfig` | the same settings, on their own |

For a machine where you can't install a package, `--format stage
--prefix ~/.local` puts the same tree under your home directory, with
the cell at `~/.local/lib/antlir`. The derivation only cares about the
shape of the path, so both work the same way.

That repository isn't the antlir repository. It holds about 300 files:
the BUCK and PACKAGE files for the packages an image build can reach,
every bzl file those load, and the Python helpers and data beside
them. There are no tests, no docs and no Rust, because the binaries
are already in libexec and a cell that could rebuild them would
defeat the point of installing them. Image tests aren't in there
either, for now.

The cell ships as a git repository rather than a directory because
buck2's external cells understand git and nothing else local.
The script makes that commit with a fixed identity and date, so it's
a function of the tree alone. Rebuilding the same source gives a
consumer the same `commit_hash`, while changing a bzl file changes
it, and the binaries and the rules that drive them can't drift apart.

## Building images with it

Copy `/usr/share/antlir/example/` somewhere with a Btrfs filesystem
and run `buck2 build //images:hello.tar`. The project's `.buckconfig`
does the whole job:

```ini
[external_cell_antlir]
    git_origin = file:///usr/lib/antlir
    commit_hash = <the revision the binaries were built from>
```

That's the only place a project names the package. Buck2 lets antlir's
bzl read those external cell settings back, and the package layout is
fixed, so the binaries are always in the libexec beside that
repository and the commit is always what changes when they do. A
layout that isn't the package's can still override `[antlir2] libexec`
and `version`, while a cell fetched from GitHub has no installed
binaries next to it and simply builds from source.

Finding libexec is what rewrites the binary and plugin targets
themselves, in `antlir/antlir2/toolchain/libexec.bzl` and
`antlir/antlir2/features/defs.bzl`. That has to happen at the target
rather than only in the toolchain, because every feature pulls its
plugin target into a layer's graph whether the toolchain mentions it
or not. The result is a graph with no Rust in it at all: the example
image depends on about 80 configured targets and asks the project's
`toolchains//` cell for `python_bootstrap` and nothing else.

## Appliances

Appliances are plain rootfs directories under libexec, and antlir2
bind-mounts them by their absolute path. They don't belong in
buck-out at all, so there's nothing to download, unpack or copy
before an image can build. Each one also has a symlink named for the
repository commit, which is what the bzl names, because otherwise upgrading the package
in place wouldn't change any action.

There are two bootstrap appliances rather than one per operating
system, one for rpm and one for deb. A real appliance depends on the
repos a project chose, and the package can't know those, so the
bootstrap for a package manager builds that project's real appliance
instead. `build_appliance_from_repos` in
`antlir/antlir2/build_appliance/defs.bzl` compiles a layer with the
usual appliance features, resolving every package from the configured
flavor or suite, and images then build with the result. Pin your own
CentOS snapshot in `.buckconfig` and the appliance gets made from it
without anybody asking. A project that already has a prebuilt
appliance it trusts can point `[antlir2] <os>_build_appliance` at it,
and the real appliance simply never builds.

The packager appliances don't have that problem, since packaging an
image doesn't care which operating system is inside it, so both the
CentOS 10 and Ubuntu noble ones ship ready to use. CentOS 9 has no
repos in the open source tree yet, so it builds with the rpm bootstrap
directly rather than pretending it can make its own.

Two kinds of target keep building from source in that world, and both
are deliberate. A feature a project defines for itself isn't in the
package, so it compiles against the antlir cell as it would against
anything else. The Python helpers aren't compiled in the first place,
and the repo in the package already carries them, versioned with the
bzl files that call them.

## What isn't finished

Operating systems still come from antlir, repo sets and all, because
the list of them lives in `antlir/antlir2/os/oses.bzl`. A project can
point antlir at its own flavor, build appliance or apt suite through
`.buckconfig`, which is the seam for defining a whole new OS from the
consumer's side, but that work hasn't happened yet. See
`antlir/antlir2/bzl/config.bzl`.

Image tests also still compile their own test binaries from the
antlir cell, since `image-test` gets installed into the image under
test and needs the resource providers a `rust_binary` carries.

Inside fbsource none of this applies. The msdk archive in
`antlir/antlir2/toolchain/defs.bzl` is the prebuilt path there, and
an installed libexec stays ignored whatever a config says.
