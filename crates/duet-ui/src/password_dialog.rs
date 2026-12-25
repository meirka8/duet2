// SPDX-License-Identifier: MIT
//! The question for the password of an encrypted archive (T-6.1.5).
//!
//! Whoever could not read something for want of a password sends a
//! [`Question`]; `Workspace::ask_password` shows it. The dialog tries what
//! is typed by doing the very thing that failed, off the UI thread
//! (`Archives::unlock`), and says "wrong password" itself; the asker only
//! hears how it ended, through [`Question::answer`]. Opening an archive
//! inside another one may need a password for each: the dialog then asks for
//! the next.
//!
//! **Once per session.** A password that fits is remembered for its archive
//! by the mount table's `PasswordCache`, in memory only, so that nobody asks
//! again before Duet quits. The dialog has it in its field
//! (`duet_widgets::password`, wiped with the dialog) and hands on `Secret`s,
//! which wipe themselves.
//!
//! Enter tries the password, Esc gives up (also while one is tried), Alt+S
//! shows the text. While a password is tried the field is locked and Enter
//! does nothing.

use duet_types::VPath;
use duet_vfs::mount::Secret;
use duet_widgets::password::{PasswordChanged, PasswordField};
use duet_widgets::theme::TokenPalette;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, Focusable as _, FontWeight, InteractiveElement as _,
    IntoElement, KeyBinding, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, Window, actions, div,
    px,
};
use tokio::sync::{oneshot, watch};

use crate::archives::{Archives, OpenError, OpenTicket, PasswordNeed, ToUnlock, Unlocked, Why};
use crate::delete_dialog::whole_name_line;
use crate::dialog_job::SAID_AFTER;
use crate::location::{PanelLocation, escape_for_display};
use crate::workspace::Workspace;

actions!(
    duet_password_dialog,
    [TryPassword, GiveUpPassword, TogglePasswordShown]
);

pub(crate) fn bind_password_dialog_keys(cx: &mut App) {
    let here = Some("PasswordDialog");
    cx.bind_keys([
        KeyBinding::new("enter", TryPassword, here),
        KeyBinding::new("escape", GiveUpPassword, here),
        KeyBinding::new("alt-s", TogglePasswordShown, here),
    ]);
}

/// What needs a password.
pub(crate) struct Question {
    pub(crate) need: PasswordNeed,
    /// What failed, to be done again with the password.
    pub(crate) what: ToUnlock,
    /// How it ended: done, failed for another reason than the password, or
    /// [`OpenError::Cancelled`]. Dropped, it is the same as that.
    pub(crate) answer: oneshot::Sender<Result<Unlocked, OpenError>>,
    /// Its sender is dropped when nobody wants the answer any more: the
    /// dialog closes.
    pub(crate) wanted: watch::Receiver<()>,
}

/// A password being tried. Dropping it stops that; the password is then
/// forgotten.
struct Trying {
    ticket: OpenTicket,
    task: tokio::task::AbortHandle,
    /// It takes long enough to say so.
    shown: bool,
}

impl Drop for Trying {
    fn drop(&mut self) {
        self.ticket.cancel();
        self.task.abort();
    }
}

pub(crate) struct PasswordDialogState {
    need: PasswordNeed,
    what: ToUnlock,
    /// `None` once it is given.
    answer: Option<oneshot::Sender<Result<Unlocked, OpenError>>>,
    field: Entity<PasswordField>,
    trying: Option<Trying>,
    /// Counts the attempts, so that one given up is not heard of.
    attempt: u64,
    /// Why the last password was not taken, until the text changes. Enter
    /// (held down) does not try the same one again.
    refused: Option<&'static str>,
    archives: Archives,
    runtime: tokio::runtime::Handle,
    workspace: WeakEntity<Workspace>,
    _subscriptions: Vec<Subscription>,
}

impl PasswordDialogState {
    pub(crate) fn new(
        question: Question,
        runtime: tokio::runtime::Handle,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let Question {
            need,
            what,
            answer,
            mut wanted,
        } = question;
        let field = cx.new(PasswordField::new);
        window.focus(&field.focus_handle(cx));
        cx.spawn_in(window, async move |this, cx| {
            // Nothing is ever sent: this is the sender's end.
            while wanted.changed().await.is_ok() {}
            let _ = this.update_in(cx, |this, window, cx| this.end(None, window, cx));
        })
        .detach();
        let changed = cx.subscribe(&field, |this, _, _: &PasswordChanged, cx| {
            this.refused = None;
            cx.notify();
        });
        Self {
            refused: (need.why != Why::Missing).then_some(OLD_ONE_WRONG),
            need,
            what,
            answer: Some(answer),
            field,
            trying: None,
            attempt: 0,
            archives: Archives::current(&runtime, cx),
            runtime,
            workspace,
            _subscriptions: vec![changed],
        }
    }

    #[cfg(test)]
    pub(crate) fn field(&self) -> &Entity<PasswordField> {
        &self.field
    }

    #[cfg(test)]
    pub(crate) fn is_trying(&self) -> bool {
        self.trying.is_some()
    }

