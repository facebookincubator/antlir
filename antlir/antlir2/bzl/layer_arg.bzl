# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/bzl:types.bzl", "LayerContents")

def layer_arg(contents: LayerContents | None, working_format: str, flag: str) -> cmd_args:
    """One `cmd_args` passing a layer as a single flat JSON string arg.

    `contents` is the layer's `LayerContents` and `working_format` is the
    format the layer is built in (`"btrfs"` or `"cad-stack"`). The JSON
    string is either `{"SubvolSymlink": "<path>"}` or
    `{"CadStack": {"layers": [...]}}`, matching the `Layer` enum in
    `antlir2_working_volume`, and is read with a single `--layer` flag on
    the Rust side. The layer artifacts are attached as hidden inputs so
    they are materialized for the action reading the JSON string.

    A missing layer (`None` contents) produces no args. Any other
    mismatch between `working_format` and the contents (e.g. a btrfs
    layer with no `subvol_symlink`) is a build definition error and fails
    analysis.
    """
    if contents == None:
        return cmd_args()
    if working_format == "btrfs":
        subvol_symlink = contents.subvol_symlink
        if subvol_symlink == None:
            fail("btrfs layer has no subvol_symlink: {}".format(contents))
        return cmd_args(
            cmd_args(
                '{"SubvolSymlink":',
                cmd_args(subvol_symlink, format = '"{}"'),
                "}",
                delimiter = "",
            ),
            format = flag + "={}",
            hidden = [subvol_symlink],
        )
    if working_format == "cad-stack":
        layers = contents.cad_stack
        if not layers:
            fail("cad-stack layer has no cad_stack layers: {}".format(contents))
        return cmd_args(
            cmd_args(
                '{"CadStack":{"layers":[',
                cmd_args(layers, delimiter = ",", format = '"{}"'),
                "]}}",
                delimiter = "",
            ),
            format = flag + "={}",
            hidden = layers,
        )
    fail("unknown working format '{}'".format(working_format))
