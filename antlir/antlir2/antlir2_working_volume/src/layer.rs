/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::path::PathBuf;

use cad_stack::Stack;
use json_arg::Json;

/// A layer in either on-disk format, parsed from a single `--layer` JSON
/// string argument.
///
/// The `SubvolSymlink` variant carries the symlink path, not an opened
/// subvolume: `antlir2_btrfs::Subvolume` is an opened handle (file
/// descriptors plus ioctl-verified btrfs state) and cannot be deserialized
/// from JSON. Callers that need btrfs operations open it from the path
/// with `antlir2_btrfs::Subvolume::open`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub enum Layer {
    SubvolSymlink(PathBuf),
    CadStack(Stack),
}

impl Layer {
    pub fn subvol_symlink(&self) -> Option<&PathBuf> {
        match self {
            Self::SubvolSymlink(path) => Some(path),
            Self::CadStack(_) => None,
        }
    }

    pub fn cad_stack(&self) -> Option<&Stack> {
        match self {
            Self::SubvolSymlink(_) => None,
            Self::CadStack(stack) => Some(stack),
        }
    }

    pub fn require_subvol_symlink(&self) -> anyhow::Result<&PathBuf> {
        self.subvol_symlink().ok_or_else(|| {
            anyhow::anyhow!("expected a subvol_symlink layer, got a cad-stack layer")
        })
    }

    pub fn require_cad_stack(&self) -> anyhow::Result<&Stack> {
        self.cad_stack().ok_or_else(|| {
            anyhow::anyhow!("expected a cad-stack layer, got a subvol_symlink layer")
        })
    }
}

/// Standardized clap type for parsing a `--layer` JSON string argument
/// into a [`Layer`]. Flatten this into any binary that consumes a layer
/// instead of defining per-binary `--subvol-symlink` / `--stack` flags.
#[derive(Debug, Clone, Default, clap::Parser)]
pub struct LayerArg {
    #[clap(long)]
    pub layer: Option<Json<Layer>>,
}

impl LayerArg {
    pub fn layer(&self) -> Option<&Layer> {
        self.layer.as_ref().map(Json::as_inner)
    }

    pub fn into_layer(self) -> Option<Layer> {
        self.layer.map(Json::into_inner)
    }

    pub fn require_layer(&self) -> anyhow::Result<Layer> {
        self.layer()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("--layer is required"))
    }

    /// Open the layer as a read-only parent chain, or `None` when no layer
    /// was supplied. A `SubvolSymlink` layer is not a cad-stack and cannot
    /// be opened as one.
    pub fn open_parent_store(&self) -> anyhow::Result<Option<cad_stack::ObjectStore>> {
        match self.layer() {
            None => Ok(None),
            Some(Layer::CadStack(stack)) => Ok(stack.open_parent_store()?),
            Some(Layer::SubvolSymlink(_)) => {
                anyhow::bail!("parent layer is a subvol_symlink, not a cad-stack")
            }
        }
    }

    /// Open the layer itself: the first entry of each cad-stack chain is
    /// the writable top, the rest are its parents. Requires a cad-stack
    /// layer.
    pub fn open_stack(&self) -> anyhow::Result<cad_stack::ObjectStore> {
        match self.layer() {
            Some(Layer::CadStack(stack)) => Ok(stack.open_stack()?),
            Some(Layer::SubvolSymlink(_)) => {
                anyhow::bail!("expected a cad-stack layer, got a subvol_symlink layer")
            }
            None => anyhow::bail!("--layer is required"),
        }
    }

    /// Open a new store on top of the given output directory, with this
    /// layer as its parent chain. An absent layer means an empty parent
    /// chain. Requires a cad-stack layer when one is supplied.
    pub fn open_with_top(&self, top: PathBuf) -> anyhow::Result<cad_stack::ObjectStore> {
        match self.layer() {
            None => Ok(Stack::default().open_with_top(top)?),
            Some(Layer::CadStack(stack)) => Ok(stack.open_with_top(top)?),
            Some(Layer::SubvolSymlink(_)) => {
                anyhow::bail!("expected a cad-stack layer, got a subvol_symlink layer")
            }
        }
    }
}
