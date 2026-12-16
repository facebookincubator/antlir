/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::BTreeSet;
use std::fmt::Write as FmtWrite;
use std::io::Write;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use clap::Parser;
use json_arg::JsonFile;
use serde::Deserialize;
use snapshot_common::Checksums;

#[derive(Parser, Debug)]
pub(crate) struct GenerateRelease {
    /// Path to release.json (output of `snapshot parse deb release`)
    #[clap(long)]
    release_json: JsonFile<ReleaseJson>,
    /// Repodata directory (the `dists/<distribution>/` subtree)
    /// holding the published indexes named by release.json hrefs
    #[clap(long)]
    repodata_dir: PathBuf,
    /// Output path for the generated Release file
    out: PathBuf,
    #[clap(long)]
    components_json: JsonFile<Vec<ComponentArg>>,
}

/// Just the fields we need from release.json: the header fields copied
/// into the generated Release, plus each component's published index
/// href (e.g. `main/binary-amd64/Packages.xz`) so entries point at the
/// files the local archive actually stores.
#[derive(Debug, Clone, Deserialize)]
struct ReleaseJson {
    origin: Option<String>,
    label: Option<String>,
    suite: Option<String>,
    codename: Option<String>,
    date: String,
    description: Option<String>,
    #[serde(default)]
    components: std::collections::BTreeMap<String, ReleaseComponent>,
}

#[derive(Debug, Clone, Deserialize)]
struct ReleaseComponent {
    #[serde(default)]
    packages: std::collections::BTreeMap<String, ReleaseHref>,
}

#[derive(Debug, Clone, Deserialize)]
struct ReleaseHref {
    href: String,
}

#[derive(Debug, Clone, Deserialize)]
struct ComponentArg {
    arch: String,
    name: String,
}

struct ComponentEntry {
    arch: String,
    name: String,
    /// Published href, e.g. `main/binary-amd64/Packages.xz`.
    href: String,
    size: u64,
    checksums: Checksums,
    /// Href, size and checksums of the same index decompressed.
    /// Apt only creates a Packages target when the uncompressed
    /// entry is listed (compressed variants are alternatives for
    /// that target), so both entries are emitted even though only
    /// the published file is stored.
    plain_href: String,
    plain_size: u64,
    plain_checksums: Checksums,
}

impl GenerateRelease {
    pub(crate) fn run(self) -> Result<()> {
        let mut entries = Vec::new();
        for comp in self.components_json.into_inner() {
            let href = self
                .release_json
                .as_inner()
                .components
                .get(&comp.name)
                .and_then(|c| c.packages.get(&comp.arch))
                .map(|p| p.href.clone())
                .with_context(|| {
                    format!(
                        "no published Packages href for {}/{} in release.json",
                        comp.name, comp.arch
                    )
                })?;
            let packages_path = self.repodata_dir.join(&href);
            let bytes = std::fs::read(&packages_path)
                .with_context(|| format!("while reading '{}'", packages_path.display()))?;
            let size = bytes.len() as u64;
            // Checksum the decompressed index as well: its entry
            // anchors apt's Packages target (see ComponentEntry).
            let mut plain_reader =
                crate::parse::maybe_decompress(std::io::Cursor::new(bytes.clone()))?;
            let mut plain = Vec::new();
            std::io::Read::read_to_end(&mut plain_reader, &mut plain)
                .with_context(|| format!("while decompressing {}", packages_path.display()))?;
            entries.push(ComponentEntry {
                arch: comp.arch,
                name: comp.name,
                plain_href: plain_href(&href),
                plain_size: plain.len() as u64,
                plain_checksums: Checksums::from_reader(std::io::Cursor::new(plain)).with_context(
                    || {
                        format!(
                            "while checksumming decompressed {}",
                            packages_path.display()
                        )
                    },
                )?,
                href,
                checksums: Checksums::from_reader(std::io::Cursor::new(bytes))
                    .with_context(|| format!("while checksumming {}", packages_path.display()))?,
                size,
            });
        }

        // The Release file is intentionally unsigned: the only signing
        // key ever used here was a dummy whose secret is checked into
        // the repo, so a signature would prove nothing. Consumers read
        // the archive as a trusted source, and integrity is enforced
        // by the checksums Buck pins for every downloaded file.
        let release_content = build_release_content(self.release_json.as_inner(), &entries)?;

        let mut outfile = std::io::BufWriter::new(
            stdio_path::create(&self.out)
                .with_context(|| format!("creating {}", self.out.display()))?,
        );
        outfile.write_all(release_content.as_bytes())?;

        Ok(())
    }
}

