// SPDX-License-Identifier: MIT
//! T-5.3.4: opening files with their applications (FR-TOOL-08). The
//! policy layer over `duet_meta`'s associations and launching:
//!
//! 1. **Classify** the file: the shared-mime-info name rules first
//!    (`MimeDb::mime_for_name`), content sniffing (`duet_meta::sniff`) for
//!    names the database can't place -- an extension-less script, a
//!    downloaded binary.
//! 2. **Overrides** from `settings.toml`'s `[associations.overrides]`
//!    (FR-TOOL-08's "internal association overrides"): a command in
//!    `Exec` syntax keyed by MIME type (`"text/markdown"`) or extension
//!    glob (`"*.md"`); the most specific key wins (exact type, then glob,
//!    then the type's media class such as `"text/*"`).
//! 3. **Executables**: a file with an execute bit whose type is a binary
//!    (`application/x-executable`, `-pie-executable`) runs as itself; an
//!    executable *script* runs in a terminal that stays open until
//!    Enter, so its output is seen -- Total Commander's own behaviour for
//!    Enter on a program. A script without the execute bit is a
//!    document: it opens in the editor its type maps to.
//! 4. **Default application** from the association database
//!    ([`duet_meta::AssociationDb::default_for`]), else the first
//!    candidate for the type, else a clear notice naming the type.
//!
//! The tables (`MimeDb` + `AssociationDb`) are loaded once per process,
//! lazily, on the first launch -- on the Tokio runtime, never the UI
//! thread -- and cached in a `OnceLock`; a session doesn't pick up
//! `mimeapps.list` edits made while it runs (known_issues.md). Tests
//! inject their own tables instead ([`TablesSource`]). The
//! spawned child is reaped by a small named thread so it never lingers
//! as a zombie.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use duet_meta::{AssociationDb, LaunchError, LaunchPlan, MimeDb};
use gpui::{App, Global};

/// `[associations.overrides]` from `settings.toml`, installed as a
/// global once at startup (like every other settings-derived value).
pub(crate) struct LaunchSettings {
    pub(crate) overrides: Arc<BTreeMap<String, String>>,
}

impl Global for LaunchSettings {}

impl LaunchSettings {
    pub(crate) fn install(cx: &mut App, overrides: BTreeMap<String, String>) {
        cx.set_global(Self {
            overrides: Arc::new(overrides),
        });
    }

    /// The installed overrides, or none.
    pub(crate) fn overrides(cx: &App) -> Arc<BTreeMap<String, String>> {
        cx.try_global::<Self>()
            .map(|s| s.overrides.clone())
            .unwrap_or_default()
    }
}

/// The launch ended without an answer (its task died).
pub(crate) const NOT_STARTED: &str = "The program couldn\u{2019}t be started. Try again.";

/// The lookup tables -- see the module doc comment.
pub(crate) struct LaunchTables {
    mime: MimeDb,
    associations: AssociationDb,
}

impl LaunchTables {
    /// Loads the running user's databases. File I/O; call off the UI
    /// thread.
    fn load() -> Self {
        let data_dirs = mime_data_dirs();
        Self {
            mime: MimeDb::load(&data_dirs),
            associations: AssociationDb::load(
                &AssociationDb::default_config_dirs(),
                duet_meta::default_application_dirs(),
                &data_dirs,
            ),
        }
    }

    #[cfg(test)]
    pub(crate) fn from_parts(mime: MimeDb, associations: AssociationDb) -> Self {
        Self { mime, associations }
    }

    /// The MIME type of `path`: by name, else by content, else
    /// `application/octet-stream`.
    pub(crate) fn mime_of(&self, path: &Path) -> String {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if let Some(mime) = self.mime.mime_for_name(&name) {
            return mime.to_string();
        }
        duet_meta::sniff_file(path)
            .unwrap_or("application/octet-stream")
            .to_string()
    }
}

