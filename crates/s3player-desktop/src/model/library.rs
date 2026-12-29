//! The browse pages: what was listened to, the stations, a station's shows, a
//! show's months, a month's episodes, a favourite's recent episodes, one
//! episode, and the uploads. A stack of them above one of three roots: the
//! home page (an empty stack), the stations or the uploads (the stack's first
//! page). Each keeps what it loaded while it is on the stack.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Duration;

use chrono::{DateTime, Datelike, Utc};

use super::dialogs::{Dialog, Dialogs, Purpose};
use super::format::{completed_text, format_ms, month_name, plural};
use super::uploads::{UploadQueue, types_text};
use super::view::ViewState;
use crate::api::{Api, ApiError, ApiErrorKind};
use crate::auth::Auth;
use crate::catalog::{
    ChapterSummary, Episode, EpisodeDetail, FavoriteShow, ListedUpload, MonthBucket, Progress,
    RecentEpisode, Show, ShowDetail, ShowEpisode, Station, Track, TrackId, Upload, aired_line, day,
    time_slot,
};
use crate::changes::Changes;
use crate::playback::{Playback, SessionState};
use crate::start;
use crate::ui::{
    CardState, ChapterState, CrumbState, LoadPhase, Page, RowState, Section, SectionState,
    SummaryState,
};

/// How many episodes each of the home page's rails asks for.
const RAIL_LIMIT: u32 = 10;
/// How many episodes a favourite's page asks for.
const SHOW_RECENT_LIMIT: u32 = 20;
/// How often the page on top reads again what other devices may have changed.
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(15);

const NOT_SIGNED_IN: &str = "Not signed in.";

#[derive(Clone, Debug, PartialEq)]
enum Load<T> {
    Loading,
    Failed(String),
    Ready(T),
}

impl<T> Load<T> {
    fn ready(&self) -> Option<&T> {
        match self {
            Load::Ready(value) => Some(value),
            _ => None,
        }
    }

    fn is_ready(&self) -> bool {
        self.ready().is_some()
    }
}

