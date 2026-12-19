#!/bin/bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.
set -euo pipefail

tar_path="$1"
expected_os="$2"
expected_hello="$3"

os_release="$(tar -xOf "$tar_path" ./usr/lib/os-release)"
case "$os_release" in
    *"$expected_os"*) ;;
    *)
        echo "expected os-release to mention $expected_os, got:" >&2
        echo "$os_release" >&2
        exit 1
        ;;
esac

hello="$(tar -xOf "$tar_path" ./etc/hello-antlir)"
if [ "$hello" != "$expected_hello" ]; then
    echo "bad /etc/hello-antlir: $hello" >&2
    exit 1
fi

# A real rootfs, not a tar with a couple of files somebody made by hand.
for path in ./usr/bin/bash ./usr/bin/ls ./etc/passwd; do
    tar -tf "$tar_path" "$path" > /dev/null
done
