# Building images with an installed antlir2

This project builds a CentOS 10 image with the antlir2 package
installed on this machine. It doesn't vendor antlir, and it doesn't
compile any of it either: buck2 reads antlir's bzl files from the
package as a `file://` external cell, and it runs the binaries the
package installed in libexec.

```bash
./setup.py            # or ./setup.py ~/.local
buck2 test //tests:
buck2 build //images:hello.tar --show-output
```

`setup.py` reads the commit out of `/usr/lib/antlir`, or out of
`~/.local/lib/antlir` for a low-privilege install, so nobody keeps a
hash in sync by hand. The copy the package installs under
`/usr/share/antlir/example` is already set up for `/usr`.

The build needs a Btrfs working volume, which antlir2 creates as
`antlir2-out/` in this directory, plus subordinate uid and gid ranges
for your user so it can build rootlessly. Watchman has to be
installed too, because buck2's own file watchers choke on the
mode-000 files inside image subvolumes.

## What belongs to this project

The `toolchains//` cell is this project's, and antlir asks little of
it beyond what buck2's prelude already requires. Add the compilers
you build your own binaries with, and antlir will happily install
what they produce into images.

Appliances stay where the package installed them, under
`libexec/antlir/appliances/`, and antlir2 mounts them by that path.
The package carries a bootstrap appliance for each package manager
plus the packager appliances. Your real CentOS or Debian appliance
gets built from your own repos by the matching bootstrap, the first
time an image needs it, so pinning a snapshot below also pins the
appliance made from it.

Operating systems still come from antlir for now, repo sets and all.
When you want your own pinned snapshot of one, point antlir at it in
`.buckconfig` rather than restating antlir's targets. Setting a build
appliance there is for a project that already has a prebuilt one it
trusts; leave it out and antlir builds yours:

```ini
[antlir2]
    centos10_flavor = root//flavor/centos10:centos10
    centos10_build_appliance = root//flavor/centos10:build-appliance
    apt_suite_debian_trixie = root//snapshots/debian:trixie
```

Defining a whole new operating system from this side isn't possible
yet, because the list of them lives in antlir's `os/oses.bzl`. The
settings above are the seam that work will widen.
