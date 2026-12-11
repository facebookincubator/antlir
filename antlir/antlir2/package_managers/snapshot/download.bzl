# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/package_managers/snapshot:snapshot_urls.bzl", "resolve_snapshot_url")
load("//antlir/bzl:internal_external.bzl", "internal_external")
load(":content_based_path.bzl", "should_use_content_based_path")

def download(
    *,
    actions: AnalysisActions,
    url: str,
    metadata_run_info: RunInfo | None = None,
    download_run_info: RunInfo | None = None,
    out_name: str | None = None,
    out: OutputArtifact | None = None,
    checksums: dict[str, str] = {},
    size_bytes: int | None = None,
    allow_nondeterministic_downloads: bool = False,
    cache_buster: str = "",
    decompress: bool = True,
) -> Artifact:
    url = resolve_snapshot_url(url)

    if not allow_nondeterministic_downloads and not checksums:
        fail("when allow_nondeterministic_downloads=False, at least one checksum must be provided")

    filetype = url.rsplit(".", 1)[-1]
    if not decompress or filetype not in ("xz", "gz"):
        filetype = None

    has_content_based_path = should_use_content_based_path(actions, checksums) if checksums else allow_nondeterministic_downloads

    if not out:
        out = actions.declare_output(
            out_name,
            has_content_based_path = has_content_based_path,
        )

    if filetype:
        dl_target = actions.declare_output(
            out.short_path + "." + filetype,
            has_content_based_path = has_content_based_path,
        )
    else:
        dl_target = out
    dl_output = dl_target if isinstance(dl_target, OutputArtifact) else dl_target.as_output()

    if checksums:
        if checksums.get("sha256", None) or checksums.get("sha1", None):
            actions.download_file(
                dl_target,
                url,
                sha256 = checksums.get("sha256", None),
                sha1 = checksums.get("sha1", None),
                size_bytes = size_bytes,
            )
        elif "sha512" in checksums:
            # TEMPORARY: Buck2's download_file only supports sha1/sha256,
            # but some repositories (e.g. Ubuntu 26.10+) publish only
            # SHA512 checksums. Download and verify with the standalone
            # `download` binary instead; it fails the action on mismatch,
            # so the declared output is already the verified bytes.
            # Remove this branch when D136802098 lands and call
            # `actions.download_file(..., sha512 = ...)` here instead.
            # Files with a sha1 or sha256 above keep using download_file.
            if not download_run_info:
                fail("download_run_info is required to download files with only sha512 checksums")
            actions.run(
                cmd_args(
                    download_run_info,
                    url,
                    cmd_args(dl_output, format = "--out={}"),
                    cmd_args(checksums["sha512"], format = "--sha512={}"),
                    cmd_args(size_bytes, format = "--size={}") if size_bytes != None else cmd_args(),
                ),
                env = internal_external(
                    fb = {
                        "HTTPS_PROXY": "fwdproxy:8080",
                        # Both spellings: curl reads the lowercase ones,
                        # reqwest prefers the uppercase ones, and an
                        # inherited NO_PROXY must not shadow the bypass
                        # list for internal mirrors.
                        "HTTP_PROXY": "fwdproxy:8080",
                        "NO_PROXY": ".fbcdn.net,.facebook.com,.thefacebook.com,.tfbnw.net,.fb.com,.fburl.com,.facebook.net,.sb.fbsbx.com,.fbinfra.net,localhost,yum",
                        "http_proxy": "fwdproxy:8080",
                        "https_proxy": "fwdproxy:8080",
                        "no_proxy": ".fbcdn.net,.facebook.com,.thefacebook.com,.tfbnw.net,.fb.com,.fburl.com,.facebook.net,.sb.fbsbx.com,.fbinfra.net,localhost,yum",
                    },
                    oss = {},
                ),
                category = "download_sha512",
                identifier = out.short_path,
                # Must be able to hit network
                local_only = True,
            )
        else:
            fail("unsupported checksums (need sha1, sha256 or sha512): {}".format(sorted(checksums.keys())))
    if not checksums and allow_nondeterministic_downloads:
        # It sucks to have any nondeterministic actions, but sometimes we need
        # to get things up and running super quickly and we need a
        # non-deterministic entrypoint (for example if we are downloading
        # upstream artifacts that may change but give us deterministic data
        # after that initial entrypoint)
        #
        # A cache buster (the snapshot run's timestamp, passed by the
        # snapshot binary via buckconfig) is folded into the action
        # identifier so each snapshot run gets a fresh action key and
        # really re-downloads, instead of reusing the first cached
        # copy forever. Checksum-pinned downloads don't need it: their
        # bytes are controlled by the checksum in the action key.
        # TEMPORARY: the standalone `download` binary fetches these too,
        # via `--nondeterministic`; the buster is folded into both the
        # flag value (hence the action key) and the identifier below so
        # each snapshot run really re-downloads. Remove with the rest of
        # the temporary binary when D136802098 lands.
        if not download_run_info:
            fail("download_run_info is required for nondeterministic downloads")
        buster = cache_buster.replace(":", "-").replace("+", "-")
        identifier = out.short_path if not buster else "{}/{}".format(out.short_path, buster)
        actions.run(
            cmd_args(
                download_run_info,
                url,
                cmd_args(dl_output, format = "--out={}"),
                cmd_args(cache_buster, format = "--nondeterministic={}"),
            ),
            env = internal_external(
                fb = {
                    "HTTPS_PROXY": "fwdproxy:8080",
                    # Both spellings, as in the sha512 branch above.
                    "HTTP_PROXY": "fwdproxy:8080",
                    "NO_PROXY": ".fbcdn.net,.facebook.com,.thefacebook.com,.tfbnw.net,.fb.com,.fburl.com,.facebook.net,.sb.fbsbx.com,.fbinfra.net,localhost,yum",
                    "http_proxy": "fwdproxy:8080",
                    "https_proxy": "fwdproxy:8080",
                    "no_proxy": ".fbcdn.net,.facebook.com,.thefacebook.com,.tfbnw.net,.fb.com,.fburl.com,.facebook.net,.sb.fbsbx.com,.fbinfra.net,localhost,yum",
                },
                oss = {},
            ),
            category = "download_nondeterministic",
            identifier = identifier,
            # Must be able to hit network
            local_only = True,
            # Everything after this is hopefully well-behaved and deterministic,
            # but we don't want to cache this nondeterministic artifact
            allow_cache_upload = False,
        )

    if filetype:
        if not metadata_run_info:
            fail("metadata_run_info is required to decompress {} files".format(filetype))
        actions.run(
            cmd_args(
                metadata_run_info,
                "decompress",
                dl_target,
                out if isinstance(out, OutputArtifact) else out.as_output(),
                cmd_args(filetype, format = "--format={}"),
            ),
            category = "decompress",
            identifier = out.short_path,
        )

    if isinstance(out, OutputArtifact):
        return out.as_input()
    return out
