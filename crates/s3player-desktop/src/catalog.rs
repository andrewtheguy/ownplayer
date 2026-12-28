//! The server's JSON, field for field. Dates are days ("2026-05-01");
//! timestamps the app only shows or passes on stay text.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Station {
    pub id: String,
    pub show_count: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Show {
    pub id: i64,
    pub name: String,
    pub episode_count: i64,
    pub is_favorite: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct FavoriteShow {
    pub id: i64,
    pub station: String,
    pub name: String,
    pub episode_count: i64,
    pub favorited_at: String,
    pub latest_aired_on: Option<NaiveDate>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ShowEpisode {
    pub id: i64,
    pub aired_on: NaiveDate,
    pub time_slot: Option<String>,
    pub title: Option<String>,
    pub show_id: i64,
    pub show_name: String,
    pub station: String,
    pub position_ms: i64,
    pub duration_ms: Option<i64>,
    pub completed: bool,
    pub last_played_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct RecentShowEpisodes {
    pub show: ShowDetail,
    pub episodes: Vec<ShowEpisode>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct ShowDetail {
    pub id: i64,
    pub station: String,
    pub name: String,
    pub episode_count: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct MonthBucket {
    pub year: i32,
    pub month: u32,
    pub episode_count: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Months {
    pub show: ShowDetail,
    pub months: Vec<MonthBucket>,
}

/// A chapter of an episode; start and end are milliseconds.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Chapter {
    pub title: String,
    pub start: i64,
    pub end: i64,
}

/// A chapter's summary (markdown); the index is 1-based.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ChapterSummary {
    pub index: i64,
    pub content: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Episode {
    pub id: i64,
    pub aired_on: NaiveDate,
    pub time_slot: Option<String>,
    pub title: Option<String>,
    pub s3_key: String,
    pub chapters: Option<Vec<Chapter>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct EpisodeDetail {
    #[serde(flatten)]
    pub episode: Episode,
    pub show: ShowDetail,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Episodes {
    pub show: ShowDetail,
    pub episodes: Vec<Episode>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProgressRequest {
    pub position_ms: i64,
    pub duration_ms: Option<i64>,
    pub completed: bool,
}

/// What the server says of itself, for the status dialog.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ServerStatus {
    pub version: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Progress {
    pub position_ms: i64,
    pub duration_ms: Option<i64>,
    pub completed: bool,
    pub last_played_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct RecentEpisode {
    pub id: i64,
    pub aired_on: NaiveDate,
    pub time_slot: Option<String>,
    pub title: Option<String>,
    pub show_id: i64,
    pub show_name: String,
    pub station: String,
    pub position_ms: i64,
    pub duration_ms: Option<i64>,
    pub last_played_at: String,
}

/// "0900_1000" as "09:00–10:00"; anything else as it is.
pub fn time_slot(slot: Option<&str>) -> String {
    let Some(slot) = slot else {
        return String::new();
    };
    let bytes = slot.as_bytes();
    let is_range = bytes.len() == 9
        && bytes[4] == b'_'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || b.is_ascii_digit());
    if !is_range {
        return slot.to_owned();
    }
    format!(
        "{}:{}–{}:{}",
        &slot[0..2],
        &slot[2..4],
        &slot[5..7],
        &slot[7..9]
    )
}

/// A day as the browse lists show it: "2026-05-01".
pub fn day(day: NaiveDate) -> String {
    day.format("%Y-%m-%d").to_string()
}

/// A position as "1:02:03" or "2:03".
pub fn clock(seconds: f64) -> String {
    let total = if seconds.is_finite() && seconds > 0.0 {
        seconds as u64
    } else {
        0
    };
    let (h, m, s) = (total / 3600, total % 3600 / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_slot_is_shown_as_a_range() {
        assert_eq!(time_slot(Some("0900_1000")), "09:00–10:00");
        assert_eq!(time_slot(Some("2330_0030")), "23:30–00:30");
        assert_eq!(time_slot(Some("morning")), "morning");
        assert_eq!(time_slot(Some("")), "");
        assert_eq!(time_slot(None), "");
    }

    #[test]
    fn clock_formats_seconds() {
        assert_eq!(clock(0.0), "0:00");
        assert_eq!(clock(59.9), "0:59");
        assert_eq!(clock(125.0), "2:05");
        assert_eq!(clock(3723.0), "1:02:03");
        assert_eq!(clock(f64::NAN), "0:00");
    }

    #[test]
    fn episode_detail_is_read_from_the_servers_json() {
        let json = r#"
            {"id":7,"aired_on":"2026-05-01","time_slot":"0900_1000","title":"May Day","s3_key":"a/b.m4a",
             "chapters":[{"title":"News","start":0,"end":60000}],
             "show":{"id":3,"station":"rthk1","name":"Morning","episode_count":12}}
            "#;
        let detail: EpisodeDetail = serde_json::from_str(json).unwrap();

        assert_eq!(
            detail.episode.aired_on,
            NaiveDate::from_ymd_opt(2026, 5, 1).unwrap()
        );
        assert_eq!(detail.show.name, "Morning");
        assert_eq!(detail.episode.title.as_deref(), Some("May Day"));
        let chapters = detail.episode.chapters.unwrap();
        assert_eq!(chapters.len(), 1);
        assert_eq!(chapters[0].end, 60000);
        assert_eq!(detail.episode.s3_key, "a/b.m4a");
    }

    #[test]
    fn progress_is_written_in_the_servers_field_names() {
        let json = serde_json::to_string(&ProgressRequest {
            position_ms: 1500,
            duration_ms: None,
            completed: true,
        })
        .unwrap();

        assert_eq!(
            json,
            r#"{"position_ms":1500,"duration_ms":null,"completed":true}"#
        );
    }
}
