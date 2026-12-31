/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::path::PathBuf;

use antlir2_facts::RwDatabase;
use antlir2_facts::fact::FactsUpdate;
use anyhow::Context;
use clap::Parser;
use json_arg::JsonFile;

use crate::Result;

/// Apply facts updates to a copy of a facts database. The depgraph action
/// does this for layers it builds; a prebuilt layer has no depgraph, so its
/// package manager's initial facts land through here instead.
#[derive(Parser, Debug)]
pub(crate) struct ApplyFacts {
    #[clap(long)]
    db_in: PathBuf,
    #[clap(long)]
    db_out: PathBuf,
    #[clap(long)]
    update: Vec<JsonFile<FactsUpdate>>,
}

impl ApplyFacts {
    pub(crate) fn run(self) -> Result<()> {
        RwDatabase::copy(&self.db_in, &self.db_out).context("while copying facts db")?;
        let mut db = RwDatabase::open(&self.db_out)?;
        let mut tx = db.transaction()?;
        for update in &self.update {
            tx.apply_facts_update(update.as_inner())?;
        }
        tx.commit()?;
        Ok(())
    }
}
