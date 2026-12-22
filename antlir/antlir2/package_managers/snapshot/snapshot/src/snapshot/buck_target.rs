/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::PathBuf;

use buck_label::Label;
use buck_targets::BuckTarget;
use buck_targets::Load;
use buck_targets::Select;
use serde::Deserialize;
use serde::Serialize;
use serde_with::serde_as;
use snapshot_common::Checksums;

use super::storage::MissingPackageBehavior;
use super::storage::StorageDict;

/// `repomd_checksums` can be either a single dict (when all arches share the
/// same checksums) or a `select()` keyed by `ovr_config//cpu` constraints.
/// `Checksums` now serializes as a dict natively via custom `Serialize` in
/// `snapshot_common`, so no `checksums_to_dict` helper is needed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RepomdChecksums {
    Single(Checksums),
    Multi(Select<Checksums>),
}

/// Value of a rule's `snapshot_settings` attr in a generated target:
/// the storage backend dict, plus how to treat packages whose
/// upstream files no longer exist. `missing_package_behavior` is
/// omitted when it is the default (`fail`), so generated targets
/// only carry it when it changes behavior.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotSettings {
    pub missing_package_behavior: MissingPackageBehavior,
    pub storage: StorageDict,
}

/// serde_with wrapper rendering [`SnapshotSettings`] as a plain
/// dict, not a `SnapshotSettings(...)` call, like the `BTreeMap` it
/// replaces.
struct SnapshotSettingsAs;

impl serde_with::SerializeAs<SnapshotSettings> for SnapshotSettingsAs {
    fn serialize_as<S>(source: &SnapshotSettings, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;

        let mut map = serializer.serialize_map(None)?;
        if !source.missing_package_behavior.is_fail() {
            map.serialize_entry("missing_package_behavior", &source.missing_package_behavior)?;
        }
        map.serialize_entry("storage", &source.storage)?;
        map.end()
    }
}

impl<'de> serde_with::DeserializeAs<'de, SnapshotSettings> for SnapshotSettingsAs {
    fn deserialize_as<D>(deserializer: D) -> Result<SnapshotSettings, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Wire {
            #[serde(default)]
            missing_package_behavior: MissingPackageBehavior,
            storage: StorageDict,
        }

        let wire = Wire::deserialize(deserializer)?;
        Ok(SnapshotSettings {
            missing_package_behavior: wire.missing_package_behavior,
            storage: wire.storage,
        })
    }
}
/// Every package a snapshot kept, mapped to the repository
/// architectures whose repodata actually listed it.
///
/// That observed membership is the only thing the snapshotter knows
/// about where a package belongs, and it's all the rendering below
/// consults. The arch spelled at the end of a NEVRA is just part of
/// the package's name: an x86_64 index carries i686 multilib and stray
/// arm builds, a vendor can publish one shared index for both arches,
/// and a noarch package needn't be in every index at all. Nothing here
/// infers availability from that suffix, because repodata already
/// answered the question when the snapshotter read it.
pub type Members = BTreeMap<String, BTreeSet<String>>;

/// A `repo()` target from `//antlir/antlir2/package_managers/yum:repo.bzl`
/// rendered via `buck_targets`.
#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename = "repo")]
pub struct YumRepo {
    pub name: String,
    pub arches: Vec<String>,
    pub baseurl: String,
    /// `{name}_{version}_{arch}` identifiers of every package in the repo.
    /// The `repo()` rule downloads all of these (checksums from repodata)
    /// and exposes them as `packages` subtargets and in `YumRepoInfo`.
    /// Rendered manually (see `render_target`: `members_compressed`
    /// when `compress_members` applies, else `members_starlark`), so
    /// serde skips it.
    #[serde(default, skip_serializing)]
    pub members: Members,
    /// Package names exposed as individually-buildable
    /// `package_aliases_subtargets` (resolved by name, first match wins).
    #[serde(
        default,
        skip_serializing_if = "BTreeSet::is_empty",
        alias = "package_subtargets"
    )]
    pub package_aliases_subtargets: BTreeSet<String>,
    pub repomd_checksums: RepomdChecksums,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_source: Option<Label>,
    #[serde_as(as = "SnapshotSettingsAs")]
    pub snapshot_settings: SnapshotSettings,
    pub visibility: Vec<String>,
    /// Extra rule attrs serialized verbatim into the generated
    /// target, from `SnapshottableInfo.attrs`. Keys are rule attr
    /// names; values are JSON values. The snapshotter does not
    /// interpret or store them. Skipped by serde so the struct
    /// still renders as a rule call; `render_target` splices the
    /// entries in. Flattened on deserialize so reading a generated
    /// file back keeps them.
    #[serde(default, skip_serializing, flatten)]
    pub attrs: BTreeMap<String, serde_json::Value>,
}

/// The repository architectures compressed membership letters can
/// name for one package manager (see `compress_members`), plus the
/// NEVRA suffix its arch-independent packages carry. The suffix is
/// here only so the decoder can rebuild a package's name; where that
/// package belongs comes from the repodata that listed it, and the
/// Starlark rule impls expand compressed members with these same
/// spellings.
struct MemberArchNames {
    independent_suffix: &'static str,
    x86: &'static str,
    arm: &'static str,
}

const DEB_ARCH_NAMES: MemberArchNames = MemberArchNames {
    independent_suffix: "all",
    x86: "amd64",
    arm: "arm64",
};

const YUM_ARCH_NAMES: MemberArchNames = MemberArchNames {
    independent_suffix: "noarch",
    x86: "x86_64",
    arm: "aarch64",
};

/// Minimum number of stems that must share a prefix for
/// `compress_members` to factor it out as a group. Smaller families
/// fall back to a shorter shared prefix, or to the ungrouped (`""`)
/// bucket as full stems when there isn't one.
const MEMBERS_MIN_GROUP: usize = 4;

fn cpu_constraint(arch: &str) -> Option<Label> {
    match arch {
        "amd64" | "x86_64" => Label::new("ovr_config//cpu:x86_64").ok(),
        "arm64" | "aarch64" => Label::new("ovr_config//cpu:arm64").ok(),
        _ => None,
    }
}

/// Members split by whether the compressed form can represent them.
#[derive(Debug, PartialEq, Eq)]
struct CompressedMembers {
    groups: BTreeMap<String, Vec<String>>,
    /// Members whose observed membership the letters can't name
    /// exactly, which stay in the plain `members` list the rules
    /// merge with the compressed form.
    plain: Members,
}

