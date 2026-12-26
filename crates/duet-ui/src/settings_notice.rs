// SPDX-License-Identifier: MIT
//! The one notice that `settings.toml` can't be used, with the line and what
//! is wrong there. It stays while the file is being mended and goes once it
//! is. And the notices on `hotlist.toml`, which is read only at the start.
//!
//! Duet leaves such a file alone and goes on with the settings it has: with
//! its own if the file was broken when it started. (Reading it goes on in
//! `SortPrefs::install_from`, and writing it in `duet_config::writer`.)

use std::path::Path;

use duet_config::ConfigError;
use gpui::{App, Global};

use crate::theme_controller::reason;

/// What the notice says in every window, if there is one.
#[derive(Default)]
pub(crate) struct SettingsNotice {
    text: Option<String>,
    /// Duet started with its own settings, as the file could not be used.
    started_without: bool,
}

impl Global for SettingsNotice {}

impl SettingsNotice {
    pub(crate) fn text(cx: &App) -> Option<String> {
        cx.try_global::<Self>()
            .and_then(|notice| notice.text.clone())
    }

    /// The file was read when Duet started (`at_start`) or later. One that
    /// is not there is as good as one that can be used.
    pub(crate) fn was_read(
        path: &Path,
        at_start: bool,
        broken: Option<&ConfigError>,
        cx: &mut App,
    ) {
        let broken = broken.filter(|err| err.is_a_broken_file());
        let was = cx.try_global::<Self>();
        let started_without =
            broken.is_some() && (at_start || was.is_some_and(|was| was.started_without));
        let text = broken.map(|err| {
            let (name, why) = reason(path, err);
            if started_without {
                format!(
                    "{name} can\u{2019}t be used, so Duet uses its own settings until the file \
                     is mended and Duet started again: {why}"
                )
            } else {
                format!("{name} can\u{2019}t be used, so the settings stay as they were: {why}")
            }
        });
        // Nothing to take away, and nobody to wake.
        if text.is_some() || was.is_some_and(|was| was.text.is_some()) {
            cx.set_global(Self {
                text,
                started_without,
            });
        }
    }

    /// A change made in Duet could not be saved, because of what is in the
    /// file. Whether that is why: if not, nothing is said here.
    pub(crate) fn was_not_saved(path: &Path, err: &ConfigError, cx: &mut App) -> bool {
        if !err.is_a_broken_file() {
            return false;
        }
        let (name, why) = reason(path, err);
        let started_without = cx
            .try_global::<Self>()
            .is_some_and(|was| was.started_without);
        cx.set_global(Self {
            text: Some(format!(
                "{name} can\u{2019}t be used, so the change isn\u{2019}t saved: {why}. Duet \
                 leaves the file as it is."
            )),
            started_without,
        });
        true
    }
}

/// The same for what is not a mistake in the file.
pub(crate) fn not_saved_text(path: &Path, err: &ConfigError) -> String {
    let (name, why) = reason(path, err);
    format!("The change couldn\u{2019}t be saved in {name}: {why}")
}

/// The word on a `hotlist.toml` of a newer Duet.
pub(crate) const NEWER_HOTLIST: &str = "hotlist.toml was written by a newer Duet, so what you \
     change in the hotlist isn\u{2019}t saved. Duet leaves the file as it is.";

/// The word on a change of the hotlist that could not be saved.
pub(crate) fn hotlist_not_saved_text(path: &Path, err: &ConfigError) -> String {
    let (name, why) = reason(path, err);
    match err {
        ConfigError::Changed { .. } => format!(
            "{name} was changed outside this Duet, so the change to the hotlist isn\u{2019}t \
             saved. Start Duet again to read the file."
        ),
        _ => format!("The change to the hotlist couldn\u{2019}t be saved in {name}: {why}"),
    }
}

/// The word on a `hotlist.toml` that can't be used when Duet starts.
pub(crate) fn hotlist_text(path: &Path, err: &ConfigError) -> String {
    let (name, why) = reason(path, err);
    format!(
        "{name} can\u{2019}t be used, so the hotlist is empty, and what is added to it isn\u{2019}t \
         saved until the file is mended and Duet started again: {why}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn broken(text: &str) -> ConfigError {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        std::fs::write(&path, text).unwrap();
        duet_config::settings::load(&path)
            .and_then(|file| file.typed())
            .unwrap_err()
    }

    #[gpui::test]
    fn the_notice_says_which_settings_are_used(cx: &mut gpui::TestAppContext) {
        let path = Path::new("/c/settings.toml");
        let wrong = broken("schema_version = 1\n[panels]\nshow_hidden = 3\n");
        cx.update(|cx| {
            SettingsNotice::was_read(path, true, None, cx);
            assert_eq!(SettingsNotice::text(cx), None);

            SettingsNotice::was_read(path, false, Some(&wrong), cx);
            assert_eq!(
                SettingsNotice::text(cx).unwrap(),
                "settings.toml can\u{2019}t be used, so the settings stay as they were: line 3, \
                 column 15: true or false is expected here, not the number 3"
            );
            SettingsNotice::was_read(path, false, None, cx);
            assert_eq!(SettingsNotice::text(cx), None);

            SettingsNotice::was_read(path, true, Some(&wrong), cx);
            let own = SettingsNotice::text(cx).unwrap();
            assert!(own.contains("Duet uses its own settings until"), "{own}");
            assert!(SettingsNotice::was_not_saved(path, &wrong, cx));
            let kept = SettingsNotice::text(cx).unwrap();
            assert!(
                kept.contains("the change isn\u{2019}t saved: line 3"),
                "{kept}"
            );
            // Saved again with a mistake: still its own ones.
            SettingsNotice::was_read(path, false, Some(&wrong), cx);
            assert_eq!(SettingsNotice::text(cx).unwrap(), own);
        });
    }

    #[gpui::test]
    fn a_file_that_is_not_there_is_no_mistake(cx: &mut gpui::TestAppContext) {
        let path = Path::new("/nowhere/at/all/settings.toml");
        let missing = duet_config::settings::load(path).err().unwrap();
        cx.update(|cx| {
            SettingsNotice::was_read(path, true, Some(&missing), cx);
            assert!(!SettingsNotice::was_not_saved(path, &missing, cx));
            assert_eq!(SettingsNotice::text(cx), None);
        });
    }
}
