#!/usr/bin/env python3
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

"""
Resolve apt transactions using python-apt against a local snapshot archive.

This script is invoked by the plan binary. It reads a JSON spec from stdin
and outputs the resolved transaction as line-delimited JSON events to stdout.

Must be run inside a Debian chroot that has python3-apt installed.
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile

import apt_pkg


def _is_essential(pkg) -> bool:
    candidate = pkg.candidate
    if candidate is None or candidate.record is None:
        return False
    return str(candidate.record.get("Essential", "")).lower() == "yes"


def _is_required(pkg) -> bool:
    candidate = pkg.candidate
    if candidate is None or candidate.record is None:
        return False
    return str(candidate.record.get("Priority", "")).lower() == "required"


def _installed_package(pkg) -> dict | None:
    """The version of `pkg` the parent has, if it has one"""
    installed = pkg.installed
    if installed is None:
        return None
    arch = getattr(installed, "architecture", "") or ""
    if not arch:
        try:
            arch = pkg.architecture
            # In some versions, architecture is a method
            if callable(arch):
                arch = arch()
        except Exception:
            arch = ""
    return {"name": pkg.name, "version": installed.version, "arch": str(arch)}


def _deb_fact(pkg, candidate) -> dict:
    """The facts database's record of one package this transaction installs"""
    record = candidate.record
    installed_size = record.get("Installed-Size") if record else None
    return {
        "name": pkg.name,
        "version": candidate.version,
        "arch": candidate.architecture,
        "source": (record.get("Source") or None) if record else None,
        "installed_size": int(installed_size)
        if installed_size and str(installed_size).isdigit()
        else None,
    }


def _essential_dependencies(changes) -> set[str]:
    """
    Packages in the transaction that satisfy an Essential package's
    (Pre-)Depends, such as the awk base-files needs when it is not mawk.
    """
    marked = {p.name for p in changes if p.marked_install or p.marked_upgrade}
    return {
        version.package.name
        for pkg in changes
        if _is_essential(pkg) and pkg.candidate is not None
        for dep in pkg.candidate.get_dependencies("PreDepends", "Depends")
        for alternative in dep.or_dependencies
        for version in alternative.target_versions
        if version.package.name in marked
    }


def _distribution(candidate, distributions: list[str]) -> str | None:
    """
    The archive distribution (dists/<distribution>) a candidate comes from,
    matched against its Release's Suite (e.g. noble-updates), then Codename
    (Debian's Suite is "stable" for trixie).
    """
    for origin in candidate.origins:
        if origin.archive in distributions:
            return origin.archive
    for origin in candidate.origins:
        if origin.codename in distributions:
            return origin.codename
    return None


def apt_order(install: list[dict]) -> tuple[list[str], list[str]]:
    """
    The order apt has dpkg unpack the packages to install in, and the ones
    it has dpkg configure as it goes (that later ones pre-depend on), from
    the transaction apt-get simulates with the configuration apt_pkg runs
    with here, and APT::Immediate-Configure off as debootstrap and mkosi
    install
    """
    with tempfile.NamedTemporaryFile("w", suffix=".conf") as conf:
        conf.write(apt_pkg.config.dump())
        conf.flush()
        out = subprocess.run(
            ["apt-get", "--simulate", "--quiet"]
            + ["-o", "APT::Immediate-Configure=false", "install"]
            + [f"{i['package']['name']}={i['package']['version']}" for i in install],
            check=True,
            env={**os.environ, "APT_CONFIG": conf.name},
            stdout=subprocess.PIPE,
            text=True,
        ).stdout
    lines = [line.split() for line in out.splitlines()]
    unpacks = [i for i, words in enumerate(lines) if words[:1] == ["Inst"]]
    # Conf lines after the last unpack are what apt leaves to `dpkg
    # --configure --pending`
    return (
        [lines[i][1] for i in unpacks],
        [
            words[1]
            for words in lines[: unpacks[-1] if unpacks else 0]
            if words[:1] == ["Conf"]
        ],
    )


def load_soname_index(dist_path: str, arch: str) -> dict[str, list[str]]:
    """
    soname -> packages that install it, inverted from each component's Contents
    index when the archive was snapshotted. This is what debian has in place of
    the soname `Provides` an rpm declares.
    """
    index = {}
    for component in sorted(os.listdir(dist_path)):
        path = os.path.join(dist_path, component, f"sonames-{arch}.json")
        if not os.path.exists(path):
            continue
        with open(path) as f:
            for soname, packages in json.load(f).items():
                index.setdefault(soname, []).extend(packages)
    return index


