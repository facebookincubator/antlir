# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/package_managers/snapshot:download.bzl", "download")

def _download_repodata_impl(
    actions: AnalysisActions,
    repodata_dir,
    packages_json,
    repomd_json: ArtifactValue,
    repomd_xml: typing.Any,
    baseurl: str,
    metadata_run_info: RunInfo,
    download_run_info: RunInfo,
):
    repomd = repomd_json.read_json()

    # Download every repodata blob into one directory artifact rooted
    # at the repo's `repodata/` subtree, exactly as published (still
    # compressed, at the basenames the repomd hrefs name). No rule
    # outside this dynamic action ever names an individual blob.
    files = {"repomd.xml": repomd_xml}
    blobs = [repomd[name] for name in ["primary", "filelists", "other"]] + repomd.get("extra", [])
    for blob in blobs:
        href = blob["href"]
        basename = href.rsplit("/", 1)[-1]
        if basename in files:
            continue
        files[basename] = download(
            actions = actions,
            url = baseurl + href,
            out_name = basename,
            checksums = blob["checksums"],
            decompress = False,
            metadata_run_info = metadata_run_info,
            download_run_info = download_run_info,
        )

    actions.copied_dir(repodata_dir, files)

    # The only Buck-level consumer of an individual blob is the
    # package index JSON used for subtargets and resolution; derive
    # it from the directory (the parser locates the primary blob
    # through the directory's own repomd.xml).
    actions.run(
        cmd_args(
            metadata_run_info,
            "parse",
            "yum",
            "primary",
            repodata_dir.as_input(),
            cmd_args(packages_json, format = "--basic-out={}"),
        ),
        category = "parse",
        identifier = "primary.xml",
    )

    return []

_download_repodata = dynamic_actions(
    impl = _download_repodata_impl,
    attrs = {
        "baseurl": dynattrs.value(str),
        "download_run_info": dynattrs.value(RunInfo),
        "metadata_run_info": dynattrs.value(RunInfo),
        "packages_json": dynattrs.output(),
        "repodata_dir": dynattrs.output(),
        "repomd_json": dynattrs.artifact_value(),
        "repomd_xml": dynattrs.value(Artifact),
    },
)

Repodata = record(
    # Directory artifact rooted at the repo's `repodata/` subtree,
    # holding `repomd.xml` and every blob it names, as published.
    dir = Artifact,
    # Parsed package index JSON derived from the primary blob.
    packages_json = Artifact,
)

def download_repodata(
    *,
    actions: AnalysisActions,
    repomd_json: Artifact,
    repomd_xml: Artifact,
    baseurl: str,
    metadata_run_info: RunInfo,
    download_run_info: RunInfo,
) -> Repodata:
    repodata_dir = actions.declare_output("repodata", dir = True, has_content_based_path = False)
    packages_json = actions.declare_output("packages.json", has_content_based_path = False)

    actions.dynamic_output_new(
        _download_repodata(
            baseurl = baseurl,
            download_run_info = download_run_info,
            metadata_run_info = metadata_run_info,
            packages_json = packages_json.as_output(),
            repodata_dir = repodata_dir.as_output(),
            repomd_json = repomd_json,
            repomd_xml = repomd_xml,
        ),
    )
    return Repodata(
        dir = repodata_dir,
        packages_json = packages_json,
    )