/// `$XDG_DATA_HOME` then each `$XDG_DATA_DIRS`, where `mime/` lives.
fn mime_data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local").join("share")))
    {
        dirs.push(home);
    }
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_string());
    dirs.extend(
        data_dirs
            .split(':')
            .filter(|d| !d.is_empty())
            .map(PathBuf::from),
    );
    dirs
}

static TABLES: OnceLock<Arc<LaunchTables>> = OnceLock::new();

/// The process-wide tables, loaded on first use (blocking file I/O --
/// call on the Tokio runtime).
fn tables() -> Arc<LaunchTables> {
    TABLES
        .get_or_init(|| Arc::new(LaunchTables::load()))
        .clone()
}

/// Which tables a launch uses: the process-wide ones ([`tables`]), or,
/// in tests, a set injected into the app ([`TestLaunchTables`]) so a
/// test needs no environment change and no per-process `OnceLock`.
/// Read on the UI thread ([`Self::current`]), resolved on the Tokio
/// runtime ([`Self::resolve`], which may load files).
#[derive(Clone, Default)]
pub(crate) struct TablesSource(Option<Arc<LaunchTables>>);

impl TablesSource {
    /// The source for launches started from `cx`. No I/O.
    pub(crate) fn current(cx: &App) -> Self {
        #[cfg(test)]
        if let Some(injected) = cx.try_global::<TestLaunchTables>() {
            return Self(Some(injected.0.clone()));
        }
        let _ = cx;
        Self(None)
    }

    /// The tables themselves (loads the process-wide set on first use:
    /// call on the Tokio runtime).
    pub(crate) fn resolve(self) -> Arc<LaunchTables> {
        self.0.unwrap_or_else(tables)
    }
}

/// Test-only tables, set as an app global: every launch started in that
/// app uses them instead of the user's databases.
#[cfg(test)]
pub(crate) struct TestLaunchTables(pub(crate) Arc<LaunchTables>);

#[cfg(test)]
impl Global for TestLaunchTables {}

/// One file to open, with what the launch policy needs to know about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OpenTarget {
    pub(crate) path: PathBuf,
    /// The file has an execute bit for the user.
    pub(crate) executable: bool,
}

/// What Enter/"Open" resolved a file to, before grouping.
enum Resolution {
    Override(String),
    Executable(LaunchPlan),
    Entry(duet_meta::DesktopEntry),
}

/// Whether a command in `Exec` syntax takes every file at once.
fn command_accepts_multiple(command: &str) -> bool {
    duet_meta::split_exec(command)
        .iter()
        .any(|token| token == "%F" || token == "%U")
}

/// An application offered in the "Open With" chooser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AppChoice {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) is_default: bool,
    pub(crate) terminal: bool,
}

/// The override command for `mime`/`file_name`, most specific key first
/// -- see the module doc comment.
pub(crate) fn override_for<'a>(
    overrides: &'a BTreeMap<String, String>,
    mime: &str,
    file_name: &str,
) -> Option<&'a str> {
    if let Some(cmd) = overrides.get(mime) {
        return Some(cmd);
    }
    let lower = file_name.to_lowercase();
    for (ix, _) in lower.match_indices('.') {
        if ix == 0 {
            continue;
        }
        if let Some(cmd) = overrides.get(&format!("*.{}", &lower[ix + 1..])) {
            return Some(cmd);
        }
    }
    if let Some((media, _)) = mime.split_once('/')
        && let Some(cmd) = overrides.get(&format!("{media}/*"))
    {
        return Some(cmd);
    }
    None
}

fn is_binary_executable(mime: &str) -> bool {
    matches!(
        mime,
        "application/x-executable"
            | "application/x-pie-executable"
            | "application/vnd.appimage"
            | "application/x-appimage"
    )
}

