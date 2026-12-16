# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/package_managers/snapshot:download.bzl", "download")

def _download_repodata_impl(
    actions: AnalysisActions,
    architectures: list[str],
    components: list[str],
    repodata_dir,
    packages_jsons: dict[str, typing.Any],
    sonames: dict[str, typing.Any],
    release_json: ArtifactValue,
    suite_baseurl: str,
    metadata_run_info: RunInfo,
    download_run_info: RunInfo,
):
    release = release_json.read_json()

    # Download every published index into one directory artifact,
    # rooted at the `dists/<distribution>/` subtree: files keep the
    # exact hrefs the Release file names (`<component>/binary-<arch>/
    # Packages.xz`, `<component>/Contents-<arch>.gz` or the suite-wide
    # `Contents-<arch>.gz`), exactly as published. No rule outside this
    # dynamic action ever names an individual index file.
    files = {}
    for arch in architectures:
        for component_name in components:
            comp_data = release["components"].get(component_name)
            if comp_data == None:
                fail("component '{}' not found in Release file".format(component_name))
            for kind in ["packages", "contents"]:
                info = comp_data[kind].get(arch)
                if info == None:
                    if kind == "packages":
                        fail("architecture '{}' not found for component '{}'".format(arch, component_name))
                    # Contents is optional in the archive format.
                    # Without it nothing in this component can be
                    # found by soname, but naming packages explicitly
                    # still works, so this is not fatal.
                    continue
                info = struct(**info)
                if info.href in files:
                    # A suite-wide Contents index is folded into
                    # every component by the Release parser; download
                    # its shared href only once.
                    continue
                fetched = download(
                    actions = actions,
                    url = suite_baseurl + info.href,
                    out_name = info.href.replace("/", "_"),
                    checksums = info.checksums,
                    decompress = False,
                    metadata_run_info = metadata_run_info,
                    download_run_info = download_run_info,
                )
                files[info.href] = fetched

    actions.copied_dir(repodata_dir, files)

    # The only Buck-level consumers of individual indexes are the
    # package/soname JSONs used for subtargets and resolution; derive
    # them from the directory (the parsers locate whichever variant
    # was published inside it).
    for arch in architectures:
        for component_name in components:
            key = arch + "/" + component_name
            actions.run(
                cmd_args(
                    metadata_run_info,
                    "parse",
                    "deb",
                    "packages",
                    repodata_dir.as_input(),
                    component_name,
                    arch,
                    packages_jsons[key],
                ),
                category = "parse",
                identifier = key + "/Packages",
            )
            comp_data = release["components"][component_name]
            if comp_data["contents"].get(arch) == None:
                actions.write_json(sonames[key], {})
            else:
                actions.run(
                    cmd_args(
                        metadata_run_info,
                        "parse",
                        "deb",
                        "contents",
                        repodata_dir.as_input(),
                        component_name,
                        arch,
                        sonames[key],
                    ),
                    category = "parse",
                    identifier = key + "/Contents",
                )

    return []

_download_repodata = dynamic_actions(
    impl = _download_repodata_impl,
    attrs = {
        "architectures": dynattrs.value(list),
        "components": dynattrs.value(list),
        "download_run_info": dynattrs.value(RunInfo),
        "metadata_run_info": dynattrs.value(RunInfo),
        "packages_jsons": dynattrs.dict(str, dynattrs.output()),
        "release_json": dynattrs.artifact_value(),
        "repodata_dir": dynattrs.output(),
        "sonames": dynattrs.dict(str, dynattrs.output()),
        "suite_baseurl": dynattrs.value(str),
    },
)

Repodata = record(
    # Directory artifact rooted at `dists/<distribution>/`, holding
    # every published Packages/Contents index at its upstream href.
    dir = Artifact,
    # Parsed package index JSON per `arch/component` key.
    packages_jsons = dict[str, Artifact],
    # Soname -> providing packages JSON per `arch/component` key.
    sonames = dict[str, Artifact],
)

def download_repodata(
    *,
    actions: AnalysisActions,
    architectures: list[str],
    components: list[str],
    suite_baseurl: str,
    release_json: Artifact,
    metadata_run_info: RunInfo,
    download_run_info: RunInfo,
) -> Repodata:
    repodata_dir = actions.declare_output("repodata", dir = True, has_content_based_path = False)
    packages_jsons = {}
    sonames = {}
    for arch in architectures:
        for component in components:
            key = arch + "/" + component
            packages_jsons[key] = actions.declare_output(key, "packages.json", has_content_based_path = False)
            sonames[key] = actions.declare_output(key, "sonames.json", has_content_based_path = False)

    actions.dynamic_output_new(
        _download_repodata(
            architectures = architectures,
            components = components,
            download_run_info = download_run_info,
            metadata_run_info = metadata_run_info,
            packages_jsons = {key: out.as_output() for key, out in packages_jsons.items()},
            release_json = release_json,
            repodata_dir = repodata_dir.as_output(),
            sonames = {key: out.as_output() for key, out in sonames.items()},
            suite_baseurl = suite_baseurl,
        ),
    )
    return Repodata(
        dir = repodata_dir,
        packages_jsons = packages_jsons,
        sonames = sonames,
    )
