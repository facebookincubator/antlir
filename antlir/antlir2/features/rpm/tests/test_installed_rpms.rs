/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Check the rpms a layer ended up with, using its facts db.
//!
//! Anything that really is about dnf's own view of the image, rather than
//! about which packages are in it, belongs in a one-off `image_*_test`
//! instead: see `test-history.sh` and the modularity tests.

use std::path::PathBuf;

use antlir2_facts::RoDatabase;
use antlir2_facts::fact::rpm::InstallReason;
use antlir2_facts::fact::rpm::Rpm;
use anyhow::Context;
use anyhow::Result;
use clap::Parser;
use glob::MatchOptions;
use glob::Pattern;
use serde::Deserialize;

#[derive(Parser)]
struct Args {
    #[clap(long)]
    facts_db: PathBuf,
    /// JSON file holding an `Expected`
    #[clap(long)]
    expected: PathBuf,
}

/// Mirrors `expected_t` in defs.bzl. Every entry is a package spec in the
/// forms `rpm -q` accepts: a name, or a name with as much of
/// `-[epoch:]version-release.arch` as the test cares to pin down, with globs
/// allowed (eg `nginx-1.20.*`). Provides and file paths are not specs here --
/// `rpm -q` wouldn't have matched those either.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Expected {
    #[serde(default)]
    installed: Vec<String>,
    #[serde(default)]
    userinstalled: Vec<String>,
    #[serde(default)]
    installed_not_userinstalled: Vec<String>,
    #[serde(default)]
    not_installed: Vec<String>,
}

fn nevra(rpm: &Rpm) -> String {
    format!(
        "{}-{}:{}-{}.{}",
        rpm.name(),
        rpm.epoch(),
        rpm.version(),
        rpm.release(),
        rpm.arch()
    )
}

const GLOB: MatchOptions = MatchOptions {
    case_sensitive: true,
    require_literal_separator: false,
    require_literal_leading_dot: false,
};

/// Whether a spec matches a package.
fn matches(spec: &Pattern, rpm: &Rpm) -> bool {
    // Package names contain hyphens, so there's no way to parse a spec into
    // its fields on its own. Compare it against every form the package can
    // be named by instead.
    let (name, epoch, version, release, arch) = (
        rpm.name(),
        rpm.epoch(),
        rpm.version(),
        rpm.release(),
        rpm.arch(),
    );
    [
        name.to_owned(),
        format!("{name}.{arch}"),
        format!("{name}-{version}"),
        format!("{name}-{epoch}:{version}"),
        format!("{name}-{version}.{arch}"),
        format!("{name}-{version}-{release}"),
        format!("{name}-{epoch}:{version}-{release}"),
        format!("{name}-{version}-{release}.{arch}"),
        format!("{name}-{epoch}:{version}-{release}.{arch}"),
    ]
    .iter()
    .any(|form| spec.matches_with(form, GLOB))
}

fn matching<'a>(spec: &str, rpms: &'a [Rpm]) -> Result<Vec<&'a Rpm>> {
    let pattern = Pattern::new(spec).with_context(|| format!("'{spec}' is not a valid spec"))?;
    Ok(rpms.iter().filter(|rpm| matches(&pattern, rpm)).collect())
}

/// Whether `dnf repoquery --userinstalled` would list the package. dnf
/// counts a package with no recorded reason as user-installed, since it
/// most likely got into the rpmdb directly with rpm.
fn is_userinstalled(rpm: &Rpm) -> bool {
    matches!(
        rpm.reason(),
        None | Some(InstallReason::User | InstallReason::Unknown)
    )
}

fn reason(rpm: &Rpm) -> &'static str {
    match rpm.reason() {
        None | Some(InstallReason::Unknown) => "unknown",
        Some(InstallReason::Dependency) => "dependency",
        Some(InstallReason::User) => "user",
        Some(InstallReason::Clean) => "clean",
        Some(InstallReason::WeakDependency) => "weak-dependency",
        Some(InstallReason::Group) => "group",
    }
}

