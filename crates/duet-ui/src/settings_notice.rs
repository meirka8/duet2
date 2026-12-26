// SPDX-License-Identifier: MIT
//! The one notice that `settings.toml` can't be used, with the line and what
//! is wrong there. It stays until the file is fixed, and then until Duet is
//! restarted if it runs with its default settings. And the notices on
//! `hotlist.toml` and `session.json`, which are read only at the start.
//!
//! Duet leaves such a file alone and goes on with the settings it has: with
//! the default ones if the file was broken when it started. (Reading it goes on in
//! `SortPrefs::install_from`, and writing it in `duet_config::writer`.)

use std::path::{Path, PathBuf};

use duet_config::ConfigError;
use gpui::{App, Global};

use crate::location::escape_for_display;
use crate::theme_controller::reason;

/// What the notice says in every window, if there is one.
#[derive(Default)]
pub(crate) struct SettingsNotice {
    text: Option<String>,
    /// Duet started with its default settings, as the file could not be used.
    started_without: bool,
}

impl Global for SettingsNotice {}

impl SettingsNotice {
    pub(crate) fn text(cx: &App) -> Option<String> {
        cx.try_global::<Self>()
            .and_then(|notice| notice.text.clone())
    }

    /// The file was read when Duet started (`at_start`) or later. Without
    /// one, the default settings are the right ones.
    pub(crate) fn was_read(
        path: &Path,
        at_start: bool,
        failed: Option<&ConfigError>,
        cx: &mut App,
    ) {
        let broken = failed.filter(|err| err.is_a_broken_file());
        let (was, was_without) = match cx.try_global::<Self>() {
            Some(was) => (was.text.clone(), was.started_without),
            None => (None, false),
        };
        let started_without = was_without || (at_start && broken.is_some());
        let text = match (broken, started_without) {
            (Some(err), true) => Some(format!(
                "{}. Duet is using its default settings and leaves the file as it is. Fix it, \
                 then restart Duet. The file is in {}.",
                what(path, err),
                folder(path)
            )),
            (Some(err), false) => Some(format!(
                "{}. The settings stay as they were. Fix the file, then restart Duet. It is in {}.",
                what(path, err),
                folder(path)
            )),
            // It was not read whole again: most settings are taken from it
            // only at the start.
            (None, true) if failed.is_none() => Some(format!(
                "{} is fine now. Restart Duet to use it.",
                name(path)
            )),
            (None, _) => None,
        };
        // Nobody is woken for nothing, nor told twice what they took away.
        if broken.is_some() || text != was {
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
        let started_without = cx
            .try_global::<Self>()
            .is_some_and(|was| was.started_without);
        let (what, folder) = (what(path, err), folder(path));
        let text = if matches!(err, ConfigError::NewerSchema { .. }) {
            // (Nothing is wrong with it.)
            format!(
                "Change not saved, so it lasts only until Duet is closed: {} was written by a \
                 newer Duet, and this one leaves the file as it is. It is in {folder}.",
                name(path)
            )
        } else if started_without {
            format!(
                "Change not saved: {what}. Fix the file, restart Duet, then make the change \
                 again. Duet is still using its default settings. The file is in {folder}."
            )
        } else {
            format!(
                "Change not saved: {what}. After fixing the file, make the change again. The file \
                 is in {folder}."
            )
        };
        cx.set_global(Self {
            text: Some(text),
            started_without,
        });
        true
    }
}

/// The name of the file at `path`.
fn name(path: &Path) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    escape_for_display(&name.to_string_lossy()).into_owned()
}

/// The folder of the file at `path`, from the home folder on if it is there.
fn folder(path: &Path) -> String {
    let folder = path.parent().unwrap_or(path);
    let home = std::env::var_os("HOME").filter(|home| home.len() > 1);
    let shown = match home.and_then(|home| folder.strip_prefix(home).ok().map(Path::to_owned)) {
        Some(rest) => Path::new("~").join(rest),
        None => folder.to_owned(),
    };
    escape_for_display(&shown.to_string_lossy()).into_owned()
}

/// Which file can't be used and why, with the place if there is one.
fn what(path: &Path, err: &ConfigError) -> String {
    let (name, why) = reason(path, err);
    let why = why.trim_end_matches('.');
    match err {
        ConfigError::Parse { .. } => format!("{name}, {why}"),
        ConfigError::Deserialize { line, .. } if *line > 0 => format!("{name}, {why}"),
        _ => format!("{name} can\u{2019}t be used: {why}"),
    }
}

/// The same for what is not a mistake in the file.
pub(crate) fn not_saved_text(path: &Path, err: &ConfigError) -> String {
    if let Some(text) = not_synced_text(path, err) {
        return text;
    }
    let (name, why) = reason(path, err);
    format!("The change couldn\u{2019}t be saved in {name}: {why}")
}

