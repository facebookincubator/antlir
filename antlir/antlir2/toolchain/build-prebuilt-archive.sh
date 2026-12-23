#!/bin/bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

# Build the antlir2 toolchain archive from source and store it at the
# known path the prebuilt toolchain reads, so the prebuilt resolution
# can be exercised without an msdk publish.
set -euo pipefail

cd "$(hg root 2>/dev/null || sl root || pwd)"
out_json=$(buck2 build 'fbcode//antlir/antlir2/facebook/msdk:antlir2[out]' --show-json-output)
out_dir=$(python3 -c 'import json,sys; print(list(json.load(sys.stdin).values())[0])' <<<"$out_json")
mkdir -p fbcode/antlir/antlir2/toolchain/prebuilt
tar -chzf fbcode/antlir/antlir2/toolchain/prebuilt/antlir2.tar.gz -C "$out_dir" .
echo "wrote fbcode/antlir/antlir2/toolchain/prebuilt/antlir2.tar.gz"
