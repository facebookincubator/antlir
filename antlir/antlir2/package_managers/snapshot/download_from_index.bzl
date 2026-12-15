# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/package_managers/snapshot:snapshot_urls.bzl", "resolve_snapshot_url")
load(":content_based_path.bzl", "should_use_content_based_path")
load(":download.bzl", "download")

def _download_from_index_impl(
    actions: AnalysisActions,
    index_json: ArtifactValue,
    baseurl: str,
    files: dict[str, typing.Any],
    optional: list[str],
    metadata_run_info: RunInfo,
    download_run_info: RunInfo,
):
    index = index_json.read_json()

    for relpath, out in files.items():
        checksums = index.get(relpath)
        if checksums == None and relpath in optional:
            actions.write(out, "")
            continue
        if checksums == None:
            fail("no checksums for relpath found '{}' in index {}".format(relpath, index_json))

        url = baseurl + relpath
        url = resolve_snapshot_url(url)

        has_content_based_path = should_use_content_based_path(actions, checksums)
        dl = actions.declare_output(
            relpath,
            has_content_based_path = has_content_based_path,
        )
        # `download` keeps sha1/sha256 on `download_file` and only falls
        # back to the TEMPORARY standalone `download` binary when sha512
        # is the only known checksum (remove when D136802098 lands).
        fetched = download(
            actions = actions,
            url = url,
            out = dl.as_output(),
            checksums = checksums,
            metadata_run_info = metadata_run_info,
            download_run_info = download_run_info,
        )
        actions.copy_file(out, fetched)
    return []

_download_from_index = dynamic_actions(
    impl = _download_from_index_impl,
    attrs = {
        "baseurl": dynattrs.value(str),
        "download_run_info": dynattrs.value(RunInfo),
        "files": dynattrs.dict(str, dynattrs.output()),
        "index_json": dynattrs.artifact_value(),
        "metadata_run_info": dynattrs.value(RunInfo),
        "optional": dynattrs.value(list[str]),
    },
)

def download_from_index(
    *,
    actions: AnalysisActions,
    index_json: Artifact,
    baseurl: str,
    relpaths: list[str],
    optional_relpaths: list[str] = [],
    metadata_run_info: RunInfo,
    download_run_info: RunInfo,
) -> dict[str, Artifact]:
    """Download files listed in an index.json that maps relpath → checksums.

    The index JSON is expected to be a dict of relpath → {"sha1":..., "sha256":...}.
    For each relpath in relpaths, this will declare an output and download it
    with checksums from the index: `actions.download_file` when a sha1 or
    sha256 is known, otherwise the TEMPORARY standalone `download` binary
    for sha512-only files (remove when D136802098 lands).

    `optional_relpaths` may be missing from the index, in which case their
    output is an empty file.
    """
    relpaths = relpaths + optional_relpaths
    if not relpaths:
        return {}

    outputs = {}
    for relpath in relpaths:
        outputs[relpath] = actions.declare_output(relpath)

    actions.dynamic_output_new(
        _download_from_index(
            baseurl = baseurl,
            download_run_info = download_run_info,
            index_json = index_json,
            files = {relpath: out.as_output() for relpath, out in outputs.items()},
            metadata_run_info = metadata_run_info,
            optional = optional_relpaths,
        ),
    )
    return outputs