/// Group member stems by shared name prefix, or `None` when no member
/// can be represented this way (the caller then falls back to the
/// plain `members` list).
///
/// A *stem* is a NEVRA without its final arch suffix. The result maps
/// a shared prefix to the stem remainders under it, one entry per
/// stem as `{rest}|{membership}`, where each letter records the
/// repodata one package under that stem was actually observed in:
/// `a` for an arch-independent package listed by both binary repos,
/// `b` and `c` for one listed only by the x86 or only by the arm
/// repo, and `x` and `r` for a package listed only by the x86 or
/// only by the arm repo under that repo's own suffix -- e.g.
/// `us_1.0-1|a` or `dev_2.0-1|xr`. The suffix only tells the decoder
/// how to rebuild the name. Membership decides whether a letter can
/// name the package at all, and which letter it gets.
///
/// Prefixes are discovered, not hardcoded: every `-`-terminated
/// prefix of a package name, the whole name, and the name plus its
/// epoch (see `stem_prefixes`) are candidates when at least
/// `MEMBERS_MIN_GROUP` stems share them, and each stem joins the
/// longest candidate it matches (so `asterisk-core-sounds-en-` wins
/// over `asterisk-`, while the many versions of one package land
/// together under `wobble_0:`). Groups that still end up with fewer
/// than `MEMBERS_MIN_GROUP` entries, because their stems mostly chose
/// longer prefixes, are dissolved and their stems fall back to the
/// next longest candidate. Keeping
/// one line per package inside its family group keeps the generated
/// file glanceable and makes member changes single-line diffs next
/// to their relatives. The Starlark decoder is `expand_members` in
/// `//antlir/antlir2/package_managers/snapshot:members.bzl`; keep the
/// two in sync.
///
/// Compression applies to every member whose observed membership a
/// letter names exactly, single-repo snapshots included;
/// `render_target` only picks it when it renders smaller than the
/// plain list, so tiny member sets keep the plain form. Everything
/// else stays plain on its own, where [`members_starlark`] selects it
/// by that same membership: i686 multilib in an x86_64 repo, a shared
/// vendor index listing both arches' packages and `src` for everyone,
/// a stray arm build in x86 repodata, or simply a separator in a
/// stem. Approximating any of those with a nearby letter would
/// declare the package somewhere its repodata never put it, or drop
/// somewhere it did. Rejecting the whole repo for a handful of them
/// once left tens of thousands of members uncompressed.
fn compress_members(members: &Members, arch_names: &MemberArchNames) -> Option<CompressedMembers> {
    // Every membership a letter can name, with the NEVRA suffix that
    // letter rebuilds. Matching is exact on purpose: a package both
    // indexes list under the x86 suffix isn't an `x` with some extra
    // membership ignored, it's a plain member.
    let observed = |arches: &[&str]| arches.iter().map(|arch| arch.to_string()).collect();
    let letters: [(&str, BTreeSet<String>, u8); 5] = [
        (
            arch_names.independent_suffix,
            observed(&[arch_names.x86, arch_names.arm]),
            1,
        ),
        (
            arch_names.independent_suffix,
            observed(&[arch_names.x86]),
            8,
        ),
        (
            arch_names.independent_suffix,
            observed(&[arch_names.arm]),
            16,
        ),
        (arch_names.x86, observed(&[arch_names.x86]), 2),
        (arch_names.arm, observed(&[arch_names.arm]), 4),
    ];
    let mut stem_masks: BTreeMap<String, u8> = BTreeMap::new();
    let mut plain = Members::new();
    for (nevra, observed_in) in members {
        let compressible = letters.iter().find_map(|(suffix, membership, bit)| {
            if observed_in != membership {
                return None;
            }
            nevra
                .strip_suffix(&format!("_{suffix}"))
                .filter(|stem| stem.is_ascii() && !stem.contains('|'))
                .map(|stem| (stem, *bit))
        });
        let Some((stem, bit)) = compressible else {
            plain.insert(nevra.clone(), observed_in.clone());
            continue;
        };
        *stem_masks.entry(stem.to_owned()).or_default() |= bit;
    }
    if stem_masks.is_empty() {
        return None;
    }

    // Count how many stems share each candidate prefix.
    let mut prefix_counts: BTreeMap<String, usize> = BTreeMap::new();
    for stem in stem_masks.keys() {
        for prefix in stem_prefixes(stem) {
            *prefix_counts.entry(prefix.to_owned()).or_default() += 1;
        }
    }

    // Each stem's qualifying prefixes, longest first. Assign the
    // longest, then dissolve groups that end up below the threshold
    // anyway and let their stems fall back to the next candidate --
    // a stem whose family mostly chose longer prefixes still belongs
    // under `acme-`, not in the ungrouped bucket. Dissolve the longest
    // small prefix first and recount, since its stems may be exactly
    // what its own parent group needed to survive.
    let choices: BTreeMap<&str, Vec<&str>> = stem_masks
        .keys()
        .map(|stem| {
            let mut candidates: Vec<&str> = stem_prefixes(stem)
                .into_iter()
                .filter(|p| prefix_counts.get(*p).copied().unwrap_or(0) >= MEMBERS_MIN_GROUP)
                .collect();
            candidates.sort_by_key(|p| std::cmp::Reverse(p.len()));
            (stem.as_str(), candidates)
        })
        .collect();
    let mut assigned: BTreeMap<&str, &str> = choices
        .iter()
        .map(|(stem, candidates)| (*stem, candidates.first().copied().unwrap_or("")))
        .collect();
    let mut group_sizes: BTreeMap<&str, usize> = BTreeMap::new();
    for prefix in assigned.values() {
        *group_sizes.entry(prefix).or_default() += 1;
    }
    let mut dissolved: BTreeSet<&str> = BTreeSet::new();
    while let Some((&small, _)) = group_sizes
        .iter()
        .filter(|(prefix, size)| !prefix.is_empty() && **size < MEMBERS_MIN_GROUP)
        .max_by_key(|(prefix, _)| prefix.len())
    {
        dissolved.insert(small);
        group_sizes.remove(small);
        for (stem, prefix) in assigned.iter_mut() {
            if *prefix == small {
                *prefix = choices[stem]
                    .iter()
                    .copied()
                    .find(|p| !dissolved.contains(p))
                    .unwrap_or("");
                *group_sizes.entry(prefix).or_default() += 1;
            }
        }
    }

    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (stem, prefix) in assigned {
        let mask = stem_masks[stem];
        let membership: String = [(1, 'a'), (8, 'b'), (16, 'c'), (2, 'x'), (4, 'r')]
            .into_iter()
            .filter(|(bit, _)| mask & bit != 0)
            .map(|(_, c)| c)
            .collect();
        groups
            .entry(prefix.to_owned())
            .or_default()
            .push(format!("{}|{membership}", &stem[prefix.len()..]));
    }
    Some(CompressedMembers { groups, plain })
}

/// Every candidate group prefix for a stem, shortest first: each
/// `-`-terminated prefix of the package name, then the whole name with
/// its `_` separator, then that plus the epoch when the version has
/// one. `acme-widget_0:20260930-021130` yields `acme-`, `acme-widget_` and
/// `acme-widget_0:`; `wobble_0:...`, whose name has no dash at all, still
/// yields the last two, which is what gathers its versions together.
///
/// The boundary isn't simply the first or last `_`. Names contain
/// underscores (`acme-gadget_snake_case_worker`) and so do versions
/// (`acme-clock_0:20261027_060054_...`), so the name ends at the `_`
/// before a numeric epoch -- yum versions always carry one, and a name
/// can't contain `:`. Without an epoch it's the first `_`, which is
/// exact for deb, whose names have no underscores. Prefixes stop at
/// the epoch rather than reaching into the version: grouping by date
/// would save a little more on a version-heavy repo, but it would scatter one
/// package across dozens of groups that churn on every snapshot.
fn stem_prefixes(stem: &str) -> Vec<&str> {
    let epoch_end = |rest: &str| {
        rest.split_once(':')
            .filter(|(epoch, _)| !epoch.is_empty() && epoch.bytes().all(|b| b.is_ascii_digit()))
            .map(|(epoch, _)| epoch.len() + 1)
    };
    let Some(name_end) = stem
        .match_indices('_')
        .find(|(i, _)| epoch_end(&stem[i + 1..]).is_some())
        .map(|(i, _)| i)
        .or_else(|| stem.find('_'))
    else {
        return stem.match_indices('-').map(|(i, _)| &stem[..=i]).collect();
    };
    let name = &stem[..name_end];
    let mut prefixes: Vec<&str> = name.match_indices('-').map(|(i, _)| &name[..=i]).collect();
    prefixes.push(&stem[..=name_end]);
    if let Some(epoch) = epoch_end(&stem[name_end + 1..]) {
        prefixes.push(&stem[..name_end + 1 + epoch]);
    }
    prefixes
}

/// Render the `members_compressed` attr value (a prefix-grouped dict
/// from [`compress_members`]), or `None` to fall back to the plain
/// `members` list.
fn members_compressed_starlark(
    members: &Members,
    arch_names: &MemberArchNames,
) -> Result<Option<(String, Members)>, buck_targets::Error> {
    let Some(compressed) = compress_members(members, arch_names) else {
        return Ok(None);
    };
    Ok(Some((
        buck_targets::serde_starlark::to_string(&compressed.groups)?
            .trim_end()
            .to_owned(),
        compressed.plain,
    )))
}

/// Render the `members` attr value as `[...] + select({...})`, with
/// full NEVRAs throughout and observed repodata membership deciding
/// every branch. A package every repo listed stays unconditional, and
/// the rest go into exactly the `ovr_config//cpu` branches whose
/// repodata listed them. All grouping decisions are made here; the
/// Starlark rules consume the resolved list verbatim.
///
/// `repo_arches` is every architecture the target publishes, not just
/// the ones these members happened to appear in. This also renders
/// the plain leftovers of a compressed repo, and leftovers that all
/// came from one of two indexes still need a select, as does a repo
/// whose other index listed nothing at all. A select only becomes
/// impossible when there's one repo to begin with, or when a repo
/// architecture has no cpu constraint to select on.
fn members_starlark(
    members: &Members,
    repo_arches: &[String],
) -> Result<Option<String>, buck_targets::Error> {
    if members.is_empty() {
        return Ok(None);
    }
    let render_list = |items: &BTreeSet<String>| -> Result<String, buck_targets::Error> {
        Ok(buck_targets::serde_starlark::to_string(&items)?
            .trim_end()
            .to_owned())
    };
    let every_repo: BTreeSet<String> = repo_arches.iter().cloned().collect();
    if every_repo.len() < 2
        || every_repo
            .iter()
            .chain(members.values().flatten())
            .any(|arch| cpu_constraint(arch).is_none())
    {
        return Ok(Some(render_list(&members.keys().cloned().collect())?));
    }
    let mut everywhere: BTreeSet<String> = BTreeSet::new();
    let mut by_repo: BTreeMap<Label, Vec<String>> = BTreeMap::new();
    for (nevra, observed_in) in members {
        if observed_in == &every_repo {
            everywhere.insert(nevra.clone());
        } else {
            for repo_arch in observed_in {
                by_repo
                    .entry(cpu_constraint(repo_arch).expect("checked above"))
                    .or_default()
                    .push(nevra.clone());
            }
        }
    }

    let mut parts: Vec<String> = Vec::new();
    if !everywhere.is_empty() {
        parts.push(render_list(&everywhere)?);
    }
    if !by_repo.is_empty() {
        let select = Select::Other {
            by_constraint: by_repo,
            default: Some(Box::new(Vec::new())),
        };
        parts.push(
            buck_targets::serde_starlark::to_string(&select)?
                .trim_end()
                .to_owned(),
        );
    }
    Ok(Some(parts.join(" + ")))
}