fn is_script(mime: &str) -> bool {
    matches!(
        mime,
        "application/x-shellscript"
            | "text/x-shellscript"
            | "text/x-python"
            | "text/x-python3"
            | "application/x-python"
            | "application/x-perl"
            | "text/x-perl"
            | "application/x-ruby"
            | "text/x-ruby"
            | "application/javascript"
            | "text/javascript"
            | "text/x-lua"
    )
}

fn resolve_one(
    tables: &LaunchTables,
    overrides: &BTreeMap<String, String>,
    path: &Path,
    executable: bool,
) -> Result<Resolution, String> {
    let mime = tables.mime_of(path);
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(command) = override_for(overrides, &mime, &file_name) {
        return Ok(Resolution::Override(command.to_string()));
    }
    if executable && is_binary_executable(&mime) {
        return Ok(Resolution::Executable(LaunchPlan::for_executable(
            path, false,
        )));
    }
    if executable && is_script(&mime) {
        return Ok(Resolution::Executable(LaunchPlan::for_executable(
            path, true,
        )));
    }
    tables
        .associations
        .default_for(&mime)
        .map(Resolution::Entry)
        .ok_or_else(|| format!("No application is associated with {mime} ({file_name})"))
}

/// The plan Enter on `path` runs -- see the module doc comment.
/// `executable`: the file has an execute bit for the user.
#[cfg(test)]
pub(crate) fn resolve_open(
    tables: &LaunchTables,
    overrides: &BTreeMap<String, String>,
    path: &Path,
    executable: bool,
) -> Result<LaunchPlan, String> {
    let target = OpenTarget {
        path: path.to_path_buf(),
        executable,
    };
    let (mut plans, errors) = plan_open_many(tables, overrides, std::slice::from_ref(&target));
    match (plans.pop(), errors.into_iter().next()) {
        (Some(plan), _) => Ok(plan),
        (None, Some(err)) => Err(err),
        (None, None) => Err("nothing to open".to_string()),
    }
}

/// The plans for opening several files with their *defaults* -- "Open"
/// on a selection. Consecutive files that resolve to the same
/// application are launched together when its `Exec` takes several
/// files (`%F`/`%U`: one player with a playlist), one instance per file
/// otherwise; executables and overrides follow the same rule. Files
/// that can't be resolved are reported, the rest still get their plans.
pub(crate) fn plan_open_many(
    tables: &LaunchTables,
    overrides: &BTreeMap<String, String>,
    targets: &[OpenTarget],
) -> (Vec<LaunchPlan>, Vec<String>) {
    let mut plans: Vec<LaunchPlan> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    // (grouping key, files) runs in selection order.
    let mut groups: Vec<(String, Resolution, Vec<PathBuf>)> = Vec::new();
    for target in targets {
        match resolve_one(tables, overrides, &target.path, target.executable) {
            Ok(Resolution::Executable(plan)) => plans.push(plan),
            Ok(resolution) => {
                let key = match &resolution {
                    Resolution::Override(command) => format!("override:{command}"),
                    Resolution::Entry(entry) => format!("entry:{}", entry.id),
                    Resolution::Executable(_) => unreachable!("handled above"),
                };
                match groups.last_mut() {
                    Some((last_key, _, files)) if *last_key == key => {
                        files.push(target.path.clone())
                    }
                    _ => groups.push((key, resolution, vec![target.path.clone()])),
                }
            }
            Err(err) => errors.push(err),
        }
    }
    for (_, resolution, files) in groups {
        match resolution {
            Resolution::Override(command) => {
                let batches: Vec<&[PathBuf]> = if command_accepts_multiple(&command) {
                    vec![&files[..]]
                } else {
                    files.chunks(1).collect()
                };
                for batch in batches {
                    match LaunchPlan::for_command(&command, batch) {
                        Some(plan) => plans.push(plan),
                        None => errors.push(format!("empty override command: {command}")),
                    }
                }
            }
            Resolution::Entry(entry) => {
                let batches: Vec<&[PathBuf]> = if entry.accepts_multiple() {
                    vec![&files[..]]
                } else {
                    files.chunks(1).collect()
                };
                for batch in batches {
                    match LaunchPlan::for_entry(&entry, batch) {
                        Some(plan) => plans.push(plan),
                        None => errors.push(format!("{} has no usable Exec line", entry.name)),
                    }
                }
            }
            Resolution::Executable(_) => unreachable!("never grouped"),
        }
    }
    (plans, errors)
}

