// ---------------------------------------------------------------------------
// Copyright:   (c) 2027 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Application state paths as a gpui global.
//!
//! The library's [`ConfigPaths`] carries the directory every persisted
//! file derives from, but it is a foreign type and cannot implement
//! gpui's foreign [`Global`] trait. [`AppPaths`] wraps it so the GUI
//! reads the same configured directory everywhere instead of resolving
//! the platform default (and the environment) on every access.

use std::ops::Deref;
#[cfg(test)]
use std::path::PathBuf;

use cocomo_lib::{ConfigDirError, ConfigPaths};
use gpui::{App, Global};

/// The GUI's configured application state paths.
#[derive(Clone, Debug)]
pub struct AppPaths(ConfigPaths);

impl Global for AppPaths {}

impl AppPaths {
    /// Paths rooted at the platform default configuration directory.
    ///
    /// # Errors
    ///
    /// Returns an error when the platform configuration directory cannot
    /// be resolved to a safe path.
    pub fn platform_default() -> Result<Self, ConfigDirError> {
        Ok(Self(ConfigPaths::platform_default()?))
    }

    /// Paths rooted at the temporary directory `dir`, for tests that must
    /// not touch the user's real configuration.
    #[cfg(test)]
    pub fn temp(dir: impl Into<PathBuf>) -> Self {
        Self(ConfigPaths::from_dir(dir))
    }

    /// Install `paths` as the application's global path configuration.
    pub fn init_global(cx: &mut App, paths: Self) {
        cx.set_global(paths);
    }

    /// The installed application paths, or an error when the global has
    /// not been initialized.
    pub fn try_get(cx: &App) -> Result<&Self, ConfigDirError> {
        cx.try_global::<Self>()
            .ok_or_else(|| ConfigDirError::Unavailable {
                reason: "the application path configuration is not \
                         initialized"
                    .to_string(),
            })
    }

    /// Install a temporary directory as the application's paths, for
    /// tests that must not touch the user's real configuration.
    #[cfg(test)]
    pub fn init_temp(cx: &mut App, dir: impl Into<PathBuf>) {
        Self::init_global(cx, Self::temp(dir));
    }
}

impl Deref for AppPaths {
    type Target = ConfigPaths;

    fn deref(&self) -> &ConfigPaths {
        &self.0
    }
}