def resolve_soname(
    soname: str, index: dict[str, list[str]], cache, requested: set[str]
) -> tuple[str | None, str | None]:
    """(package providing `soname`, error)"""
    providers = sorted(
        {package for package in index.get(soname, []) if package in cache}
    )
    if not index:
        return None, (
            f"cannot look up {soname!r}: this archive has no Contents index "
            "(snapshots taken before Contents was collected lack one; "
            "re-snapshot the suite)"
        )
    if not providers:
        return None, f"no package in this archive provides {soname!r}"
    if len(providers) == 1:
        return providers[0], None

    # Several packages ship the same soname because they are interchangeable
    # builds of it (the desktop and gles flavors of Qt, two boost releases,
    # ...). Nothing in the archive says which one is meant, so only an explicit
    # request or the parent layer can break the tie.
    chosen = [
        package
        for package in providers
        if package in requested or cache[package].is_installed
    ]
    if len(chosen) == 1:
        return chosen[0], None
    return None, (
        f"{soname!r} is provided by more than one package ({', '.join(providers)}); "
        f"install the one you want by name"
    )


def main() -> int:
    spec = json.load(sys.stdin)

    archive_dir = spec["archive_dir"]
    install_root = spec["install_root"]
    items = spec["items"]
    arch = spec.get("arch")
    mode = spec["mode"]
    dpkg_status_content = spec.get("dpkg_status")
    base_variant = spec.get("base_variant", "none")

    assert mode == "resolve", f"resolve.py only supports mode=resolve, got {mode}"
    if base_variant not in ("none", "essential", "minbase", "standard"):
        print(f"Error: unknown base_variant {base_variant!r}", file=sys.stderr)
        return 1
    assert arch, "arch is required to pick the right per-arch indexes"

    if not os.path.isdir(archive_dir):
        print(f"Error: archive dir {archive_dir} does not exist", file=sys.stderr)
        return 1

    # Discover the distributions from the archive layout (more than one when
    # the suite is a `suite_set`)
    dists_dir = os.path.join(archive_dir, "dists")
    if not os.path.isdir(dists_dir):
        print(f"Error: {dists_dir} does not exist", file=sys.stderr)
        return 1
    distributions = sorted(os.listdir(dists_dir))
    if not distributions:
        print(f"Error: no distributions in {dists_dir}", file=sys.stderr)
        return 1

    with tempfile.TemporaryDirectory() as apt_root:
        # Set up the directory structure apt expects
        apt_conf_dir = os.path.join(apt_root, "etc", "apt")
        apt_state_dir = os.path.join(apt_root, "var", "lib", "apt")
        apt_cache_dir = os.path.join(apt_root, "var", "cache", "apt")
        apt_log_dir = os.path.join(apt_root, "var", "log", "apt")
        dpkg_dir = os.path.join(apt_root, "var", "lib", "dpkg")
        trusted_gpg_dir = os.path.join(apt_conf_dir, "trusted.gpg.d")

        for d in [
            apt_conf_dir,
            os.path.join(apt_state_dir, "lists", "partial"),
            os.path.join(apt_cache_dir, "archives", "partial"),
            apt_log_dir,
            dpkg_dir,
            trusted_gpg_dir,
        ]:
            os.makedirs(d, exist_ok=True)

        # Use the parent layer's dpkg status if available, otherwise start empty
        status_path = os.path.join(dpkg_dir, "status")
        if dpkg_status_content is not None:
            with open(status_path, "w") as f:
                f.write(dpkg_status_content)
        else:
            parent_status = os.path.join(install_root, "var", "lib", "dpkg", "status")
            if os.path.exists(parent_status):
                shutil.copy2(parent_status, status_path)
            else:
                with open(status_path, "w") as f:
                    pass

        # Write sources.list pointing at the local archive, one entry per
        # distribution with the components in its dists/<distribution>/
        sources_list = os.path.join(apt_conf_dir, "sources.list")
        with open(sources_list, "w") as f:
            for distribution in distributions:
                dist_path = os.path.join(dists_dir, distribution)
                components = [
                    d
                    for d in os.listdir(dist_path)
                    if os.path.isdir(os.path.join(dist_path, d)) and d != "InRelease"
                ]
                components_str = " ".join(sorted(components))
                f.write(
                    f"deb [trusted=yes] file://{archive_dir} {distribution} {components_str}\n"
                )

        # Initialize apt_pkg with our custom root
        apt_pkg.init()
        apt_pkg.config.set("Dir", apt_root)
        apt_pkg.config.set("Dir::Etc", apt_conf_dir)
        apt_pkg.config.set("Dir::Etc::sourcelist", sources_list)
        apt_pkg.config.set("Dir::Etc::sourceparts", "/dev/null")
        apt_pkg.config.set("Dir::State", apt_state_dir)
        apt_pkg.config.set("Dir::Cache", apt_cache_dir)
        apt_pkg.config.set("Dir::Log", apt_log_dir)
        apt_pkg.config.set("Dir::State::status", status_path)
        apt_pkg.config.set("Acquire::AllowInsecurearchivesitories", "true")

        if arch:
            apt_pkg.config.set("APT::Architecture", arch)
            apt_pkg.config.set("APT::Architectures", arch)

        # Suggests are advisory only and never installed. Recommends are
        # left at apt's default (installed) unless a feature opts out:
        # images rely on them for parts of the intended system (e.g. dbus
        # and systemd-resolved/sysv via systemd on ubuntu).
        apt_pkg.config.set("APT::Install-Suggests", "false")
        # Only features naming packages count: the deps of a binary installed
        # with transition_to_distro_platform (sonames) take whatever the
        # layer's apt features chose
        install_recommends = {
            item["install_recommends"]
            for item in items
            if item["action"] == "install" and item["apt"].get("subject")
        }
        if len(install_recommends) > 1:
            print(
                "Error: apt features in one layer disagree on install_recommends",
                file=sys.stderr,
            )
            return 1
        if install_recommends == {False}:
            apt_pkg.config.set("APT::Install-Recommends", "false")

        # Update the package lists
        import apt

        cache = apt.Cache(rootdir=apt_root)
        try:
            cache.update()
        except apt.cache.FetchFailedException as e:
            print(f"Warning: apt update had issues: {e}", file=sys.stderr)
        cache.open()

        # `name=version` installs pin that version as the candidate before
        # anything is marked, so a package pulled in as a dependency of an
        # earlier item cannot resolve to a newer version first.
        for item in items:
            subject = item["apt"].get("subject") or ""
            name, _, version = subject.partition("=")
            if item["action"] != "install" or not version or name not in cache:
                continue
            pinned = cache[name].versions.get(version)
            if pinned is None:
                available = ", ".join(v.version for v in cache[name].versions)
                json.dump(
                    {
                        "tx_error": f"{name} has no version {version} (available: {available})"
                    },
                    sys.stdout,
                )
                sys.stdout.write("\n")
                continue
            cache[name].candidate = pinned

        # Seed the debootstrap base set (Essential + Required for "minbase",
        # plus Important for "standard"), so layers get a complete minimal
        # system instead of only the requested closure, before any item, so
        # explicit removals still win. "essential" seeds only the Essential
        # packages, after the requested installs (as a single apt install of
        # everything would), so a requested package providing a virtual one
        # of them needs (an awk) is the one that satisfies it. Skipped for
        # remove-only transactions.
        def seed_base() -> bool:
            for pkg in cache:
                candidate = pkg.candidate
                if candidate is None or candidate.record is None:
                    continue
                wanted = (
                    _is_essential(pkg)
                    or (base_variant != "essential" and _is_required(pkg))
                    or (
                        base_variant == "standard"
                        and str(candidate.record.get("Priority", "")).lower()
                        == "important"
                    )
                )
                if not wanted:
                    continue
                try:
                    pkg.mark_install()
                except Exception as e:
                    print(
                        f"Error: failed to mark base package {pkg.name}: {e}",
                        file=sys.stderr,
                    )
                    return False
            return True

        # Process items
        install_packages = []
        remove_packages = []

        requested = {
            item["apt"]["subject"].partition("=")[0]
            for item in items
            if item["action"] == "install" and item["apt"].get("subject")
        }
        soname_index = None

        seeding = base_variant != "none" and any(
            item["action"] == "install" for item in items
        )
        if base_variant == "essential":
            # after the last install, keeping the items in order
            last_install = max(
                (i for i, item in enumerate(items) if item["action"] == "install"),
                default=-1,
            )
            ordered = items[: last_install + 1] + [None] + items[last_install + 1 :]
        else:
            ordered = [None] + items
        for item in ordered:
            if item is None:
                if seeding and not seed_base():
                    return 1
                continue
            action = item["action"]
            source = item["apt"]
            if "soname" in source:
                if soname_index is None:
                    soname_index = {}
                    for distribution in distributions:
                        dist_index = load_soname_index(
                            os.path.join(dists_dir, distribution), arch
                        )
                        for soname, pkgs in dist_index.items():
                            soname_index.setdefault(soname, []).extend(pkgs)
                subject, error = resolve_soname(
                    source["soname"], soname_index, cache, requested
                )
                if subject is None:
                    json.dump({"tx_error": error}, sys.stdout)
                    sys.stdout.write("\n")
                    continue
            else:
                subject, _, version = source["subject"].partition("=")
                if version and action != "install":
                    json.dump(
                        {
                            "tx_error": f"only installs take a version: {source['subject']}"
                        },
                        sys.stdout,
                    )
                    sys.stdout.write("\n")
                    continue

            if action == "install":
                if subject not in cache:
                    json.dump({"package_not_found": subject}, sys.stdout)
                    sys.stdout.write("\n")
                    continue
                cache[subject].mark_install()
                install_packages.append(subject)
            elif action == "remove":
                if subject not in cache or not cache[subject].is_installed:
                    json.dump({"package_not_installed": subject}, sys.stdout)
                    sys.stdout.write("\n")
                    continue
                cache[subject].mark_delete()
                remove_packages.append(subject)
            elif action == "remove_if_exists":
                if subject in cache and cache[subject].is_installed:
                    cache[subject].mark_delete()
                    remove_packages.append(subject)

        # Get the list of changes
        changes = cache.get_changes()

        install_list = []
        remove_list = []
        facts_add = []
        facts_remove = []

        # Unpack Essential packages first, mirroring dpkg: base-files (and
        # other essentials) own paths like the merged-/usr alias symlinks
        # that later packages populate, so extracting them out of order
        # fails (creating a symlink over an already-created directory).
        # Required packages come next, the way debootstrap installs them in
        # an earlier stage than everything else: maintainer scripts assume
        # them without declaring a dependency (e.g. ucf runs awk, whose
        # /usr/bin/awk alternative only exists once mawk is configured), and
        # packages unrelated by Depends are configured in this order. What
        # the Essential packages depend on goes with them (an awk other than
        # mawk, which is Priority: optional).
        early = _essential_dependencies(changes)
        for pkg in sorted(
            changes,
            key=lambda p: (
                not _is_essential(p),
                not (_is_required(p) or p.name in early),
                p.name,
            ),
        ):
            if pkg.marked_install or pkg.marked_upgrade:
                candidate = pkg.candidate
                if candidate is None:
                    continue
                distribution = _distribution(candidate, distributions)
                if distribution is None and len(distributions) > 1:
                    origins = [(o.archive, o.codename) for o in candidate.origins]
                    json.dump(
                        {
                            "tx_error": f"{pkg.name} {candidate.version} comes from none of {distributions} (origins: {origins})"
                        },
                        sys.stdout,
                    )
                    sys.stdout.write("\n")
                    continue
                record = candidate.record
                filename = record.get("Filename", "") if record else ""
                sha256 = record.get("SHA256", "") if record else ""
                sha512 = record.get("SHA512", "") if record else ""
                install_list.append(
                    {
                        "package": {
                            "name": pkg.name,
                            "version": candidate.version,
                            "arch": candidate.architecture,
                            "filename": filename,
                            "sha256": sha256,
                            "sha512": sha512,
                        },
                        "archive": distribution,
                    }
                )
                facts_add.append(_deb_fact(pkg, candidate))
                # apt reports an upgrade as one package rather than a removal
                # and an install, but the old version's fact still has to go
                previous = _installed_package(pkg)
                if previous is not None:
                    facts_remove.append(previous)
            elif pkg.marked_delete:
                installed = _installed_package(pkg) or {
                    "name": pkg.name,
                    "version": "",
                    "arch": "",
                }
                remove_list.append(installed)
                facts_remove.append(installed)

        # Compute the resulting dpkg status after the transaction.
        # This is used by child layers via supplements so they don't need
        # the full parent layer subvolume to plan their own apt transactions.
        # Each entry is the package's whole record: apt takes an installed
        # version whose relations differ from the archive's (as they would
        # with them left out) for another version, and reinstalls it.
        status_entries = []
        for pkg in sorted(cache, key=lambda p: p.name):
            if pkg.marked_delete:
                continue
            if pkg.marked_install or pkg.marked_upgrade:
                version = pkg.candidate
            elif pkg.is_installed:
                version = pkg.installed
            else:
                continue
            if version is None:
                continue
            fields = [
                line
                for line in version._records.record.rstrip("\n").split("\n")
                if not line.startswith("Status:")
            ]
            status_entries.append(
                "\n".join(fields[:1] + ["Status: install ok installed"] + fields[1:])
                + "\n"
            )
        dpkg_status_out = "\n".join(status_entries)
        unpack_order, configure_order = (
            apt_order(install_list) if install_list else ([], [])
        )

        # Output the resolved transaction as a single JSON event
        json.dump(
            {
                "transaction_resolved": {
                    "install": install_list,
                    "remove": remove_list,
                    "dpkg_status": dpkg_status_out,
                    "unpack": unpack_order,
                    "configure": configure_order,
                    "facts_add": facts_add,
                    "facts_remove": facts_remove,
                }
            },
            sys.stdout,
        )
        sys.stdout.write("\n")
        sys.stdout.flush()

    return 0


if __name__ == "__main__":
    sys.exit(main())
