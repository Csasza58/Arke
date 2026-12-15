//! The description field under the preview's title, above Info.
//!
//! Reading and writing go through [`crate::descriptions`] on a background thread. A failure to
//! open the database is shown in the pane; it does not stop the preview.

use std::path::{Path, PathBuf};
use std::time::Duration;

use arke_core::Entry;
use gpui::{
    AnyElement, ClickEvent, Context, Entity, Focusable as _, SharedString, Window, div, prelude::*,
};
use rust_i18n::t;

use super::super::spawn_thread;
use super::pane::PreviewPane;
use crate::components::{Button, ButtonVariant};
use crate::descriptions::{self, Error};
use crate::text_input::{InputEvent, TextInput};
use crate::theme;

/// The field and the load or save that belongs to the file on screen.
pub(super) struct DescriptionEditor {
    input: Entity<TextInput>,
    /// The file the field is editing. None for a folder, a remote item, or an empty selection.
    path: Option<PathBuf>,
    /// Bumped for every load and save. A result from an older one is dropped.
    generation: u64,
    /// The user has typed since the text was last loaded or saved.
    edited: bool,
    /// The text last loaded or sent to be saved, so a late load can tell a typed change.
    known: String,
    error: Option<SharedString>,
    /// Re-reads left after a miss. A copy or move can show the new file before its bytes are
    /// the ones the description was saved for; the field asks again instead of staying blank.
    retries_left: u8,
    /// A timed re-read is waiting, so another miss doesn't stack one.
    retry_pending: bool,
}

/// How many times a miss is read again, a fifth of a second apart.
const RETRIES: u8 = 4;

impl DescriptionEditor {
    pub(super) fn new(cx: &mut Context<PreviewPane>) -> Self {
        let input = cx.new(|cx| {
            let mut input =
                TextInput::new(t!("preview.description_placeholder").to_string(), cx).key_stop();
            input.set_wrap(Some(4), cx);
            input.align_wrap_to_start(cx);
            input
        });
        Self {
            input,
            path: None,
            generation: 0,
            edited: false,
            known: String::new(),
            error: None,
            retries_left: RETRIES,
            retry_pending: false,
        }
    }

    /// The input, so the pane can hear Enter and edits.
    pub(super) fn input(&self) -> &Entity<TextInput> {
        &self.input
    }

    pub(super) fn on_input(&mut self, event: &InputEvent, cx: &mut Context<PreviewPane>) {
        match event {
            InputEvent::Changed => self.edited = true,
            InputEvent::Confirm => self.save(cx),
            InputEvent::Cancel => {}
        }
    }

    /// Shows `path` when `enabled`, and loads its description. `reload` reads it again for the
    /// same path (the file was saved over) unless the user is mid-edit.
    pub(super) fn watch(
        &mut self,
        path: &Path,
        enabled: bool,
        reload: bool,
        cx: &mut Context<PreviewPane>,
    ) {
        if !enabled {
            self.dismiss(cx);
            return;
        }
        let same = self.path.as_deref() == Some(path);
        if same && (!reload || self.edited) {
            return;
        }
        let generation = self.bump();
        if !same {
            // A new file starts empty. `edited` goes false before the clear, so a Confirm that
            // lands on this clear (Enter while the selection moves) cannot delete the description
            // the previous file shares with its copies.
            self.edited = false;
            self.retries_left = RETRIES;
            self.retry_pending = false;
            self.known.clear();
            self.error = None;
            self.input
                .update(cx, |input, cx| input.set_text(String::new(), cx));
        }
        self.path = Some(path.to_path_buf());
        Self::spawn_load(generation, path.to_path_buf(), cx);
        cx.notify();
    }

    /// Drops the field. A second call, and a call when nothing is shown, does not redraw.
    pub(super) fn dismiss(&mut self, cx: &mut Context<PreviewPane>) {
        if self.path.is_none() && self.error.is_none() {
            return;
        }
        self.bump();
        self.path = None;
        self.edited = false;
        self.retry_pending = false;
        self.known.clear();
        self.error = None;
        self.input
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        cx.notify();
    }

    /// Types `text` and saves it. Tests use this for Mentés after an edit.
    #[cfg(test)]
    pub(super) fn save_text(&mut self, text: String, cx: &mut Context<PreviewPane>) {
        self.edited = true;
        self.input.update(cx, |input, cx| input.set_text(text, cx));
        self.save(cx);
    }

    /// Writes the field. Blank text the user typed, or the Delete button, deletes the description.
    pub(super) fn save(&mut self, cx: &mut Context<PreviewPane>) {
        self.write(false, cx);
    }