/// The path of a file, from the home folder on if it is there.
fn place(path: &Path) -> String {
    let (folder, name) = (folder(path), name(path));
    format!("{}/{name}", folder.trim_end_matches('/'))
}

/// The word on a file that was left beside the one that was to be saved
/// ([`ConfigError::Kept`]).
pub(crate) fn kept_text(err: &ConfigError) -> Option<String> {
    let ConfigError::Kept {
        path,
        kept,
        is_saved,
    } = err
    else {
        return None;
    };
    let (name, kept) = (name(path), place(kept));
    Some(match is_saved {
        true => format!(
            "Your change is saved in {name}, but another program changed the file at the same \
             moment. What it wrote is in {kept}."
        ),
        false => format!(
            "Your change isn\u{2019}t saved: another program changed {name} at the same moment. \
             Another version of the file is in {kept}. Compare the two, then delete that one."
        ),
    })
}

/// The word on such files that are there when Duet starts, as it was killed
/// while it saved, or as nobody looked at them.
pub(crate) fn kept_at_start_text(path: &Path, kept: &[PathBuf]) -> Option<String> {
    let name = name(path);
    match kept {
        [] => None,
        [one] => Some(format!(
            "Duet left another version of {name} when it was interrupted while saving, or when \
             another program wrote to the file at the same moment. Often it is only what Duet \
             was saving. Compare the two, then delete {}.",
            place(one)
        )),
        [one, ..] => Some(format!(
            "Duet left {} other versions of {name} when it was interrupted while saving, or \
             when another program wrote to the file at the same moment. Often they are only what \
             Duet was saving. Compare them with {name}, then delete them. They are in {}, and \
             their names start with {name}.kept-.",
            kept.len(),
            folder(one)
        )),
    }
}

/// The word on a file that is saved, if perhaps not for good.
fn not_synced_text(path: &Path, err: &ConfigError) -> Option<String> {
    let ConfigError::NotSynced { .. } = err else {
        return None;
    };
    let (name, why) = reason(path, err);
    Some(format!(
        "{name} is saved, but a crash may still undo that: {why}."
    ))
}

/// The word on a `hotlist.toml` of a newer Duet.
pub(crate) const NEWER_HOTLIST: &str = "hotlist.toml was written by a newer Duet, so what you \
     change in the hotlist isn\u{2019}t saved. Duet leaves the file as it is.";

/// The word on a change of the hotlist when its file is not to be written, as
/// it is of a newer Duet (`is_newer`) or could not be used at the start.
/// `added`: the folder that was bookmarked.
pub(crate) fn hotlist_not_written_text(added: Option<&str>, is_newer: bool) -> String {
    match (added, is_newer) {
        (Some(added), true) => format!(
            "Bookmarked {added} only until Duet is closed: hotlist.toml was written by a newer \
             Duet, and this one leaves the file as it is."
        ),
        (None, true) => NEWER_HOTLIST.to_string(),
        (Some(added), false) => format!(
            "Bookmarked {added} only until Duet is closed: hotlist.toml couldn\u{2019}t be used \
             when Duet started. Fix the file, then restart Duet."
        ),
        (None, false) => "The change to the hotlist isn\u{2019}t saved: hotlist.toml \
                          couldn\u{2019}t be used when Duet started. Fix the file, then restart \
                          Duet."
            .to_string(),
    }
}

/// The word on a change of the hotlist that could not be saved.
pub(crate) fn hotlist_not_saved_text(path: &Path, err: &ConfigError) -> String {
    let (name, why) = reason(path, err);
    match err {
        ConfigError::Changed { .. } => format!(
            "{name} was changed outside this Duet, so your change isn\u{2019}t saved. Restart \
             Duet to load the file, then make the change again."
        ),
        ConfigError::NotSynced { .. } => {
            format!("{name} is saved, but a crash may still undo that: {why}.")
        }
        _ => format!("The change to the hotlist couldn\u{2019}t be saved in {name}: {why}"),
    }
}

/// The word on a `hotlist.toml` that can't be used when Duet starts.
pub(crate) fn hotlist_text(path: &Path, err: &ConfigError) -> String {
    format!(
        "{}. The hotlist is empty, and what you add to it isn\u{2019}t saved. Fix the file, then \
         restart Duet. The file is in {}.",
        what(path, err),
        folder(path)
    )
}

/// The word on a `session.json` that can't be used when Duet starts. `kept`:
/// whether there is a copy of it.
pub(crate) fn session_text(path: &Path, err: &ConfigError, kept: Option<&Path>) -> String {
    let ((file, why), folder) = (reason(path, err), folder(path));
    match kept {
        Some(copy) => format!(
            "Couldn\u{2019}t restore your last session: {file} can\u{2019}t be used ({why}). A \
             copy is kept as {} in {folder}.",
            name(copy)
        ),
        None => format!(
            "Couldn\u{2019}t restore your last session: {file} can\u{2019}t be used ({why}). No \
             copy could be made, and the file will be replaced. It is in {folder}."
        ),
    }
}

