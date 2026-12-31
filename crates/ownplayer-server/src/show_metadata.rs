//! Parsing of the `{audio_key}.metadata.json` sidecar an importer writes beside
//! the audio: the `show` object and the `chapters` array. What it must hold is
//! in `docs/architecture.md`, under "Sidecar requirements".

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The sidecar's `type` for a show, the only one there is so far. It is for
/// the indexer alone: neither stored nor served.
const SHOW_TYPE: &str = "show";

#[derive(Debug, PartialEq, Eq)]
pub struct ShowMetadata {
    pub name: String,
    /// The episode's own title; `None` when absent, blank or not a string.
    pub title: Option<String>,
    pub aired_on: NaiveDate,
    /// `HHMM_HHMM` when both `show.start` and `show.end` are `HH:MM`.
    pub time_slot: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, thiserror::Error)]
pub enum ShowMetadataError {
    #[error("missing_type")]
    MissingType,
    #[error("unsupported_type")]
    UnsupportedType,
    #[error("missing_show_object")]
    MissingShowObject,
    #[error("missing_name")]
    MissingName,
    #[error("missing_date")]
    MissingDate,
    #[error("invalid_date")]
    InvalidDate,
    #[error("non_printable_character")]
    NonPrintableCharacter,
    #[error("nul_in_chapter_title")]
    NulInChapterTitle,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chapter {
    pub title: String,
    pub start: i64,
    pub end: i64,
}

fn is_hh_mm(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 5 && b[2] == b':' && [0, 1, 3, 4].iter().all(|&i| b[i].is_ascii_digit())
}

fn format_time_slot(start: Option<&Value>, end: Option<&Value>) -> Option<String> {
    let start = start?.as_str()?;
    let end = end?.as_str()?;
    if !is_hh_mm(start) || !is_hh_mm(end) {
        return None;
    }
    Some(format!(
        "{}_{}",
        start.replace(':', ""),
        end.replace(':', "")
    ))
}

/// Whether a chapter's title has a NUL: JSON may hold one, Postgres does not
/// take it in `JSONB`.
fn has_nul_in_chapter_title(chapters: Option<&Value>) -> bool {
    chapters
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| c.get("title")?.as_str())
        .any(|title| title.contains('\0'))
}

pub fn extract_show_metadata(meta: &Value) -> Result<ShowMetadata, ShowMetadataError> {
    if meta.get("type").ok_or(ShowMetadataError::MissingType)? != SHOW_TYPE {
        return Err(ShowMetadataError::UnsupportedType);
    }

    let show = meta
        .get("show")
        .and_then(Value::as_object)
        .ok_or(ShowMetadataError::MissingShowObject)?;

    let name = show
        .get("name")
        .and_then(Value::as_str)
        .filter(|n| !n.is_empty())
        .ok_or(ShowMetadataError::MissingName)?;

    let date_raw = show
        .get("date")
        .and_then(Value::as_str)
        .filter(|d| !d.is_empty())
        .ok_or(ShowMetadataError::MissingDate)?;
    let aired_on = NaiveDate::parse_from_str(date_raw, "%Y-%m-%d")
        .map_err(|_| ShowMetadataError::InvalidDate)?;

    let title = show.get("title").and_then(Value::as_str);

    // One line of text each, and never a NUL, which Postgres does not take.
    if [name]
        .into_iter()
        .chain(title)
        .any(|text| text.contains(char::is_control))
    {
        return Err(ShowMetadataError::NonPrintableCharacter);
    }
    if has_nul_in_chapter_title(meta.get("chapters")) {
        return Err(ShowMetadataError::NulInChapterTitle);
    }

    Ok(ShowMetadata {
        name: name.to_string(),
        title: title
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string),
        aired_on,
        time_slot: format_time_slot(show.get("start"), show.get("end")),
    })
}

