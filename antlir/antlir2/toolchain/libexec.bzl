# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/bzl:build_defs.bzl", "rust_binary")
load("//antlir/bzl:installed.bzl", _antlir2_libexec = "antlir2_libexec", _antlir2_version = "antlir2_version")

# Re-exported, because this is where callers already look for them.
antlir2_libexec = _antlir2_libexec
antlir2_version = _antlir2_version

# Copy an installed binary, plus the resources its `.resources.json`
# names, into buck-out. Copying rather than pointing actions at the
# installed path is what gives the artifact a content digest, and
# it's also what lets a binary be installed into an image.
_COPY_BINARY = """
set -eu
src="$1"
out="$2"
version="$3"
if [ ! -x "$src" ]; then
    echo "antlir2: $src is not installed; is the antlir external cell pointing at a complete antlir2 package?" >&2
    exit 1
fi
mkdir -p "$out"
cp -a "$src" "$out/"
if [ -f "$src.resources.json" ]; then
    cp -a "$src.resources.json" "$out/"
    python3 -c '
import json, shutil, sys
from pathlib import Path
src, out = Path(sys.argv[1]), Path(sys.argv[2])
for rel in json.loads(Path(str(src) + ".resources.json").read_text()).values():
    resource = Path(rel)
    if not resource.is_absolute():
        shutil.copy2(src.parent / resource, out / resource)
' "$src" "$out"
fi
printf '%s\\n' "$version" > "$out/.antlir2-version"
"""

def _prebuilt_binary_impl(ctx: AnalysisContext) -> list[Provider]:
    out = ctx.actions.declare_output("libexec", dir = True, has_content_based_path = False)
    ctx.actions.run(
        cmd_args(
            "sh",
            "-c",
            _COPY_BINARY,
            "antlir2-libexec",
            ctx.attrs.path,
            out.as_output(),
            ctx.attrs.version,
        ),
        category = "antlir2_libexec",
        identifier = ctx.label.name,
        local_only = True,
    )
    binary = out.project(ctx.attrs.path.rsplit("/", 1)[1])
    return [
        DefaultInfo(binary, other_outputs = [out]),
        RunInfo(args = cmd_args(binary, hidden = [out])),
    ]

prebuilt_binary = rule(
    impl = _prebuilt_binary_impl,
    attrs = {
        "path": attrs.string(),
        "version": attrs.string(default = ""),
    },
    doc = "A binary from an installed antlir2 package, copied into buck-out with its resources.",
)

def antlir2_binary(*, name: str, libexec_name: str | None = None, **kwargs):
    """A Rust binary antlir2 runs during an image build.

    This is a plain `rust_binary` in this repo. When a project uses
    an installed antlir, the same target instead resolves to the
    installed binary, so no rule that depends on it has to know which
    world it's in. `libexec_name` names the file in the package when
    the target name isn't unique enough for a flat directory, the way
    both `features/rpm:plan` and `features/apt:plan` would collide.
    """
    libexec = antlir2_libexec()
    if not libexec:
        rust_binary(name = name, **kwargs)
        return

    prebuilt = {
        "name": name,
        "path": libexec.removesuffix("/") + "/" + (libexec_name or name),
        "version": antlir2_version(),
    }
    for key in ("compatible_with", "target_compatible_with", "visibility"):
        if kwargs.get(key) != None:
            prebuilt[key] = kwargs[key]
    prebuilt_binary(**prebuilt)

# Feature plugins are shared objects rather than executables, and the
# loader finds their own libraries through an `$ORIGIN/lib` runpath,
# so the package keeps them together in `plugins/` and this copies
# that directory's shape.
_COPY_PLUGIN = """
set -eu
src="$1"
out="$2"
version="$3"
if [ ! -f "$src" ]; then
    echo "antlir2: $src is not installed; is the antlir external cell pointing at a complete antlir2 package?" >&2
    exit 1
fi
mkdir -p "$out/lib"
cp -a "$src" "$out/"
if [ -d "$(dirname "$src")/lib" ]; then
    cp -a "$(dirname "$src")/lib/." "$out/lib/"
fi
printf '%s\\n' "$version" > "$out/.antlir2-version"
"""

def copy_prebuilt_plugin(ctx: AnalysisContext, name: str) -> (Artifact, Artifact):
    out = ctx.actions.declare_output("libexec", dir = True, has_content_based_path = False)
    ctx.actions.run(
        cmd_args(
            "sh",
            "-c",
            _COPY_PLUGIN,
            "antlir2-libexec-plugin",
            ctx.attrs.path,
            out.as_output(),
            ctx.attrs.version,
        ),
        category = "antlir2_libexec",
        identifier = name,
        local_only = True,
    )
    return out.project(name + ".so"), out.project("lib")