impl<T> Load<Vec<T>> {
    fn section(&self, loading: &str, empty: &str) -> SectionState {
        let (phase, message) = match self {
            Load::Loading => (LoadPhase::Loading, loading),
            Load::Failed(error) => (LoadPhase::Failed, error.as_str()),
            Load::Ready(items) if items.is_empty() => (LoadPhase::Empty, empty),
            Load::Ready(_) => (LoadPhase::Ready, ""),
        };
        SectionState {
            phase,
            message: message.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rail {
    Favorites,
    InProgress,
    Completed,
}

struct Home {
    stations: Load<Vec<Station>>,
    in_progress: Load<Vec<RecentEpisode>>,
    completed: Load<Vec<RecentEpisode>>,
    favorites: Load<Vec<FavoriteShow>>,
    /// The first load has answered: from then on the rails are kept fresh.
    did_initial_load: bool,
}

impl Home {
    fn new() -> Self {
        Self {
            stations: Load::Loading,
            in_progress: Load::Loading,
            completed: Load::Loading,
            favorites: Load::Loading,
            did_initial_load: false,
        }
    }
}

struct EpisodePage {
    route_episode: Episode,
    route_show: ShowDetail,
    detail: Load<EpisodeDetail>,
    progress: Option<Progress>,
    summaries: Load<Vec<ChapterSummary>>,
    marking: bool,
    mark_failed: bool,
}

impl EpisodePage {
    /// The loaded episode, or until then what the row it was opened from
    /// knew of it.
    fn episode(&self) -> &Episode {
        self.detail
            .ready()
            .map_or(&self.route_episode, |detail| &detail.episode)
    }

    fn show(&self) -> &ShowDetail {
        self.detail
            .ready()
            .map_or(&self.route_show, |detail| &detail.show)
    }
}

enum Kind {
    /// The stations, which the home page loads: a root.
    Stations,
    Shows {
        station: String,
        shows: Load<Vec<Show>>,
    },
    Months {
        show: ShowDetail,
        /// By year, then by month.
        months: Load<Vec<MonthBucket>>,
    },
    Episodes {
        show: ShowDetail,
        year: i32,
        month: u32,
        episodes: Load<Vec<Episode>>,
    },
    Recent {
        show_id: i64,
        name: String,
        show: Option<ShowDetail>,
        episodes: Load<Vec<ShowEpisode>>,
    },
    Episode(Box<EpisodePage>),
    /// A root.
    Uploads {
        /// The newest first.
        uploads: Load<Vec<ListedUpload>>,
        truncated: bool,
        /// The number of the last request for them: an answer to an earlier
        /// one would bring back what was deleted since.
        asked: u64,
    },
}

impl Kind {
    /// It is where a section of the app starts, not a page under another.
    fn is_root(&self) -> bool {
        matches!(self, Kind::Stations | Kind::Uploads { .. })
    }

    /// What the page is called, in its own heading and on the way back to it.
    /// `below` is the page under it.
    fn title(&self, below: Option<&Kind>) -> String {
        match self {
            Kind::Stations => "Stations".to_owned(),
            Kind::Shows { station, .. } => station.clone(),
            Kind::Months { show, .. } => show.name.clone(),
            Kind::Episodes {
                show, year, month, ..
            } => {
                let month = format!("{} {year}", month_name(*month));
                // Reached past the show's own page, the month alone says
                // nothing of whose it is.
                match below {
                    Some(Kind::Months { .. }) => month,
                    _ => format!("{} · {month}", show.name),
                }
            }
            Kind::Recent { name, .. } => name.clone(),
            Kind::Episode(page) => day(page.episode().aired_on),
            Kind::Uploads { .. } => "Uploads".to_owned(),
        }
    }
}

struct Entry {
    id: u64,
    kind: Kind,
    /// It has been on top, and so has asked for its content.
    shown: bool,
}

/// An episode as a row or a card knows it: without its file or chapters.
fn episode_of(
    id: i64,
    aired_on: chrono::NaiveDate,
    slot: Option<&str>,
    title: Option<&str>,
) -> Episode {
    Episode {
        id,
        aired_on,
        time_slot: slot.map(str::to_owned),
        title: title.map(str::to_owned),
        s3_key: String::new(),
        chapters: None,
    }
}

/// What a screen reader says of an episode: what tells it from the others.
fn episode_label(aired_on: chrono::NaiveDate, title: Option<&str>) -> String {
    match title {
        Some(title) => format!("{} {title}", day(aired_on)),
        None => day(aired_on),
    }
}

/// How far something was listened to, in words and from 0 to 1: nothing, and
/// below zero, when it was not started.
fn listened(progress: &Progress, now: DateTime<Utc>) -> (String, f32) {
    let (position, duration) = (progress.position_ms, progress.duration_ms.unwrap_or(0));
    if progress.completed {
        let completed = completed_text(progress.last_played_at.as_deref(), now);
        (completed, -1.0)
    } else if position > 0 && duration > 0 {
        (
            format!("{} / {}", format_ms(position), format_ms(duration)),
            position.min(duration) as f32 / duration as f32,
        )
    } else {
        (String::new(), -1.0)
    }
}

pub struct Library {
    me: Weak<Library>,
    auth: Rc<Auth>,
    playback: Rc<Playback>,
    dialogs: Rc<Dialogs>,
    queue: Rc<UploadQueue>,
    changes: Changes,
    home: RefCell<Home>,
    /// The pages above the home page; the first may be another root.
    stack: RefCell<Vec<Entry>>,
    next_id: Cell<u64>,
    /// Counts sign-outs: what was asked for before one is not shown after it.
    generation: Cell<u64>,
    /// The browse pages are on screen (no sign-in or waiting screen is).
    active: Cell<bool>,
    started: Cell<bool>,
    refreshing: Cell<bool>,
    /// The server takes uploads.
    uploads_enabled: Cell<bool>,
    seen_ticks: Cell<(u32, u32)>,
    seen_finished: Cell<u32>,
}

impl Library {
    pub fn new(
        auth: Rc<Auth>,
        playback: Rc<Playback>,
        dialogs: Rc<Dialogs>,
        queue: Rc<UploadQueue>,
        changes: Changes,
        refresh_interval: Duration,
    ) -> Rc<Self> {
        let library = Rc::new_cyclic(|me: &Weak<Library>| Self {
            me: me.clone(),
            seen_ticks: Cell::new((playback.completion_tick(), playback.current_track_tick())),
            auth,
            playback,
            dialogs,
            seen_finished: Cell::new(queue.finished()),
            queue,
            changes,
            home: RefCell::new(Home::new()),
            stack: RefCell::new(Vec::new()),
            next_id: Cell::new(1),
            generation: Cell::new(0),
            active: Cell::new(false),
            started: Cell::new(false),
            refreshing: Cell::new(false),
            uploads_enabled: Cell::new(false),
        });
        let weak = Rc::downgrade(&library);
        start(async move {
            loop {
                tokio::time::sleep(refresh_interval).await;
                let Some(library) = weak.upgrade() else {
                    return;
                };
                library.refresh_what_other_devices_change();
            }
        });
        library
    }

    fn rc(&self) -> Rc<Self> {
        self.me.upgrade().expect("the library is alive")
    }

    /// Follow what changed elsewhere. `main` says whether the browse pages
    /// are on screen.
    pub fn sync(&self, main: bool) {
        if !self.auth.is_authenticated() {
            self.reset();
            return;
        }
        self.active.set(main);
        if main && !self.started.replace(true) {
            start(self.rc().reload_home());
        }
        let finished = self.queue.finished();
        if self.seen_finished.replace(finished) != finished
            && let Some(id) = self.top()
            && self.is_uploads(id)
        {
            start(self.rc().reload_page(id));
        }
        let ticks = (
            self.playback.completion_tick(),
            self.playback.current_track_tick(),
        );
        let seen = self.seen_ticks.replace(ticks);
        if seen == ticks || !main {
            return;
        }
        match self.top() {
            None => self.refresh_rails_quietly(),
            // What was played before this one has its last position by now.
            Some(id) if self.is_uploads(id) => self.refresh_page_quietly(id),
            Some(id) if seen.0 != ticks.0 => {
                if self.page(
                    id,
                    |kind| matches!(kind, Kind::Recent { episodes, .. } if episodes.is_ready()),
                ) == Some(true)
                {
                    start(self.rc().reload_page(id));
                }
            }
            Some(_) => {}
        }
    }

    /// Forget everything: the user signed out.
    fn reset(&self) {
        if !self.started.replace(false) && self.stack.borrow().is_empty() {
            return;
        }
        self.generation.set(self.generation.get() + 1);
        self.active.set(false);
        self.refreshing.set(false);
        self.uploads_enabled.set(false);
        self.stack.borrow_mut().clear();
        *self.home.borrow_mut() = Home::new();
        self.changes.touch();
    }

    fn top(&self) -> Option<u64> {
        self.stack.borrow().last().map(|entry| entry.id)
    }

    /// Read a page that is still on the stack.
    fn page<R>(&self, id: u64, read: impl FnOnce(&Kind) -> R) -> Option<R> {
        let stack = self.stack.borrow();
        stack
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| read(&entry.kind))
    }

    /// Change a page that is still on the stack.
    fn update<R>(&self, id: u64, change: impl FnOnce(&mut Kind) -> R) -> Option<R> {
        let result = {
            let mut stack = self.stack.borrow_mut();
            stack
                .iter_mut()
                .find(|entry| entry.id == id)
                .map(|entry| change(&mut entry.kind))
        };
        self.changes.touch();
        result
    }

    fn update_home(&self, generation: u64, change: impl FnOnce(&mut Home)) {
        if generation == self.generation.get() {
            change(&mut self.home.borrow_mut());
            self.changes.touch();
        }
    }

    /// What a request came to. `None` when it ended the sign-in.
    fn settle<T>(&self, result: Result<T, ApiError>) -> Option<Load<T>> {
        match result {
            Ok(value) => Some(Load::Ready(value)),
            Err(error) if error.kind == ApiErrorKind::Unauthorized => {
                self.auth.logout();
                None
            }
            Err(error) => Some(Load::Failed(error.to_string())),
        }
    }

    // ---- The stack ----

    /// How many of the stack's pages are the root: one, or none under the
    /// home page.
    fn root_len(&self) -> usize {
        usize::from(
            self.stack
                .borrow()
                .first()
                .is_some_and(|entry| entry.kind.is_root()),
        )
    }

    /// There is a page under this one: a root has none.
    pub fn can_go_back(&self) -> bool {
        self.stack.borrow().len() > self.root_len()
    }

    /// The part of the app the page on top belongs to.
    pub fn section(&self) -> Section {
        match self.stack.borrow().first().map(|entry| &entry.kind) {
            Some(Kind::Stations) => Section::Stations,
            Some(Kind::Uploads { .. }) => Section::Uploads,
            _ => Section::Home,
        }
    }

    pub fn is_refreshing(&self) -> bool {
        self.refreshing.get()
    }

    fn push(&self, kind: Kind) {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        self.stack.borrow_mut().push(Entry {
            id,
            kind,
            shown: false,
        });
    }

    /// The page on top is on screen: the first time, it asks for its content.
    fn show_top(&self) {
        let first = {
            let mut stack = self.stack.borrow_mut();
            stack.last_mut().filter(|entry| !entry.shown).map(|entry| {
                entry.shown = true;
                entry.id
            })
        };
        if let Some(id) = first {
            start(self.rc().reload_page(id));
        }
        self.changes.touch();
    }

    fn navigate(&self, kind: Kind) {
        self.push(kind);
        self.show_top();
    }

    pub fn back(&self) {
        if self.can_go_back() {
            self.stack.borrow_mut().pop();
            self.reappear();
        }
    }

    /// The home page, with nothing above it.
    pub fn go_home(&self) {
        if !self.stack.borrow().is_empty() {
            self.stack.borrow_mut().clear();
            self.reappear();
        }
    }

    /// The stations, with nothing above them.
    pub fn open_stations(&self) {
        if self.section() == Section::Stations {
            let changed = self.stack.borrow().len() > 1;
            if changed {
                self.stack.borrow_mut().truncate(1);
                self.reappear();
            }
            return;
        }
        self.stack.borrow_mut().clear();
        self.navigate(Kind::Stations);
    }

    /// Back to the page the crumb at `index` names: the root first, then the
    /// pages on the way from it to the one on top.
    pub fn open_crumb(&self, index: usize) {
        let keep = self.root_len() + index;
        if keep < self.stack.borrow().len() {
            self.stack.borrow_mut().truncate(keep);
            self.reappear();
        }
    }

    /// The page on top is on screen again after another was above it.
    fn reappear(&self) {
        let fresh = self.stack.borrow().last().is_some_and(|entry| !entry.shown);
        if fresh {
            self.show_top();
            return;
        }
        self.changes.touch();
        match self.top() {
            None => self.refresh_rails_quietly(),
            Some(id) => self.refresh_page_quietly(id),
        }
    }

    pub fn has_uploads(&self) -> bool {
        self.uploads_enabled.get()
    }

    fn is_uploads(&self, id: u64) -> bool {
        self.page(id, |kind| matches!(kind, Kind::Uploads { .. })) == Some(true)
    }

    /// The uploads, with nothing above them.
    pub fn open_uploads(&self) {
        if self.top().is_some_and(|id| self.is_uploads(id)) {
            return;
        }
        self.stack.borrow_mut().clear();
        self.navigate(Kind::Uploads {
            uploads: Load::Loading,
            truncated: false,
            asked: 0,
        });
    }

    /// The episode's page, with its month's list below it. `replacing_stack`
    /// puts the two directly above the home page.
    pub fn open_episode(&self, episode: Episode, show: ShowDetail, replacing_stack: bool) {
        if replacing_stack {
            self.stack.borrow_mut().clear();
        }
        self.push(Kind::Episodes {
            show: show.clone(),
            year: episode.aired_on.year(),
            month: episode.aired_on.month(),
            episodes: Load::Loading,
        });
        self.push_episode(episode, show);
    }

    fn push_episode(&self, episode: Episode, show: ShowDetail) {
        self.navigate(Kind::Episode(Box::new(EpisodePage {
            route_episode: episode,
            route_show: show,
            detail: Load::Loading,
            progress: None,
            summaries: Load::Loading,
            marking: false,
            mark_failed: false,
        })));
    }

    /// Open the row at `index` of the page on top.
    pub fn open_row(&self, index: usize) {
        let Some(id) = self.top() else {
            return;
        };
        enum Open {
            Page(Kind),
            Episode(Episode, ShowDetail),
            Upload(Upload),
        }
        let open = self.page(id, |kind| match kind {
            Kind::Stations => {
                let home = self.home.borrow();
                let station = home.stations.ready()?.get(index)?;
                Some(Open::Page(Kind::Shows {
                    station: station.id.clone(),
                    shows: Load::Loading,
                }))
            }
            Kind::Shows { station, shows } => {
                let show = shows.ready()?.get(index)?;
                Some(Open::Page(Kind::Months {
                    show: ShowDetail {
                        id: show.id,
                        station: station.clone(),
                        name: show.name.clone(),
                        episode_count: show.episode_count,
                    },
                    months: Load::Loading,
                }))
            }
            Kind::Months { show, months } => {
                let bucket = months.ready()?.get(index)?;
                Some(Open::Page(Kind::Episodes {
                    show: show.clone(),
                    year: bucket.year,
                    month: bucket.month,
                    episodes: Load::Loading,
                }))
            }
            Kind::Episodes { show, episodes, .. } => {
                let episode = episodes.ready()?.get(index)?;
                Some(Open::Episode(episode.clone(), show.clone()))
            }
            Kind::Recent { show, episodes, .. } => {
                let episode = episodes.ready()?.get(index)?;
                Some(Open::Episode(
                    episode_of(
                        episode.id,
                        episode.aired_on,
                        episode.time_slot.as_deref(),
                        episode.title.as_deref(),
                    ),
                    show.clone()?,
                ))
            }
            Kind::Episode(_) => None,
            Kind::Uploads { uploads, .. } => {
                Some(Open::Upload(uploads.ready()?.get(index)?.upload.clone()))
            }
        });
        match open.flatten() {
            Some(Open::Page(kind)) => self.navigate(kind),
            Some(Open::Episode(episode, show)) => self.push_episode(episode, show),
            // An upload has no page: it is played, or shown playing.
            Some(Open::Upload(upload)) => {
                let track = Track::Upload(upload);
                if self.playback.current_track_id() == Some(track.id()) {
                    self.playback.set_is_expanded(true);
                } else {
                    self.playback.play(track);
                }
            }
            None => {}
        }
    }

    /// Open the card at `index` of one of the home page's rails.
    pub fn open_card(&self, rail: Rail, index: usize) {
        let home = self.home.borrow();
        match rail {
            Rail::Favorites => {
                let Some(entry) = home.favorites.ready().and_then(|all| all.get(index)) else {
                    return;
                };
                let kind = Kind::Recent {
                    show_id: entry.id,
                    name: entry.name.clone(),
                    show: None,
                    episodes: Load::Loading,
                };
                drop(home);
                self.navigate(kind);
            }
            Rail::InProgress | Rail::Completed => {
                let list = if rail == Rail::InProgress {
                    &home.in_progress
                } else {
                    &home.completed
                };
                let Some(entry) = list.ready().and_then(|all| all.get(index)) else {
                    return;
                };
                let episode = episode_of(
                    entry.id,
                    entry.aired_on,
                    entry.time_slot.as_deref(),
                    entry.title.as_deref(),
                );
                let show = ShowDetail {
                    id: entry.show_id,
                    station: entry.station.clone(),
                    name: entry.show_name.clone(),
                    episode_count: 0,
                };
                drop(home);
                self.open_episode(episode, show, false);
            }
        }
    }

    // ---- Loading ----

    /// Refresh, asked for by the user: everything of the page on top.
    pub fn refresh(&self) {
        if self.refreshing.replace(true) {
            return;
        }
        self.changes.touch();
        let library = self.rc();
        let generation = self.generation.get();
        start(async move {
            match library.top() {
                None => library.clone().reload_home().await,
                Some(id) => library.clone().reload_page(id).await,
            }
            if generation == library.generation.get() {
                library.changes.set(&library.refreshing, false);
            }
        });
    }

    /// Ask again for the list that failed.
    pub fn retry(&self) {
        match self.top() {
            None => start(self.rc().reload_home()),
            Some(id) => start(self.rc().reload_page(id)),
        }
    }

    pub fn retry_rails(&self) {
        start(self.rc().load_rails(true));
    }

    pub fn retry_summaries(&self) {
        if let Some(id) = self.top() {
            start(self.rc().load_summaries(id));
        }
    }

    async fn reload_home(self: Rc<Self>) {
        let generation = self.generation.get();
        let Some(client) = self.auth.create_client() else {
            self.update_home(generation, |home| {
                home.stations = Load::Failed(NOT_SIGNED_IN.to_owned());
                home.in_progress = Load::Failed(NOT_SIGNED_IN.to_owned());
                home.completed = Load::Failed(NOT_SIGNED_IN.to_owned());
                home.favorites = Load::Failed(NOT_SIGNED_IN.to_owned());
            });
            return;
        };
        // What is on screen stays there while it is asked for again.
        self.update_home(generation, |home| {
            fn restart<T>(load: &mut Load<T>) {
                if !load.is_ready() {
                    *load = Load::Loading;
                }
            }
            restart(&mut home.stations);
            restart(&mut home.in_progress);
            restart(&mut home.completed);
            restart(&mut home.favorites);
        });
        let stations = async {
            let stations = self.settle(client.stations().await);
            if let Some(stations) = stations {
                self.update_home(generation, |home| home.stations = stations);
            }
        };
        let rails = async {
            if self.fetch_rails(&client, generation, true).await {
                self.update_home(generation, |home| home.did_initial_load = true);
            }
        };
        // Only for the way to the uploads: a failure is not worth a word, and
        // what was known before stands.
        let status = async {
            if let Some(Load::Ready(status)) = self.settle(client.status().await)
                && generation == self.generation.get()
            {
                self.changes
                    .set(&self.uploads_enabled, status.uploads_enabled);
            }
        };
        tokio::join!(stations, rails, status);
    }

    /// Ask for the three rails. A failure is shown only with `show_failures`:
    /// without, what is on screen stays. False when the sign-in ended.
    async fn fetch_rails(&self, client: &Api, generation: u64, show_failures: bool) -> bool {
        let (in_progress, completed, favorites) = tokio::join!(
            client.in_progress(RAIL_LIMIT),
            client.recent_completed(RAIL_LIMIT),
            client.favorites()
        );
        let (Some(in_progress), Some(completed), Some(favorites)) = (
            self.settle(in_progress),
            self.settle(completed),
            self.settle(favorites),
        ) else {
            return false;
        };
        self.update_home(generation, |home| {
            fn put<T>(slot: &mut Load<T>, load: Load<T>, show_failures: bool) {
                if show_failures || load.is_ready() {
                    *slot = load;
                }
            }
            put(&mut home.in_progress, in_progress, show_failures);
            put(&mut home.completed, completed, show_failures);
            put(&mut home.favorites, favorites, show_failures);
        });
        true
    }

    async fn load_rails(self: Rc<Self>, show_loading: bool) {
        let generation = self.generation.get();
        let Some(client) = self.auth.create_client() else {
            return;
        };
        if show_loading {
            self.update_home(generation, |home| {
                home.in_progress = Load::Loading;
                home.completed = Load::Loading;
                home.favorites = Load::Loading;
            });
        }
        self.fetch_rails(&client, generation, show_loading).await;
    }

    fn refresh_rails_quietly(&self) {
        if self.home.borrow().did_initial_load {
            start(self.rc().load_rails(false));
        }
    }

    /// The page is on screen again, or its time to look again has come.
    fn refresh_page_quietly(&self, id: u64) {
        enum Refresh {
            Reload,
            Progress,
        }
        let refresh = self.page(id, |kind| match kind {
            Kind::Recent { episodes, .. } if episodes.is_ready() => Some(Refresh::Reload),
            Kind::Uploads { uploads, .. } if uploads.is_ready() => Some(Refresh::Reload),
            Kind::Episode(page) if page.detail.is_ready() => Some(Refresh::Progress),
            _ => None,
        });
        match refresh.flatten() {
            Some(Refresh::Reload) => start(self.rc().reload_page(id)),
            Some(Refresh::Progress) => start(self.rc().refresh_progress(id)),
            None => {}
        }
    }

    fn refresh_what_other_devices_change(&self) {
        if !self.active.get() {
            return;
        }
        match self.top() {
            None => self.refresh_rails_quietly(),
            Some(id) => {
                if self.page(id, |kind| {
                    matches!(kind, Kind::Episode(_) | Kind::Uploads { .. })
                }) == Some(true)
                {
                    self.refresh_page_quietly(id);
                }
            }
        }
    }

    async fn reload_page(self: Rc<Self>, id: u64) {
        enum Request {
            Stations,
            Shows(String),
            Months(i64),
            Episodes(i64, i32, u32),
            Recent(i64),
            Episode(i64),
            Uploads(u64),
        }
        let request = self.update(id, |kind| match kind {
            Kind::Stations => Request::Stations,
            Kind::Shows { station, shows } => {
                *shows = Load::Loading;
                Request::Shows(station.clone())
            }
            Kind::Months { show, months } => {
                *months = Load::Loading;
                Request::Months(show.id)
            }
            Kind::Episodes {
                show,
                year,
                month,
                episodes,
            } => {
                *episodes = Load::Loading;
                Request::Episodes(show.id, *year, *month)
            }
            Kind::Recent {
                show_id, episodes, ..
            } => {
                // What is on screen stays while it is asked for again.
                if !episodes.is_ready() {
                    *episodes = Load::Loading;
                }
                Request::Recent(*show_id)
            }
            Kind::Episode(page) => {
                page.detail = Load::Loading;
                page.progress = None;
                Request::Episode(page.route_episode.id)
            }
            Kind::Uploads { uploads, asked, .. } => {
                // What is on screen stays while it is asked for again.
                if !uploads.is_ready() {
                    *uploads = Load::Loading;
                }
                *asked += 1;
                Request::Uploads(*asked)
            }
        });
        let Some(request) = request else {
            return;
        };
        let generation = self.generation.get();
        let Some(client) = self.auth.create_client() else {
            self.update(id, |kind| {
                let error = NOT_SIGNED_IN.to_owned();
                match kind {
                    Kind::Stations => self.home.borrow_mut().stations = Load::Failed(error),
                    Kind::Shows { shows, .. } => *shows = Load::Failed(error),
                    Kind::Months { months, .. } => *months = Load::Failed(error),
                    Kind::Episodes { episodes, .. } => *episodes = Load::Failed(error),
                    Kind::Recent { episodes, .. } => *episodes = Load::Failed(error),
                    Kind::Episode(page) => page.detail = Load::Failed(error),
                    Kind::Uploads { uploads, .. } => *uploads = Load::Failed(error),
                }
            });
            return;
        };
        match request {
            Request::Stations => {
                // What is on screen stays while it is asked for again.
                self.update_home(generation, |home| {
                    if !home.stations.is_ready() {
                        home.stations = Load::Loading;
                    }
                });
                if let Some(stations) = self.settle(client.stations().await) {
                    self.update_home(generation, |home| home.stations = stations);
                }
            }
            Request::Shows(station) => {
                let Some(loaded) = self.settle(client.shows(&station).await) else {
                    return;
                };
                self.update(id, |kind| {
                    if let Kind::Shows { shows, .. } = kind {
                        *shows = loaded;
                    }
                });
            }
            Request::Months(show_id) => {
                let Some(loaded) = self.settle(client.months(show_id).await) else {
                    return;
                };
                self.update(id, |kind| {
                    if let Kind::Months { months, .. } = kind {
                        *months = match loaded {
                            Load::Ready(mut response) => {
                                response.months.sort_by_key(|m| (m.year, m.month));
                                Load::Ready(response.months)
                            }
                            Load::Failed(error) => Load::Failed(error),
                            Load::Loading => Load::Loading,
                        };
                    }
                });
            }
            Request::Episodes(show_id, year, month) => {
                let Some(loaded) = self.settle(client.episodes(show_id, year, month).await) else {
                    return;
                };
                self.update(id, |kind| {
                    if let Kind::Episodes { episodes, .. } = kind {
                        *episodes = match loaded {
                            Load::Ready(response) => Load::Ready(response.episodes),
                            Load::Failed(error) => Load::Failed(error),
                            Load::Loading => Load::Loading,
                        };
                    }
                });
            }
            Request::Recent(show_id) => {
                let Some(loaded) = self.settle(
                    client
                        .recent_show_episodes(show_id, SHOW_RECENT_LIMIT)
                        .await,
                ) else {
                    return;
                };
                self.update(id, |kind| {
                    if let Kind::Recent {
                        name,
                        show,
                        episodes,
                        ..
                    } = kind
                    {
                        *episodes = match loaded {
                            Load::Ready(response) => {
                                name.clone_from(&response.show.name);
                                *show = Some(response.show);
                                Load::Ready(response.episodes)
                            }
                            Load::Failed(error) => Load::Failed(error),
                            Load::Loading => Load::Loading,
                        };
                    }
                });
            }
            Request::Uploads(number) => {
                let Some(loaded) = self.settle(client.uploads().await) else {
                    return;
                };
                self.update(id, |kind| {
                    if let Kind::Uploads {
                        uploads,
                        truncated,
                        asked,
                    } = kind
                        && *asked == number
                    {
                        *uploads = match loaded {
                            Load::Ready(mut response) => {
                                response.uploads.reverse();
                                *truncated = response.truncated;
                                Load::Ready(response.uploads)
                            }
                            // Not asked for by the user: what is shown stays.
                            Load::Failed(_) if uploads.is_ready() && !self.refreshing.get() => {
                                return;
                            }
                            Load::Failed(error) => Load::Failed(error),
                            Load::Loading => Load::Loading,
                        };
                    }
                });
            }
            Request::Episode(episode_id) => {
                let track = TrackId::Episode(episode_id);
                let (detail, progress) =
                    tokio::join!(client.episode_detail(episode_id), client.progress(&track));
                let Some(detail) = self.settle(detail) else {
                    return;
                };
                // No saved position (the episode was never played) is not a
                // failure, and neither is one that cannot be read now.
                let progress = match progress {
                    Ok(progress) => Some(progress),
                    Err(error) if error.kind == ApiErrorKind::Unauthorized => {
                        self.auth.logout();
                        return;
                    }
                    Err(_) => None,
                };
                self.update(id, |kind| {
                    if let Kind::Episode(page) = kind {
                        page.detail = detail;
                        page.progress = progress;
                    }
                });
                self.load_summaries(id).await;
            }
        }
    }

    async fn load_summaries(self: Rc<Self>, id: u64) {
        let episode_id = self.update(id, |kind| match kind {
            Kind::Episode(page) => {
                page.summaries = Load::Loading;
                Some(page.route_episode.id)
            }
            _ => None,
        });
        let (Some(episode_id), Some(client)) = (episode_id.flatten(), self.auth.create_client())
        else {
            return;
        };
        let loaded = match client.chapter_summaries(episode_id).await {
            // An episode without summaries.
            Err(error) if error.kind == ApiErrorKind::NotFound => Load::Ready(Vec::new()),
            other => match self.settle(other) {
                Some(loaded) => loaded,
                None => return,
            },
        };
        self.update(id, |kind| {
            if let Kind::Episode(page) = kind {
                page.summaries = loaded;
            }
        });
    }

    /// Read the episode's saved position again: another device may have
    /// moved it.
    async fn refresh_progress(self: Rc<Self>, id: u64) {
        let episode_id = self.page(id, |kind| match kind {
            Kind::Episode(page) if page.detail.is_ready() => Some(page.route_episode.id),
            _ => None,
        });
        let (Some(episode_id), Some(client)) = (episode_id.flatten(), self.auth.create_client())
        else {
            return;
        };
        match client.progress(&TrackId::Episode(episode_id)).await {
            Ok(progress) => {
                self.update(id, |kind| {
                    if let Kind::Episode(page) = kind {
                        page.progress = Some(progress);
                    }
                });
            }
            Err(error) if error.kind == ApiErrorKind::Unauthorized => self.auth.logout(),
            Err(_) => {}
        }
    }

    // ---- What the pages' controls do ----

    /// Make the show of row `index` a favourite, or no longer one. The star
    /// turns at once; it turns back if the server does not take the change.
    pub fn toggle_favorite(&self, index: usize) {
        let Some(id) = self.top() else {
            return;
        };
        let flip = move |library: &Library, show_id: Option<i64>| {
            library
                .update(id, |kind| {
                    let Kind::Shows {
                        shows: Load::Ready(shows),
                        ..
                    } = kind
                    else {
                        return None;
                    };
                    let show = match show_id {
                        Some(show_id) => shows.iter_mut().find(|show| show.id == show_id)?,
                        None => shows.get_mut(index)?,
                    };
                    show.is_favorite = !show.is_favorite;
                    Some((show.id, show.is_favorite))
                })
                .flatten()
        };
        let Some((show_id, favorite)) = flip(self, None) else {
            return;
        };
        let library = self.rc();
        start(async move {
            let Some(client) = library.auth.create_client() else {
                return;
            };
            let result = if favorite {
                client.add_favorite(show_id).await
            } else {
                client.remove_favorite(show_id).await
            };
            if let Some(Load::Failed(_)) = library.settle(result) {
                flip(&library, Some(show_id));
            }
        });
    }

    /// Play the episode of the page on top.
    pub fn play_episode(&self) {
        let play = self.top().and_then(|id| {
            self.page(id, |kind| match kind {
                Kind::Episode(page) => Some((page.episode().clone(), page.show().clone())),
                _ => None,
            })
            .flatten()
        });
        if let Some((episode, show)) = play {
            self.playback.play(Track::Episode { episode, show });
        }
    }

    /// Mark the episode of the page on top as listened to.
    pub fn mark_episode_completed(&self) {
        let Some(id) = self.top() else {
            return;
        };
        let marked = self
            .update(id, |kind| match kind {
                Kind::Episode(page) if !page.marking => {
                    page.marking = true;
                    page.mark_failed = false;
                    let progress = page.progress.as_ref();
                    Some((
                        page.episode().id,
                        progress.map_or(0, |p| p.position_ms),
                        progress.and_then(|p| p.duration_ms),
                    ))
                }
                _ => None,
            })
            .flatten();
        let Some((episode_id, position_ms, duration_ms)) = marked else {
            return;
        };
        let library = self.rc();
        start(async move {
            let done = library
                .playback
                .mark_episode_completed(episode_id, position_ms, duration_ms)
                .await;
            library.update(id, |kind| {
                if let Kind::Episode(page) = kind {
                    page.marking = false;
                    page.mark_failed = !done;
                }
            });
            if done {
                library.refresh_progress(id).await;
            }
        });
    }

    fn no_session_alert(&self) {
        self.dialogs.alert(
            "No active player session",
            "Only the device that holds playback can change it. Take over in the player bar, \
             then try again.",
        );
    }

    /// Ask how to take the card at `index` off Continue listening.
    pub fn ask_remove(&self, index: usize) {
        let entry = self
            .home
            .borrow()
            .in_progress
            .ready()
            .and_then(|entries| entries.get(index))
            .cloned();
        let Some(entry) = entry else {
            return;
        };
        if self.auth.player_session_token().is_none() {
            self.no_session_alert();
            return;
        }
        self.dialogs.open(Dialog {
            purpose: Purpose::RemoveInProgress(entry.clone()),
            title: "Remove from Continue listening?".to_owned(),
            message: entry.show_name,
            primary: Some("Mark as completed".to_owned()),
            destructive: false,
            secondary: Some("Delete progress".to_owned()),
            close: "Cancel".to_owned(),
        });
    }

    fn forget_in_progress(&self, episode_id: i64) {
        if let Load::Ready(entries) = &mut self.home.borrow_mut().in_progress {
            entries.retain(|entry| entry.id != episode_id);
        }
        self.changes.touch();
    }

    pub fn remove_by_completing(&self, entry: RecentEpisode) {
        let library = self.rc();
        start(async move {
            if library
                .playback
                .mark_episode_completed(entry.id, entry.position_ms, entry.duration_ms)
                .await
            {
                library.forget_in_progress(entry.id);
            } else {
                library.dialogs.alert(
                    "Couldn't update Continue listening",
                    "Failed to mark as completed. Please try again.",
                );
            }
        });
    }

    pub fn remove_by_deleting(&self, entry: RecentEpisode) {
        let library = self.rc();
        start(async move {
            let (Some(token), Some(client)) = (
                library.auth.player_session_token(),
                library.auth.create_client(),
            ) else {
                library.no_session_alert();
                return;
            };
            let Some(deleted) = library
                .playback
                .delete_progress(entry.id, &client, &token)
                .await
            else {
                return;
            };
            match library.settle(deleted) {
                Some(Load::Ready(())) => library.forget_in_progress(entry.id),
                Some(Load::Failed(error)) => library.dialogs.alert(
                    "Couldn't update Continue listening",
                    &format!("Failed to remove from Continue listening. {error}"),
                ),
                _ => {}
            }
        });
    }

    /// Ask whether to delete the upload of row `index`.
    pub fn ask_delete_upload(&self, index: usize) {
        let upload = self.top().and_then(|id| {
            self.page(id, |kind| match kind {
                Kind::Uploads { uploads, .. } => Some(uploads.ready()?.get(index)?.upload.clone()),
                _ => None,
            })
            .flatten()
        });
        let Some(upload) = upload else {
            return;
        };
        self.dialogs.open(Dialog {
            title: "Delete this upload?".to_owned(),
            message: format!(
                "{}\n{}\n\nThe file and its saved position are deleted. This cannot be undone.",
                upload.filename,
                upload.uploaded_line()
            ),
            primary: Some("Delete".to_owned()),
            destructive: true,
            secondary: None,
            close: "Cancel".to_owned(),
            purpose: Purpose::DeleteUpload(upload),
        });
    }

    pub fn delete_upload(&self, upload: Upload) {
        let library = self.rc();
        start(async move {
            let Some(client) = library.auth.create_client() else {
                return;
            };
            let Some(deleted) = library.playback.delete_upload(&upload.key, &client).await else {
                return;
            };
            match library.settle(deleted) {
                Some(Load::Ready(())) => library.forget_upload(&upload.key),
                Some(Load::Failed(error)) => library.dialogs.alert(
                    "Couldn't delete the upload",
                    &format!("{} was not deleted. {error}", upload.filename),
                ),
                _ => {}
            }
        });
    }

    /// Take a deleted upload off the pages that list it, and ask the one on
    /// screen for the list again: with more uploads than the server lists,
    /// another has moved up.
    fn forget_upload(&self, key: &str) {
        for entry in self.stack.borrow_mut().iter_mut() {
            if let Kind::Uploads { uploads, asked, .. } = &mut entry.kind {
                if let Load::Ready(uploads) = uploads {
                    uploads.retain(|entry| entry.upload.key != key);
                }
                *asked += 1;
            }
        }
        self.changes.touch();
        if let Some(id) = self.top()
            && self.is_uploads(id)
        {
            start(self.rc().reload_page(id));
        }
    }

    // ---- What the pages show ----

    fn is_playing_here(&self, track: &TrackId) -> bool {
        self.playback.session_state() == SessionState::Active
            && self.playback.current_track_id().as_ref() == Some(track)
    }

    /// The way from the root to the page on top, by name: the root first, the
    /// page itself last.
    fn trail(&self) -> Vec<String> {
        let stack = self.stack.borrow();
        let mut trail = Vec::with_capacity(stack.len() + 1);
        if self.root_len() == 0 {
            trail.push("Home".to_owned());
        }
        let mut below = None;
        for entry in stack.iter() {
            trail.push(entry.kind.title(below));
            below = Some(&entry.kind);
        }
        trail
    }

    /// What the page on top is called.
    pub fn title(&self) -> String {
        self.trail().pop().unwrap_or_default()
    }

    /// The pages under the one on top, the root first: each a way back.
    pub fn crumbs(&self) -> Vec<CrumbState> {
        let mut trail = self.trail();
        trail.pop();
        trail
            .into_iter()
            .enumerate()
            .map(|(index, text)| CrumbState {
                id: format!("Crumb_{index}").into(),
                text: text.into(),
            })
            .collect()
    }

    pub fn view(&self, view: &mut ViewState, now: DateTime<Utc>) {
        let stack = self.stack.borrow();
        view.page_id = stack.last().map_or(0, |entry| entry.id);
        match stack.last().map(|entry| &entry.kind) {
            None => self.view_home(view, now),
            Some(Kind::Stations) => {
                let home = self.home.borrow();
                view.page = Page::Stations;
                view.list = home.stations.section("", "No stations indexed yet.");
                view.rows = home
                    .stations
                    .ready()
                    .into_iter()
                    .flatten()
                    .map(|station| RowState {
                        id: format!("Station_{}", station.id).into(),
                        label: station.id.as_str().into(),
                        title: station.id.as_str().into(),
                        count: plural(station.show_count, "show").into(),
                        fraction: -1.0,
                        ..RowState::default()
                    })
                    .collect();
            }
            Some(Kind::Shows { shows, .. }) => {
                view.page = Page::Shows;
                view.list = shows.section("", "No shows for this station.");
                view.rows = shows
                    .ready()
                    .into_iter()
                    .flatten()
                    .map(|show| RowState {
                        id: format!("Show_{}", show.id).into(),
                        label: show.name.as_str().into(),
                        title: show.name.as_str().into(),
                        count: plural(show.episode_count, "episode").into(),
                        fraction: -1.0,
                        star: if show.is_favorite { 2 } else { 1 },
                        star_id: format!("ShowFavorite_{}", show.id).into(),
                        ..RowState::default()
                    })
                    .collect();
            }
            Some(Kind::Months { months, .. }) => {
                view.page = Page::Months;
                view.list = months.section("", "No episodes for this show yet.");
                let mut year = None;
                view.rows = months
                    .ready()
                    .into_iter()
                    .flatten()
                    .map(|bucket| {
                        let first_of_year = year.replace(bucket.year) != Some(bucket.year);
                        RowState {
                            id: format!("Month_{}_{:02}", bucket.year, bucket.month).into(),
                            label: format!("{} {}", month_name(bucket.month), bucket.year).into(),
                            heading: if first_of_year {
                                bucket.year.to_string().into()
                            } else {
                                "".into()
                            },
                            title: month_name(bucket.month).into(),
                            count: plural(bucket.episode_count, "episode").into(),
                            fraction: -1.0,
                            ..RowState::default()
                        }
                    })
                    .collect();
            }
            Some(Kind::Episodes { episodes, .. }) => {
                view.page = Page::Episodes;
                view.list = episodes.section("", "No episodes in this month.");
                view.rows = episodes
                    .ready()
                    .into_iter()
                    .flatten()
                    .map(|episode| {
                        let mut parts = Vec::new();
                        let slot = time_slot(episode.time_slot.as_deref());
                        if !slot.is_empty() {
                            parts.push(slot);
                        }
                        let chapters = episode.chapters.as_ref().map_or(0, Vec::len);
                        if chapters > 0 {
                            parts.push(plural(chapters as i64, "chapter"));
                        }
                        RowState {
                            id: format!("Episode_{}", episode.id).into(),
                            label: episode_label(episode.aired_on, episode.title.as_deref()).into(),
                            title: day(episode.aired_on).into(),
                            subtitle: episode.title.as_deref().unwrap_or_default().into(),
                            caption: parts.join("  ·  ").into(),
                            fraction: -1.0,
                            ..RowState::default()
                        }
                    })
                    .collect();
            }
            Some(Kind::Recent { episodes, .. }) => {
                view.page = Page::Recent;
                view.list = episodes.section("", "No episodes for this show yet.");
                view.rows = episodes
                    .ready()
                    .into_iter()
                    .flatten()
                    .map(|episode| {
                        let (caption, fraction) = listened(
                            &Progress {
                                position_ms: episode.position_ms,
                                duration_ms: episode.duration_ms,
                                completed: episode.completed,
                                last_played_at: episode.last_played_at.clone(),
                            },
                            now,
                        );
                        RowState {
                            id: format!("Episode_{}", episode.id).into(),
                            label: episode_label(episode.aired_on, episode.title.as_deref()).into(),
                            title: day(episode.aired_on).into(),
                            subtitle: episode.title.as_deref().unwrap_or_default().into(),
                            aside: time_slot(episode.time_slot.as_deref()).into(),
                            caption: caption.into(),
                            fraction,
                            ..RowState::default()
                        }
                    })
                    .collect();
            }
            Some(Kind::Episode(page)) => self.view_episode(page, view),
            Some(Kind::Uploads {
                uploads, truncated, ..
            }) => {
                view.page = Page::Uploads;
                view.list = uploads.section("", "Nothing uploaded yet.");
                view.uploads.types = format!("{}, up to 5 GB each", types_text()).into();
                view.uploads.truncated = *truncated;
                view.sending = self.queue.view();
                view.rows = uploads
                    .ready()
                    .into_iter()
                    .flatten()
                    .map(|ListedUpload { upload, progress }| {
                        let playing_here =
                            self.is_playing_here(&TrackId::Upload(upload.key.clone()));
                        // What is played here is further on than the list says.
                        let current = playing_here
                            .then(|| self.playback.current_progress())
                            .flatten();
                        let (listened, fraction) =
                            listened(current.as_ref().unwrap_or(progress), now);
                        let mut caption = upload.uploaded_line();
                        if !listened.is_empty() {
                            caption = format!("{caption}  ·  {listened}");
                        }
                        RowState {
                            id: format!("Upload_{}", upload.key).into(),
                            label: format!("{}, {caption}", upload.filename).into(),
                            title: upload.filename.as_str().into(),
                            caption: caption.into(),
                            playing_here,
                            playing_id: format!("UploadPlayingHere_{}", upload.key).into(),
                            fraction,
                            plays: true,
                            delete_id: format!("UploadDelete_{}", upload.key).into(),
                            delete_label: format!("Delete {}", upload.filename).into(),
                            ..RowState::default()
                        }
                    })
                    .collect();
            }
        }
    }

    fn view_home(&self, view: &mut ViewState, now: DateTime<Utc>) {
        let home = self.home.borrow();
        view.page = Page::Home;
        view.favorites = home
            .favorites
            .ready()
            .into_iter()
            .flatten()
            .map(|entry| CardState {
                id: format!("Favorite_{}", entry.id).into(),
                label: entry.name.as_str().into(),
                overline: entry.station.to_uppercase().into(),
                title: entry.name.as_str().into(),
                caption: plural(entry.episode_count, "episode").into(),
                footer: entry
                    .latest_aired_on
                    .map(|latest| format!("Latest: {}", day(latest)))
                    .unwrap_or_default()
                    .into(),
                fraction: -1.0,
                ..CardState::default()
            })
            .collect();
        view.has_favorites = !view.favorites.is_empty();
        let card = |entry: &RecentEpisode, completed: bool| {
            let playing_here = self.is_playing_here(&TrackId::Episode(entry.id));
            let duration = entry.duration_ms.unwrap_or(0);
            let (footer, fraction) = if playing_here {
                (String::new(), -1.0)
            } else if completed {
                (completed_text(Some(&entry.last_played_at), now), -1.0)
            } else if duration > 0 {
                (
                    format!("{} / {}", format_ms(entry.position_ms), format_ms(duration)),
                    entry.position_ms.min(duration) as f32 / duration as f32,
                )
            } else {
                (String::new(), -1.0)
            };
            let prefix = if completed { "Completed" } else { "InProgress" };
            CardState {
                id: format!("{prefix}_{}", entry.id).into(),
                label: format!(
                    "{} {}",
                    entry.show_name,
                    episode_label(entry.aired_on, entry.title.as_deref())
                )
                .into(),
                title: entry.show_name.as_str().into(),
                subtitle: entry.title.as_deref().unwrap_or_default().into(),
                caption: aired_line(&episode_of(
                    entry.id,
                    entry.aired_on,
                    entry.time_slot.as_deref(),
                    entry.title.as_deref(),
                ))
                .into(),
                footer: footer.into(),
                playing_here,
                fraction,
                remove_id: if completed {
                    "".into()
                } else {
                    format!("InProgressRemove_{}", entry.id).into()
                },
                remove_label: if completed {
                    "".into()
                } else {
                    format!("Dismiss {} from Continue listening", entry.show_name).into()
                },
                ..CardState::default()
            }
        };
        view.in_progress_section = home
            .in_progress
            .section("Loading…", "Nothing in progress yet.");
        view.in_progress = home
            .in_progress
            .ready()
            .into_iter()
            .flatten()
            .map(|entry| card(entry, false))
            .collect();
        view.completed_section = home
            .completed
            .section("Loading…", "No recently completed episodes yet.");
        view.completed = home
            .completed
            .ready()
            .into_iter()
            .flatten()
            .map(|entry| card(entry, true))
            .collect();
    }

    fn view_episode(&self, page: &EpisodePage, view: &mut ViewState) {
        let (episode, show) = (page.episode(), page.show());
        let playing_here = self.is_playing_here(&TrackId::Episode(episode.id));
        let slot = time_slot(episode.time_slot.as_deref());
        let resumable = page
            .progress
            .as_ref()
            .filter(|progress| !progress.completed && progress.position_ms > 0);
        view.page = Page::Episode;
        view.episode.show_name = show.name.as_str().into();
        view.episode.title = episode.title.as_deref().unwrap_or_default().into();
        view.episode.date = day(episode.aired_on).into();
        view.episode.caption = if slot.is_empty() {
            show.station.as_str().into()
        } else {
            format!("{} · {slot}", show.station).into()
        };
        view.episode.playing_here = playing_here;
        view.episode.format = if playing_here {
            self.playback
                .current_audio_format()
                .unwrap_or_default()
                .to_uppercase()
                .into()
        } else {
            "".into()
        };
        view.episode.play_text = if resumable.is_some() {
            "Resume".into()
        } else {
            "Play episode".into()
        };
        view.episode.saved_position = resumable
            .map(|progress| match progress.duration_ms {
                Some(duration) if duration > 0 => format!(
                    "Saved position {} / {}",
                    format_ms(progress.position_ms),
                    format_ms(duration)
                ),
                _ => format!("Saved position {}", format_ms(progress.position_ms)),
            })
            .unwrap_or_default()
            .into();
        view.episode.completed = page.progress.as_ref().is_some_and(|p| p.completed);
        view.episode.can_mark =
            !page.marking && self.playback.session_state() == SessionState::Active;
        view.episode.mark_error = if page.mark_failed {
            "Couldn't mark this episode complete. Try again.".into()
        } else {
            "".into()
        };
        let chapters = match &page.detail {
            Load::Loading => Load::Loading,
            Load::Failed(error) => Load::Failed(error.clone()),
            Load::Ready(detail) => Load::Ready(detail.episode.chapters.clone().unwrap_or_default()),
        };
        view.episode.details = chapters.section(
            "Loading episode details…",
            "No chapter info available for this episode.",
        );
        view.episode_chapters = chapters
            .ready()
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(index, chapter)| ChapterState {
                id: format!("EpisodeChapter_{index}").into(),
                label: chapter.title.as_str().into(),
                title: chapter.title.as_str().into(),
                time: format!("{} - {}", format_ms(chapter.start), format_ms(chapter.end)).into(),
                ..ChapterState::default()
            })
            .collect();
        view.episode.summaries = page.summaries.section("Loading chapter summaries…", "");
        view.episode_summaries = summaries_view(page.summaries.ready().map_or(&[], Vec::as_slice));
        view.episode.summary_count = view.episode_summaries.len().to_string().into();
    }
}

/// One fold per chapter summary.
pub fn summaries_view(summaries: &[ChapterSummary]) -> Vec<SummaryState> {
    summaries
        .iter()
        .map(|summary| SummaryState {
            id: format!("Summary_{}", summary.index).into(),
            title: format!("Chapter {:02}", summary.index).into(),
            content: summary.content.as_str().into(),
        })
        .collect()
}
