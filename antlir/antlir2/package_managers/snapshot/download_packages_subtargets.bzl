# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/package_managers/snapshot:snapshot_urls.bzl", "resolve_snapshot_url")
load(":download.bzl", "download")

def _pkg_size_bytes(pkg: dict[str, typing.Any]) -> int | None:
    # `read_json` only preserves JSON numbers as Starlark ints when they fit
    # in i32 (`json_convert` in buck2_build_api); package sizes above ~2 GiB
    # therefore arrive as floats, while `download_file`'s `size_bytes` wants
    # an int. Float64 represents integers exactly up to 2^53, far above any
    # package size, so coercing back with `int()` is lossless here.
    size = pkg.get("size")
    return int(size) if size != None else None

def _download_packages_subtargets_impl(
    actions: AnalysisActions,
    packages_jsons: dict[str, ArtifactValue],
    baseurl: str,
    packages: dict[str, typing.Any],
    metadata_run_info: RunInfo,
    download_run_info: RunInfo,
):
    all_packages = []
    for _key, packages_json in packages_jsons.items():
        all_packages.extend(packages_json.read_json())

    for name, out in packages.items():
        matches = [p for p in all_packages if p["package"] == name]
        if len(matches) != 1:
            fail("expected exactly one package named '{}', found {}".format(name, len(matches)))
        pkg = matches[0]
        filename = pkg["filename"]
        checksums = pkg["checksums"]

        url = baseurl + filename
        url = resolve_snapshot_url(url)

        # Let download() pick the content-based-path flag from the checksums
        # instead of forcing it: new-style yum snapshots can carry sha1-only
        # packages whose digests the config may not allow as content paths.
        fetched = download(
            actions = actions,
            url = url,
            out_name = name,
            checksums = checksums,
            size_bytes = _pkg_size_bytes(pkg),
            metadata_run_info = metadata_run_info,
            download_run_info = download_run_info,
        )
        actions.copy_file(out, fetched)
    return []

_download_packages_subtargets = dynamic_actions(
    impl = _download_packages_subtargets_impl,
    attrs = {
        "baseurl": dynattrs.value(str),
        "download_run_info": dynattrs.value(RunInfo),
        "metadata_run_info": dynattrs.value(RunInfo),
        "packages": dynattrs.dict(str, dynattrs.output()),
        "packages_jsons": dynattrs.dict(str, dynattrs.artifact_value()),
    },
)

def download_packages_subtargets(
    *,
    actions: AnalysisActions,
    packages_jsons: dict[str, Artifact],
    baseurl: str,
    names: list[str],
    extension: str,
    metadata_run_info: RunInfo,
    download_run_info: RunInfo,
) -> dict[str, Artifact]:
    """Download individual packages by name.

    Searches all provided packages.json files for each name to get its
    filename and checksums (both parsed from the repo's entrypoint-anchored
    metadata). Uses content based paths when the checksums allow.

    This is distinct from packages downloaded as part of normal package-manager
    dependency resolution – it is for the `package_subtargets` feature that
    exposes individual .rpm/.deb files as Buck subtargets.
    """
    if not names:
        return {}

    outputs = {}
    for name in names:
        outputs[name] = actions.declare_output(
            "packages",
            name + extension,
        )

    actions.dynamic_output_new(
        _download_packages_subtargets(
            baseurl = baseurl,
            download_run_info = download_run_info,
            metadata_run_info = metadata_run_info,
            packages_jsons = packages_jsons,
            packages = {name: out.as_output() for name, out in outputs.items()},
        ),
    )
    return outputs

def _member_nevra(pkg: dict[str, typing.Any]) -> str:
    # Must match Package::nevra in
    # //antlir/antlir2/package_managers/snapshot:snapshot_common, which is
    # what the snapshot binary stores in the `members` attr. Deliberately
    # one format (`{name}_{version}_{arch}`) for yum and deb alike.
    return "{}_{}_{}".format(pkg["package"], pkg["version"], pkg["architecture"])

def _download_members_impl(
    actions: AnalysisActions,
    packages_jsons: dict[str, ArtifactValue],
    baseurl: str,
    members: dict[str, typing.Any],
    metadata_run_info: RunInfo,
    download_run_info: RunInfo,
):
    # Index packages by nevra once: the same nevra may be listed by
    # several indexes (e.g. a deb visible under multiple components);
    # they all point at the same file, so first match wins. Scanning the
    # full list per member is quadratic and dominates dynamic analysis
    # time on large suites.
    by_nevra = {}
    for _key, packages_json in packages_jsons.items():
        for pkg in packages_json.read_json():
            nevra = _member_nevra(pkg)
            if nevra not in by_nevra:
                by_nevra[nevra] = pkg

    for nevra, out in members.items():
        pkg = by_nevra.get(nevra)
        if pkg == None:
            fail("no package found for member '{}'".format(nevra))
        filename = pkg["filename"]
        checksums = pkg["checksums"]

        url = baseurl + filename
        url = resolve_snapshot_url(url)

        # No content-based paths for member artifacts: package checksums
        # are sha256/sha512, and content-based paths need a sha1 we
        # almost never know. `download` keeps sha1/sha256 on
        # `download_file` and only falls back to the TEMPORARY standalone
        # `download` binary when sha512 is the only known checksum
        # (remove that fallback when D136802098 lands). Let `download`
        # declare its own output: an output declared here is an
        # `Artifact`, which `download`'s `out` parameter does not accept.
        fetched = download(
            actions = actions,
            url = url,
            out_name = nevra.replace(":", "_"),
            checksums = checksums,
            size_bytes = _pkg_size_bytes(pkg),
            metadata_run_info = metadata_run_info,
            download_run_info = download_run_info,
        )
        actions.copy_file(out, fetched)
    return []

_download_members = dynamic_actions(
    impl = _download_members_impl,
    attrs = {
        "baseurl": dynattrs.value(str),
        "download_run_info": dynattrs.value(RunInfo),
        "members": dynattrs.dict(str, dynattrs.output()),
        "metadata_run_info": dynattrs.value(RunInfo),
        "packages_jsons": dynattrs.dict(str, dynattrs.artifact_value()),
    },
)

def download_members(
    *,
    actions: AnalysisActions,
    packages_jsons: dict[str, Artifact],
    baseurl: str,
    nevras: list[str],
    metadata_run_info: RunInfo,
    download_run_info: RunInfo,
) -> dict[str, Artifact]:
    """Download every repo member by `{name}_{version}_{arch}`.

    This is the beefed-up version of `download_packages_subtargets`: instead
    of a caller-provided list of package names, `nevras` is the full
    `members` attr (emitted by the snapshot binary) and every entry becomes
    an artifact keyed by that identifier. URLs and checksums come from the
    packages.json files exactly like `download_packages_subtargets`. Always
    uses content based paths.
    """
    if not nevras:
        return {}

    outputs = {}
    for nevra in nevras:
        # Identifiers contain `:` (epoch separator) which is not safe in
        # output paths, so flatten it for the on-disk name. The dict keys
        # (and subtarget names) keep the real identifier.
        outputs[nevra] = actions.declare_output(
            "members",
            nevra.replace(":", "_"),
        )

    actions.dynamic_output_new(
        _download_members(
            baseurl = baseurl,
            download_run_info = download_run_info,
            metadata_run_info = metadata_run_info,
            packages_jsons = packages_jsons,
            members = {nevra: out.as_output() for nevra, out in outputs.items()},
        ),
    )
    return outputs
