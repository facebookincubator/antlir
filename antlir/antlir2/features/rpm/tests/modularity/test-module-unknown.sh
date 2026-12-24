#!/bin/bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

set -e

# Blindly installing the rpm should not leave any module info around, so dnf
# shouldn't know about the module at all with no repos available.
if dnf --disablerepo='*' module info nginx; then
    echo "dnf should have failed to find module 'nginx'"
    exit 1
fi
