#!/usr/libexec/platform-python
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

# The dnf shell interface kind of sucks for how we really want to drive it as
# part of an image build tool.
# By using the api directly, we can handle errors much more reasonably (instead
# of, to name a totally reasonable operation of dnf, silently ignoring packages
# that don't exist)

# NOTE: this must be run with system python, so cannot be a PAR file
# /usr/bin/dnf itself uses /usr/libexec/platform-python, so by using that we can
# ensure that we're using the same python that dnf itself is using

import json
import os
import sys

import antlir2_dnf_base
import dnf
import hawkey
import libdnf
import rpm as librpm
from antlir2_features_rpm_common import (
    AntlirError,
    compute_explicitly_installed_package_names,
    download_info,
    drop_stale_bdb_regions,
    enable_modules,
    LockedOutput,
    package_struct,
)


def dnf_base(spec) -> dnf.Base:
    base = dnf.Base()
    antlir2_dnf_base.configure_base(
        base=base, install_root=spec["install_root"], arch=spec["arch"]
    )
    return base


REASON_TO_STRING = {
    getattr(libdnf.transaction, r): libdnf.transaction.TransactionItemReasonToString(
        getattr(libdnf.transaction, r)
    )
    for r in dir(libdnf.transaction)
    if r.startswith("TransactionItemReason_")
}
REASON_FROM_STRING = {s: r for r, s in REASON_TO_STRING.items()}


def _rpm_fact(pkg, reason):
    """
    The facts database's record of one package this transaction installs.

    Repository packages take everything from the repodata dnf resolved
    against, which is why the resolver loads other.xml: it's the only place
    a changelog lives outside the .rpm itself, and the planner runs before
    buck2 has downloaded any of them. A local file's header is right there,
    so it doesn't need repodata for anything.
    """
    # libsolv hands changelogs back oldest first, the reverse of the order
    # the package's own header and other.xml list them in
    changelog = "\n".join(entry["text"] for entry in reversed(pkg.changelogs)) or None
    if pkg.reponame == hawkey.CMDLINE_REPO_NAME:
        ts = librpm.TransactionSet()
        ts.setVSFlags(librpm._RPMVSF_NOSIGNATURES | librpm._RPMVSF_NODIGESTS)
        with open(pkg.localPkg(), "rb") as f:
            hdr = ts.hdrFromFdno(f.fileno())
        changelog = "\n".join(hdr[librpm.RPMTAG_CHANGELOGTEXT] or []) or None
    source_rpm = pkg.sourcerpm
    if not source_rpm or source_rpm == "(none)":
        source_rpm = None
    return {
        **package_struct(pkg),
        "changelog": changelog,
        "size": pkg.installsize,
        "source_rpm": source_rpm,
        "reason": REASON_TO_STRING[reason],
    }


