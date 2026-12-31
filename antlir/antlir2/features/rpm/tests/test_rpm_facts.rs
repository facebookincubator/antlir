/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::HashMap;

use antlir2_facts::RoDatabase;
use antlir2_facts::fact::rpm::InstallReason;
use antlir2_facts::fact::rpm::Rpm;
use tracing_test::traced_test;

fn all_rpms(resource: &str) -> Vec<Rpm> {
    let db = RoDatabase::open(
        buck_resources::get(resource).unwrap_or_else(|_| panic!("{resource} resource not set")),
    )
    .expect("failed to open db");
    db.iter::<Rpm>()
        .expect("failed to iterate over rpms")
        .collect()
}

fn rpms_in(resource: &str) -> HashMap<String, Rpm> {
    all_rpms(resource)
        .into_iter()
        .map(|rpm| (rpm.name().to_owned(), rpm))
        .collect()
}

#[test]
#[traced_test]
fn rpms() {
    let rpms = rpms_in("antlir/antlir2/features/rpm/tests/test_db");

    assert!(rpms.len() > 1, "multiple rpm facts should be found");
    assert!(
        rpms.contains_key("foobar"),
        "explicitly installed rpm should be recorded"
    );
    assert!(
        rpms.contains_key("foo"),
        "rpm installed as a dep should be recorded"
    );
    assert_eq!(rpms.get("foo").map(Rpm::epoch), Some(0), "foo has no epoch");
    assert_eq!(
        rpms.get("foo-epoch").map(Rpm::epoch),
        Some(3),
        "epoch should be recorded"
    );
    assert_eq!(
        rpms.get("antlir2-changelog")
            .expect("antlir2-changelog rpm missing")
            .changelog(),
        Some("- Example changelog\n- CVE-2024-0101"),
    );
    assert_eq!(
        rpms.get("foobar").and_then(Rpm::reason),
        Some(InstallReason::User),
        "an explicitly installed rpm should record why it's there"
    );
    assert_eq!(
        rpms.get("foo").and_then(Rpm::reason),
        Some(InstallReason::Dependency),
        "a dependency should say so"
    );
}

#[test]
#[traced_test]
fn child_removes_things() {
    let parent = rpms_in("antlir/antlir2/features/rpm/tests/test_db");
    let rpms = rpms_in("antlir/antlir2/features/rpm/tests/child_db");

    assert!(
        !rpms.contains_key("foobar"),
        "'foobar' should have been removed"
    );
    for name in ["foo-epoch", "antlir2-changelog"] {
        assert_eq!(
            rpms.get(name),
            parent.get(name),
            "{name} should be inherited exactly as the parent recorded it"
        );
    }
    // The child asked for foo explicitly, which changes its reason and
    // nothing else: the changelog the parent recorded isn't dnf's to
    // rediscover from an installed package
    let foo = rpms.get("foo").expect("foo should still be recorded");
    assert_eq!(foo.reason(), Some(InstallReason::User));
    assert_eq!(
        foo.changelog(),
        Some("- Example changelog\n- CVE-2024-0101")
    );
}

#[test]
#[traced_test]
fn upgrade_replaces_the_old_version() {
    let rpms = all_rpms("antlir/antlir2/features/rpm/tests/upgrade_db");
    let versions = |name: &str| {
        rpms.iter()
            .filter(|rpm| rpm.name() == name)
            .map(|rpm| rpm.version())
            .collect::<Vec<_>>()
    };

    assert_eq!(
        versions("foo"),
        ["3"],
        "only the upgraded version should remain"
    );
    assert_eq!(
        rpms.iter()
            .find(|rpm| rpm.name() == "foo")
            .and_then(Rpm::reason),
        Some(InstallReason::User)
    );
    assert_eq!(
        versions("foo-empty"),
        ["3"],
        "a dependency upgraded along with it should move too"
    );
}

#[test]
#[traced_test]
fn prebuilt_image_gets_its_packages_back() {
    let rpms = rpms_in("antlir/antlir2/features/rpm/tests/prebuilt_db");
    let original = rpms_in("antlir/antlir2/features/rpm/tests/test_db");

    for name in ["foobar", "foo", "foo-epoch", "antlir2-changelog"] {
        assert_eq!(
            rpms.get(name),
            original.get(name),
            "{name} should survive the round trip exactly"
        );
    }

    // And a planner building on top changes those facts like any others
    let child = rpms_in("antlir/antlir2/features/rpm/tests/prebuilt_child_db");
    assert!(
        !child.contains_key("foobar"),
        "the child removed foobar from a prebuilt parent"
    );
    assert!(child.contains_key("foo-epoch"));
}
