# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

YumRepoInfo = provider(
    fields = {
        # Where the repository is, for the packages this analysis did
        # not materialize as members. A served repository gives its
        # url. One built locally from rpm targets is already fully on
        # disk and has nowhere to download anything from, so it gives
        # its own label instead, which is also how a caller tells the
        # two apart.
        "baseurl": str | Label,
        # dnf.conf key/value overrides for this repo (eg `module_hotfixes`).
        # The repo rule writes this once, the way the old `RepoInfo` did,
        # so consumers just put it next to the repodata.
        "dnf_conf_json": Artifact,
        "dnf_safe_id": str,
        # GPG key artifacts this repo's packages are signed with.
        "gpg_keys": list[Artifact],
        # The repo's name in dnf.conf (`nvidia`, `epel`, ...), when it has
        # one. Layers name extra repos and excluded repos by this, and it
        # is not recoverable from the target name or baseurl: two `nvidia`
        # trees are `nvidia` and `nvidia_prerelease`.
        "logical_id": provider_field(str | None, default = None),
        # Member .rpm artifacts keyed by `{name}_{version}_{arch}`. This is
        # the view for the current analysis arch: only members for this
        # arch (plus arch-independent ones like `noarch`) are present.
        "members": dict[str, Artifact],
        "packages_json": Artifact,
        "repodata": Artifact,
        # The upstream repodata directory (`repodata/` subtree, as
        # published), before solv files are added for dnf.
        "repodata_dir": Artifact,
        # Checksums pinning this repo's repomd.xml entrypoint (empty for
        # upstream repos). The snapshotter compares these against the new
        # tree's repomd.xml for its cheap unchanged check.
        "repomd_checksums": dict[str, str],
    }
)

def member_name(member: str) -> str:
    """The package name in a `{name}_{epoch}:{version}-{release}_{arch}` member key.

    Names contain underscores of their own, so this looks for the
    underscore that starts the epoch rather than splitting on the first
    one it finds.
    """
    for i in range(len(member)):
        if member[i] != "_":
            continue
        rest = member[i + 1 :]
        epoch = rest.split(":", 1)[0]
        if ":" in rest and epoch.isdigit():
            return member[:i]
    fail("'{}' is not a member key".format(member))

YumRepoSetInfo = provider(
    fields = {
        # Member repos keyed by target name. Dependencies rather than
        # providers, since consumers need the labels too -- the
        # snapshotter has to name every member it snapshots.
        "repos": dict[str, Dependency],
    }
)