    /// Writes the field. `explicit_delete` is the Delete button: it removes the description even
    /// though clearing the box did not count as an edit. A blank field left by switching files
    /// does not, or that save would delete the fingerprint a copy still shares.
    fn write(&mut self, explicit_delete: bool, cx: &mut Context<PreviewPane>) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let mut text = self.input.read(cx).text().to_owned();
        if text.trim().is_empty() {
            text.clear();
            self.input
                .update(cx, |input, cx| input.set_text(String::new(), cx));
        }
        if text.is_empty() && !explicit_delete && !self.edited {
            return;
        }
        let generation = self.bump();
        self.known.clone_from(&text);
        self.edited = false;
        self.error = None;
        let (tx, rx) = flume::bounded(1);
        spawn_thread("description", move || {
            let outcome = if text.is_empty() {
                descriptions::delete(&path)
            } else {
                descriptions::set(&path, &text, descriptions::Source::Manual).map(|_| ())
            };
            let _ = tx.send(outcome);
        });
        cx.spawn(async move |this, cx| {
            let Ok(outcome) = rx.recv_async().await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                this.desc.apply_save(generation, outcome, cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// Clears the field and deletes the stored description.
    pub(super) fn delete(&mut self, cx: &mut Context<PreviewPane>) {
        self.input
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        self.write(true, cx);
    }

    /// The block for the file on screen. Drawn whenever the preview is a local file, including
    /// while its text is still being read, so a tall preview cannot hide it by failing the path
    /// check.
    pub(super) fn section(&self, window: &Window, cx: &mut Context<PreviewPane>) -> AnyElement {
        let title = SharedString::from(t!("preview.description").into_owned());
        let focused = self.input.focus_handle(cx).is_focused(window);
        let error = self.error.clone();
        div()
            .id("file-description")
            .debug_selector(|| "file-description".into())
            .flex_none()
            .flex()
            .flex_col()
            .gap(theme::s_6())
            .w_full()
            .child(
                div()
                    .text_size(theme::fs_12())
                    .text_color(theme::text_subtle())
                    .when(crate::a11y::active(), |row| {
                        row.child(crate::a11y::label_scope(title.clone()))
                    })
                    .child(title),
            )
            .child(
                div()
                    .w_full()
                    .min_h(theme::h_ctl() * 2.)
                    .px(theme::s_8())
                    .py(theme::s_4())
                    .flex()
                    .flex_col()
                    .rounded(theme::r_8())
                    .border_1()
                    .bg(if focused {
                        theme::surface()
                    } else {
                        theme::wash()
                    })
                    .border_color(if focused {
                        theme::signal_line()
                    } else {
                        theme::line()
                    })
                    .child(self.input.clone()),
            )
            .child(crate::a11y::end_label_scope())
            .child(
                div()
                    .flex()
                    .flex_none()
                    .gap(theme::s_8())
                    .child(
                        Button::new(
                            "description-save",
                            t!("preview.description_save").to_string(),
                        )
                        .variant(ButtonVariant::Primary)
                        .key_stop()
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.desc.save(cx))),
                    )
                    .child(
                        Button::new(
                            "description-delete",
                            t!("preview.description_delete").to_string(),
                        )
                        .key_stop()
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.desc.delete(cx))),
                    ),
            )
            .children(error.map(|text| {
                div()
                    .text_size(theme::fs_12())
                    .text_color(theme::danger())
                    .child(text)
            }))
            .into_any_element()
    }

    fn bump(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    fn spawn_load(generation: u64, path: PathBuf, cx: &mut Context<PreviewPane>) {
        let (tx, rx) = flume::bounded(1);
        spawn_thread("description", move || {
            let _ = tx.send(descriptions::get(&path));
        });
        cx.spawn(async move |this, cx| {
            let Ok(outcome) = rx.recv_async().await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                this.desc.apply_load(generation, outcome, cx);
            });
        })
        .detach();
    }

    fn apply_load(
        &mut self,
        generation: u64,
        outcome: Result<Option<descriptions::Description>, Error>,
        cx: &mut Context<PreviewPane>,
    ) {
        if self.generation != generation || self.edited {
            return;
        }
        match outcome {
            Ok(Some(desc)) => {
                self.known.clone_from(&desc.text);
                self.error = None;
                self.input
                    .update(cx, |input, cx| input.set_text(desc.text, cx));
            }
            Ok(None) => {
                self.known.clear();
                self.error = None;
                self.input
                    .update(cx, |input, cx| input.set_text(String::new(), cx));
                self.schedule_retry(cx);
            }
            Err(err) => {
                if !self.schedule_retry(cx) {
                    self.error = Some(message(&err));
                }
            }
        }
        cx.notify();
    }

    /// Reads the file again after a miss. The preview can meet a copy while `CopyFile2` (or the
    /// shell's copy) has already given it the final size and the source's modification time, and
    /// a move can be asked for at the new path a moment before the rename is visible. Either way
    /// the first read finds nothing; the bytes are there shortly after.
    fn schedule_retry(&mut self, cx: &mut Context<PreviewPane>) -> bool {
        if self.edited || self.retry_pending || self.retries_left == 0 {
            return false;
        }
        self.retries_left -= 1;
        self.retry_pending = true;
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(200))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.desc.retry_pending = false;
                if this.desc.generation != generation || this.desc.edited {
                    return;
                }
                if let Some(path) = this.desc.path.clone() {
                    this.desc.watch(&path, true, true, cx);
                }
            });
        })
        .detach();
        true
    }

    fn apply_save(
        &mut self,
        generation: u64,
        outcome: Result<(), Error>,
        cx: &mut Context<PreviewPane>,
    ) {
        if self.generation != generation {
            return;
        }
        if let Err(err) = outcome {
            self.edited = true;
            self.error = Some(message(&err));
            cx.notify();
        }
    }
}

/// A local file. Folders and remote items are left for later.
pub(super) fn describable(path: &Path, entry: &Entry) -> bool {
    !entry.is_dir_like() && !arke_core::remote::is_remote(path)
}

/// Height the description block keeps, so the preview frame can leave room for it.
pub(super) fn reserved_height() -> gpui::Pixels {
    // A heading, a two-line field, the save and delete buttons, and the gaps between them.
    theme::h_ctl_sm() + theme::h_ctl() * 2. + theme::h_ctl_sm() + theme::s_6() * 2.
}

fn message(err: &Error) -> SharedString {
    log::warn!("file description: {err}");
    let text = match err {
        Error::Read(_) | Error::Missing | Error::NotAFile => t!("preview.description_io_error"),
        Error::NoLocation
        | Error::Schema(_)
        | Error::Corrupt(_)
        | Error::Sqlite(_)
        | Error::Open(_) => {
            t!("preview.description_db_error")
        }
    };
    SharedString::from(text.into_owned())
}