/// Indent every line of a rendered attribute expression after the
/// first by one level. `serde_starlark` renders a standalone value at
/// indent 0, but it is spliced in as an attribute value (indent 1), so
/// its entries belong at indent 2, its closing brackets at indent 1.
fn indent_attr_expr(expr: &str) -> String {
    let mut lines = expr.lines();
    let mut indented = lines.next().unwrap_or_default().to_owned();
    for line in lines {
        indented.push('\n');
        if !line.is_empty() {
            indented.push_str("    ");
            indented.push_str(line);
        }
    }
    indented
}

/// Render one `attrs` entry as a rule kwarg line: the JSON value
/// serialized to its Starlark literal form.
fn attrs_starlark(
    attrs: &BTreeMap<String, serde_json::Value>,
) -> Result<String, buck_targets::Error> {
    let mut out = String::new();
    for (key, value) in attrs {
        let expr = buck_targets::serde_starlark::to_string(value)?;
        out.push_str(&format!("    {key} = {},\n", indent_attr_expr(expr.trim())));
    }
    Ok(out)
}

/// Render a target struct with serde, then splice in the manually
/// rendered members attr (skipped by serde) when non-empty: the
/// compressed form when [`compress_members`] renders smaller,
/// otherwise the plain `members` list (see `members_starlark`).
/// `attrs` entries (skipped by serde so the struct still renders
/// as a rule call, flattened back in on deserialize) are spliced
/// in after the members attr.
fn render_target<T: Serialize>(
    target: &T,
    members: &Members,
    repo_arches: &[String],
    arch_names: &MemberArchNames,
    attrs: &BTreeMap<String, serde_json::Value>,
) -> Result<String, buck_targets::Error> {
    let rendered = buck_targets::serde_starlark::to_string(target)?;
    let extra_attrs = attrs_starlark(attrs)?;
    if members.is_empty() && extra_attrs.is_empty() {
        return Ok(rendered);
    }
    let members_attrs: Vec<(&str, String)> = if members.is_empty() {
        Vec::new()
    } else {
        let plain = members_starlark(members, repo_arches)?;
        // The compressed form brings its unrepresentable members along
        // as a plain list, so the size comparison has to count both.
        let compressed = members_compressed_starlark(members, arch_names)?
            .map(
                |(groups, leftover)| -> Result<Vec<(&str, String)>, buck_targets::Error> {
                    let mut attrs = Vec::new();
                    if let Some(plain) = members_starlark(&leftover, repo_arches)? {
                        attrs.push(("members", plain));
                    }
                    attrs.push(("members_compressed", groups));
                    Ok(attrs)
                },
            )
            .transpose()?;
        let rendered_len = |attrs: &[(&str, String)]| {
            attrs
                .iter()
                .map(|(attr, expr)| attr.len() + expr.len())
                .sum::<usize>()
        };
        match (plain, compressed) {
            (Some(p), Some(c)) if rendered_len(&c) < p.len() => c,
            (Some(p), _) => vec![("members", p)],
            (None, Some(c)) => c,
            (None, None) => Vec::new(),
        }
    };
    let body = rendered.trim_end();
    let Some(body) = body.strip_suffix(')') else {
        return Ok(rendered);
    };
    let mut out = String::from(body);
    for (attr, expr) in &members_attrs {
        out.push_str(&format!("    {attr} = {},\n", indent_attr_expr(expr)));
    }
    out.push_str(&extra_attrs);
    out.push_str(")\n");
    Ok(out)
}

impl buck_targets::ToStarlark for YumRepo {
    fn to_starlark(&self) -> Result<String, buck_targets::Error> {
        render_target(
            self,
            &self.members,
            &self.arches,
            &YUM_ARCH_NAMES,
            &self.attrs,
        )
    }
}

#[typetag::serde(name = "repo")]
impl BuckTarget for YumRepo {
    fn name(&self) -> &str {
        &self.name
    }

    fn loads(&self) -> Vec<Load> {
        vec![
            Load::builder()
                .bzl(
                    Label::new("antlir//antlir/antlir2/package_managers/yum:repo.bzl")
                        .expect("valid label"),
                )
                .symbol("repo")
                .build(),
        ]
    }
}

/// A `suite()` target from `//antlir/antlir2/package_managers/deb:suite.bzl`
/// rendered via `buck_targets`.
#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename = "suite")]
pub struct DebSuite {
    pub name: String,
    pub architectures: Vec<String>,
    pub archive_url: String,
    pub components: Vec<String>,
    pub distribution: String,
    pub inrelease_checksums: Checksums,
    /// `{name}_{version}_{arch}` identifiers of every package in the suite.
    /// The `suite()` rule downloads all of these (checksums from the
    /// Release-anchored package indexes) and exposes them as `packages`
    /// subtargets and in `DebSuiteInfo`.
    /// Rendered manually (see `render_target`: `members_compressed`
    /// when `compress_members` applies, else `members_starlark`), so
    /// serde skips it.
    #[serde(default, skip_serializing)]
    pub members: Members,
    #[serde(
        default,
        skip_serializing_if = "BTreeSet::is_empty",
        alias = "package_subtargets"
    )]
    pub package_aliases_subtargets: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_source: Option<Label>,
    #[serde_as(as = "SnapshotSettingsAs")]
    pub snapshot_settings: SnapshotSettings,
    pub visibility: Vec<String>,
    /// Extra rule attrs serialized verbatim into the generated
    /// target, from `SnapshottableInfo.attrs`. Keys are rule attr
    /// names; values are JSON values. The snapshotter does not
    /// interpret or store them. Skipped by serde so the struct
    /// still renders as a rule call; `render_target` splices the
    /// entries in. Flattened on deserialize so reading a generated
    /// file back keeps them.
    #[serde(default, skip_serializing, flatten)]
    pub attrs: BTreeMap<String, serde_json::Value>,
}

impl buck_targets::ToStarlark for DebSuite {
    fn to_starlark(&self) -> Result<String, buck_targets::Error> {
        render_target(
            self,
            &self.members,
            &self.architectures,
            &DEB_ARCH_NAMES,
            &self.attrs,
        )
    }
}

#[typetag::serde(name = "suite")]
impl BuckTarget for DebSuite {
    fn name(&self) -> &str {
        &self.name
    }

    fn loads(&self) -> Vec<Load> {
        vec![
            Load::builder()
                .bzl(
                    Label::new("antlir//antlir/antlir2/package_managers/deb:suite.bzl")
                        .expect("valid label"),
                )
                .symbol("suite")
                .build(),
        ]
    }
}

/// A `repo_set()` target naming the snapshotted target of every member
/// of a live repo set. Membership is kept per arch because that's how
/// prepare read it: a set's `select()` can put a repo on one arch only,
/// and the snapshot has to reproduce that rather than inferring it from
/// each repo's own arches.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename = "repo_set")]
pub struct YumRepoSet {
    pub name: String,
    /// Snapshot labels by arch (`x86_64`, `aarch64`). Rendered
    /// manually as `repos`, so serde skips it.
    #[serde(default, skip_serializing)]
    pub repos_by_arch: BTreeMap<String, BTreeSet<Label>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_source: Option<Label>,
    pub visibility: Vec<String>,
}

/// Render a snapshot set's `repos`: members every arch selected in the
/// plain list, the rest in a per-arch `select()` tail. A set that only
/// configured on one arch gets no plain list, and its `DEFAULT` branch
/// is empty so the set still analyzes elsewhere.
fn repos_starlark(
    repos_by_arch: &BTreeMap<String, BTreeSet<Label>>,
) -> Result<String, buck_targets::Error> {
    let constraints = [
        ("x86_64", "ovr_config//cpu:x86_64"),
        ("aarch64", "ovr_config//cpu:arm64"),
    ];
    let common: BTreeSet<Label> = match (repos_by_arch.get("x86_64"), repos_by_arch.get("aarch64"))
    {
        (Some(x86), Some(arm)) => x86.intersection(arm).cloned().collect(),
        _ => BTreeSet::new(),
    };
    let mut branches: BTreeMap<Label, Vec<Label>> = BTreeMap::new();
    for (arch, constraint) in constraints {
        if let Some(repos) = repos_by_arch.get(arch) {
            branches.insert(
                Label::new(constraint).expect("valid constraint"),
                repos.difference(&common).cloned().collect(),
            );
        }
    }
    let mut parts = Vec::new();
    if !common.is_empty() {
        parts.push(buck_targets::serde_starlark::to_string(
            &common.into_iter().collect::<Vec<_>>(),
        )?);
    }
    if branches.values().any(|repos| !repos.is_empty()) || parts.is_empty() {
        parts.push(buck_targets::serde_starlark::to_string(
            &Select::other_with_default(branches, Vec::<Label>::new()),
        )?);
    }
    Ok(parts.join(" + "))
}

