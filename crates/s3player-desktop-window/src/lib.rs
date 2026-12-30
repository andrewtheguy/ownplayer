//! The desktop client's window (`ui/*.slint`): how a [`ViewState`] is put into
//! it, and the [`Command`]s it sends. It decides nothing.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;

use slint::{ComponentHandle, Model as _, ModelRc, VecModel};

use crate::command::Command;
use crate::view::ViewState;

slint::include_modules!();

pub mod command;

#[cfg(any(test, feature = "test-driver"))]
pub mod probe;
#[cfg(test)]
mod tests;
pub mod view;

/// A list of the window's, kept so that it is changed row by row: a row that
/// stays the same keeps its element, and with it its place on screen, its
/// hover and the keyboard.
struct List<T: Clone + PartialEq + 'static>(Rc<VecModel<T>>);

impl<T: Clone + PartialEq + 'static> List<T> {
    fn new(set: impl FnOnce(ModelRc<T>)) -> Self {
        let model = Rc::new(VecModel::default());
        set(model.clone().into());
        Self(model)
    }

    fn show(&self, rows: &[T]) {
        if self.0.row_count() != rows.len() {
            self.0.set_vec(rows.to_vec());
            return;
        }
        for (index, row) in rows.iter().enumerate() {
            if self.0.row_data(index).as_ref() != Some(row) {
                self.0.set_row_data(index, row.clone());
            }
        }
    }
}

/// The window's side of the conversation with the app's thread.
pub struct Presenter {
    window: slint::Weak<AppWindow>,
    last: ViewState,
    /// How many edits of the sign-in fields the window has sent.
    edits_sent: Rc<Cell<u64>>,
    /// How far the pages under the one shown are scrolled, by their
    /// [`ViewState::page_id`].
    offsets: BTreeMap<u64, f32>,
    crumbs: List<CrumbState>,
    rows: List<RowState>,
    favorites: List<CardState>,
    in_progress: List<CardState>,
    completed: List<CardState>,
    episode_chapters: List<ChapterState>,
    episode_summaries: List<SummaryState>,
    player_chapters: List<ChapterState>,
    player_summaries: List<SummaryState>,
    status_paths: List<PathState>,
    sending: List<SendingState>,
}

impl Presenter {
    /// Send what the window's controls ask for to `send`.
    pub fn new(window: &AppWindow, send: impl Fn(Command) + 'static) -> Self {
        let edits_sent = Rc::new(Cell::new(0));
        let sent = edits_sent.clone();
        window
            .global::<Bridge>()
            .on_act(move |action, index, text, value| {
                if matches!(
                    action,
                    Action::HostEdited | Action::ServerIdEdited | Action::PasswordEdited
                ) {
                    sent.set(sent.get() + 1);
                }
                send(Command::Ui {
                    action,
                    index,
                    text: text.into(),
                    value,
                });
            });
        let state = window.global::<State>();
        Self {
            window: window.as_weak(),
            last: ViewState::default(),
            edits_sent,
            offsets: BTreeMap::new(),
            crumbs: List::new(|model| state.set_crumbs(model)),
            rows: List::new(|model| state.set_rows(model)),
            favorites: List::new(|model| state.set_favorites(model)),
            in_progress: List::new(|model| state.set_in_progress(model)),
            completed: List::new(|model| state.set_completed(model)),
            episode_chapters: List::new(|model| state.set_episode_chapters(model)),
            episode_summaries: List::new(|model| state.set_episode_summaries(model)),
            player_chapters: List::new(|model| state.set_player_chapters(model)),
            player_summaries: List::new(|model| state.set_player_summaries(model)),
            status_paths: List::new(|model| state.set_status_paths(model)),
            sending: List::new(|model| state.set_sending(model)),
        }
    }

    /// Whether the user is asked before the window closes.
    pub fn confirm_close(&self) -> bool {
        self.last.confirm_close
    }

