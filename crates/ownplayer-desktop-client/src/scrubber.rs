//! The rules of the player's chapter view, where the scrubber covers one
//! chapter at a time: which chapter it shows, where its thumb rests, and where
//! a drag lands. The previous and next buttons step to the neighbouring
//! chapters without seeking; the scrubber follows playback from one chapter
//! to the next unless the user has stepped away.

use crate::catalog::Chapter;

#[derive(Default)]
pub struct ChapterScrubber {
    chapters: Vec<Chapter>,
    browsed: Option<usize>,
}

impl ChapterScrubber {
    pub fn new(chapters: Vec<Chapter>) -> Self {
        Self {
            chapters,
            browsed: None,
        }
    }

    pub fn chapters(&self) -> &[Chapter] {
        &self.chapters
    }

    pub fn set_chapters(&mut self, chapters: Vec<Chapter>) {
        self.chapters = chapters;
        if self.browsed.is_some_and(|i| i >= self.chapters.len()) {
            self.browsed = None;
        }
    }

    /// The chapter shown after the user stepped away from the one being
    /// played; `None` follows playback.
    pub fn browsed_index(&self) -> Option<usize> {
        self.browsed
    }

    pub fn contains(chapter: &Chapter, ms: i64) -> bool {
        ms >= chapter.start && ms < chapter.end
    }

    /// The chapter the playhead is in; between chapters, the one before it.
    pub fn followed_index(&self, elapsed_ms: i64) -> usize {
        if let Some(i) = self
            .chapters
            .iter()
            .position(|c| Self::contains(c, elapsed_ms))
        {
            return i;
        }
        self.chapters
            .iter()
            .rposition(|c| c.start <= elapsed_ms)
            .unwrap_or(0)
    }

    /// The chapter the scrubber shows.
    pub fn selected_index(&self, elapsed_ms: i64) -> usize {
        self.browsed
            .filter(|&i| i < self.chapters.len())
            .unwrap_or_else(|| self.followed_index(elapsed_ms))
    }

    /// Playback moved: once it reaches the chapter the user stepped to, the
    /// scrubber follows it again.
    pub fn playhead_moved(&mut self, elapsed_ms: i64) {
        if self.browsed == Some(self.followed_index(elapsed_ms)) {
            self.browsed = None;
        }
    }

    /// Show a chapter in the scrubber. Stepping back onto the chapter being
    /// played resumes following playback.
    pub fn browse(&mut self, index: usize, elapsed_ms: i64) {
        if index >= self.chapters.len() {
            return;
        }
        self.browsed = (index != self.followed_index(elapsed_ms)).then_some(index);
    }

    /// Hold the scrubber on a chapter while it is dragged, whatever playback
    /// does meanwhile.
    pub fn pin(&mut self, index: usize) {
        if index < self.chapters.len() {
            self.browsed = Some(index);
        }
    }

    /// Follow playback again.
    pub fn follow(&mut self) {
        self.browsed = None;
    }

    /// The scrubber's range for a chapter, in seconds: never empty, whatever
    /// the data says.
    pub fn range(chapter: &Chapter) -> (f64, f64) {
        let lower = chapter.start as f64 / 1000.0;
        (lower, (chapter.end as f64 / 1000.0).max(lower + 1.0))
    }

    /// Where the thumb sits when it is not being dragged: at the playhead
    /// inside the chapter shown, else at that chapter's start.
    pub fn resting_seconds(&self, elapsed_ms: i64) -> f64 {
        let Some(chapter) = self.chapters.get(self.selected_index(elapsed_ms)) else {
            return 0.0;
        };
        if Self::contains(chapter, elapsed_ms) {
            elapsed_ms as f64 / 1000.0
        } else {
            chapter.start as f64 / 1000.0
        }
    }

    /// A drag in `index`'s chapter ended at `seconds`: the position to seek
    /// to, in milliseconds. The scrubber keeps showing the chapter the seek
    /// lands in until the player reports the new position; a drag to the very
    /// end lands in the next chapter.
    pub fn commit_scrub(&mut self, index: usize, seconds: f64, elapsed_ms: i64) -> i64 {
        let (lower, upper) = Self::range(&self.chapters[index]);
        let target_ms = (seconds.clamp(lower, upper) * 1000.0).round() as i64;
        let landed = self
            .chapters
            .iter()
            .position(|c| Self::contains(c, target_ms))
            .unwrap_or(index);
        self.browse(landed, elapsed_ms);
        target_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chapter(title: &str, start: i64, end: i64) -> Chapter {
        Chapter {
            title: title.to_owned(),
            start,
            end,
        }
    }

    fn scrubber() -> ChapterScrubber {
        ChapterScrubber::new(vec![
            chapter("News", 0, 60_000),
            chapter("Weather", 60_000, 90_000),
            // A gap before the last chapter.
            chapter("Music", 100_000, 180_000),
        ])
    }

    #[test]
    fn the_scrubber_follows_the_playhead() {
        for (elapsed_ms, expected) in [
            (0, 0),
            (59_999, 0),
            (60_000, 1),
            (95_000, 1),
            (100_000, 2),
            (500_000, 2),
        ] {
            assert_eq!(scrubber().selected_index(elapsed_ms), expected);
        }
    }

    #[test]
    fn stepping_away_shows_another_chapter_at_its_start_until_playback_reaches_it() {
        let mut scrubber = scrubber();

        scrubber.browse(1, 10_000);
        assert_eq!(scrubber.selected_index(10_000), 1);
        assert_eq!(scrubber.resting_seconds(10_000), 60.0);

        scrubber.playhead_moved(59_000);
        assert_eq!(scrubber.browsed_index(), Some(1));

        scrubber.playhead_moved(61_000);
        assert_eq!(scrubber.browsed_index(), None);
        assert_eq!(scrubber.resting_seconds(61_000), 61.0);
    }

    #[test]
    fn stepping_back_onto_the_chapter_being_played_follows_again() {
        let mut scrubber = scrubber();
        scrubber.browse(2, 10_000);

        scrubber.browse(0, 10_000);

        assert_eq!(scrubber.browsed_index(), None);
    }

    #[test]
    fn a_drag_seeks_inside_its_chapter_and_to_the_very_end_lands_in_the_next() {
        let mut scrubber = scrubber();

        assert_eq!(scrubber.commit_scrub(0, 30.0, 10_000), 30_000);
        assert_eq!(scrubber.browsed_index(), None);

        assert_eq!(scrubber.commit_scrub(0, 75.0, 10_000), 60_000);
        assert_eq!(scrubber.selected_index(10_000), 1);
    }

    #[test]
    fn a_chapter_without_length_still_has_a_range() {
        assert_eq!(
            ChapterScrubber::range(&chapter("x", 5_000, 5_000)),
            (5.0, 6.0)
        );
    }

    #[test]
    fn fewer_chapters_drop_a_step_that_no_longer_exists() {
        let mut scrubber = scrubber();
        scrubber.browse(2, 0);

        scrubber.set_chapters(vec![chapter("Only", 0, 10_000)]);

        assert_eq!(scrubber.browsed_index(), None);
        assert_eq!(scrubber.selected_index(0), 0);
    }
}