def resolve(out, spec, base, local_rpms, explicitly_installed_package_names):
    explicitly_removed_package_names = set()

    versionlock = spec["versionlock"] or {}
    locked_packages = antlir2_dnf_base.locked_packages(
        sack=base.sack,
        versionlock=versionlock,
        hard_enforce=spec["versionlock_hard_enforce"],
    )

    module_enable = enable_modules(spec["items"], base)

    for item in spec["items"]:
        action = item["action"]
        rpm = item["rpm"]
        if "subject" in rpm:
            source = rpm["subject"]
            # If the versionlock contains a match for this name, install that
            # package.  If an image author specifies an exact NEVRA, this
            # condition will be false, which is our versionlock opt-out
            # mechanism.
            if source in locked_packages:
                source = locked_packages[source]
                if (
                    not source
                    and spec["versionlock_hard_enforce"]
                    and action in {"install", "upgrade"}
                ):
                    raise AntlirError(
                        f"{rpm['subject']} is locked to version {versionlock[rpm['subject']]}, but that version was not found in any available repository"
                    )
        else:
            source = local_rpms[rpm["src"]]

        if action == "install":
            if isinstance(source, dnf.package.Package):
                base.package_install(source, strict=True)
            else:
                try:
                    base.install(source, strict=True)
                except dnf.exceptions.PackageNotFoundError as e:
                    with out as o:
                        json.dump({"package_not_found": e.pkg_spec}, o)
        elif action == "upgrade":
            if isinstance(source, dnf.package.Package):
                try:
                    base.package_upgrade(source)
                except dnf.exceptions.MarkingError:
                    # If it's not installed, upgrade should behave the same as install
                    base.package_install(source, strict=True)
            else:
                try:
                    base.upgrade(source)
                except dnf.exceptions.PackageNotFoundError as e:
                    with out as o:
                        json.dump({"package_not_found": e.pkg_spec}, o)
                except dnf.exceptions.PackagesNotInstalledError:
                    # If it's not installed, upgrade should behave the same as install
                    base.install(source, strict=True)
        elif action == "remove":
            # cannot remove by file path, so let's do this to be extra safe
            try:
                base.remove(rpm["subject"])
            except dnf.exceptions.PackagesNotInstalledError:
                with out as o:
                    json.dump({"package_not_installed": rpm["subject"]}, o)
            explicitly_removed_package_names.add(rpm["subject"])
        elif action == "remove_if_exists":
            # cannot remove by file path, so let's do this to be extra safe
            try:
                base.remove(rpm["subject"])
            except dnf.exceptions.PackagesNotInstalledError:
                # The action is 'remove_if_exists'...
                # We should probably have a 'remove' version as well to
                # force users to clean up features that are no longer doing
                # anything
                pass
            explicitly_removed_package_names.add(rpm["subject"])
        elif action == "module_enable":
            # The modules have already been enabled at this point
            pass
        else:
            raise RuntimeError(f"unknown action '{action}'")

    excluded_rpms = set(spec.get("excluded_rpms", []))
    # A user explicitly installing an rpm overrides the exclusion policy.
    # In other words, excluded_rpms only applies to RPMs installed as
    # dependencies, where it's not obvious that they were intended.
    excluded_rpms = excluded_rpms - explicitly_installed_package_names

    antlir2_dnf_base.versionlock_sack(
        sack=base.sack,
        versionlock=versionlock,
        explicitly_installed_package_names=explicitly_installed_package_names,
        excluded_rpms=excluded_rpms,
        hard_enforce=spec["versionlock_hard_enforce"],
    )

    base.resolve(allow_erasing=True)

    def _try_get_repoid(p):
        try:
            return p.pkg.repo.id
        except KeyError:
            return None

    # Each entry carries the package's download info (href + checksums)
    # from the dnf package object itself, so the buck2 side can download
    # the blobs without re-looking anything up in a snapshot index.json
    # (which live or externally snapshotted repos do not have at all).
    # See some documentation of the different actions here
    # https://github.com/rpm-software-management/libdnf/blob/3fca06e8b1037f117ba57b5e824ea59a343b44ed/libdnf/transaction/Types.hpp#L60
    installing = {
        libdnf.transaction.TransactionItemAction_INSTALL,
        libdnf.transaction.TransactionItemAction_REINSTALL,
        libdnf.transaction.TransactionItemAction_DOWNGRADE,
        libdnf.transaction.TransactionItemAction_OBSOLETE,
        libdnf.transaction.TransactionItemAction_UPGRADE,
    }
    reason_change = libdnf.transaction.TransactionItemAction_REASON_CHANGE
    install = [
        {
            "package": package_struct(p.pkg),
            "repo": _try_get_repoid(p),
            "reason": REASON_TO_STRING[p.reason],
            **download_info(p.pkg),
        }
        for p in base.transaction
        if p.action in installing | {reason_change}
    ]
    # What this transaction does to the facts database, beyond the removals
    # below (dnf's remove set already holds the upgraded, obsoleted and
    # reinstalled packages, not just the erased ones). A reason change
    # reinstalls nothing and dnf only has the installed package for it, with
    # no changelog to be had, so it updates the fact the parent recorded
    # rather than replacing it.
    facts_add = [
        _rpm_fact(p.pkg, p.reason) for p in base.transaction if p.action in installing
    ]
    reason_changes = {
        tuple(package_struct(p.pkg).values()): {
            "package": package_struct(p.pkg),
            "reason": REASON_TO_STRING[p.reason],
        }
        for p in base.transaction
        if p.action == reason_change
    }
    # Asking for a package the parent already has is a no-op to dnf, so it
    # doesn't appear in the transaction at all. The driver still marks it
    # user-installed in the history database (otherwise a later removal
    # would take it out as an unwanted dependency), and the facts have to
    # say the same thing.
    settled = {
        tuple(package_struct(p.pkg).values())
        for p in base.transaction
        if p.action in installing
    } | {tuple(package_struct(p).values()) for p in base.transaction.remove_set}
    for name in explicitly_installed_package_names:
        for pkg in (
            dnf.subject.Subject(name)
            .get_best_query(base.sack, forms=[hawkey.FORM_NAME])
            .installed()
        ):
            package = package_struct(pkg)
            if tuple(package.values()) not in settled:
                reason_changes[tuple(package.values())] = {
                    "package": package,
                    "reason": REASON_TO_STRING[
                        libdnf.transaction.TransactionItemReason_USER
                    ],
                }
    reason_changes = list(reason_changes.values())

    with out as o:
        json.dump(
            {
                "transaction_resolved": {
                    "install": install,
                    "remove": [package_struct(p) for p in base.transaction.remove_set],
                    "module_enable": module_enable,
                    "facts_add": facts_add,
                    "reason_changes": reason_changes,
                }
            },
            o,
        )
        o.write("\n")

    try:
        antlir2_dnf_base.ensure_no_implicit_removes(
            base=base,
            explicitly_removed_package_names=explicitly_removed_package_names,
        )
    except Exception as e:
        with out as o:
            json.dump({"tx_error": str(e)}, o)


