# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

"""
Where antlir2 finds the flavor registry for this repo.

A repo that takes antlir as a submodule defines its own registry with
`flavors()` and points antlir at it once, in its root .buckconfig:

    [antlir2]
        flavors = //flavor:flavors

Core only knows the contract that target provides, never which flavors are
in it.
"""

_DEFAULT_REGISTRY = "antlir//antlir/antlir2/flavor:flavors"

def flavors_registry() -> str:
    registry = native.read_root_config("antlir2", "flavors", _DEFAULT_REGISTRY)
    if ":" not in registry or "[" in registry:
        fail("[antlir2] flavors must be a target label like //flavor:flavors, not '{}'".format(registry))
    return registry

def configured_flavor_alias() -> str:
    """The alias the registry macro creates, suffixed from the registry."""
    return flavors_registry() + ".configured"
