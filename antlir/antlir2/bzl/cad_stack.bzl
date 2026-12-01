# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

def cad_stack_json_arg(layers: list[Artifact] | None, flag: str) -> cmd_args:
    """One `cmd_args` passing a cad-stack (list of layer directories, top
    first) as a single flat JSON string arg.

    The JSON string has the shape `{"layers": [...]}` matching
    `cad_stack::Stack`, and is read with `json_arg::Json`. The layer
    artifacts are attached as hidden inputs so they are materialized for
    the action reading the JSON string.

    Empty or missing layers produce no args, so callers need not gate on
    the working format: btrfs layers carry no cad-stack at all.
    """
    if not layers:
        return cmd_args()
    stack_json = cmd_args(
        '{"layers":[',
        cmd_args(layers, delimiter = ",", format = '"{}"'),
        "]}",
        delimiter = "",
    )
    return cmd_args(
        stack_json,
        format = flag + "={}",
        hidden = layers,
    )