def base_init(spec):
    base = dnf_base(spec)
    antlir2_dnf_base.add_repos(base=base, repos_dir=spec["repos"])
    # Changelogs for the facts database live in other.xml, which dnf skips
    # unless it's asked for it. Only the resolver needs them, so the driver
    # doesn't pay to parse it again when it installs.
    for repo in base.repos.iter_enabled():
        repo.load_metadata_other = True

    # Load .solv files to determine available repos and rpms. This will re-parse
    # repomd.xml, but does not require re-loading all the other large xml blobs,
    # since the .solv{x} files are copied into the cache dir immediately before
    # this. `fill_sack_from_repos_in_cache` will force dnf to use the cached
    # solv files.
    # @oss-disable[end= ]: base.fill_sack_from_repos_in_cache()
    base.fill_sack() # @oss-enable

    # Local rpm files must be added before anything is added to the transaction goal
    # They also don't appear in the recorded transaction resolution, so are
    # common to mode=resolve and mode=run
    local_rpms = {}
    for item in spec["items"]:
        rpm = item["rpm"]
        if "src" in rpm:
            packages = base.add_remote_rpms([os.path.realpath(rpm["src"])])
            local_rpms[rpm["src"]] = packages[0]

    return (base, local_rpms)


def driver(spec) -> None:
    assert spec["mode"] == "resolve"
    # The parent layer was built by processes that have since exited; anything
    # they left behind in the rpmdb stops us from opening it.
    drop_stale_bdb_regions(spec["install_root"])
    out = LockedOutput(sys.stdout)
    base, local_rpms = base_init(spec)
    explicitly_installed_package_names = compute_explicitly_installed_package_names(
        spec, local_rpms
    )

    return resolve(out, spec, base, local_rpms, explicitly_installed_package_names)


def main():
    spec = json.load(sys.stdin)
    driver(spec)


if __name__ == "__main__":
    main()