/// Keep chapters with integer, non-negative, non-empty `start_ms_in_show` /
/// `end_ms_in_show` ranges; a missing or non-string title becomes "".
pub fn normalize_chapters(raw: &[Value]) -> Vec<Chapter> {
    raw.iter()
        .filter_map(|c| {
            let c = c.as_object()?;
            let start = c.get("start_ms_in_show")?.as_i64()?;
            let end = c.get("end_ms_in_show")?.as_i64()?;
            if start < 0 || end <= start {
                return None;
            }
            let title = c.get("title").and_then(Value::as_str).unwrap_or_default();
            Some(Chapter {
                title: title.to_string(),
                start,
                end,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn chapter(title: &str, start: i64, end: i64) -> Chapter {
        Chapter {
            title: title.to_string(),
            start,
            end,
        }
    }

    #[test]
    fn happy_path() {
        let meta = json!({"type": "show", "show": {"name": "管理新思維", "title": "領導的藝術", "date": "2026-04-05", "start": "14:00", "end": "16:00"}});
        assert_eq!(
            extract_show_metadata(&meta),
            Ok(ShowMetadata {
                name: "管理新思維".to_string(),
                title: Some("領導的藝術".to_string()),
                aired_on: NaiveDate::from_ymd_opt(2026, 4, 5).unwrap(),
                time_slot: Some("1400_1600".to_string()),
            })
        );
    }

    #[test]
    fn structural_errors() {
        use ShowMetadataError::*;
        let cases = [
            (json!({}), MissingType),
            (json!({"type": "show"}), MissingShowObject),
            (json!({"type": "show", "show": "nope"}), MissingShowObject),
            (
                json!({"type": "show", "show": {"date": "2026-04-05"}}),
                MissingName,
            ),
            (
                json!({"type": "show", "show": {"name": "", "date": "2026-04-05"}}),
                MissingName,
            ),
            (
                json!({"type": "show", "show": {"name": 123, "date": "2026-04-05"}}),
                MissingName,
            ),
            (json!({"type": "show", "show": {"name": "X"}}), MissingDate),
            (
                json!({"type": "show", "show": {"name": "X", "date": "2026/04/05"}}),
                InvalidDate,
            ),
            (
                json!({"type": "show", "show": {"name": "X", "date": "04-05-2026"}}),
                InvalidDate,
            ),
            (
                json!({"type": "show", "show": {"name": "X", "date": "2026-02-30"}}),
                InvalidDate,
            ),
        ];
        for (meta, expected) in cases {
            assert_eq!(extract_show_metadata(&meta), Err(expected), "{meta}");
        }
    }

    #[test]
    fn time_slot_is_none_unless_both_times_are_hh_mm() {
        for (start, end) in [
            (json!(null), json!(null)),
            (json!("14:00"), json!(null)),
            (json!("6:00"), json!("10:00")),
            (json!("0600"), json!("1000")),
            (json!("14:0"), json!("16:00")),
            (json!(1400), json!(1600)),
        ] {
            let meta = json!({"type": "show", "show": {"name": "X", "date": "2026-04-05", "start": start, "end": end}});
            assert_eq!(
                extract_show_metadata(&meta).unwrap().time_slot,
                None,
                "{meta}"
            );
        }
    }

    #[test]
    fn only_the_type_show_is_read() {
        let show = json!({"name": "X", "date": "2026-04-05"});
        assert_eq!(
            extract_show_metadata(&json!({ "show": show })),
            Err(ShowMetadataError::MissingType)
        );
        assert!(extract_show_metadata(&json!({"type": "show", "show": show})).is_ok());
        for other in [
            json!("upload"),
            json!("Show"),
            json!(""),
            json!(null),
            json!(1),
        ] {
            let meta = json!({"type": other, "show": show});
            assert_eq!(
                extract_show_metadata(&meta),
                Err(ShowMetadataError::UnsupportedType),
                "{meta}"
            );
        }
    }

    #[test]
    fn title_is_trimmed_and_none_when_blank_or_not_a_string() {
        for (title, expected) in [
            (json!("  A title "), Some("A title")),
            (json!(""), None),
            (json!("  "), None),
            (json!(null), None),
            (json!(42), None),
        ] {
            let meta = json!({"type": "show", "show": {"name": "X", "date": "2026-04-05", "title": title}});
            assert_eq!(
                extract_show_metadata(&meta).unwrap().title.as_deref(),
                expected,
                "{meta}"
            );
        }
        let meta = json!({"type": "show", "show": {"name": "X", "date": "2026-04-05"}});
        assert_eq!(extract_show_metadata(&meta).unwrap().title, None);
    }

    #[test]
    fn name_and_title_hold_only_printable_characters() {
        for text in [
            "A\u{0}B",
            "A\tB",
            "A\nB",
            "A\r",
            "\u{1b}[1mA",
            "A\u{7f}",
            "\u{85}A",
        ] {
            for show in [
                json!({"name": text, "date": "2026-04-05"}),
                json!({"name": "X", "title": text, "date": "2026-04-05"}),
            ] {
                let meta = json!({"type": "show", "show": show});
                assert_eq!(
                    extract_show_metadata(&meta),
                    Err(ShowMetadataError::NonPrintableCharacter),
                    "{meta}"
                );
            }
        }
        for text in [
            "戲曲天地（重溫）",
            "Café – “live” №1",
            "👨\u{200d}👩\u{200d}👧 family",
        ] {
            let meta = json!({"type": "show", "show": {"name": text, "title": text, "date": "2026-04-05"}});
            let show = extract_show_metadata(&meta).unwrap();
            assert_eq!(
                (show.name.as_str(), show.title.as_deref()),
                (text, Some(text))
            );
        }
    }

    #[test]
    fn a_nul_in_a_chapter_title_is_an_error() {
        let with_chapter = |chapter: Value| {
            let show = json!({"name": "X", "date": "2026-04-05"});
            extract_show_metadata(
                &json!({"type": "show", "show": show, "chapters": [{"title": "ok"}, chapter]}),
            )
        };
        assert_eq!(
            with_chapter(json!({"title": "A\u{0}B"})),
            Err(ShowMetadataError::NulInChapterTitle)
        );
        // One in a field that is not stored does no harm.
        assert!(with_chapter(json!({"source": "\u{0}"})).is_ok());
    }

    #[test]
    fn midnight_boundary() {
        let meta = json!({"type": "show", "show": {"name": "X", "date": "2026-04-05", "start": "00:00", "end": "02:00"}});
        assert_eq!(
            extract_show_metadata(&meta).unwrap().time_slot.as_deref(),
            Some("0000_0200")
        );
    }

    #[test]
    fn normalize_basic_sidecar_shape() {
        let raw = json!([
            {"index": 0, "start_ms_in_show": 0, "end_ms_in_show": 1454362, "title": "00:05:45 - 00:30:00 [show1]"},
            {"index": 1, "start_ms_in_show": 1454362, "end_ms_in_show": 3211415, "title": "00:30:00 - 00:59:17 [show2]"},
        ]);
        assert_eq!(
            normalize_chapters(raw.as_array().unwrap()),
            vec![
                chapter("00:05:45 - 00:30:00 [show1]", 0, 1454362),
                chapter("00:30:00 - 00:59:17 [show2]", 1454362, 3211415),
            ]
        );
    }

    #[test]
    fn normalize_title_defaults_to_empty() {
        let raw = json!([
            {"start_ms_in_show": 1000, "end_ms_in_show": 2000},
            {"start_ms_in_show": 1000, "end_ms_in_show": 2000, "title": 42},
        ]);
        assert_eq!(
            normalize_chapters(raw.as_array().unwrap()),
            vec![chapter("", 1000, 2000), chapter("", 1000, 2000)]
        );
    }

    #[test]
    fn normalize_skips_invalid_entries() {
        let raw = json!([
            "not a dict", 42, null,
            {"title": "missing times"},
            {"start_ms_in_show": 3000},
            {"start_ms_in_show": "1000", "end_ms_in_show": 2000, "title": "string start"},
            {"start_ms_in_show": 1000, "end_ms_in_show": 2.5, "title": "float end"},
            {"start_ms_in_show": -1, "end_ms_in_show": 1000, "title": "neg start"},
            {"start_ms_in_show": 0, "end_ms_in_show": -1, "title": "neg end"},
            {"start_ms_in_show": 1000, "end_ms_in_show": 1000, "title": "zero length"},
            {"start_ms_in_show": 2000, "end_ms_in_show": 1500, "title": "end before start"},
            {"start_ms_in_show": 1000, "end_ms_in_show": 2000, "title": "ok"},
        ]);
        assert_eq!(
            normalize_chapters(raw.as_array().unwrap()),
            vec![chapter("ok", 1000, 2000)]
        );
        assert_eq!(normalize_chapters(&[]), vec![]);
    }
}
