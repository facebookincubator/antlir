/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io::BufRead;
use std::io::BufReader;
use std::io::BufWriter;
use std::io::Write;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use clap::Parser;
use serde::Deserialize;
use serde::Serialize;
use serde_with::serde_as;
use snapshot_common::Checksums;

use super::Location;
use super::XmlConv;

#[derive(Parser, Debug)]
pub(crate) struct ParseRepomd {
    /// Path to repomd.xml
    repomd_xml: PathBuf,
    /// Output path (or - for stdout)
    out: PathBuf,
}

#[derive(Debug, Deserialize)]
struct Repomd {
    data: Vec<RepomdData>,
}

#[serde_as]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct RepomdData {
    #[serde(rename = "@type")]
    typ: String,
    /// One or more `<checksum>` elements — yum primary.xml typically has a
    /// single sha256, but the snapshot pipeline augments repomd.xml with
    /// an additional sha1 entry so the build can use content-based paths.
    /// All entries are merged into a single `Checksums` (sha1 + sha256 + sha512).
    #[serde_as(as = "Vec<XmlConv>")]
    #[serde(rename = "checksum")]
    checksum: Vec<Checksums>,
    location: Location,
}

impl RepomdData {
    fn merged_checksums(&self) -> Result<Checksums> {
        let mut sha1: Option<[u8; 20]> = None;
        let mut sha256: Option<[u8; 32]> = None;
        let mut sha512: Option<[u8; 64]> = None;
        for c in &self.checksum {
            if let Some(new) = &c.sha1 {
                if let Some(existing) = &sha1 {
                    anyhow::ensure!(
                        existing == new,
                        "conflicting sha1 checksums in repomd.xml for type '{}': {} vs {}",
                        self.typ,
                        hex::encode(existing),
                        hex::encode(new),
                    );
                }
                sha1 = Some(*new);
            }
            if let Some(new) = &c.sha256 {
                if let Some(existing) = &sha256 {
                    anyhow::ensure!(
                        existing == new,
                        "conflicting sha256 checksums in repomd.xml for type '{}': {} vs {}",
                        self.typ,
                        hex::encode(existing),
                        hex::encode(new),
                    );
                }
                sha256 = Some(*new);
            }
            if let Some(new) = &c.sha512 {
                if let Some(existing) = &sha512 {
                    anyhow::ensure!(
                        existing == new,
                        "conflicting sha512 checksums in repomd.xml for type '{}': {} vs {}",
                        self.typ,
                        hex::encode(existing),
                        hex::encode(new),
                    );
                }
                sha512 = Some(*new);
            }
        }
        Ok(Checksums {
            sha1,
            sha256,
            sha512,
        })
    }
}

#[derive(Debug, PartialEq, Serialize)]
struct Out {
    primary: BlobDl,
    filelists: BlobDl,
    other: BlobDl,
    /// Every remaining downloadable `<data>` blob (comps,
    /// updateinfo, ...). The repodata directory is downloaded whole,
    /// so consumers such as dnf that fetch whatever `repomd.xml`
    /// lists find all of it. Solv-cache entries (`solv`,
    /// `filenames_solvx`) are excluded: they are dnf-generated cache
    /// files whose published checksums are placeholders, and the
    /// build regenerates them with makecache.
    #[serde(default)]
    extra: Vec<BlobDl>,
}

#[derive(Debug, PartialEq, Serialize)]
struct BlobDl {
    href: String,
    checksums: Checksums,
    filetype: String,
}

fn blob_dl(data: &RepomdData) -> Result<BlobDl> {
    // The suffix of the file name, if it has one: solv-cache entries
    // are published extensionless (e.g. `<hash>-solv`), and nothing
    // about the blob depends on its name having a suffix.
    let basename = data
        .location
        .href
        .rsplit('/')
        .next()
        .unwrap_or(&data.location.href);
    let filetype = basename
        .rsplit_once('.')
        .map(|(_, suffix)| suffix.to_owned())
        .unwrap_or_default();
    Ok(BlobDl {
        href: data.location.href.to_owned(),
        checksums: data.merged_checksums()?,
        filetype,
    })
}

fn parse<R: BufRead>(reader: R) -> Result<Out> {
    let repomd: Repomd = quick_xml::de::from_reader(reader).context("while reading xml")?;

    // Index every blob by its data type (first entry wins, as a
    // repomd should never repeat a type), then pull the known blobs
    // out of the map; whatever remains is downloaded as `extra`.
    let mut blobs = std::collections::BTreeMap::new();
    for data in &repomd.data {
        if !blobs.contains_key(&data.typ) {
            blobs.insert(data.typ.clone(), blob_dl(data)?);
        }
    }
    let primary = blobs
        .remove("primary")
        .context("no data of type 'primary'")?;
    let filelists = blobs
        .remove("filelists")
        .context("no data of type 'filelists'")?;
    let other = blobs.remove("other").context("no data of type 'other'")?;

    // Solv-cache entries are dnf-generated cache files whose
    // published checksums are placeholders; the build regenerates
    // them with makecache, so they are not downloadable blobs.
    blobs.remove("solv");
    blobs.remove("filenames_solvx");

    Ok(Out {
        primary,
        filelists,
        other,
        extra: blobs.into_values().collect(),
    })
}