impl buck_targets::ToStarlark for YumRepoSet {
    fn to_starlark(&self) -> Result<String, buck_targets::Error> {
        let rendered = buck_targets::serde_starlark::to_string(self)?;
        let body = rendered.trim_end();
        let Some(body) = body.strip_suffix(')') else {
            return Ok(rendered);
        };
        Ok(format!(
            "{body}    repos = {},\n)\n",
            indent_attr_expr(&repos_starlark(&self.repos_by_arch)?)
        ))
    }
}

#[typetag::serde(name = "repo_set")]
impl BuckTarget for YumRepoSet {
    fn name(&self) -> &str {
        &self.name
    }

    fn loads(&self) -> Vec<Load> {
        vec![
            Load::builder()
                .bzl(
                    Label::new("antlir//antlir/antlir2/package_managers/yum:repo.bzl")
                        .expect("valid label"),
                )
                .symbol("repo_set")
                .build(),
        ]
    }
}

/// A single buck target paired with the file it should be written to. This
/// replaces the old `BuckTargetDescriptor` which carried a raw starlark
/// snippet.
pub struct DescribedTarget {
    pub package_path: PathBuf,
    pub target: Box<dyn BuckTarget>,
}

/// Helper to build `RepomdChecksums` from a list of `(arch, arch_modifier,
/// checksums)` tuples. Always builds a `select()` even when checksums are
/// identical across arches – duplication is fine and simplifies logic.
pub fn make_repomd_checksums(
    entries: &[(&str, &str, &Checksums)],
) -> anyhow::Result<RepomdChecksums> {
    if entries.is_empty() {
        anyhow::bail!("no architectures found");
    }

    // Detect duplicate arch entries early (last-wins previously hid bugs)
    let mut seen_arches = BTreeSet::new();
    for (arch, _, _) in entries {
        if !seen_arches.insert(*arch) {
            anyhow::bail!("duplicate arch entry '{}'", arch);
        }
    }

    let mut x86_64: Option<Checksums> = None;
    let mut aarch64: Option<Checksums> = None;
    let mut other: BTreeMap<Label, Checksums> = BTreeMap::new();

    for (arch, modifier, cs) in entries {
        match *arch {
            "x86_64" => x86_64 = Some((*cs).clone()),
            "aarch64" => aarch64 = Some((*cs).clone()),
            _ => {
                let label = Label::new((*modifier).to_owned())
                    .map_err(|e| anyhow::anyhow!("invalid modifier {}: {}", modifier, e))?;
                if other.insert(label.clone(), (*cs).clone()).is_some() {
                    anyhow::bail!("duplicate modifier '{}'", modifier);
                }
            }
        }
    }

    if !other.is_empty() {
        // When custom arches exist, include x86_64/aarch64 if present, but avoid overwriting
        // an explicit custom entry that already uses the same label.
        if let Some(cs) = x86_64 {
            let lbl = Label::new("ovr_config//cpu:x86_64").expect("valid");
            other.entry(lbl).or_insert(cs);
        }
        if let Some(cs) = aarch64 {
            let lbl = Label::new("ovr_config//cpu:arm64").expect("valid");
            other.entry(lbl).or_insert(cs);
        }
        Ok(RepomdChecksums::Multi(Select::other(other)))
    } else {
        let sel = match (x86_64, aarch64) {
            (Some(x), Some(a)) => Select::arch().x86_64(x).aarch64(a).call(),
            (Some(x), None) => Select::arch().x86_64(x).call(),
            (None, Some(a)) => Select::arch().aarch64(a).call(),
            (None, None) => anyhow::bail!("no architectures for arch select"),
        }
        .map_err(|e| anyhow::anyhow!("invalid arch select: {}", e))?;
        Ok(RepomdChecksums::Multi(sel))
    }
}

#[cfg(test)]
mod tests {
    use buck_targets::ToStarlark as _;
    use hex_literal::hex;

    use super::*;

    fn settings() -> SnapshotSettings {
        SnapshotSettings {
            missing_package_behavior: MissingPackageBehavior::Fail,
            storage: storage_map(),
        }
    }

    fn storage_map() -> StorageDict {
        StorageDict {
            api_key: Some("key".to_owned()),
            bucket: Some("test".to_owned()),
            backend: Some("manifold".to_owned()),
            ..Default::default()
        }
    }

    /// The repository architectures whose repodata listed a package.
    fn observed_in(arches: &[&str]) -> BTreeSet<String> {
        arches.iter().map(|arch| arch.to_string()).collect()
    }

    /// Reference decoder mirroring `expand_members` in
    /// `//antlir/antlir2/package_managers/snapshot:members.bzl`:
    /// reconstruct the NEVRAs that repo's repodata listed (the empty
    /// string models a platform matching neither binary arch, which
    /// still sees the packages both repos listed).
    fn expand_for_test(
        groups: &BTreeMap<String, Vec<String>>,
        arch_names: &MemberArchNames,
        current_arch: &str,
    ) -> BTreeSet<String> {
        let spellings = [
            (arch_names.independent_suffix, 'a'),
            (arch_names.x86, 'x'),
            (arch_names.arm, 'r'),
        ];
        let mut out = BTreeSet::new();
        for (prefix, entries) in groups {
            for entry in entries {
                let (rest, membership) =
                    entry.split_once('|').expect("entry has membership letters");
                let stem = format!("{prefix}{rest}");
                for (spelling, letter) in spellings {
                    if (membership.contains(letter) && (letter == 'a' || spelling == current_arch))
                        || (letter == 'a'
                            && ((membership.contains('b') && current_arch == arch_names.x86)
                                || (membership.contains('c') && current_arch == arch_names.arm)))
                    {
                        out.insert(format!("{stem}_{spelling}"));
                    }
                }
            }
        }
        out
    }

    #[test]
    fn yum_repo_renders_with_single_checksums() {
        let cs = Checksums::new_sha256(hex!(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        ));
        let repo = YumRepo {
            name: "my-repo".to_owned(),
            arches: vec!["x86_64".to_owned(), "aarch64".to_owned()],
            baseurl: "https://example.com/{arch}/".to_owned(),
            members: BTreeMap::new(),
            package_aliases_subtargets: BTreeSet::new(),
            repomd_checksums: RepomdChecksums::Single(cs),
            snapshot_source: None,
            snapshot_settings: settings(),
            visibility: vec!["PUBLIC".to_owned()],
            attrs: BTreeMap::from([(
                "gpg_keys".to_owned(),
                serde_json::json!([
                    "fbcode//antlir/rpm/facebook:fb_repo_gpg_keys/RPM-GPG-KEY-Test"
                ]),
            )]),
        };
        let starlark = repo.to_starlark().expect("renders");
        assert!(starlark.contains("repo("), "should be repo rule");
        assert!(
            starlark.contains(
                "gpg_keys = [\"fbcode//antlir/rpm/facebook:fb_repo_gpg_keys/RPM-GPG-KEY-Test\"]"
            ),
            "attrs gpg keys should serialize into the generated target: {starlark}"
        );
        assert!(starlark.contains("name = \"my-repo\""), "name");
        assert!(starlark.contains("arches = ["), "arches");
        assert!(starlark.contains("baseurl ="), "baseurl");
        assert!(
            starlark.contains("repomd_checksums ="),
            "checksums should be repomd_checksums: {starlark}"
        );
        assert!(
            starlark.contains(&"a".repeat(64)),
            "checksum value should be hex encoded"
        );
        // Must be dict, not Checksums() constructor – custom Serialize in
        // snapshot_common::Checksums makes it a dict.
        assert!(
            !starlark.contains("Checksums("),
            "should serialize as dict, not Checksums(): {starlark}"
        );
        assert!(starlark.contains("snapshot_settings ="), "settings");
        assert!(
            starlark.contains("snapshot_settings = {"),
            "settings render as a dict: {starlark}"
        );
        assert!(
            !starlark.contains("SnapshotSettings("),
            "settings must not render as a constructor call: {starlark}"
        );
        assert!(
            !starlark.contains("missing_package_behavior"),
            "default behavior is omitted: {starlark}"
        );
        // members and package_aliases_subtargets should be omitted when empty
        assert!(
            !starlark.contains("package_aliases_subtargets"),
            "empty subtargets should be omitted"
        );
        assert!(
            !starlark.contains("members"),
            "empty members should be omitted"
        );
    }

