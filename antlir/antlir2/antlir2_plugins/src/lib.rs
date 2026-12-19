/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Statically bundled feature implementations.
//!
//! In the default (dynamic) mode every feature implementation is built
//! as a `.so` plugin and loaded with `libloading`. When antlir2 is
//! built with the `bundled_plugins` feature, the same implementations
//! are linked into the binary and dispatched from here by plugin
//! label, so no plugin files need to be loaded. Both modes deserialize
//! the exact same `Feature.data` payloads.

use std::collections::HashMap;

use antlir2_compile::CompileFeature;
use antlir2_compile::CompilerContext;
use antlir2_depgraph_if::RequiresProvides;
use antlir2_features::Feature;
use serde::de::DeserializeOwned;

fn deserialize<T: DeserializeOwned>(feature: &Feature) -> antlir2_features::Result<T> {
    serde_json::from_value(feature.data.clone()).map_err(antlir2_features::Error::Deserialize)
}

fn unknown_plugin(feature: &Feature) -> antlir2_features::Error {
    antlir2_features::Error::PluginNotLoaded(feature.plugin_label().clone())
}

/// Construct the bundled `CompileFeature` for `feature`, mirroring the
/// `as_compile_feature` plugin symbol.
pub fn as_compile_feature(feature: &Feature) -> antlir2_features::Result<Box<dyn CompileFeature>> {
    let label = feature.plugin_label().to_string();
    macro_rules! bundled {
        ($suffix:literal, $krate:ident) => {
            if label.ends_with($suffix) {
                return Ok(Box::new(deserialize::<$krate::Feature>(feature)?));
            }
        };
    }
    bundled!("antlir/antlir2/features/apt:apt", apt);
    bundled!("antlir/antlir2/features/clone:clone", clone);
    bundled!("antlir/antlir2/features/dot_meta:dot_meta", dot_meta);
    bundled!(
        "antlir/antlir2/features/ensure_dir_exists:ensure_dir_exists",
        ensure_dir_exists
    );
    bundled!("antlir/antlir2/features/extract:extract", extract);
    bundled!("antlir/antlir2/features/genrule:genrule", genrule);
    bundled!("antlir/antlir2/features/group:group", group);
    bundled!("antlir/antlir2/features/hardlink:hardlink", hardlink);
    bundled!("antlir/antlir2/features/install:install", install);
    bundled!("antlir/antlir2/features/mount:mount", mount);
    bundled!("antlir/antlir2/features/oci/oci_cmd:oci_cmd", oci_cmd);
    bundled!("antlir/antlir2/features/oci/oci_env:oci_env", oci_env);
    bundled!(
        "antlir/antlir2/features/oci/oci_exposed_port:oci_exposed_port",
        oci_exposed_port
    );
    bundled!("antlir/antlir2/features/oci/oci_label:oci_label", oci_label);
    bundled!(
        "antlir/antlir2/features/oci/oci_stop_signal:oci_stop_signal",
        oci_stop_signal
    );
    bundled!("antlir/antlir2/features/oci/oci_user:oci_user", oci_user);
    bundled!(
        "antlir/antlir2/features/oci/oci_volume:oci_volume",
        oci_volume
    );
    bundled!(
        "antlir/antlir2/features/oci/oci_working_dir:oci_working_dir",
        oci_working_dir
    );
    bundled!("antlir/antlir2/features/remove:remove", remove);
    bundled!("antlir/antlir2/features/requires:requires", requires);
    bundled!("antlir/antlir2/features/rpm:rpm", rpm);
    bundled!("antlir/antlir2/features/symlink:symlink", symlink);
    bundled!("antlir/antlir2/features/tarball:tarball", tarball);
    bundled!("antlir/antlir2/features/user:user", user);
    bundled!("antlir/antlir2/features/usermod:usermod", usermod);
    #[cfg(feature = "facebook_plugins")]
    {
        bundled!(
            "antlir/antlir2/features/facebook/chef_solo:bootstrap",
            bootstrap
        );
        bundled!(
            "antlir/antlir2/features/facebook/chef_solo:chef_solo",
            chef_solo
        );
        bundled!(
            "antlir/antlir2/features/facebook/chef_solo:package_manager",
            package_manager
        );
        bundled!(
            "antlir/antlir2/features/facebook/chef_solo/json_recipes:json_recipes",
            json_recipes
        );
        bundled!(
            "antlir/antlir2/features/facebook/container:buck_only_feature",
            buck_only_feature
        );
        bundled!(
            "antlir/antlir2/features/facebook/fbpkg_builder:fbpkg_builder",
            fbpkg_builder
        );
        bundled!(
            "antlir/antlir2/features/facebook/fbpkg_install:fbpkg_install",
            fbpkg_install
        );
        bundled!(
            "antlir/antlir2/features/facebook/fetch_fbpkg_mount:fetch_fbpkg_mount",
            fetch_fbpkg_mount
        );
    }
    Err(unknown_plugin(feature))
}