/// Uncompressed href for a published index href: strip a trailing
/// compression extension (`Packages.xz` -> `Packages`).
fn plain_href(href: &str) -> String {
    match href.rsplit_once('.') {
        Some((stem, "gz" | "xz" | "bz2" | "zst" | "lzma")) => stem.to_owned(),
        _ => href.to_owned(),
    }
}

fn build_release_content(release: &ReleaseJson, entries: &[ComponentEntry]) -> Result<String> {
    let mut out = String::new();

    if let Some(origin) = &release.origin {
        writeln!(out, "Origin: {origin}")?;
    }
    if let Some(label) = &release.label {
        writeln!(out, "Label: {label}")?;
    }
    if let Some(suite) = &release.suite {
        writeln!(out, "Suite: {suite}")?;
    }
    if let Some(codename) = &release.codename {
        writeln!(out, "Codename: {codename}")?;
    }
    writeln!(out, "Date: {}", release.date)?;
    if let Some(description) = &release.description {
        writeln!(out, "Description: {description}")?;
    }

    let archs: BTreeSet<&str> = entries.iter().map(|e| e.arch.as_str()).collect();
    writeln!(
        out,
        "Architectures: {}",
        archs.into_iter().collect::<Vec<_>>().join(" ")
    )?;

    let component_names: BTreeSet<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    writeln!(
        out,
        "Components: {}",
        component_names.into_iter().collect::<Vec<_>>().join(" ")
    )?;

    // Per entry: the uncompressed line first (it anchors apt's
    // Packages target), then the published variant that is actually
    // stored and apt prefers. Uncompressed published indexes emit
    // just the one line.
    writeln!(out, "SHA256:")?;
    for entry in entries {
        writeln!(
            out,
            " {} {:>8} {}",
            entry
                .plain_checksums
                .sha256_hex()
                .with_context(|| format!("missing sha256 for {}", entry.name))?,
            entry.plain_size,
            entry.plain_href,
        )?;
        if entry.href != entry.plain_href {
            writeln!(
                out,
                " {} {:>8} {}",
                entry
                    .checksums
                    .sha256_hex()
                    .with_context(|| format!("missing sha256 for {}", entry.name))?,
                entry.size,
                entry.href,
            )?;
        }
    }
    writeln!(out, "SHA1:")?;
    for entry in entries {
        writeln!(
            out,
            " {} {:>8} {}",
            entry
                .plain_checksums
                .sha1_hex()
                .with_context(|| format!("missing sha1 for {}", entry.name))?,
            entry.plain_size,
            entry.plain_href,
        )?;
        if entry.href != entry.plain_href {
            writeln!(
                out,
                " {} {:>8} {}",
                entry
                    .checksums
                    .sha1_hex()
                    .with_context(|| format!("missing sha1 for {}", entry.name))?,
                entry.size,
                entry.href,
            )?;
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_content_is_unsigned_and_deterministic() {
        let release = ReleaseJson {
            origin: Some("Test".to_owned()),
            label: None,
            suite: Some("testsuite".to_owned()),
            codename: None,
            date: "Thu, 01 Jan 1970 00:00:00 UTC".to_owned(),
            description: None,
            components: Default::default(),
        };
        let entries = vec![ComponentEntry {
            arch: "amd64".to_owned(),
            name: "main".to_owned(),
            href: "main/binary-amd64/Packages.xz".to_owned(),
            size: 42,
            checksums: Checksums::builder()
                .sha1("cd".repeat(20))
                .sha256("ab".repeat(32))
                .build()
                .expect("test checksums"),
            plain_href: "main/binary-amd64/Packages".to_owned(),
            plain_size: 4200,
            plain_checksums: Checksums::builder()
                .sha1("ef".repeat(20))
                .sha256("cd".repeat(32))
                .build()
                .expect("test checksums"),
        }];

        let first = build_release_content(&release, &entries).expect("build release content");
        let second = build_release_content(&release, &entries).expect("rebuild release content");
        assert_eq!(first, second, "release content must be deterministic");
        assert!(
            !first.contains("PGP"),
            "release content must not be signed: {first}"
        );
        assert!(first.starts_with("Origin: Test\n"));
        assert!(first.contains("main/binary-amd64/Packages.xz"));
        // The uncompressed entry must be present for apt to create
        // the Packages target at all.
        assert!(first.contains("main/binary-amd64/Packages\n"));
    }
}
