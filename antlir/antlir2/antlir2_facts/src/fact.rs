/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::any::Any;

use serde::Deserialize;
use serde::Serialize;

pub mod deb;
pub mod dir_entry;
#[cfg(facebook)]
pub mod facebook;
pub mod rpm;
pub mod subvolume;
pub mod systemd_unit;
pub mod user;

use super::Key;

#[typetag::serde(tag = "type", content = "value")]
pub trait Fact: Any {
    fn key(&self) -> Key;
}

static_assertions::assert_obj_safe!(Fact);

pub trait FactKind {
    const KIND: &'static str;
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Generic {
    #[serde(rename = "type")]
    ty: String,
    key: String,
    value: serde_json::Value,
}

impl Generic {
    pub fn from_fact<F>(fact: &F) -> super::Result<Self>
    where
        F: Fact,
    {
        let mut serialized = serde_json::to_value(fact as &dyn Fact)?;
        let object = serialized
            .as_object_mut()
            .expect("a fact always serializes to a JSON object");
        Ok(Self {
            ty: serde_json::from_value(
                object
                    .remove("type")
                    .expect("a serialized fact always has a type"),
            )?,
            key: String::from_utf8(fact.key().0)?,
            value: object
                .remove("value")
                .expect("a serialized fact always has a value"),
        })
    }

    pub fn ty(&self) -> &str {
        &self.ty
    }

    pub fn key(&self) -> Key {
        self.key.clone().into()
    }

    pub fn value(&self) -> &serde_json::Value {
        &self.value
    }
}

/// The kind and key of a fact, which is all a removal needs to name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FactKey {
    #[serde(rename = "type")]
    ty: String,
    key: String,
}

impl FactKey {
    pub fn ty(&self) -> &str {
        &self.ty
    }

    pub fn key(&self) -> Key {
        self.key.clone().into()
    }
}

/// Facts to add, remove and update.
///
/// This is how a feature reports what it does to the facts database, for
/// example the packages its transaction installs and removes. A planner
/// usually knows that in advance and the depgraph action applies its update
/// to the parent facts; a feature that can't know until it compiles reports
/// the same shape then, and the compile command applies it over the planned
/// facts. Either way, everything the update doesn't touch is inherited as
/// it was.
///
/// A file that is only a list of facts means additions and nothing else, which
/// is the shape `extend_facts_json` files written from Starlark still have.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct FactsUpdate {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    add: Vec<Generic>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    remove: Vec<FactKey>,
    /// Partial facts: each value holds only the fields to change on the fact
    /// it names, and the rest of that fact stays as the parent recorded it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    update: Vec<Generic>,
}

impl<'de> Deserialize<'de> for FactsUpdate {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Additions(Vec<Generic>),
            Update {
                #[serde(default)]
                add: Vec<Generic>,
                #[serde(default)]
                remove: Vec<FactKey>,
                #[serde(default)]
                update: Vec<Generic>,
            },
        }

        Ok(match Repr::deserialize(deserializer)? {
            Repr::Additions(add) => Self {
                add,
                ..Default::default()
            },
            Repr::Update {
                add,
                remove,
                update,
            } => Self {
                add,
                remove,
                update,
            },
        })
    }
}

impl FactsUpdate {
    pub fn add_fact<F>(&mut self, fact: &F) -> super::Result<()>
    where
        F: Fact,
    {
        self.add.push(Generic::from_fact(fact)?);
        Ok(())
    }

    pub fn remove_key<F>(&mut self, key: Key) -> super::Result<()>
    where
        F: FactKind,
    {
        self.remove.push(FactKey {
            ty: F::KIND.to_owned(),
            key: String::from_utf8(key.0)?,
        });
        Ok(())
    }

    /// Change only `fields` on an existing fact. A fact that isn't there is
    /// left alone, since a parent that antlir2 didn't build may never have
    /// recorded it.
    pub fn update_fact<F>(&mut self, key: Key, fields: serde_json::Value) -> super::Result<()>
    where
        F: FactKind,
    {
        if !fields.is_object() {
            return Err(super::Error::InvalidFactUpdate(fields));
        }
        self.update.push(Generic {
            ty: F::KIND.to_owned(),
            key: String::from_utf8(key.0)?,
            value: fields,
        });
        Ok(())
    }

    pub fn add(&self) -> &[Generic] {
        &self.add
    }

    pub fn remove(&self) -> &[FactKey] {
        &self.remove
    }

    pub fn update(&self) -> &[Generic] {
        &self.update
    }
}