    #[test]
    fn yum_repo_renders_ignore_missing_behavior() {
        let mut settings = settings();
        settings.missing_package_behavior = MissingPackageBehavior::Ignore;
        let repo = YumRepo {
            name: "my-repo".to_owned(),
            arches: vec!["x86_64".to_owned()],
            baseurl: "https://example.com/{arch}/".to_owned(),
            members: BTreeMap::new(),
            package_aliases_subtargets: BTreeSet::new(),
            repomd_checksums: RepomdChecksums::Single(Checksums::new_sha256(hex!(
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            ))),
            snapshot_source: None,
            snapshot_settings: settings,
            visibility: vec!["PUBLIC".to_owned()],
            attrs: BTreeMap::new(),
        };
        let starlark = repo.to_starlark().expect("renders");
        assert!(
            starlark.contains("missing_package_behavior"),
            "behavior key renders: {starlark}"
        );
        assert!(
            starlark.contains("\"ignore\""),
            "behavior renders kebab-case: {starlark}"
        );
        assert!(
            starlark.contains("snapshot_settings = {"),
            "settings render as a dict: {starlark}"
        );
        assert!(
            !starlark.contains("SnapshotSettings("),
            "settings must not render as a constructor call: {starlark}"
        );
    }

    #[test]
    fn yum_repo_attrs_round_trip_through_json() {
        // The JSON shape `load_targets.bxl` emits for a generated
        // target: rule attrs at top level, with extra attrs as
        // additional keys. Flattened deserialize must capture them
        // back into `attrs` so a read-back target re-renders them.
        let wire = serde_json::json!({
            "name": "my-repo",
            "arches": ["x86_64"],
            "baseurl": "https://example.com/{arch}/",
            "repomd_checksums": {"sha256": "a".repeat(64)},
            "snapshot_settings": {"storage": {
                "type": "manifold",
                "copy_obj_src_key": [
                    "tree/prod/latest/yum/x/{filename}",
                    "tree/prod/latest/removed/yum/x/{filename}",
                ],
            }},
            "visibility": ["PUBLIC"],
            "gpg_keys": ["fbcode//antlir/rpm/facebook:fb_repo_gpg_keys/RPM-GPG-KEY-Test"],
        });
        let repo: YumRepo = serde_json::from_value(wire).expect("deserializes");
        assert_eq!(
            repo.attrs.get("gpg_keys"),
            Some(&serde_json::json!([
                "fbcode//antlir/rpm/facebook:fb_repo_gpg_keys/RPM-GPG-KEY-Test"
            ])),
            "extra keys land in attrs"
        );
        assert_eq!(
            repo.snapshot_settings.storage.copy_obj_src_key,
            [
                "tree/prod/latest/yum/x/{filename}",
                "tree/prod/latest/removed/yum/x/{filename}",
            ],
            "copy sources keep their order through the round trip"
        );
        let starlark = repo.to_starlark().expect("renders");
        assert!(
            starlark.contains("\"copy_obj_src_key\": ["),
            "copy sources render as a list: {starlark}"
        );
        assert!(
            !starlark.contains("StorageDict("),
            "storage renders as a dict, not a constructor: {starlark}"
        );
        assert!(
            starlark.contains(
                "gpg_keys = [\"fbcode//antlir/rpm/facebook:fb_repo_gpg_keys/RPM-GPG-KEY-Test\"]"
            ),
            "read-back target re-renders attrs: {starlark}"
        );
    }

    #[test]
    fn yum_repo_renders_with_select_checksums() {
        let c1 = Checksums::new_sha256(hex!(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        ));
        let c2 = Checksums::new_sha256(hex!(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        ));
        let repomd = make_repomd_checksums(&[
            ("aarch64", "ovr_config//cpu:arm64", &c1),
            ("x86_64", "ovr_config//cpu:x86_64", &c2),
        ])
        .expect("make");

        let mut subtargets = BTreeSet::new();
        subtargets.insert("basesystem".to_owned());
        let mut members = BTreeMap::new();
        members.insert(
            "basesystem_0:11-13.el9_noarch".to_owned(),
            observed_in(&["aarch64", "x86_64"]),
        );
        let repo = YumRepo {
            name: "my-repo".to_owned(),
            arches: vec!["aarch64".to_owned(), "x86_64".to_owned()],
            baseurl: "https://example.com/{arch}/".to_owned(),
            members,
            package_aliases_subtargets: subtargets,
            repomd_checksums: repomd,
            snapshot_source: None,
            snapshot_settings: settings(),
            visibility: vec!["PUBLIC".to_owned()],
            attrs: BTreeMap::new(),
        };
        let starlark = repo.to_starlark().expect("renders");
        assert!(starlark.contains("select("), "should be select");
        assert!(starlark.contains("ovr_config//cpu:arm64"), "arm64 key");
        assert!(starlark.contains("ovr_config//cpu:x86_64"), "x86 key");
        assert!(starlark.contains(&"a".repeat(64)), "aaa hex");
        assert!(starlark.contains(&"b".repeat(64)), "bbb hex");
        assert!(
            starlark.contains("package_aliases_subtargets"),
            "subtargets: {starlark}"
        );
        assert!(starlark.contains("members = ["), "members: {starlark}");
        assert!(
            starlark.contains("basesystem_0:11-13.el9_noarch"),
            "member nevra: {starlark}"
        );
        assert!(
            starlark.contains("repomd_checksums ="),
            "should be repomd_checksums: {starlark}"
        );
        assert!(
            !starlark.contains("Checksums("),
            "should not contain Checksums() constructor: {starlark}"
        );
    }

    #[test]
    fn deb_suite_renders() {
        let cs = Checksums::new_sha256(hex!(
            "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
        ));
        let suite = DebSuite {
            name: "trixie".to_owned(),
            architectures: vec!["amd64".to_owned()],
            archive_url: "https://example.com/archive".to_owned(),
            components: vec!["main".to_owned()],
            distribution: "trixie".to_owned(),
            inrelease_checksums: cs,
            members: BTreeMap::from([("bash_5.2-5_amd64".to_owned(), observed_in(&["amd64"]))]),
            package_aliases_subtargets: BTreeSet::new(),
            snapshot_source: None,
            snapshot_settings: settings(),
            visibility: vec!["PUBLIC".to_owned()],
            attrs: BTreeMap::from([("extra_note".to_owned(), serde_json::json!("from attrs"))]),
        };
        let starlark = suite.to_starlark().expect("renders");
        assert!(starlark.contains("suite("), "suite rule");
        assert!(starlark.contains("archive_url ="), "archive_url");
        assert!(
            starlark.contains("extra_note = \"from attrs\""),
            "attrs should serialize into the generated target: {starlark}"
        );
        assert!(
            starlark.contains("deadbeef"),
            "checksum should contain the hex pattern"
        );
        assert!(
            starlark.contains("inrelease_checksums ="),
            "should be inrelease_checksums: {starlark}"
        );
        assert!(
            !starlark.contains("Checksums("),
            "should serialize checksums as dict, not Checksums(): {starlark}"
        );
        assert!(
            starlark.contains("bash_5.2-5_amd64"),
            "members should be rendered: {starlark}"
        );
        assert!(
            !starlark.contains("package_aliases_subtargets"),
            "empty aliases should be omitted: {starlark}"
        );
    }

    #[test]
    fn members_dedupe_across_arches() {
        let cs = Checksums::new_sha256(hex!(
            "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
        ));
        let suite = DebSuite {
            name: "trixie".to_owned(),
            architectures: vec!["amd64".to_owned(), "arm64".to_owned()],
            archive_url: "https://example.com/archive".to_owned(),
            components: vec!["main".to_owned()],
            distribution: "trixie".to_owned(),
            inrelease_checksums: cs,
            members: BTreeMap::from([
                ("bash_5.2-5_amd64".to_owned(), observed_in(&["amd64"])),
                ("bash_5.2-5_arm64".to_owned(), observed_in(&["arm64"])),
                ("data_1.0_all".to_owned(), observed_in(&["amd64", "arm64"])),
                ("onlyx_1.0_amd64".to_owned(), observed_in(&["amd64"])),
            ]),
            package_aliases_subtargets: BTreeSet::new(),
            snapshot_source: None,
            snapshot_settings: settings(),
            visibility: vec!["PUBLIC".to_owned()],
            attrs: BTreeMap::new(),
        };
        let starlark = suite.to_starlark().expect("renders");
        // Both binary arches present: members render compressed, with
        // each stem stored once, and expand back to the same NEVRAs
        // per arch as the plain rendering would select.
        assert!(
            starlark.contains("members_compressed = {"),
            "members should be compressed: {starlark}"
        );
        assert!(
            !starlark.contains("bash_5.2-5_amd64"),
            "full nevras should not appear: {starlark}"
        );
        let groups = compress_members(&suite.members, &DEB_ARCH_NAMES)
            .expect("compressible")
            .groups;
        for current in ["amd64", "arm64", ""] {
            // That repo's members, or the packages both repos listed
            // when the platform matches neither.
            let expected: BTreeSet<String> = suite
                .members
                .iter()
                .filter(|(_, observed_in)| observed_in.contains(current) || observed_in.len() == 2)
                .map(|(n, _)| n.clone())
                .collect();
            assert_eq!(
                expand_for_test(&groups, &DEB_ARCH_NAMES, current),
                expected,
                "expansion for arch '{current}'"
            );
        }
    }