impl ParseRepomd {
    #[tracing::instrument(ret, err)]
    pub(crate) fn run(&self) -> Result<()> {
        let infile = BufReader::new(stdio_path::open(&self.repomd_xml)?);
        let out = parse(infile)
            .with_context(|| format!("while parsing {}", self.repomd_xml.display()))?;

        let mut outfile = BufWriter::new(stdio_path::create(&self.out)?);
        serde_json::to_writer_pretty(&mut outfile, &out)?;
        outfile.write_all(b"\n")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use hex_literal::hex;

    use super::*;

    #[test]
    fn test_parse() {
        assert_eq!(
            Out {
                primary: BlobDl {
                    href: "repodata/667884884bc57fb9652ec407549d3463e25e36ed145cb2de19485e550789ba95-primary.xml.gz".into(),
                    checksums: Checksums::new_sha256(hex!(
                        "667884884bc57fb9652ec407549d3463e25e36ed145cb2de19485e550789ba95"
                    )),
                    filetype: "gz".into(),
                },
                filelists: BlobDl {
                    href: "repodata/f65070f2741942596762ce01084d000b2b340ffe0a30741857ad895658a5ef8a-filelists.xml.gz".into(),
                    checksums: Checksums::new_sha256(hex!(
                        "f65070f2741942596762ce01084d000b2b340ffe0a30741857ad895658a5ef8a"
                    )),
                    filetype: "gz".into(),
                },
                other: BlobDl {
                    href: "repodata/6904eff5506edbcd3fb2459c08c2d52cc6707cff31000df4226aebf8989cdc7c-other.xml.gz".into(),
                    checksums: Checksums::new_sha256(hex!(
                        "6904eff5506edbcd3fb2459c08c2d52cc6707cff31000df4226aebf8989cdc7c"
                    )),
                    filetype: "gz".into(),
                },
                extra: vec![
                    BlobDl {
                        href: "repodata/5a02a98e0c482ea43fcf9160a247dfe06f6fb450bf2d42a811ac9a0244ddf939-filelists.sqlite.xz".into(),
                        checksums: Checksums::new_sha256(hex!(
                            "5a02a98e0c482ea43fcf9160a247dfe06f6fb450bf2d42a811ac9a0244ddf939"
                        )),
                        filetype: "xz".into(),
                    },
                    BlobDl {
                        href: "repodata/ee41540e54efdb992b0d2fe56f16df2d84c804295d414f65aae6d1d91a339ee3-comps-BaseOS.x86_64.xml".into(),
                        checksums: Checksums::new_sha256(hex!(
                            "ee41540e54efdb992b0d2fe56f16df2d84c804295d414f65aae6d1d91a339ee3"
                        )),
                        filetype: "xml".into(),
                    },
                    BlobDl {
                        href: "repodata/1c134685819df0907fb328edad9528293196943b7494a017a6b7e89d6da878b4-comps-BaseOS.x86_64.xml.xz".into(),
                        checksums: Checksums::new_sha256(hex!(
                            "1c134685819df0907fb328edad9528293196943b7494a017a6b7e89d6da878b4"
                        )),
                        filetype: "xz".into(),
                    },
                    BlobDl {
                        href: "repodata/25510b4e02a275b9842b0af99354612ac6243e21f122c57e3a6dcbd9d1efa19f-other.sqlite.xz".into(),
                        checksums: Checksums::new_sha256(hex!(
                            "25510b4e02a275b9842b0af99354612ac6243e21f122c57e3a6dcbd9d1efa19f"
                        )),
                        filetype: "xz".into(),
                    },
                    BlobDl {
                        href: "repodata/40d4bfa75cf8c1c3bf554f0171ede515a1040191a0db7bc07fb457b5ff72e3fe-primary.sqlite.xz".into(),
                        checksums: Checksums::new_sha256(hex!(
                            "40d4bfa75cf8c1c3bf554f0171ede515a1040191a0db7bc07fb457b5ff72e3fe"
                        )),
                        filetype: "xz".into(),
                    },
                ],
            },
            parse(Cursor::new(include_str!("../../../../testdata/yum/repomd.xml")))
                .expect("failed to parse test repomd.xml")
        );
    }

    #[test]
    fn test_parse_extensionless_href() {
        // dnf-solv-cache repos publish extensionless `<hash>-solv`
        // entries alongside the usual compressed indexes.
        let sha = "a".repeat(64);
        let xml = format!(
            r#"<repomd xmlns="http://linux.duke.edu/metadata/repo">
  <data type="primary">
    <checksum type="sha256">{sha}</checksum>
    <location href="repodata/{sha}-primary.xml.gz"/>
  </data>
  <data type="filelists">
    <checksum type="sha256">{sha}</checksum>
    <location href="repodata/{sha}-filelists.xml.gz"/>
  </data>
  <data type="other">
    <checksum type="sha256">{sha}</checksum>
    <location href="repodata/{sha}-other.xml.gz"/>
  </data>
  <data type="solv">
    <checksum type="sha256">{sha}</checksum>
    <location href="repodata/69f5c898ede324abe9a13e53f19448fa5c5c111ae8bfbc3ead4100f6742b60df-solv"/>
  </data>
  <data type="prestodelta">
    <checksum type="sha256">{sha}</checksum>
    <location href="repodata/deltas"/>
  </data>
</repomd>"#
        );
        let out = parse(Cursor::new(xml)).expect("failed to parse extensionless href");
        // The extensionless solv entry parses without error but is
        // not a downloadable blob; the other extensionless entry is
        // kept with an empty filetype.
        assert_eq!(out.extra.len(), 1);
        assert_eq!(out.extra[0].href, "repodata/deltas");
        assert_eq!(out.extra[0].filetype, "");
    }
}
