# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

load("//antlir/antlir2/package_managers/snapshot:snapshot_urls.bzl", "resolve_snapshot_url")
load("//antlir/bzl:internal_external.bzl", "internal_external")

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
    published_out: OutputArtifact | None = None,
    filetype: str | None = None,
) -> Artifact:
    # Resolve non-http URLs (e.g. `mf://`) to http(s) here: every fetch
    # below, including the standalone `download` binary, only speaks http.
    url = resolve_snapshot_url(url)

    if not allow_nondeterministic_downloads and not checksums:
        fail("when allow_nondeterministic_downloads=False, at least one checksum must be provided")

    # Compression of the published bytes: the caller's signed-index
    # value when it knows it, else guessed from the URL path (query
    # strings, e.g. Manifold's, must not leak into the extension).
    if filetype == None:
        filetype = url.split("?", 1)[0].rsplit(".", 1)[-1]
    if not decompress or filetype not in ("xz", "gz", "zst"):
        filetype = None

    # Content-based paths need a sha1, which upstream repodata almost
    # never publishes (sha256/sha512 only), so declaring them is wrong.
    # Keep every download on a regular path for now.
    has_content_based_path = False

    if not out:
        out = actions.declare_output(
            out_name,
            has_content_based_path = has_content_based_path,
        )

    # With `published_out`, the caller owns the raw download target (the bytes
    # exactly as published, still compressed) so it can snapshot them
    # without a second declared copy; `out` is then derived from it by
    # the decompress/copy below. Without it the raw file stays an
    # internal intermediate of the decompress.
    if published_out != None:
        dl_target = published_out
    elif filetype:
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
                    cmd_args(str(size_bytes), format = "--size={}") if size_bytes != None else cmd_args(),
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
        # bytes are controlled by the checksum in the action key. The
        # standalone `download` binary is not used here - it exists only
        # for checksums `download_file` cannot verify (sha512 today).
        buster = cache_buster.replace(":", "-").replace("+", "-")
        identifier = out.short_path if not buster else "{}/{}".format(out.short_path, buster)
        actions.run(
            cmd_args(
                "curl",
                "--fail-with-body",
                "-L",
                url,
                "-o",
                dl_output,
            ),
            env = internal_external(
                fb = {
                    "http_proxy": "fwdproxy:8080",
                    "https_proxy": "fwdproxy:8080",
                    "no_proxy": ".fbcdn.net,.facebook.com,.thefacebook.com,.tfbnw.net,.fb.com,.fburl.com,.facebook.net,.sb.fbsbx.com,.fbinfra.net,localhost,yum",
                },
                oss = {},
            ),
            category = "curl_nondeterministic",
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
                dl_target.as_input() if isinstance(dl_target, OutputArtifact) else dl_target,
                out if isinstance(out, OutputArtifact) else out.as_output(),
                cmd_args(filetype, format = "--format={}"),
            ),
            category = "decompress",
            identifier = out.short_path,
        )
    elif published_out != None:
        # Uncompressed download into `published_out`: `out` is the same bytes,
        # materialized as a copy so both artifacts exist independently.
        actions.copy_file(
            out if isinstance(out, OutputArtifact) else out.as_output(),
            dl_target.as_input() if isinstance(dl_target, OutputArtifact) else dl_target,
        )

    if isinstance(out, OutputArtifact):
        return out.as_input()
    return out