    #[test]
    fn members_are_indented_as_an_attribute_value() {
        let cs = Checksums::new_sha256(hex!(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        ));
        // Enough members that serde_starlark renders the grouped dict
        // multi-line rather than inlining it.
        let mut members = BTreeMap::from([
            ("bash_5.2-5_x86_64".to_owned(), observed_in(&["x86_64"])),
            ("bash_5.2-5_aarch64".to_owned(), observed_in(&["aarch64"])),
        ]);
        for i in 0..200 {
            members.insert(
                format!("data-{i}_1.0_noarch"),
                observed_in(&["aarch64", "x86_64"]),
            );
        }
        let repo = YumRepo {
            name: "my-repo".to_owned(),
            arches: vec!["aarch64".to_owned(), "x86_64".to_owned()],
            baseurl: "https://example.com/{arch}/".to_owned(),
            members,
            package_aliases_subtargets: BTreeSet::new(),
            repomd_checksums: RepomdChecksums::Single(cs),
            snapshot_source: None,
            snapshot_settings: settings(),
            visibility: vec!["PUBLIC".to_owned()],
            attrs: BTreeMap::from([
                (
                    "dnf_conf".to_owned(),
                    serde_json::json!({"module_hotfixes": "1"}),
                ),
                (
                    "gpg_keys".to_owned(),
                    serde_json::json!([
                        "fbcode//antlir/rpm/facebook:fb_repo_gpg_keys/RPM-GPG-KEY-One",
                        "fbcode//antlir/rpm/facebook:fb_repo_gpg_keys/RPM-GPG-KEY-Two",
                    ]),
                ),
            ]),
        };
        let starlark = repo.to_starlark().expect("renders");
        // Compressed groups sit at indent 2 and the dict closes at
        // indent 1, like any other attribute value. The `data-`
        // family (200 stems) is factored out as its own group.
        assert!(
            starlark.contains("    members_compressed = {\n        \""),
            "compressed members indentation: {starlark}"
        );
        assert!(
            starlark.contains("\"data-\": ["),
            "family group should be factored out: {starlark}"
        );
        assert!(
            starlark.contains("    },\n    dnf_conf = {\n        \"module_hotfixes\": \"1\",\n    },\n    gpg_keys = [\n        \""),
            "spliced attrs indentation: {starlark}"
        );
        assert!(
            starlark.ends_with("    ],\n)\n"),
            "attrs and target closing indentation: {starlark}"
        );
        let groups = compress_members(&repo.members, &YUM_ARCH_NAMES)
            .expect("compressible")
            .groups;
        assert_eq!(
            expand_for_test(&groups, &YUM_ARCH_NAMES, "x86_64"),
            repo.members
                .iter()
                .filter(|(_, observed_in)| observed_in.contains("x86_64"))
                .map(|(n, _)| n.clone())
                .collect::<BTreeSet<_>>(),
            "x86_64 expansion"
        );
    }

    #[test]
    fn yum_members_compress_x86_64() {
        // The x86_64 suffix contains an underscore of its own, so
        // compression matches whole suffixes rather than splitting a
        // NEVRA at its last underscore.
        let members = BTreeMap::from([
            ("bash_5.2-5_x86_64".to_owned(), observed_in(&["x86_64"])),
            ("bash_5.2-5_aarch64".to_owned(), observed_in(&["aarch64"])),
            (
                "onlyarm_1.0-1_aarch64".to_owned(),
                observed_in(&["aarch64"]),
            ),
        ]);
        let groups = compress_members(&members, &YUM_ARCH_NAMES)
            .expect("compressible")
            .groups;
        // The stem shared by both binary arches is stored once.
        assert_eq!(
            groups.values().map(Vec::len).sum::<usize>(),
            2,
            "stems stored once: {groups:?}"
        );
        assert_eq!(
            expand_for_test(&groups, &YUM_ARCH_NAMES, "x86_64"),
            BTreeSet::from(["bash_5.2-5_x86_64".to_owned()]),
            "x86_64 expansion"
        );
        assert_eq!(
            expand_for_test(&groups, &YUM_ARCH_NAMES, "aarch64"),
            BTreeSet::from([
                "bash_5.2-5_aarch64".to_owned(),
                "onlyarm_1.0-1_aarch64".to_owned(),
            ]),
            "aarch64 expansion"
        );
    }

    #[test]
    fn compressed_members_round_trip_across_groups() {
        // A large family is factored into its own prefix group; the
        // longest shared prefix wins over shorter ones.
        let mut members = BTreeMap::new();
        for i in 0..200 {
            for arch in ["amd64", "arm64"] {
                members.insert(
                    format!("asterisk-core-sounds-en-{:03}_1.0-1_{arch}", i),
                    observed_in(&[arch]),
                );
            }
        }
        members.insert(
            "zz-data_1.0-1_all".to_owned(),
            observed_in(&["amd64", "arm64"]),
        );
        let groups = compress_members(&members, &DEB_ARCH_NAMES)
            .expect("compressible")
            .groups;
        let family = groups
            .get("asterisk-core-sounds-en-")
            .expect("family group should exist");
        assert_eq!(family.len(), 200, "family entries: {family:?}");
        assert!(
            family.iter().all(|e| e.ends_with("|xr")),
            "entries listed by both repos carry xr: {family:?}"
        );
        assert!(
            groups
                .get("")
                .expect("ungrouped bucket")
                .contains(&"zz-data_1.0-1|a".to_owned()),
            "ungrouped stem stays whole: {groups:?}"
        );
        for current in ["amd64", "arm64"] {
            let expected: BTreeSet<String> = members
                .iter()
                .filter(|(_, observed_in)| observed_in.contains(current))
                .map(|(n, _)| n.clone())
                .collect();
            assert_eq!(
                expand_for_test(&groups, &DEB_ARCH_NAMES, current),
                expected,
                "expansion for {current}"
            );
        }
        // Compressed rendering must actually shrink the plain one.
        let plain = members_starlark(&members, &["amd64".to_owned(), "arm64".to_owned()])
            .expect("renders")
            .expect("non-empty");
        let compressed = members_compressed_starlark(&members, &DEB_ARCH_NAMES)
            .expect("renders")
            .expect("compressed");
        assert!(
            compressed.0.len() < plain.len(),
            "compressed {} should beat plain {}",
            compressed.0.len(),
            plain.len()
        );
    }

    #[test]
    fn compress_members_dissolves_small_groups() {
        // `arctica-` is shared by 5 stems, but 4 of them prefer the
        // longer `arctica-session-` prefix, leaving `arctica-` with a
        // single entry. Factoring out a prefix for one stem saves
        // nothing, so the group is dissolved into the `""` bucket.
        let mut members = BTreeMap::new();
        members.insert(
            "arctica-greeter_1.0_amd64".to_owned(),
            observed_in(&["amd64"]),
        );
        for name in ["alpha", "beta", "gamma", "delta"] {
            members.insert(
                format!("arctica-session-{name}_1.0_amd64"),
                observed_in(&["amd64"]),
            );
        }
        let groups = compress_members(&members, &DEB_ARCH_NAMES)
            .expect("compressible")
            .groups;
        assert!(
            !groups.contains_key("arctica-"),
            "single-entry group should be dissolved: {groups:?}"
        );
        assert_eq!(
            groups.get("arctica-session-").map(Vec::len),
            Some(4),
            "full group survives: {groups:?}"
        );
        assert!(
            groups
                .get("")
                .expect("ungrouped bucket")
                .contains(&"arctica-greeter_1.0|x".to_owned()),
            "dissolved stem stays whole: {groups:?}"
        );
        assert_eq!(
            expand_for_test(&groups, &DEB_ARCH_NAMES, "amd64"),
            members.keys().cloned().collect::<BTreeSet<_>>(),
            "expansion still complete"
        );
    }

