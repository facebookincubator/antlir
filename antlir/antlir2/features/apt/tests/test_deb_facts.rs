/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::HashMap;

use antlir2_facts::RoDatabase;
use antlir2_facts::fact::deb::Deb;
use tracing_test::traced_test;

fn all_debs(resource: &str) -> Vec<Deb> {
    let db = RoDatabase::open(
        buck_resources::get(resource).unwrap_or_else(|_| panic!("{resource} resource not set")),
    )
    .expect("failed to open db");
    db.iter::<Deb>()
        .expect("failed to iterate over debs")
        .collect()
}

fn debs(resource: &str) -> HashMap<String, Deb> {
    all_debs(resource)
        .into_iter()
        .map(|deb| (deb.name().to_owned(), deb))
        .collect()
}

/// The apt planner records what each transaction changes, so a child layer
/// inherits the packages its parents installed and loses the ones it removes
/// without anyone reading the dpkg database out of the finished image.
#[test]
#[traced_test]
fn child_inherits_debs_and_loses_the_ones_it_removes() {
    let parent = debs("antlir/antlir2/features/apt/tests/parent_db");
    let child = debs("antlir/antlir2/features/apt/tests/child_db");

    // bash and dpkg came from the grandparent, the local debs from the parent
    for name in ["bash", "dpkg", "antlir2-files"] {
        assert_eq!(
            child.get(name),
            parent.get(name),
            "{name} should be inherited exactly as the parent recorded it"
        );
        assert!(child.contains_key(name), "{name} should be recorded");
    }
    // Untouched packages aren't the child's transaction to drop either
    assert!(
        child.len() > 10,
        "the seeded base set should come along too, got {} debs",
        child.len()
    );

    for name in ["antlir2-alternative", "antlir2-scripts"] {
        assert!(parent.contains_key(name), "{name} was in the parent");
        assert!(!child.contains_key(name), "{name} should have been removed");
    }
    assert_eq!(
        child.len(),
        parent.len() - 2,
        "removing two packages should change nothing else"
    );

    let files = child.get("antlir2-files").expect("antlir2-files missing");
    assert_eq!(files.version(), "1");
    assert_eq!(files.arch(), "all");
    let bash = child.get("bash").expect("bash missing");
    assert!(
        bash.installed_size().is_some_and(|size| size > 0),
        "a suite package should record its installed size, got {bash:?}"
    );
}

#[test]
#[traced_test]
fn upgrade_replaces_the_old_version() {
    let debs = all_debs("antlir/antlir2/features/apt/tests/upgrade_db");

    // apt reports an upgrade as one package, so the planner has to name the
    // old version itself or both would stay in the database
    let versions = debs
        .iter()
        .filter(|deb| deb.name() == "antlir2-versioned")
        .map(|deb| deb.version())
        .collect::<Vec<_>>();
    assert_eq!(versions, ["2"]);
    assert!(
        debs.iter().any(|deb| deb.name() == "bash"),
        "the parents' packages stay"
    );
}

#[test]
#[traced_test]
fn prebuilt_image_gets_its_packages_back() {
    let received = debs("antlir/antlir2/features/apt/tests/prebuilt_db");
    let original = debs("antlir/antlir2/features/apt/tests/parent_db");

    for name in ["bash", "dpkg", "antlir2-files", "antlir2-scripts"] {
        assert_eq!(
            received.get(name),
            original.get(name),
            "{name} should survive the round trip exactly"
        );
    }

    // And a planner building on top changes those facts like any others,
    // which also needs the dpkg status supplement the prebuilt layer now
    // provides
    let child = debs("antlir/antlir2/features/apt/tests/prebuilt_child_db");
    assert!(
        !child.contains_key("antlir2-scripts"),
        "the child removed antlir2-scripts from a prebuilt parent"
    );
    assert!(child.contains_key("antlir2-files"));
}