/// The word on a `session.json` that can't be written.
pub(crate) fn session_not_saved_text(path: &Path, err: &ConfigError) -> String {
    if let Some(text) = not_synced_text(path, err) {
        return text;
    }
    let ((name, why), folder) = (reason(path, err), folder(path));
    format!(
        "Your tabs and folders can\u{2019}t be saved for the next start: {name} in {folder} \
         couldn\u{2019}t be written ({why})."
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
                "settings.toml, line 3, column 15: true or false is expected here, not the \
                 number 3. The settings stay as they were. Fix the file, then restart Duet. It is \
                 in /c."
            );
            SettingsNotice::was_read(path, false, None, cx);
            assert_eq!(SettingsNotice::text(cx), None);

            SettingsNotice::was_read(path, true, Some(&wrong), cx);
            let own = SettingsNotice::text(cx).unwrap();
            assert_eq!(
                own,
                "settings.toml, line 3, column 15: true or false is expected here, not the \
                 number 3. Duet is using its default settings and leaves the file as it is. Fix \
                 it, then restart Duet. The file is in /c."
            );
            assert!(SettingsNotice::was_not_saved(path, &wrong, cx));
            let kept = SettingsNotice::text(cx).unwrap();
            assert!(
                kept.starts_with("Change not saved: settings.toml, line 3, column 15: "),
                "{kept}"
            );
            assert!(kept.contains("still using its default settings"), "{kept}");
            // Saved again with a mistake: still the default ones.
            SettingsNotice::was_read(path, false, Some(&wrong), cx);
            assert_eq!(SettingsNotice::text(cx).unwrap(), own);
            // Fixed: Duet does not use it yet. Broken again: nor then.
            for _ in 0..2 {
                SettingsNotice::was_read(path, false, None, cx);
                assert_eq!(
                    SettingsNotice::text(cx).unwrap(),
                    "settings.toml is fine now. Restart Duet to use it."
                );
                SettingsNotice::was_read(path, false, Some(&wrong), cx);
                assert_eq!(SettingsNotice::text(cx).unwrap(), own);
            }
            // Removed: the default ones are right.
            let missing = duet_config::settings::load(Path::new("/nowhere/at/all.toml"));
            SettingsNotice::was_read(path, false, missing.err().as_ref(), cx);
            assert_eq!(SettingsNotice::text(cx), None);
        });
    }

    #[test]
    fn a_system_error_is_told_in_words() {
        let path = Path::new("/s/session.json");
        let err = ConfigError::Write {
            path: path.to_owned(),
            source: std::io::Error::from_raw_os_error(28),
        };
        assert_eq!(
            session_not_saved_text(path, &err),
            "Your tabs and folders can\u{2019}t be saved for the next start: session.json in /s \
             couldn\u{2019}t be written (No space left on device)."
        );
    }

    #[test]
    fn a_kept_file_is_named_with_its_folder() {
        let kept = |is_saved| ConfigError::Kept {
            path: "/c/settings.toml".into(),
            kept: "/dot\nfiles/settings.toml.kept-7".into(),
            is_saved,
        };
        let shown = format!(
            "{}/settings.toml.kept-7",
            folder(Path::new("/dot\nfiles/x"))
        );
        assert!(!shown.contains('\n'), "{shown}");
        assert_eq!(
            kept_text(&kept(true)).unwrap(),
            format!(
                "Your change is saved in settings.toml, but another program changed the file at \
                 the same moment. What it wrote is in {shown}."
            )
        );
        let said = kept_text(&kept(false)).unwrap();
        assert!(said.starts_with("Your change isn\u{2019}t saved"), "{said}");
        assert!(said.contains(&shown), "{said}");
        let path = Path::new("/c/settings.toml");
        assert_eq!(kept_at_start_text(path, &[]), None);
        let files = ["/settings.toml.kept-7", "/settings.toml.kept-8"].map(PathBuf::from);
        let one = kept_at_start_text(path, &files[..1]).unwrap();
        assert!(one.ends_with("then delete /settings.toml.kept-7."), "{one}");
        let two = kept_at_start_text(path, &files).unwrap();
        assert!(
            two.starts_with("Duet left 2 other versions of settings.toml"),
            "{two}"
        );
    }

    #[test]
    fn a_file_that_is_saved_is_not_said_to_be_unsaved() {
        for (name, text) in [
            (
                "settings.toml",
                not_saved_text as fn(&Path, &ConfigError) -> String,
            ),
            ("hotlist.toml", hotlist_not_saved_text),
            ("session.json", session_not_saved_text),
        ] {
            let path = Path::new("/c").join(name);
            let err = ConfigError::NotSynced {
                path: path.clone(),
                source: std::io::Error::from_raw_os_error(5),
            };
            assert_eq!(
                text(&path, &err),
                format!("{name} is saved, but a crash may still undo that: Input/output error.")
            );
        }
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
