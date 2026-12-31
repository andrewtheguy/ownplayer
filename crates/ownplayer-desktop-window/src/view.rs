//! Everything the window shows at one moment, made on the app's thread and
//! handed to the window's.

use crate::{
    CardState, ChapterState, CrumbState, DialogState, EpisodeState, GateState, HeaderState,
    LoginState, Page, PathState, PlayerState, RowState, Screen, SectionState, SendingState,
    StatusState, SummaryState, TransportState, UploadsState,
};

/// What the user edits or drags, as the app has it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FieldValues {
    pub host: String,
    pub server_id: String,
    pub password: String,
    /// How many edits of the three fields the app has taken in: the window
    /// shows the app's text only when that is all it has sent.
    pub edits_seen: u64,
    pub chapter_value: f32,
    pub timeline_value: f32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ViewState {
    pub screen: Screen,
    pub login: LoginState,
    pub gate: GateState,
    pub header: HeaderState,
    /// The pages under the one shown, the root first.
    pub crumbs: Vec<CrumbState>,
    pub page: Page,
    /// Which page of the stack it is; 0 is the home page. A page above
    /// another has the higher number, and none is used twice.
    pub page_id: u64,
    pub list: SectionState,
    pub rows: Vec<RowState>,
    pub version: String,
    pub has_favorites: bool,
    pub favorites: Vec<CardState>,
    pub in_progress_section: SectionState,
    pub in_progress: Vec<CardState>,
    pub completed_section: SectionState,
    pub completed: Vec<CardState>,
    pub uploads: UploadsState,
    /// The files on their way to the server.
    pub sending: Vec<SendingState>,
    /// Quitting would stop one of them, or what plays where that may be by
    /// accident: the user is asked first.
    pub confirm_close: bool,
    pub episode: EpisodeState,
    pub episode_chapters: Vec<ChapterState>,
    pub episode_summaries: Vec<SummaryState>,
    pub transport: TransportState,
    pub player: PlayerState,
    pub player_chapters: Vec<ChapterState>,
    pub player_summaries: Vec<SummaryState>,
    pub dialog: DialogState,
    pub status: StatusState,
    pub status_paths: Vec<PathState>,
    pub fields: FieldValues,
}