/// Construct the bundled `RequiresProvides` for `feature`, mirroring
/// the `as_requires_provides` plugin symbol.
pub fn as_requires_provides(
    feature: &Feature,
) -> antlir2_features::Result<Box<dyn RequiresProvides>> {
    let label = feature.plugin_label().to_string();
    macro_rules! bundled {
        ($suffix:literal, $krate:ident) => {
            if label.ends_with($suffix) {
                return Ok(Box::new(deserialize::<$krate::Feature>(feature)?));
            }
        };
    }
    bundled!("antlir/antlir2/features/apt:apt", apt);
    bundled!("antlir/antlir2/features/clone:clone", clone);
    bundled!("antlir/antlir2/features/dot_meta:dot_meta", dot_meta);
    bundled!(
        "antlir/antlir2/features/ensure_dir_exists:ensure_dir_exists",
        ensure_dir_exists
    );
    bundled!("antlir/antlir2/features/extract:extract", extract);
    bundled!("antlir/antlir2/features/genrule:genrule", genrule);
    bundled!("antlir/antlir2/features/group:group", group);
    bundled!("antlir/antlir2/features/hardlink:hardlink", hardlink);
    bundled!("antlir/antlir2/features/install:install", install);
    bundled!("antlir/antlir2/features/mount:mount", mount);
    bundled!("antlir/antlir2/features/oci/oci_cmd:oci_cmd", oci_cmd);
    bundled!("antlir/antlir2/features/oci/oci_env:oci_env", oci_env);
    bundled!(
        "antlir/antlir2/features/oci/oci_exposed_port:oci_exposed_port",
        oci_exposed_port
    );
    bundled!("antlir/antlir2/features/oci/oci_label:oci_label", oci_label);
    bundled!(
        "antlir/antlir2/features/oci/oci_stop_signal:oci_stop_signal",
        oci_stop_signal
    );
    bundled!("antlir/antlir2/features/oci/oci_user:oci_user", oci_user);
    bundled!(
        "antlir/antlir2/features/oci/oci_volume:oci_volume",
        oci_volume
    );
    bundled!(
        "antlir/antlir2/features/oci/oci_working_dir:oci_working_dir",
        oci_working_dir
    );
    bundled!("antlir/antlir2/features/remove:remove", remove);
    bundled!("antlir/antlir2/features/requires:requires", requires);
    bundled!("antlir/antlir2/features/rpm:rpm", rpm);
    bundled!("antlir/antlir2/features/symlink:symlink", symlink);
    bundled!("antlir/antlir2/features/tarball:tarball", tarball);
    bundled!("antlir/antlir2/features/user:user", user);
    bundled!("antlir/antlir2/features/usermod:usermod", usermod);
    #[cfg(feature = "facebook_plugins")]
    {
        bundled!(
            "antlir/antlir2/features/facebook/chef_solo:bootstrap",
            bootstrap
        );
        bundled!(
            "antlir/antlir2/features/facebook/chef_solo:chef_solo",
            chef_solo
        );
        bundled!(
            "antlir/antlir2/features/facebook/chef_solo:package_manager",
            package_manager
        );
        bundled!(
            "antlir/antlir2/features/facebook/chef_solo/json_recipes:json_recipes",
            json_recipes
        );
        bundled!(
            "antlir/antlir2/features/facebook/container:buck_only_feature",
            buck_only_feature
        );
        bundled!(
            "antlir/antlir2/features/facebook/fbpkg_builder:fbpkg_builder",
            fbpkg_builder
        );
        bundled!(
            "antlir/antlir2/features/facebook/fbpkg_install:fbpkg_install",
            fbpkg_install
        );
        bundled!(
            "antlir/antlir2/features/facebook/fetch_fbpkg_mount:fetch_fbpkg_mount",
            fetch_fbpkg_mount
        );
    }
    Err(unknown_plugin(feature))
}

/// Compile `feature` with its bundled implementation, honoring any
/// compile outputs the feature requested for this instance.
pub fn compile(feature: &Feature, ctx: &CompilerContext) -> antlir2_compile::Result<()> {
    let feat = as_compile_feature(feature)?;
    let empty = HashMap::new();
    let compile_outputs = ctx.compile_outputs(&feature.id).unwrap_or(&empty);
    feat.compile_with_outputs(ctx, compile_outputs)
}
