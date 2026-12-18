# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

YumRepoInfo = provider(
    fields = {
        "baseurl": str,
        # dnf.conf key/value overrides for this repo (eg `module_hotfixes`),
        # materialized as `dnf_conf.json` next to its repodata.
        "dnf_conf": provider_field(dict[str, str], default = {}),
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

YumRepoSetInfo = provider(
    fields = {
        # Member repos keyed by target name. Dependencies rather than
        # providers, since consumers need the labels too -- the
        # snapshotter has to name every member it snapshots.
        "repos": dict[str, Dependency],
    }
)
