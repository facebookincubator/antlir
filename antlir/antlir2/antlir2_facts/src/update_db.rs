/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use antlir2_facts::RwDatabase;
use antlir2_facts::Transaction;
use antlir2_facts::fact::Fact;
use antlir2_facts::fact::dir_entry::DirEntry;
use antlir2_facts::fact::dir_entry::FileCommon;
use antlir2_facts::fact::dir_entry::Symlink;
use antlir2_facts::fact::user::Group;
use antlir2_facts::fact::user::User;
use antlir2_systemd::UnitFile;
use antlir2_users::group::EtcGroup;
use antlir2_users::passwd::EtcPasswd;
use anyhow::Context;
use anyhow::bail;
use bon::builder;
use fxhash::FxHashSet;
use walkdir::WalkDir;

use crate::Error;
use crate::Result;
use crate::fact::subvolume::Subvolume;

// Packages aren't discovered here: the feature that installs them knows
// exactly what its transaction changed, and its planner reports that as a
// FactsUpdate long before the image exists to be walked.
fn populate(tx: &mut Transaction, root: &Path) -> anyhow::Result<()> {
    let root = root.canonicalize().context("while canonicalizing root")?;
    populate_files(tx, &root)?;
    populate_usergroups(tx, &root)?;
    populate_systemd_units(tx, &root)?;
    Ok(())
}

fn populate_files(tx: &mut Transaction, root: &Path) -> anyhow::Result<()> {
    let mut remove: FxHashSet<_> = tx
        .all_keys::<DirEntry>()?
        .chain(tx.all_keys::<Subvolume>()?)
        .collect();
    for entry in WalkDir::new(root) {
        let entry = entry?;
        let full_path = entry.path();
        let relpath = full_path
            .strip_prefix(root)
            .context("all paths must start with root dir")?;
        let path = Path::new("/").join(relpath);
        let meta = std::fs::symlink_metadata(full_path)
            .with_context(|| format!("while statting {}", full_path.display()))?;
        let common = FileCommon::new_with_metadata(path.clone(), &meta);
        let fact = if entry.file_type().is_dir() {
            DirEntry::Directory(common.into())
        } else if entry.file_type().is_symlink() {
            let raw_target = std::fs::read_link(full_path)
                .with_context(|| format!("while reading raw link {}", full_path.display()))?;
            DirEntry::Symlink(Symlink::new(common, raw_target))
        } else if entry.file_type().is_file() {
            DirEntry::RegularFile(common.into())
        } else {
            bail!(
                "{} was not a directory, symlink or file",
                full_path.display()
            );
        };
        remove.remove(&fact.key());
        tx.insert(&fact)?;
        // if this is a subvolume, log it so that antlir is aware that it's not just a directory
        if meta.ino() == antlir2_btrfs::INO_SUBVOL
            && antlir2_btrfs::Subvolume::open(full_path).is_ok()
        {
            tx.insert(&Subvolume::new(path))?;
        }
    }
    for remove in &remove {
        tx.delete::<DirEntry>(remove)?;
        tx.delete::<Subvolume>(remove)?;
    }
    Ok(())
}

fn populate_usergroups(tx: &mut Transaction, root: &Path) -> anyhow::Result<()> {
    let mut remove_users: FxHashSet<_> = tx.all_keys::<User>()?.collect();
    let mut remove_groups: FxHashSet<_> = tx.all_keys::<Group>()?.collect();
    let user_db: EtcPasswd = match std::fs::read_to_string(root.join("etc/passwd")) {
        Ok(contents) => contents.parse().context("while parsing /etc/passwd"),
        Err(e) => match e.kind() {
            ErrorKind::NotFound => Ok(Default::default()),
            _ => Err(anyhow::Error::from(e).context("while reading /etc/passwd")),
        },
    }?;
    for user in user_db.into_records() {
        let fact = User::new(user.name.clone(), user.uid.into());
        remove_users.remove(&fact.key());
        tx.insert(&fact)
            .with_context(|| format!("while inserting user '{}'", user.name))?;
    }
    let group_db: EtcGroup = match std::fs::read_to_string(root.join("etc/group")) {
        Ok(contents) => contents.parse().context("while parsing /etc/group"),
        Err(e) => match e.kind() {
            ErrorKind::NotFound => Ok(Default::default()),
            _ => Err(anyhow::Error::from(e).context("while reading /etc/group")),
        },
    }?;
    for group in group_db.into_records() {
        let fact = Group::new(group.name.clone(), group.gid.into(), group.users);
        remove_groups.remove(&fact.key());
        tx.insert(&fact)
            .with_context(|| format!("while inserting group '{}'", group.name))?;
    }
    for remove in &remove_users {
        tx.delete::<User>(remove)?;
    }
    for remove in &remove_groups {
        tx.delete::<Group>(remove)?;
    }
    Ok(())
}

fn populate_systemd_units(tx: &mut Transaction, root: &Path) -> anyhow::Result<()> {
    let mut remove: FxHashSet<_> = tx.all_keys::<UnitFile>()?.collect();
    for unit in
        antlir2_systemd::list_unit_files(root).context("while listing systemd unit files")?
    {
        remove.remove(&unit.key());
        tx.insert(&unit)
            .with_context(|| format!("while inserting unit {unit:?}"))?;
    }
    for remove in &remove {
        tx.delete::<UnitFile>(remove)?;
    }

    Ok(())
}

enum Root<'a> {
    Subvol(&'a Path),
}

impl Root<'_> {
    fn path(&self) -> &Path {
        match self {
            Self::Subvol(p) => p,
        }
    }
}

#[builder]
pub fn sync_db_with_layer(db: &Path, layer: &Path) -> Result<RwDatabase> {
    let mut db = RwDatabase::create(db)
        .with_context(|| format!("while preparing db {}", db.display()))
        .map_err(Error::Populate)?;

    let mut tx = db
        .transaction()
        .context("while preparing tx")
        .map_err(Error::Populate)?;

    let root = Root::Subvol(layer);

    populate(&mut tx, root.path()).map_err(Error::Populate)?;

    tx.commit()
        .context("while committing tx")
        .map_err(Error::Populate)?;

    Ok(db)
}