/// The applications to offer for `path`, default first, and its type.
#[cfg(test)]
pub(crate) fn choices_for(tables: &LaunchTables, path: &Path) -> (String, Vec<AppChoice>) {
    let (mimes, choices) = choices_for_many(tables, std::slice::from_ref(&path.to_path_buf()));
    (mimes.into_iter().next().unwrap_or_default(), choices)
}

/// The applications that can open *every* one of `paths` -- "Open
/// With" on a selection: the first file's candidates in their order,
/// kept only when each other distinct type lists them too; marked
/// default only when they are the default for all. Returns the distinct
/// types too (for the "nothing handles" notice).
pub(crate) fn choices_for_many(
    tables: &LaunchTables,
    paths: &[PathBuf],
) -> (Vec<String>, Vec<AppChoice>) {
    let mut mimes: Vec<String> = Vec::new();
    for path in paths {
        let mime = tables.mime_of(path);
        if !mimes.contains(&mime) {
            mimes.push(mime);
        }
    }
    let Some(first) = mimes.first() else {
        return (mimes, Vec::new());
    };
    let others: Vec<Vec<duet_meta::Candidate>> = mimes[1..]
        .iter()
        .map(|mime| tables.associations.candidates(mime))
        .collect();
    let choices = tables
        .associations
        .candidates(first)
        .into_iter()
        .filter_map(|c| {
            let mut is_default = c.is_default;
            for list in &others {
                let same = list.iter().find(|o| o.entry.id == c.entry.id)?;
                is_default &= same.is_default;
            }
            Some(AppChoice {
                id: c.entry.id.clone(),
                name: c.entry.name.clone(),
                is_default,
                terminal: c.entry.terminal,
            })
        })
        .collect();
    (mimes, choices)
}

/// The plan for opening `path` with the application `id` picked in the
/// chooser.
#[cfg(test)]
pub(crate) fn plan_for_choice(
    tables: &LaunchTables,
    id: &str,
    path: &Path,
) -> Result<LaunchPlan, String> {
    plans_for_choice_many(tables, id, std::slice::from_ref(&path.to_path_buf()))
        .and_then(|mut plans| plans.pop().ok_or_else(|| "nothing to open".to_string()))
}

/// The plans for opening `paths` with the application `id`: one plan
/// when its `Exec` takes several files, else one per file.
pub(crate) fn plans_for_choice_many(
    tables: &LaunchTables,
    id: &str,
    paths: &[PathBuf],
) -> Result<Vec<LaunchPlan>, String> {
    let entry = tables
        .associations
        .desktop()
        .entry(id)
        .ok_or_else(|| format!("{id} is no longer installed"))?;
    let batches: Vec<&[PathBuf]> = if entry.accepts_multiple() {
        vec![paths]
    } else {
        paths.chunks(1).collect()
    };
    batches
        .into_iter()
        .map(|batch| {
            LaunchPlan::for_entry(&entry, batch)
                .ok_or_else(|| format!("{} has no usable Exec line", entry.name))
        })
        .collect()
}

