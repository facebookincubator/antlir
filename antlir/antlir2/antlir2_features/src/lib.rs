/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::cmp::Ordering;
use std::hash::Hash;
use std::hash::Hasher;

use buck_label::Label;
use serde::Deserialize;
use serde::Serialize;

pub mod plugin;
pub mod stat;
pub mod types;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("could not load plugin: {0}")]
    PluginLoad(#[from] libloading::Error),
    #[error("plugin '{0}' was not loaded")]
    PluginNotLoaded(Label),
    #[error("opened plugin but it was bad: {0}")]
    BadPlugin(String),
    #[error("could not deserialize feature json: {0}")]
    Deserialize(serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct Feature {
    #[serde(deserialize_with = "Label::deserialize_owned")]
    pub label: Label,
    pub feature_type: String,
    pub data: serde_json::Value,
    #[serde(deserialize_with = "Label::deserialize_owned")]
    plugin: Label,
    /// Identity of this feature instance within one phase of one layer,
    /// assigned by the layer rule when the feature is analyzed (for
    /// example `"compile/0"`). It is not part of the feature's content:
    /// two features with the same label, type, and data are the same
    /// feature even if they were assigned different ids, and the layer
    /// rule dedupes them before compiling. It only lets the compile
    /// action match per-instance data, such as requested compile
    /// outputs, back to the exact feature that declared it, even when
    /// several features share a type or only some of them declare
    /// outputs. Empty when the feature was not produced by a layer
    /// rule (for example in depgraph tests).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
}

// `id` is instance metadata, not content, so it is deliberately
// excluded from equality, hashing, and ordering to stay consistent
// with `Ord` below, which also ignores it.
impl PartialEq for Feature {
    fn eq(&self, other: &Self) -> bool {
        self.label == other.label
            && self.feature_type == other.feature_type
            && self.data == other.data
            && self.plugin == other.plugin
    }
}

impl Eq for Feature {}

impl Hash for Feature {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.label.hash(state);
        self.feature_type.hash(state);
        self.data.hash(state);
        self.plugin.hash(state);
    }
}

impl PartialOrd for Feature {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

// TODO(T177933397): this Ord implementation is inefficient and should be
// removed when we can correctly ban identical features from being included
// multiple times in a single layer.
impl Ord for Feature {
    fn cmp(&self, other: &Self) -> Ordering {
        match self.label.cmp(&other.label) {
            Ordering::Equal => match self.feature_type.cmp(&other.feature_type) {
                Ordering::Equal => serde_json::to_string(&self.data)
                    .expect("failed to serialize")
                    .cmp(&serde_json::to_string(&other.data).expect("failed to serialize")),
                ord => ord,
            },
            ord => ord,
        }
    }
}

impl Feature {
    /// Label of the plugin that implements this feature. Unlike
    /// [`Feature::plugin`], this does not require the plugin to be loaded,
    /// so bundled dispatch can key off it without a `.so`.
    pub fn plugin_label(&self) -> &Label {
        &self.plugin
    }

    pub fn plugin(&self) -> Result<&'static plugin::Plugin> {
        plugin::REGISTRY
            .lock()
            .expect("plugin registry poisoned")
            .get(&self.plugin)
            .copied()
            .ok_or_else(|| Error::PluginNotLoaded(self.plugin.clone()))
    }
}