    #[test]
    fn compress_members_groups_versions_of_one_package() {
        // The shape that made a version-heavy repo render badly: many versions of
        // each package, where the only `-`-terminated prefix on offer
        // was often `acme-` and a name like `wobble` didn't have one at
        // all. Underscores sit on both sides of the boundary, too.
        let mut members = BTreeMap::new();
        for i in 0..20 {
            for name in [
                "wobble",
                "acme-widget",
                "acme-widget-debuginfo",
                "acme-gadget_snake_case_worker",
            ] {
                members.insert(
                    format!("{name}_0:202612{i:02}-010000_aarch64"),
                    observed_in(&["aarch64"]),
                );
            }
            // A version with underscores of its own must not split the
            // package into one group per date.
            members.insert(
                format!("acme-clock_0:202612{i:02}_060054_abcdef012345-1.example_aarch64"),
                observed_in(&["aarch64"]),
            );
        }
        let groups = compress_members(&members, &YUM_ARCH_NAMES)
            .expect("compressible")
            .groups;
        for prefix in [
            "wobble_0:",
            "acme-widget_0:",
            "acme-widget-debuginfo_0:",
            "acme-gadget_snake_case_worker_0:",
            "acme-clock_0:",
        ] {
            assert_eq!(
                groups.get(prefix).map(Vec::len),
                Some(20),
                "{prefix} should hold every version: {:?}",
                groups.keys().collect::<Vec<_>>()
            );
        }
        assert!(
            !groups.contains_key(""),
            "nothing should be left ungrouped: {:?}",
            groups.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            expand_for_test(&groups, &YUM_ARCH_NAMES, "aarch64"),
            members.keys().cloned().collect::<BTreeSet<_>>(),
            "expansion still complete"
        );
    }

    #[test]
    fn stem_prefixes_find_the_name_boundary() {
        assert_eq!(
            stem_prefixes("wobble_0:20261216-101513"),
            ["wobble_", "wobble_0:"],
            "a name without a dash still has candidates"
        );
        assert_eq!(
            stem_prefixes("acme-gadget_snake_case_worker_0:20261216-1"),
            [
                "acme-",
                "acme-gadget_snake_case_worker_",
                "acme-gadget_snake_case_worker_0:",
            ],
            "underscores in the name don't end it early"
        );
        assert_eq!(
            stem_prefixes("acme-clock_0:20261027_060054_abcdef012345-1.example"),
            ["acme-", "acme-clock_", "acme-clock_0:"],
            "underscores in the version don't extend the name"
        );
        assert_eq!(
            stem_prefixes("libfoo-bar_1.0-1"),
            ["libfoo-", "libfoo-bar_"],
            "no epoch means the first underscore ends the name"
        );
        assert_eq!(
            stem_prefixes("bash_5:5.2-5"),
            ["bash_", "bash_5:"],
            "a deb epoch works the same way"
        );
    }

    #[test]
    fn compress_members_dissolved_groups_fall_back() {
        // `acme-cloud-` is shared by plenty of stems, but almost all of
        // them prefer their own package group, leaving three probe
        // versions behind. Those three still belong under `acme-` rather
        // than in the ungrouped bucket.
        let mut members = BTreeMap::new();
        for i in 0..20 {
            members.insert(
                format!("acme-cloud-agent_0:{i}-1_aarch64"),
                observed_in(&["aarch64"]),
            );
            members.insert(
                format!("acme-widget_0:{i}-1_aarch64"),
                observed_in(&["aarch64"]),
            );
        }
        for i in 0..3 {
            members.insert(
                format!("acme-cloud-probes_0:{i}-1_aarch64"),
                observed_in(&["aarch64"]),
            );
        }
        for i in 0..3 {
            members.insert(
                format!("acme-lonely-{i}_0:1-1_aarch64"),
                observed_in(&["aarch64"]),
            );
        }
        let groups = compress_members(&members, &YUM_ARCH_NAMES)
            .expect("compressible")
            .groups;
        assert!(
            !groups.contains_key("acme-cloud-"),
            "the leftovers alone don't make a group: {:?}",
            groups.keys().collect::<Vec<_>>()
        );
        let family = groups.get("acme-").expect("shared family group");
        assert!(
            family
                .iter()
                .filter(|e| e.starts_with("cloud-probes_"))
                .count()
                == 3,
            "dissolved stems fall back to acme-: {family:?}"
        );
        assert_eq!(
            expand_for_test(&groups, &YUM_ARCH_NAMES, "aarch64"),
            members.keys().cloned().collect::<BTreeSet<_>>(),
            "expansion still complete"
        );
    }

    #[test]
    fn repo_set_renders_snapshotted_members_per_arch() {
        let label = |name: &str| {
            Label::new(format!(
                "fbcode//bot_generated/antlir/snapshot/yum/{name}:{name}"
            ))
            .expect("valid label")
        };
        let set = YumRepoSet {
            name: "acme10-extra".to_owned(),
            repos_by_arch: BTreeMap::from([
                (
                    "x86_64".to_owned(),
                    BTreeSet::from([label("shared"), label("x86-only")]),
                ),
                (
                    "aarch64".to_owned(),
                    BTreeSet::from([label("shared"), label("arm-only")]),
                ),
            ]),
            snapshot_source: Some(
                Label::new("fbcode//example/repo_sets:acme10-extra").expect("valid label"),
            ),
            visibility: vec!["PUBLIC".to_owned()],
        };
        let starlark = set.to_starlark().expect("renders");
        assert!(
            starlark.starts_with("repo_set(\n"),
            "renders as the rule: {starlark}"
        );
        assert_eq!(
            starlark.matches("yum/shared:shared").count(),
            1,
            "a member every arch selected belongs in the plain list: {starlark}"
        );
        for expected in [
            "ovr_config//cpu:x86_64",
            "ovr_config//cpu:arm64",
            "yum/x86-only:x86-only",
            "yum/arm-only:arm-only",
            "snapshot_source = \"fbcode//example/repo_sets:acme10-extra\"",
        ] {
            assert!(
                starlark.contains(expected),
                "missing {expected}: {starlark}"
            );
        }
    }

    #[test]
    fn repo_set_on_one_arch_analyzes_elsewhere() {
        let set = YumRepoSet {
            name: "arm-only".to_owned(),
            repos_by_arch: BTreeMap::from([(
                "aarch64".to_owned(),
                BTreeSet::from([Label::new("fbcode//bot_generated/antlir/snapshot/yum/a:a")
                    .expect("valid label")]),
            )]),
            snapshot_source: None,
            visibility: vec!["PUBLIC".to_owned()],
        };
        let starlark = set.to_starlark().expect("renders");
        assert!(
            starlark.contains("DEFAULT"),
            "an empty default keeps the set analyzable off arm64: {starlark}"
        );
        assert!(
            !starlark.contains("x86_64"),
            "no branch claims repos that arch didn't select: {starlark}"
        );
    }

    #[test]
    fn compress_members_falls_back() {
        // Single binary arch compresses like any other representable
        // set (this is what lets single-arch suites such as noble
        // shrink); `render_target` decides plain-vs-compressed by
        // rendered size, not here.
        let single = BTreeMap::from([
            ("bash_5.2-5_amd64".to_owned(), observed_in(&["amd64"])),
            ("data_1.0_all".to_owned(), observed_in(&["amd64"])),
        ]);
        let groups = compress_members(&single, &DEB_ARCH_NAMES)
            .expect("compressible")
            .groups;
        assert_eq!(
            expand_for_test(&groups, &DEB_ARCH_NAMES, "amd64"),
            single.keys().cloned().collect::<BTreeSet<_>>(),
            "single-arch expansion"
        );
        assert_eq!(
            expand_for_test(&groups, &DEB_ARCH_NAMES, "arm64"),
            BTreeSet::new(),
            "no arm repo listed anything, arch-independent packages included"
        );
        // A member whose membership the letters can't name stays plain
        // on its own, rather than taking the whole repo down with it.
        // An x86_64 repo listing a few i386 packages is the real case.
        let mut mixed = BTreeMap::new();
        for i in 0..20 {
            mixed.insert(
                format!("acme-widget_0:{i}-1_x86_64"),
                observed_in(&["x86_64"]),
            );
        }
        mixed.insert(
            "acme-legacy_0:1-1_i386".to_owned(),
            observed_in(&["x86_64"]),
        );
        mixed.insert("acme-older_0:1-1_i686".to_owned(), observed_in(&["x86_64"]));
        mixed.insert("ba|sh_0:1-1_x86_64".to_owned(), observed_in(&["x86_64"]));
        let compressed = compress_members(&mixed, &YUM_ARCH_NAMES).expect("mostly compressible");
        assert_eq!(
            compressed.groups.get("acme-widget_0:").map(Vec::len),
            Some(20),
            "the ordinary members still group under their package"
        );
        assert_eq!(
            compressed.plain.keys().collect::<Vec<_>>(),
            [
                "acme-legacy_0:1-1_i386",
                "acme-older_0:1-1_i686",
                "ba|sh_0:1-1_x86_64",
            ],
            "only the members no letter names exactly stay plain"
        );
        let repo = YumRepo {
            name: "acme".to_owned(),
            arches: vec!["x86_64".to_owned()],
            baseurl: "https://example.com/{arch}/".to_owned(),
            members: mixed,
            package_aliases_subtargets: BTreeSet::new(),
            repomd_checksums: RepomdChecksums::Single(Checksums::new_sha256(hex!(
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            ))),
            snapshot_source: None,
            snapshot_settings: settings(),
            visibility: vec!["PUBLIC".to_owned()],
            attrs: BTreeMap::new(),
        };
        let starlark = repo.to_starlark().expect("renders");
        assert!(
            starlark.contains("members_compressed = {")
                && starlark.contains("\"acme-legacy_0:1-1_i386\""),
            "both forms render together: {starlark}"
        );
        // Nothing a letter can name at all still means no compressed form.
        assert_eq!(compress_members(&compressed.plain, &YUM_ARCH_NAMES), None);
    }

