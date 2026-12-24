/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! dpkg's stanza format, as `/var/lib/dpkg/status` and control files use it.
//!
//! A stanza is `Key: value` lines with continuation lines (starting with a
//! space or tab) folded into the field they continue, and a status file is
//! stanzas separated by blank lines. This is deliberately only as much of
//! deb822 as the apt feature reads: fields by name, and the packages a
//! status file records.

/// One stanza's fields, in the order the file lists them
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stanza {
    fields: Vec<(String, String)>,
}

impl Stanza {
    pub fn parse(stanza: &str) -> Self {
        let mut fields: Vec<(String, String)> = Vec::new();
        for line in stanza.lines() {
            if line.starts_with([' ', '\t']) {
                if let Some((_, value)) = fields.last_mut() {
                    value.push_str(line);
                }
            } else if let Some((key, value)) = line.split_once(':') {
                fields.push((key.to_owned(), value.trim().to_owned()));
            }
        }
        Self { fields }
    }

    /// Every stanza in a status file
    pub fn parse_all(contents: &str) -> Vec<Self> {
        contents
            .split("\n\n")
            .map(str::trim)
            .filter(|stanza| !stanza.is_empty())
            .map(Self::parse)
            .collect()
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// A package a dpkg status file records
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    pub name: String,
    pub version: String,
    pub arch: String,
    pub source: Option<String>,
    pub installed_size: Option<u64>,
    pub status: String,
}

impl Package {
    /// dpkg remembers packages that are only configured, or whose conffiles
    /// are all that's left of them, alongside the installed ones
    pub fn is_installed(&self) -> bool {
        self.status.contains("installed")
    }

    fn from_stanza(stanza: &Stanza) -> Option<Self> {
        Some(Self {
            name: stanza.get("Package")?.to_owned(),
            version: stanza.get("Version")?.to_owned(),
            arch: stanza.get("Architecture")?.to_owned(),
            source: stanza.get("Source").map(str::to_owned),
            installed_size: stanza
                .get("Installed-Size")
                .and_then(|size| size.parse().ok()),
            status: stanza.get("Status").unwrap_or_default().to_owned(),
        })
    }
}

/// The packages a dpkg status file records, installed or not
pub fn packages(contents: &str) -> Vec<Package> {
    Stanza::parse_all(contents)
        .iter()
        .filter_map(Package::from_stanza)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stanzas_and_continuations() {
        let stanzas = Stanza::parse_all(
            "Package: bash\nDepends: libc6,\n libtinfo6\nDescription: a shell\n\nPackage: dash\n",
        );
        assert_eq!(stanzas.len(), 2);
        assert_eq!(stanzas[0].get("Package"), Some("bash"));
        assert_eq!(stanzas[0].get("Depends"), Some("libc6, libtinfo6"));
        assert_eq!(stanzas[0].get("Essential"), None);
        assert_eq!(stanzas[1].get("Package"), Some("dash"));
    }

    #[test]
    fn only_installed_packages() {
        let packages = packages(
            "Package: bash\nStatus: install ok installed\nSource: bash\nVersion: 5.2-1\nArchitecture: amd64\nInstalled-Size: 7000\n\nPackage: gone\nStatus: deinstall ok config-files\nVersion: 1\nArchitecture: all\n",
        );
        assert_eq!(packages.len(), 2);
        let bash = &packages[0];
        assert!(bash.is_installed());
        assert_eq!(bash.version, "5.2-1");
        assert_eq!(bash.arch, "amd64");
        assert_eq!(bash.installed_size, Some(7000));
        assert!(!packages[1].is_installed());
    }
}