fn describe(rpms: &[&Rpm]) -> String {
    rpms.iter()
        .map(|rpm| format!("{} ({})", nevra(rpm), reason(rpm)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn check(expected: &Expected, rpms: &[Rpm]) -> Result<Vec<String>> {
    let mut failures = Vec::new();
    for spec in &expected.installed {
        if matching(spec, rpms)?.is_empty() {
            failures.push(format!("'{spec}' is not installed"));
        }
    }
    for spec in &expected.userinstalled {
        let matching = matching(spec, rpms)?;
        if matching.is_empty() {
            failures.push(format!("'{spec}' is not installed"));
        } else if !matching.iter().any(|rpm| is_userinstalled(rpm)) {
            failures.push(format!(
                "'{spec}' is installed ({}) but is not userinstalled",
                describe(&matching)
            ));
        }
    }
    for spec in &expected.installed_not_userinstalled {
        let matching = matching(spec, rpms)?;
        if matching.is_empty() {
            failures.push(format!("'{spec}' is not installed"));
        } else if matching.iter().any(|rpm| is_userinstalled(rpm)) {
            failures.push(format!(
                "'{spec}' is installed and userinstalled ({})",
                describe(&matching)
            ));
        }
    }
    for spec in &expected.not_installed {
        let matching = matching(spec, rpms)?;
        if !matching.is_empty() {
            failures.push(format!("'{spec}' is installed ({})", describe(&matching)));
        }
    }
    Ok(failures)
}

fn main() -> Result<()> {
    let args = Args::parse();
    let expected: Expected = serde_json::from_str(
        &std::fs::read_to_string(&args.expected).context("while reading expected rpms")?,
    )
    .context("while parsing expected rpms")?;
    let facts = RoDatabase::open(&args.facts_db).context("while opening facts db")?;
    let mut rpms: Vec<Rpm> = facts.iter::<Rpm>().context("while getting rpms")?.collect();
    rpms.sort_by_key(nevra);

    let failures = check(&expected, &rpms)?;
    if !failures.is_empty() {
        let installed = rpms
            .iter()
            .map(|rpm| format!("{} ({})", nevra(rpm), reason(rpm)))
            .collect::<Vec<_>>()
            .join("\n");
        // Not an anyhow error: the failures are the whole report, and a
        // backtrace after a few hundred package names buries them.
        eprintln!(
            "{}\n\nall installed rpms:\n{installed}",
            failures.join("\n")
        );
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rpm(name: &str, epoch: u64, version: &str, release: &str) -> Rpm {
        Rpm::builder()
            .name(name)
            .epoch(epoch)
            .version(version)
            .release(release)
            .arch("noarch")
            .build()
    }

    fn does_match(spec: &str, rpm: &Rpm) -> bool {
        matches(&Pattern::new(spec).expect("valid spec"), rpm)
    }

    #[test]
    fn spec_forms() {
        let foo = rpm("foo", 0, "2", "1");
        for spec in [
            "foo",
            "foo.noarch",
            "foo-2",
            "foo-0:2",
            "foo-2-1",
            "foo-0:2-1",
            "foo-2-1.noarch",
            "foo-0:2-1.noarch",
            "foo-*",
        ] {
            assert!(does_match(spec, &foo), "{spec} should match foo");
        }
        for spec in ["foo-3", "foo-2-2", "foo-1:2-1", "foobar", "foo-2-1.x86_64"] {
            assert!(!does_match(spec, &foo), "{spec} should not match foo");
        }
    }

    #[test]
    fn hyphenated_names_and_epochs() {
        // `antlir2-versionlock-2` is version 2 of a hyphenated name, and
        // tests write both that and names that end in a similar suffix
        let locked = rpm("antlir2-versionlock", 0, "2", "1");
        assert!(does_match("antlir2-versionlock", &locked));
        assert!(does_match("antlir2-versionlock-2", &locked));
        assert!(does_match("antlir2-versionlock-2-1", &locked));
        assert!(!does_match("antlir2-versionlock-1", &locked));
        assert!(!does_match("antlir2-versionlock-extend", &locked));

        let wanted = rpm("antlir2-slowrolled-optional-wanted", 0, "1", "1");
        assert!(!does_match("antlir2-slowrolled-optional", &wanted));

        let epoch = rpm("foo-epoch", 3, "1", "1");
        assert!(does_match("foo-epoch-3:1-1", &epoch));
        assert!(does_match("foo-epoch-1", &epoch));
        assert!(!does_match("foo-epoch-0:1-1", &epoch));

        let kernel = rpm(
            "antlir2-mock-kernel-version",
            0,
            "4.16.18_196_fbk15_5335_ga8b1aad",
            "1",
        );
        assert!(does_match(
            "antlir2-mock-kernel-version-4.16.18_196_fbk15_5335_ga8b1aad",
            &kernel
        ));
    }

    #[test]
    fn globs() {
        let nginx = Rpm::builder()
            .name("nginx")
            .version("1.20.1")
            .release("32.el9")
            .arch("x86_64")
            .build();
        assert!(does_match("nginx-1.20.*", &nginx));
        assert!(!does_match("nginx-1.22.*", &nginx));
    }

    #[test]
    fn reasons() {
        let rpms = vec![
            Rpm::builder()
                .name("foo")
                .version("2")
                .release("1")
                .arch("noarch")
                .reason(InstallReason::User)
                .build(),
            Rpm::builder()
                .name("foobar")
                .version("2")
                .release("1")
                .arch("noarch")
                .reason(InstallReason::Dependency)
                .build(),
            // no dnf history (eg imported with rpmkeys): dnf lists these as
            // userinstalled, and so do we
            rpm("gpg-pubkey", 0, "abc", "1"),
        ];
        let expected = Expected {
            installed: vec!["foo-2-1".to_owned()],
            userinstalled: vec!["foo".to_owned(), "gpg-pubkey".to_owned()],
            installed_not_userinstalled: vec!["foobar".to_owned()],
            not_installed: vec!["foobarbaz".to_owned(), "foo-3".to_owned()],
        };
        assert_eq!(
            check(&expected, &rpms).expect("check"),
            Vec::<String>::new()
        );

        // every kind of expectation can fail, and all of them get reported
        let expected = Expected {
            installed: vec!["foobarbaz".to_owned()],
            userinstalled: vec!["foobar".to_owned(), "missing".to_owned()],
            installed_not_userinstalled: vec!["foo".to_owned()],
            not_installed: vec!["foo".to_owned()],
        };
        let failures = check(&expected, &rpms).expect("check");
        assert_eq!(failures.len(), 5, "{failures:?}");
        assert!(failures[1].contains("dependency"), "{failures:?}");
    }
}
