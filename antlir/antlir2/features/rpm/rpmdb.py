# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

# The packages in an image, read inside the build appliance so that librpm
# and dnf are the ones this flavor builds with, whatever the image itself
# happens to contain. Planners normally record every transaction, so this
# is only for the cases no planner saw: a prebuilt image has no planner in
# its past, and a chef recipe can shell out to dnf while chef converges.

import argparse
import json
import sys
import tempfile

import rpm

parser = argparse.ArgumentParser()
parser.add_argument("--installroot", required=True)
args = parser.parse_args()


def reasons():
    """Install reasons from dnf's history, which the rpmdb doesn't carry"""
    try:
        import os

        import dnf

        with tempfile.TemporaryDirectory() as cachedir:
            base = dnf.Base()
            base.conf.installroot = args.installroot
            # dnf doesn't move this under the install root on its own, and
            # the history lives in it (the planner's configure_base does the
            # same thing, but that module travels with the driver)
            base.conf.persistdir = os.path.join(
                args.installroot, base.conf.persistdir.lstrip("/")
            )
            base.conf.cachedir = cachedir
            base.conf.reposdir = []
            base.fill_sack(load_system_repo=True, load_available_repos=False)
            return {
                (p.name, p.epoch or 0, p.version, p.release, p.arch): p.reason
                for p in base.sack.query().installed()
            }
    except Exception as e:
        # An image built without dnf, or with a history this dnf can't read,
        # still has packages worth recording
        print(f"no dnf history to read install reasons from: {e}", file=sys.stderr)
        return {}


def info_from_hdr(hdr, reasons):
    source_rpm = hdr[rpm.RPMTAG_SOURCERPM]
    if not source_rpm or source_rpm == "(none)":
        source_rpm = None
    fact = {
        "name": hdr[rpm.RPMTAG_NAME],
        "epoch": hdr[rpm.RPMTAG_EPOCH] or 0,
        "version": hdr[rpm.RPMTAG_VERSION],
        "release": hdr[rpm.RPMTAG_RELEASE],
        "arch": hdr[rpm.RPMTAG_ARCH] or "noarch",
        "changelog": "\n".join(hdr[rpm.RPMTAG_CHANGELOGTEXT])
        if hdr[rpm.RPMTAG_CHANGELOGTEXT]
        else None,
        "size": hdr[rpm.RPMTAG_SIZE],
        "source_rpm": source_rpm,
    }
    key = (
        fact["name"],
        fact["epoch"],
        fact["version"],
        fact["release"],
        fact["arch"],
    )
    if key in reasons:
        fact["reason"] = reasons[key]
    return fact


ts = rpm.TransactionSet(args.installroot)
found = reasons()
json.dump([info_from_hdr(hdr, found) for hdr in ts.dbMatch()], sys.stdout)