    /// Show `view`: only what differs from what is shown is touched.
    pub fn show(&mut self, view: ViewState) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let state = window.global::<State>();
        let last = &self.last;
        macro_rules! put {
            ($field:ident, $set:ident) => {
                if view.$field != last.$field {
                    state.$set(view.$field.clone());
                }
            };
        }
        put!(screen, set_screen);
        put!(login, set_login);
        put!(gate, set_gate);
        put!(header, set_header);
        put!(page, set_page);
        put!(list, set_list);
        put!(has_favorites, set_has_favorites);
        put!(in_progress_section, set_in_progress_section);
        put!(completed_section, set_completed_section);
        put!(uploads, set_uploads);
        put!(episode, set_episode);
        put!(transport, set_transport);
        put!(player, set_player);
        put!(dialog, set_dialog);
        put!(status, set_status);
        if view.version != last.version {
            state.set_version(view.version.as_str().into());
        }
        self.crumbs.show(&view.crumbs);
        self.rows.show(&view.rows);
        self.favorites.show(&view.favorites);
        self.in_progress.show(&view.in_progress);
        self.completed.show(&view.completed);
        self.episode_chapters.show(&view.episode_chapters);
        self.episode_summaries.show(&view.episode_summaries);
        self.player_chapters.show(&view.player_chapters);
        self.player_summaries.show(&view.player_summaries);
        self.status_paths.show(&view.status_paths);
        self.sending.show(&view.sending);

        let fields = window.global::<Fields>();
        // The app's text for a field is shown only once the app has seen
        // everything typed here: an older one would undo the last keys.
        if view.fields.edits_seen == self.edits_sent.get() {
            if fields.get_host() != view.fields.host.as_str() {
                fields.set_host(view.fields.host.as_str().into());
            }
            if fields.get_server_id() != view.fields.server_id.as_str() {
                fields.set_server_id(view.fields.server_id.as_str().into());
            }
            if fields.get_password() != view.fields.password.as_str() {
                fields.set_password(view.fields.password.as_str().into());
            }
        }
        // A page comes back scrolled to where it was left.
        if view.screen != Screen::Main {
            self.offsets.clear();
            fields.set_page_offset(0.0);
        } else if view.page_id != last.page_id {
            self.offsets.insert(last.page_id, fields.get_page_offset());
            // Those above it are gone from the stack.
            let mut above = self.offsets.split_off(&view.page_id);
            fields.set_page_offset(above.remove(&view.page_id).unwrap_or_default());
        }
        // A slider that goes away while it is held never says that it was let
        // go.
        let main = view.screen == Screen::Main;
        let chapter_slider =
            main && view.player.expanded && view.player.live && view.player.has_chapters;
        if !chapter_slider {
            fields.set_scrubbing_chapter(false);
        }
        if !(main && view.transport.controls == Controls::Transport) {
            fields.set_scrubbing_timeline(false);
        }
        // A slider that is held is the user's.
        if !fields.get_scrubbing_chapter()
            && fields.get_chapter_value() != view.fields.chapter_value
        {
            fields.set_chapter_value(view.fields.chapter_value);
        }
        if !fields.get_scrubbing_timeline()
            && fields.get_timeline_value() != view.fields.timeline_value
        {
            fields.set_timeline_value(view.fields.timeline_value);
        }
        self.last = view;
        keep_keyboard(&window);
    }
}

/// Give the keyboard back to the shortcuts when the control that had it is
/// gone with the view just replaced: a button that was pressed and is no
/// longer offered, a field of the other sign-in mode. Slint drops every key
/// while nothing has the focus, so no shortcut would fire until a click.
///
/// Slint has no public way to ask what has the focus; this is why the crate
/// pins its exact version.
fn keep_keyboard(window: &AppWindow) {
    use slint::private_unstable_api::re_exports::WindowInner;

    let inner = WindowInner::from_pub(window.window());
    // The controls the new view removes go now, not with the next frame.
    inner.ensure_tree_instantiated();
    let lost = inner.focus_item.borrow().upgrade().is_none();
    if lost {
        window.invoke_focus_shortcuts();
    }
}
