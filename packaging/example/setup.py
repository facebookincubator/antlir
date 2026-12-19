#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.
"""Point this repository at an installed antlir.

The cell is /usr/lib/antlir when the deb or rpm installed it, and
~/.local/lib/antlir for a low-privilege install. This reads the commit
out of whichever one you name, so nobody has to keep a hash in sync by
hand:

    ./setup.py                  # /usr/lib/antlir
    ./setup.py ~/.local         # ~/.local/lib/antlir
"""

import subprocess
import sys
from pathlib import Path


def commit(repo: Path) -> str:
    return subprocess.run(
        # A package installs the cell as root, and git won't read a
        # repository somebody else owns without being told to.
        ["git", "-c", f"safe.directory={repo}", "-C", str(repo), "rev-parse", "HEAD"],
        check=True,
        stdout=subprocess.PIPE,
        text=True,
    ).stdout.strip()


def main() -> None:
    prefix = Path(sys.argv[1]).expanduser() if len(sys.argv) > 1 else Path("/usr")
    root = Path(__file__).resolve().parent
    cell = prefix / "lib/antlir"
    shims = prefix / "lib/buck2-shims-meta.git"
    if not (cell / ".buckroot").is_file():
        sys.exit(f"{cell} isn't an installed antlir cell")
    config = root / ".buckconfig"
    text = config.read_text()
    for key, value in {
        "@ANTLIR_REPO@": str(cell),
        "@ANTLIR_COMMIT@": commit(cell),
        "@SHIMS_REPO@": str(shims),
        "@SHIMS_COMMIT@": commit(shims),
    }.items():
        text = text.replace(key, value)
    config.write_text(text)
    print(f"antlir cell: {cell} ({commit(cell)})")


if __name__ == "__main__":
    main()