    #[test]
    fn package_aliases_subtargets_sorted() {
        // BTreeSet should sort
        let mut set = BTreeSet::new();
        set.insert("zebra".to_owned());
        set.insert("alpha".to_owned());
        set.insert("middle".to_owned());
        let cs = Checksums::new_sha256(hex!(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        ));
        let repo = YumRepo {
            name: "test".to_owned(),
            arches: vec!["x86_64".to_owned()],
            baseurl: "https://example.com/{arch}/".to_owned(),
            members: BTreeMap::new(),
            package_aliases_subtargets: set,
            repomd_checksums: RepomdChecksums::Single(cs),
            snapshot_source: None,
            snapshot_settings: settings(),
            visibility: vec!["PUBLIC".to_owned()],
            attrs: BTreeMap::new(),
        };
        let starlark = repo.to_starlark().expect("renders");
        let alpha_pos = starlark.find("alpha").expect("alpha");
        let middle_pos = starlark.find("middle").expect("middle");
        let zebra_pos = starlark.find("zebra").expect("zebra");
        assert!(alpha_pos < middle_pos && middle_pos < zebra_pos, "sorted");
    }

    #[test]
    fn repomd_does_not_collapse_when_same() {
        // Same checksums across arches should still produce a select() – the
        // duplication is acceptable and simplifies the code.
        let c = Checksums::new_sha256(hex!(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        ));
        let repomd = make_repomd_checksums(&[
            ("aarch64", "ovr_config//cpu:arm64", &c),
            ("x86_64", "ovr_config//cpu:x86_64", &c),
        ])
        .expect("make");
        match repomd {
            RepomdChecksums::Single(_) => panic!("should not collapse to single"),
            RepomdChecksums::Multi(select) => {
                // Should contain both arches – use serde_starlark directly
                // since Select implements Serialize as select({...}) but not
                // ToStarlark.
                let rendered = buck_targets::serde_starlark::to_string(&select).expect("renders");
                assert!(rendered.contains("arm64"));
                assert!(rendered.contains("x86_64"));
            }
        }
    }

    #[test]
    fn duplicate_arch_bails() {
        let c = Checksums::new_sha256(hex!(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        ));
        let err = make_repomd_checksums(&[
            ("x86_64", "ovr_config//cpu:x86_64", &c),
            ("x86_64", "ovr_config//cpu:x86_64", &c),
        ])
        .expect_err("duplicate arch should bail");
        assert!(err.to_string().contains("duplicate"));
    }
    #[test]
    fn arch_independent_member_keeps_its_repository_arch() {
        let members = BTreeMap::from([
            (
                "iptables-services_0:1_noarch".to_owned(),
                observed_in(&["aarch64"]),
            ),
            (
                "shared_0:1_noarch".to_owned(),
                observed_in(&["aarch64", "x86_64"]),
            ),
        ]);
        let groups = compress_members(&members, &YUM_ARCH_NAMES)
            .expect("compressible")
            .groups;
        assert_eq!(
            expand_for_test(&groups, &YUM_ARCH_NAMES, "x86_64"),
            BTreeSet::from(["shared_0:1_noarch".to_owned()]),
        );
        assert_eq!(
            expand_for_test(&groups, &YUM_ARCH_NAMES, "aarch64").len(),
            2
        );
        let plain = members_starlark(&members, &["aarch64".to_owned(), "x86_64".to_owned()])
            .expect("renders")
            .expect("plain members");
        assert!(plain.contains("ovr_config//cpu:arm64"), "{plain}");
    }

    #[test]
    fn members_follow_observed_repodata_membership() {
        // Real repodata doesn't sort itself by the arch at the end of
        // a NEVRA. CentOS x86_64 indexes carry i686 multilib, hashicorp's
        // x86_64 index carries i386 and armv7hl builds, and microsoft
        // publishes one shared index listing both arches' packages and
        // `src` for everyone. The snapshotter saw which index listed
        // each package, and that observation is the only input here.
        let members = BTreeMap::from([
            ("acme_0:1-1_aarch64".to_owned(), observed_in(&["aarch64"])),
            ("acme_0:1-1_i686".to_owned(), observed_in(&["x86_64"])),
            ("acme_0:1-1_x86_64".to_owned(), observed_in(&["x86_64"])),
            ("data_0:1-1_noarch".to_owned(), observed_in(&["aarch64"])),
            (
                "shared_0:1-1_src".to_owned(),
                observed_in(&["aarch64", "x86_64"]),
            ),
            (
                "shared_0:1-1_x86_64".to_owned(),
                observed_in(&["aarch64", "x86_64"]),
            ),
            ("stray_0:1-1_aarch64".to_owned(), observed_in(&["x86_64"])),
            ("vendor_0:1-1_armv7hl".to_owned(), observed_in(&["x86_64"])),
        ]);
        let repo_arches = ["aarch64".to_owned(), "x86_64".to_owned()];

        let plain = members_starlark(&members, &repo_arches)
            .expect("renders")
            .expect("plain members");
        let (unconditional, select) = plain
            .split_once("select(")
            .unwrap_or_else(|| panic!("plain members select by membership: {plain}"));
        for nevra in ["shared_0:1-1_src", "shared_0:1-1_x86_64"] {
            assert!(
                unconditional.contains(nevra),
                "a package both indexes listed stays unconditional: {plain}"
            );
        }
        let branch = |constraint: &str| {
            let start = select
                .find(constraint)
                .unwrap_or_else(|| panic!("missing {constraint} branch: {plain}"));
            let rest = &select[start + constraint.len()..];
            let end = ["ovr_config//cpu:", "\"DEFAULT\""]
                .into_iter()
                .filter_map(|next| rest.find(next))
                .min()
                .unwrap_or(rest.len());
            &rest[..end]
        };
        let x86 = branch("ovr_config//cpu:x86_64");
        for nevra in [
            "acme_0:1-1_i686",
            "acme_0:1-1_x86_64",
            "stray_0:1-1_aarch64",
            "vendor_0:1-1_armv7hl",
        ] {
            assert!(x86.contains(nevra), "x86 repodata listed {nevra}: {plain}");
        }
        let arm = branch("ovr_config//cpu:arm64");
        for nevra in ["acme_0:1-1_aarch64", "data_0:1-1_noarch"] {
            assert!(arm.contains(nevra), "arm repodata listed {nevra}: {plain}");
        }
        assert!(
            !arm.contains("i686") && !x86.contains("data_0:1-1_noarch"),
            "no branch claims a package its repodata didn't list: {plain}"
        );

        // No letter names the stray or the shared x86 package exactly:
        // `r` would invent the first on arm, and `x` would drop the
        // second from arm. Both stay plain.
        let compressed = compress_members(&members, &YUM_ARCH_NAMES).expect("compressible");
        for nevra in ["stray_0:1-1_aarch64", "shared_0:1-1_x86_64"] {
            assert!(
                compressed.plain.contains_key(nevra),
                "{nevra} has no exact letter: {:?}",
                compressed.plain.keys().collect::<Vec<_>>()
            );
        }
        assert!(
            !expand_for_test(&compressed.groups, &YUM_ARCH_NAMES, "aarch64")
                .contains("stray_0:1-1_aarch64"),
            "arm expansion doesn't invent the stray package"
        );
        // The leftovers render against every repo the target
        // publishes, so they still select.
        let leftovers = members_starlark(&compressed.plain, &repo_arches)
            .expect("renders")
            .expect("plain leftovers");
        assert!(
            leftovers.contains("select(") && leftovers.contains("acme_0:1-1_i686"),
            "leftovers select by membership: {leftovers}"
        );
    }
}
