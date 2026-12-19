#!/bin/bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.
set -euo pipefail
test -s "$1"
listing="$(cpio -it --quiet < "$1")"
grep -qx 'etc/hello-antlir' <<< "$listing"