    #[cfg(test)]
    pub(crate) fn refused(&self) -> Option<&'static str> {
        self.refused
    }

    /// The archive or file it is about, whole.
    #[cfg(test)]
    pub(crate) fn about(&self) -> String {
        path_of(&self.need.at)
    }

    /// Enter.
    fn try_it(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Nothing typed yet (the Enter that brought the dialog up, held
        // down), one is being tried, or it is the one that was refused.
        let typed_wrong = self.attempt > 0 && self.refused.is_some();
        if self.trying.is_some() || typed_wrong || self.field.read(cx).is_empty() {
            return;
        }
        let secret = self
            .field
            .read(cx)
            .read(|text| Secret::from_slice(text.as_bytes()));
        self.refused = None;
        self.attempt += 1;
        let attempt = self.attempt;
        let ticket = OpenTicket::default();
        let (tx, rx) = oneshot::channel();
        let task = self.runtime.spawn({
            let (archives, what) = (self.archives.clone(), self.what.clone());
            let (mount, ticket) = (self.need.at.mount().clone(), ticket.clone());
            async move {
                let _ = tx.send(archives.unlock(&what, &mount, secret, &ticket).await);
            }
        });
        self.trying = Some(Trying {
            ticket,
            task: task.abort_handle(),
            shown: false,
        });
        self.field.update(cx, |field, cx| field.lock(true, cx));
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAID_AFTER).await;
            let _ = this.update(cx, |this, cx| {
                if let Some(trying) = this.trying.as_mut().filter(|_| this.attempt == attempt) {
                    trying.shown = true;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.spawn_in(window, async move |this, cx| {
            let result = rx.await.unwrap_or(Err(OpenError::Cancelled));
            let _ = this.update_in(cx, |this, window, cx| {
                if this.attempt == attempt && this.trying.take().is_some() {
                    this.tried(result, window, cx);
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn tried(
        &mut self,
        result: Result<Unlocked, OpenError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let need = result.as_ref().err().and_then(OpenError::password_need);
        let Some(need) = need else {
            self.end(Some(result), window, cx);
            return;
        };
        self.field.update(cx, |field, cx| field.lock(false, cx));
        if need.at.mount() == self.need.at.mount() {
            self.refused = Some(match need.why {
                Why::Missing | Why::Wrong => "Wrong password.",
                Why::WrongOrDamaged => "The password is wrong, or the file is damaged.",
            });
            self.field.update(cx, |field, cx| field.select_all(cx));
        } else {
            // That one was right, and what is inside has one of its own.
            self.field.update(cx, |field, cx| {
                field.clear(cx);
                field.show(false, cx);
            });
            self.refused = (need.why != Why::Missing).then_some(OLD_ONE_WRONG);
            self.attempt += 1;
            self.need = need;
        }
        cx.notify();
    }

    /// Closes the dialog with this answer, or without one.
    fn end(
        &mut self,
        result: Option<Result<Unlocked, OpenError>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.trying = None;
        let fits = matches!(result, Some(Ok(_)));
        // The dialog first: who hears the answer may move the focus.
        let _ = self.workspace.update(cx, |workspace, cx| {
            workspace.close_password_dialog(fits, window, cx);
        });
        if let (Some(answer), Some(result)) = (self.answer.take(), result) {
            let _ = answer.send(result);
        }
    }

    fn toggle_shown(&mut self, cx: &mut Context<Self>) {
        self.field
            .update(cx, |field, cx| field.show(!field.is_shown(), cx));
        cx.notify();
    }

    /// One whole message per case (T-9.1.14).
    fn title(&self) -> String {
        let archive = self.need.at.mount().parent();
        let name = archive.and_then(|file| file.inner().file_name());
        let name = escape_for_display(name.unwrap_or_default());
        format!("Password for \u{201c}{name}\u{201d}:")
    }
}

const OLD_ONE_WRONG: &str = "The password given before doesn\u{2019}t open it.";

/// The archive, with those around it, or the file in it.
fn path_of(at: &VPath) -> String {
    let at = match (at.parent(), at.mount().parent()) {
        (None, Some(file)) => file.clone(),
        _ => at.clone(),
    };
    let path = match duet_vfs::local::local_path(&at) {
        Ok(path) => path.to_string_lossy().into_owned(),
        Err(_) => PanelLocation::Virtual(at).path_text(),
    };
    escape_for_display(&path).into_owned()
}

impl Render for PasswordDialogState {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = TokenPalette::current(cx);
        let checking = self.trying.as_ref().is_some_and(|trying| trying.shown);
        let hint = match checking {
            true => "Checking the password\u{2026} (Esc cancels)",
            false => {
                "Enter to open, Esc to cancel. Duet remembers the password for this archive \
                 until you quit, and never saves it."
            }
        };
        let shown = match self.field.read(cx).is_shown() {
            true => "[x] Show the password (Alt+S)",
            false => "[ ] Show the password (Alt+S)",
        };
        div()
            .id("password-dialog")
            .key_context("PasswordDialog")
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .child(div().font_weight(FontWeight::BOLD).child(self.title()))
            .child(whole_name_line(path_of(&self.need.at)))
            .child(self.field.clone())
            .when_some(self.refused, |this, why| {
                this.child(
                    div()
                        .debug_selector(|| "password-refused".to_string())
                        .text_size(px(11.))
                        .text_color(tokens.color.error)
                        .child(why),
                )
            })
            .child(
                div()
                    .id("show-password")
                    .text_size(px(11.))
                    .cursor_pointer()
                    .child(SharedString::new_static(shown))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_shown(cx))),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(tokens.color.statusbar_fg)
                    .child(hint),
            )
            .on_action(cx.listener(|this, _: &TryPassword, window, cx| this.try_it(window, cx)))
            .on_action(cx.listener(|this, _: &GiveUpPassword, window, cx| {
                this.end(None, window, cx);
            }))
            .on_action(cx.listener(|this, _: &TogglePasswordShown, _, cx| this.toggle_shown(cx)))
    }
}