/// Launches every plan, collecting the failures into one message.
pub(crate) fn launch_all(plans: &[LaunchPlan]) -> Result<(), String> {
    let errors: Vec<String> = plans.iter().filter_map(|plan| launch(plan).err()).collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Starts `plan` detached. The error is user-readable ("program not found:
/// evince").
pub(crate) fn launch(plan: &LaunchPlan) -> Result<(), String> {
    start(plan).map_err(|err| format!("{}: {err}", plan.label))
}

/// The one way from Duet's window to another program: everything that opens
/// one comes through here. In a test of this crate nothing is started
/// ([`fake`]).
pub(crate) fn start(plan: &LaunchPlan) -> Result<(), LaunchError> {
    #[cfg(not(test))]
    return start_program(plan);
    #[cfg(test)]
    return fake::start(plan);
}

/// Starts `plan` for real and reaps it in the background.
fn start_program(plan: &LaunchPlan) -> Result<(), LaunchError> {
    let mut child = duet_meta::spawn(plan)?;
    let label = plan.label.clone();
    // A thread rather than a Tokio task: it may outlive the runtime that
    // called us, and `wait` blocks.
    let _ = std::thread::Builder::new()
        .name("duet-reap".to_string())
        .spawn(move || {
            let _ = child.wait();
            tracing::debug!(target: "duet_ui::launcher", "{label} exited");
        });
    Ok(())
}

/// What a test sees of the programs it would have started. A test that
/// presses Enter on a file must not open it on the desktop it runs on.
#[cfg(test)]
pub(crate) mod fake {
    use std::sync::Mutex;

    use super::{LaunchError, LaunchPlan};

    static STARTED: Mutex<Vec<LaunchPlan>> = Mutex::new(Vec::new());

    pub(super) fn start(plan: &LaunchPlan) -> Result<(), LaunchError> {
        let program = plan.argv.first().cloned().unwrap_or_default();
        if !duet_meta::desktop::program_exists(&program) {
            return Err(LaunchError::ProgramNotFound(program));
        }
        let mut started = STARTED.lock().unwrap_or_else(|e| e.into_inner());
        started.push(plan.clone());
        Ok(())
    }

    /// Everything that was to be started so far, by this process's tests.
    pub(crate) fn started() -> Vec<LaunchPlan> {
        STARTED.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// [`plan_open_many`] + launch with `source`'s tables: "Open" on a
/// selection, for the Tokio runtime. Everything that resolved is
/// launched; the labels of what ran come back with any failures.
pub(crate) fn open_default_many(
    source: TablesSource,
    overrides: &BTreeMap<String, String>,
    targets: &[OpenTarget],
) -> (Vec<String>, Vec<String>) {
    let tables = source.resolve();
    let (plans, mut errors) = plan_open_many(&tables, overrides, targets);
    let mut labels = Vec::new();
    for plan in &plans {
        match launch(plan) {
            Ok(()) => labels.push(plan.label.clone()),
            Err(err) => errors.push(err),
        }
    }
    (labels, errors)
}

/// Whether `[associations.overrides]` names a command for `path`. Reads
/// files: on the Tokio runtime.
pub(crate) fn is_overridden(
    source: TablesSource,
    overrides: &BTreeMap<String, String>,
    path: &Path,
) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    override_for(overrides, &source.resolve().mime_of(path), &name).is_some()
}

/// Whether nothing would open `target`: no override, no associated
/// application, and it is no program. Reads files: on the Tokio runtime.
pub(crate) fn is_unassociated(
    source: TablesSource,
    overrides: &BTreeMap<String, String>,
    target: &OpenTarget,
) -> bool {
    resolve_one(
        &source.resolve(),
        overrides,
        &target.path,
        target.executable,
    )
    .is_err()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, LaunchTables) {
        let root = tempfile::tempdir().unwrap();
        let apps = root.path().join("applications");
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::write(
            apps.join("editor.desktop"),
            "[Desktop Entry]\nType=Application\nName=Editor\nExec=sh -c true %f\nMimeType=text/plain;\n",
        )
        .unwrap();
        std::fs::write(
            apps.join("viewer.desktop"),
            "[Desktop Entry]\nType=Application\nName=Viewer\nExec=sh -c true %U\nTerminal=false\nMimeType=application/pdf;\n",
        )
        .unwrap();
        std::fs::write(
            apps.join("mimeinfo.cache"),
            "[MIME Cache]\ntext/plain=editor.desktop;\napplication/pdf=viewer.desktop;\n",
        )
        .unwrap();
        let mime_dir = root.path().join("mime");
        std::fs::create_dir_all(&mime_dir).unwrap();
        std::fs::write(
            mime_dir.join("subclasses"),
            "application/x-shellscript text/plain\ntext/x-python text/plain\n",
        )
        .unwrap();
        let mut mime = MimeDb::default();
        mime.parse_globs2("50:text/plain:*.txt\n50:application/pdf:*.pdf\n50:application/x-shellscript:*.sh\n50:text/markdown:*.md\n");
        let associations = AssociationDb::load(&[], vec![apps], &[root.path().to_path_buf()]);
        (root, LaunchTables::from_parts(mime, associations))
    }

    #[test]
    fn classification_uses_names_then_content() {
        let (root, tables) = fixture();
        let txt = root.path().join("a.txt");
        std::fs::write(&txt, "hi").unwrap();
        assert_eq!(tables.mime_of(&txt), "text/plain");
        let script = root.path().join("run");
        std::fs::write(&script, "#!/bin/sh\necho\n").unwrap();
        assert_eq!(tables.mime_of(&script), "application/x-shellscript");
        let blob = root.path().join("blob");
        std::fs::write(&blob, [0u8, 1, 2, 3, 0xff]).unwrap();
        assert_eq!(tables.mime_of(&blob), "application/octet-stream");
        assert_eq!(
            tables.mime_of(Path::new("/nonexistent/x")),
            "application/octet-stream"
        );
    }

    #[test]
    fn overrides_match_type_then_extension_then_media_class() {
        let mut overrides = BTreeMap::new();
        overrides.insert("text/markdown".to_string(), "mdviewer %f".to_string());
        overrides.insert("*.tar.gz".to_string(), "untar %f".to_string());
        overrides.insert("image/*".to_string(), "imgview %f".to_string());
        assert_eq!(
            override_for(&overrides, "text/markdown", "README.md"),
            Some("mdviewer %f")
        );
        assert_eq!(
            override_for(&overrides, "application/gzip", "A.TAR.GZ"),
            Some("untar %f")
        );
        assert_eq!(
            override_for(&overrides, "image/png", "x.png"),
            Some("imgview %f")
        );
        assert_eq!(override_for(&overrides, "text/plain", "x.txt"), None);
    }

    #[test]
    fn resolve_open_applies_the_policy_in_order() {
        let (root, tables) = fixture();
        let overrides: BTreeMap<String, String> = BTreeMap::new();

        let pdf = root.path().join("doc.pdf");
        std::fs::write(&pdf, "%PDF-1.4").unwrap();
        let plan = resolve_open(&tables, &overrides, &pdf, false).unwrap();
        assert_eq!(plan.label, "Viewer");
        assert_eq!(plan.argv[..3], ["sh", "-c", "true"]);
        assert!(plan.argv[3].starts_with("file://"), "%U gives a URI");

        // An executable script runs in a terminal; the same script
        // without the bit opens as a document (subclass of text/plain).
        let script = root.path().join("run.sh");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        let plan = resolve_open(&tables, &overrides, &script, true).unwrap();
        assert_eq!(plan.argv, [script.to_string_lossy().into_owned()]);
        assert!(plan.terminal);
        let plan = resolve_open(&tables, &overrides, &script, false).unwrap();
        assert_eq!(plan.label, "Editor");

        // An executable binary runs as itself, no terminal.
        let bin = root.path().join("prog");
        std::fs::write(&bin, b"\x7fELF\x02").unwrap();
        let plan = resolve_open(&tables, &overrides, &bin, true).unwrap();
        assert_eq!(plan.argv, [bin.to_string_lossy().into_owned()]);
        assert!(!plan.terminal);
        // ...but not without the bit.
        let err = resolve_open(&tables, &overrides, &bin, false).unwrap_err();
        assert!(err.contains("application/x-executable"), "{err}");

        // An override beats everything.
        let mut overrides = BTreeMap::new();
        overrides.insert("*.pdf".to_string(), "mypdf --view %f".to_string());
        let plan = resolve_open(&tables, &overrides, &pdf, false).unwrap();
        assert_eq!(
            plan.argv,
            vec![
                "mypdf".to_string(),
                "--view".to_string(),
                pdf.to_string_lossy().into_owned()
            ]
        );

        // No association: a notice naming the type and file.
        let md = root.path().join("notes.md");
        std::fs::write(&md, "# x").unwrap();
        let err = resolve_open(&tables, &BTreeMap::new(), &md, false).unwrap_err();
        assert!(
            err.contains("text/markdown") && err.contains("notes.md"),
            "{err}"
        );
    }

    #[test]
    fn choices_list_the_default_first_and_plans_for_a_choice() {
        let (root, tables) = fixture();
        let script = root.path().join("run.sh");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        let (mime, choices) = choices_for(&tables, &script);
        assert_eq!(mime, "application/x-shellscript");
        assert_eq!(choices.len(), 1, "the parent type's editor");
        assert_eq!(choices[0].name, "Editor");
        assert!(
            !choices[0].is_default,
            "inherited, not the type's own default"
        );
        let plan = plan_for_choice(&tables, "editor.desktop", &script).unwrap();
        assert_eq!(plan.label, "Editor");
        assert!(plan_for_choice(&tables, "gone.desktop", &script).is_err());
    }

    #[test]
    fn a_selection_is_grouped_per_application_and_per_exec_arity() {
        let (root, _) = fixture();
        // A playlist-style entry (%U) next to the per-file editor (%f).
        std::fs::write(
            root.path().join("applications/player.desktop"),
            "[Desktop Entry]\nType=Application\nName=Player\nExec=sh -c true %U\nMimeType=video/mp4;\n",
        )
        .unwrap();
        std::fs::write(
            root.path().join("applications/mimeinfo.cache"),
            "[MIME Cache]\ntext/plain=editor.desktop;\napplication/pdf=viewer.desktop;\nvideo/mp4=player.desktop;\n",
        )
        .unwrap();
        let mut mime = MimeDb::default();
        mime.parse_globs2(
            "50:text/plain:*.txt\n50:video/mp4:*.mp4\n50:application/x-shellscript:*.sh\n",
        );
        let associations = AssociationDb::load(
            &[],
            vec![root.path().join("applications")],
            &[root.path().to_path_buf()],
        );
        let tables = LaunchTables::from_parts(mime, associations);
        let mk = |name: &str, executable: bool| {
            let path = root.path().join(name);
            std::fs::write(&path, "x").unwrap();
            OpenTarget { path, executable }
        };
        let targets = vec![
            mk("a.mp4", false),
            mk("b.mp4", false),
            mk("one.txt", false),
            mk("two.txt", false),
            mk("run.sh", true),
            mk("c.mp4", false),
        ];
        let (plans, errors) = plan_open_many(&tables, &BTreeMap::new(), &targets);
        assert!(errors.is_empty(), "{errors:?}");
        let labels: Vec<&str> = plans.iter().map(|p| p.label.as_str()).collect();
        // The script runs on its own; the two videos share one player
        // instance (%U), the two texts get one editor each (%f), the third
        // video is a new run because it isn't consecutive.
        assert_eq!(labels, ["run.sh", "Player", "Editor", "Editor", "Player"]);
        let player = &plans[1];
        assert_eq!(player.argv.len(), 3 + 2, "sh -c true plus both URIs");
        assert!(player.argv[3].ends_with("/a.mp4") && player.argv[4].ends_with("/b.mp4"));
        assert_eq!(plans[2].argv.len(), 3 + 1, "one file per editor instance");

        // Open With on a mixed selection offers only what handles both.
        let (mimes, choices) =
            choices_for_many(&tables, &[targets[0].path.clone(), targets[2].path.clone()]);
        assert_eq!(mimes, ["video/mp4", "text/plain"]);
        assert!(
            choices.is_empty(),
            "player and editor handle different types"
        );
        let (_, choices) =
            choices_for_many(&tables, &[targets[0].path.clone(), targets[1].path.clone()]);
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].name, "Player");
        let plans = plans_for_choice_many(
            &tables,
            "player.desktop",
            &[targets[0].path.clone(), targets[1].path.clone()],
        )
        .unwrap();
        assert_eq!(plans.len(), 1, "%U: one playlist");
        let plans = plans_for_choice_many(
            &tables,
            "editor.desktop",
            &[targets[2].path.clone(), targets[3].path.clone()],
        )
        .unwrap();
        assert_eq!(plans.len(), 2, "%f: one instance per file");
    }

    /// A program is started here and nowhere else in this crate, so that
    /// tests can be kept from it.
    #[test]
    fn only_this_module_starts_programs() {
        fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    sources(&path, found);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    found.push(path);
                }
            }
        }
        let mut found = Vec::new();
        sources(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut found,
        );
        assert!(found.len() > 20);
        // Not written out, or this file would be found by it.
        let real = [
            ["duet_meta", "spawn"].join("::"),
            ["launch", "spawn"].join("::"),
            ["cx", "open_url("].join("."),
        ];
        let command = ["Command", "new("].join("::");
        // Duet itself as the SVG helper, and `mkfifo` in tests.
        let commands = ["svg_helper.rs", "viewer/worker.rs", "workspace.rs"];
        for path in found {
            let text = std::fs::read_to_string(&path).unwrap();
            let calls: usize = real.iter().map(|call| text.matches(call).count()).sum();
            let here = path.ends_with("src/launcher.rs");
            assert_eq!(calls, usize::from(here), "{}", path.display());
            let allowed = commands.iter().any(|name| path.ends_with(name));
            assert!(allowed || !text.contains(&command), "{}", path.display());
            // Under its bare name it would not be found above.
            let imports = text
                .split("\nuse ")
                .skip(1)
                .chain(text.split(" use ").skip(1));
            for import in imports.filter_map(|rest| rest.split(';').next()) {
                let mut names = import.split(|c: char| !(c.is_alphanumeric() || c == '_'));
                let starts = import.starts_with("duet_meta") && names.any(|name| name == "spawn");
                assert!(!starts, "{}: use {import}", path.display());
            }
        }
    }

    #[test]
    fn a_test_starts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started");
        for terminal in [false, true] {
            let plan = LaunchPlan {
                argv: vec!["touch".into(), marker.display().to_string()],
                cwd: None,
                terminal,
                label: "touch".into(),
            };
            launch(&plan).unwrap();
            assert!(fake::started().contains(&plan));
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!marker.exists(), "the real program ran");
    }

    #[test]
    fn a_program_runs_detached_and_failures_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let plan = LaunchPlan {
            argv: vec![
                "sh".into(),
                "-c".into(),
                format!("echo launched > '{}'", marker.display()),
            ],
            cwd: None,
            terminal: false,
            label: "sh".into(),
        };
        start_program(&plan).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !marker.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(marker.exists(), "the detached child ran");
        let missing = LaunchPlan {
            argv: vec!["definitely-not-installed-xyz".into()],
            cwd: None,
            terminal: false,
            label: "Nope".into(),
        };
        let err = launch(&missing).unwrap_err();
        assert!(err.starts_with("Nope: program not found"), "{err}");
    }
}
