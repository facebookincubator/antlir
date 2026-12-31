#!/bin/bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

set -e

# dnf has to know about the module with no repos available, which means the
# build left it both the enabled stream in /etc/dnf/modules.d and the module
# metadata in /var/lib/dnf/modulefailsafe. The facts db only says which
# packages are installed, so this one stays an in-image test.
dnf --disablerepo='*' module info nginx:1.22
