#!/usr/bin/env fbpython
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

# Run createrepo_c against a tree that already holds every rpm in a local
# repository, producing the same on-disk repository any yum server would
# serve: the rpms where the tree put them, plus repodata/ describing them.
# The createrepo_c command line tool is not built in this repo, so this
# uses the same library through its RepositoryWriter.

import shutil
from pathlib import Path

import click
import createrepo_c as cr


def createrepo(tree: Path, out: Path) -> None:
    shutil.copytree(tree, out, dirs_exist_ok=True)
    rpms = sorted(out.rglob("*.rpm"))

    # These repositories are small and every dnf version has to read them,
    # so the metadata stays uncompressed.
    with cr.RepositoryWriter(
        out,
        num_packages=len(rpms),
        compression=cr.NO_COMPRESSION,
        checksum_type=cr.SHA256,
    ) as writer:
        for rpm in rpms:
            writer.add_pkg_from_file(str(rpm))


@click.command()
@click.option(
    "--tree",
    type=click.Path(exists=True, file_okay=False, path_type=Path),
    required=True,
)
@click.option("--out", type=click.Path(path_type=Path), required=True)
def main(tree: Path, out: Path) -> None:
    createrepo(tree, out)


if __name__ == "__main__":
    main()
