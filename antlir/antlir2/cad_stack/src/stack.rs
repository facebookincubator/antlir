/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::path::Path;
use std::path::PathBuf;

use crate::ObjectStore;

/// A cad-stack: a chain of layer directories, ordered top-first. Each layer
/// is a directory holding a `store/` subdirectory; the first entry is the
/// writable top layer, the remaining entries are its read-only parent chain.
///
/// This is the shape passed around as a single `Json(File)` CLI argument
/// (`--stack` / `--parent-stack` / `--cad-stack`) instead of repeating one
/// flag per layer: the layers must always be passed together, in order, so
/// they belong in one value.
#[derive(
    Debug,
    Clone,
    Default,
    PartialEq,
    Eq,
    serde::Deserialize,
    serde::Serialize
)]
pub struct Stack {
    #[serde(default)]
    pub layers: Vec<PathBuf>,
}

impl Stack {
    pub fn is_empty(&self) -> bool {
        self.layers.is_empty()
    }

    fn open_layers(top: &Path, parents: &[PathBuf]) -> std::io::Result<ObjectStore> {
        ObjectStore::open_rw(top.join("store"), parents.iter().map(|p| p.join("store")))
    }

    /// Open the stack, creating the top store directory if needed. Errors
    /// on an empty stack.
    pub fn open_stack(&self) -> std::io::Result<ObjectStore> {
        let Some((top, parents)) = self.layers.split_first() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cad-stack stack is empty",
            ));
        };
        Self::open_layers(top, parents)
    }

    /// Open the stack as a read-only parent chain, or `None` when no parent
    /// stack was supplied.
    pub fn open_parent_store(&self) -> std::io::Result<Option<ObjectStore>> {
        if self.is_empty() {
            return Ok(None);
        }
        Ok(Some(self.open_stack()?))
    }

    /// Open a new store on top of the given output directory, with this
    /// stack as its parent chain.
    pub fn open_with_top(&self, top: PathBuf) -> std::io::Result<ObjectStore> {
        Self::open_layers(&top, &self.layers)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn test_json_round_trip() {
        let stack = Stack {
            layers: vec![PathBuf::from("/a/layer"), PathBuf::from("/b/layer")],
        };
        let json = serde_json::to_string(&stack).expect("failed to serialize");
        assert_eq!(
            serde_json::from_str::<Stack>(&json).expect("failed to deserialize"),
            stack,
        );
    }

    #[test]
    fn test_open_stack_creates_top_store() {
        let tmpdir = TempDir::new().expect("failed to create tmpdir");
        let bottom = Stack {
            layers: vec![tmpdir.path().join("bottom")],
        };
        bottom.open_stack().expect("failed to open bottom stack");
        assert!(tmpdir.path().join("bottom").join("store").is_dir());

        let stacked = Stack {
            layers: vec![tmpdir.path().join("top"), tmpdir.path().join("bottom")],
        };
        stacked.open_stack().expect("failed to open stacked store");
        assert!(tmpdir.path().join("top").join("store").is_dir());
    }

    #[test]
    fn test_empty_parent_store() {
        assert!(
            Stack::default()
                .open_parent_store()
                .expect("empty parent store should not error")
                .is_none(),
        );
        assert!(
            Stack::default().open_stack().is_err(),
            "empty stack should fail to open",
        );
    }

    #[test]
    fn test_open_with_top() {
        let tmpdir = TempDir::new().expect("failed to create tmpdir");
        let parent = Stack {
            layers: vec![tmpdir.path().join("parent")],
        };
        parent.open_stack().expect("failed to open parent stack");
        let out = tmpdir.path().join("out");
        parent
            .open_with_top(out.clone())
            .expect("failed to open output store");
        assert!(out.join("store").is_dir());
    }
}
