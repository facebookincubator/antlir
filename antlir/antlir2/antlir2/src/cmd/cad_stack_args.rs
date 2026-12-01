/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::path::PathBuf;

use cad_stack::Stack;
use clap::Parser;
use json_arg::Json;

/// The cad-stack layer chain (top layer first, then its parents) for a
/// layer being read, as a single JSON string arg.
#[derive(Parser, Debug, Clone, Default)]
pub(crate) struct CadStackArgs {
    #[clap(long)]
    /// JSON string describing the cad-stack layers (top first)
    pub stack: Option<Json<Stack>>,
}

impl CadStackArgs {
    fn stack(&self) -> Stack {
        self.stack
            .as_ref()
            .map(Json::as_inner)
            .cloned()
            .unwrap_or_default()
    }

    /// Open the parent stack as a read-only parent chain, or `None` when
    /// no parent stack was supplied.
    pub fn open_parent_store(&self) -> anyhow::Result<Option<cad_stack::ObjectStore>> {
        Ok(self.stack().open_parent_store()?)
    }

    /// Open the stack itself: the first layer is the writable top, the
    /// rest are its parents.
    pub fn open_stack(&self) -> anyhow::Result<cad_stack::ObjectStore> {
        if self.stack.is_none() {
            anyhow::bail!("--stack is required for cad-stack format");
        }
        Ok(self.stack().open_stack()?)
    }

    /// Open a new store on top of the given output directory, with this
    /// stack as its parent chain.
    pub fn open_with_top(&self, top: PathBuf) -> anyhow::Result<cad_stack::ObjectStore> {
        Ok(self.stack().open_with_top(top)?)
    }
}
