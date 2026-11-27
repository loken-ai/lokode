//! Loop detection: the same tool call made again and again, and the same text streamed again and
//! again.
//!
//! The thresholds, the chunking and the reminder follow the loop detection service of Qwen Code.
//! A detected loop ends the turn.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

/// Identical tool calls in a row that end the turn: Qwen Code `TOOL_CALL_LOOP_THRESHOLD`.
pub const TOOL_CALL_LOOP_THRESHOLD: u32 = 5;

/// Identical tool calls in a row at which the model is reminded: Qwen Code
/// `IDENTICAL_CALL_REMINDER_AT`.
pub const IDENTICAL_CALL_REMINDER_AT: u32 = 3;

/// Occurrences of one chunk that make a loop: Qwen Code `CONTENT_LOOP_THRESHOLD`.
const CONTENT_LOOP_THRESHOLD: usize = 10;

/// Characters in one chunk: Qwen Code `CONTENT_CHUNK_SIZE`.
const CONTENT_CHUNK_SIZE: usize = 50;

/// Characters of streamed text kept for the comparison: Qwen Code `MAX_HISTORY_LENGTH`.
const MAX_HISTORY_LENGTH: usize = 4000;

/// Equally spaced occurrences that make a long repeated unit: Qwen Code
/// `PERIODIC_OCCURRENCES_REQUIRED`.
const PERIODIC_OCCURRENCES_REQUIRED: usize = 5;

/// Equally spaced occurrences that suffice once the kept text is full: Qwen Code
/// `PERIODIC_MIN_TRUNCATED_OCCURRENCES`.
const PERIODIC_MIN_TRUNCATED_OCCURRENCES: usize = 3;

/// Characters a periodic region spans before it counts: Qwen Code `MIN_PERIODIC_REGION_LENGTH`.
const MIN_PERIODIC_REGION_LENGTH: usize = 1000;

/// How many times in a row the same call has been made in a turn.
#[derive(Debug, Clone, Default)]
pub struct CallStreak {
    last: Option<String>,
    count: u32,
}

impl CallStreak {
    /// Counts the call `key` and returns how many times in a row it has now been made.
    /// A different key starts the count again at 1.
    pub fn record(&mut self, key: &str) -> u32 {
        if self.last.as_deref() == Some(key) {
            self.count += 1;
        } else {
            self.last = Some(key.to_string());
            self.count = 1;
        }
        self.count
    }
}

/// What the model reads with the result of the call it has made `count` times in a row.
pub fn identical_call_reminder(tool: &str, count: u32) -> String {
    format!(
        "System: `{tool}` has been called {count} times in a row with identical arguments, so \
         its result will not change. Use the result you already have, or change the approach. \
         Repeating the same call stops this turn."
    )
}

static TABLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|\n)\s*(\|.*\||[|+-]{3,})").expect("a valid pattern"));
static BULLET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|\n)\s*[-*+]\s").expect("a valid pattern"));
static NUMBERED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|\n)\s*\d+\.\s").expect("a valid pattern"));
static HEADING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|\n)#+\s").expect("a valid pattern"));
static QUOTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|\n)>\s").expect("a valid pattern"));
static DIVIDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[-+_=*\x{2500}-\x{257F}]+$").expect("a valid pattern"));

/// The streamed text of one answer, in fixed chunks, and where each chunk was seen.
#[derive(Debug, Default)]
pub struct ContentLoop {
    /// The last [`MAX_HISTORY_LENGTH`] characters streamed.
    history: Vec<char>,
    /// Each chunk seen, with the positions in `history` where it starts.
    seen: HashMap<String, Vec<usize>>,
    /// The start of the next chunk to look at.
    next: usize,
    /// Whether the answer is inside a fenced code block.
    in_code: bool,
}

impl ContentLoop {
    /// Adds a piece of the answer and says whether the answer now repeats itself.
    ///
    /// A fence, a table, a list item, a heading, a quote or a divider starts the comparison again.
    /// Text inside a fenced code block is not compared.
    pub fn answer(&mut self, piece: &str) -> bool {
        let fences = piece.matches("```").count();
        let divider = DIVIDER.is_match(piece);
        let structure = fences > 0
            || TABLE.is_match(piece)
            || BULLET.is_match(piece)
            || NUMBERED.is_match(piece)
            || HEADING.is_match(piece)
            || QUOTE.is_match(piece)
            || divider;
        if structure {
            self.reset();
        }
        let was_in_code = self.in_code;
        if fences % 2 == 1 {
            self.in_code = !self.in_code;
        }
        if was_in_code || self.in_code || divider {
            return false;
        }
        self.append(piece)
    }

    /// Adds a piece of the reasoning and says whether the stream now repeats itself.
    /// Reasoning is compared as it comes, with no structure test.
    pub fn reasoning(&mut self, piece: &str) -> bool {
        self.append(piece)
    }

    /// Forgets the text compared so far.
    /// The fence state stays.
    pub fn reset(&mut self) {
        self.history.clear();
        self.seen.clear();
        self.next = 0;
    }

    fn append(&mut self, piece: &str) -> bool {
        self.history.extend(piece.chars());
        self.truncate();
        while self.next + CONTENT_CHUNK_SIZE <= self.history.len() {
            let chunk: String = self.history[self.next..self.next + CONTENT_CHUNK_SIZE]
                .iter()
                .collect();
            if self.repeats(chunk) {
                return true;
            }
            self.next += 1;
        }
        false
    }

    /// Keeps the last [`MAX_HISTORY_LENGTH`] characters and moves every position with them.
    fn truncate(&mut self) {
        if self.history.len() <= MAX_HISTORY_LENGTH {
            return;
        }
        let cut = self.history.len() - MAX_HISTORY_LENGTH;
        self.history.drain(..cut);
        self.next = self.next.saturating_sub(cut);
        self.seen.retain(|_, at| {
            at.retain_mut(|i| match i.checked_sub(cut) {
                Some(moved) => {
                    *i = moved;
                    true
                }
                None => false,
            });
            !at.is_empty()
        });
    }

    /// Records the chunk starting at `next` and says whether its occurrences make a loop.
    fn repeats(&mut self, chunk: String) -> bool {
        let next = self.next;
        let at = self.seen.entry(chunk).or_default();
        at.push(next);
        if at.len() < 2 {
            return false;
        }
        let at = at.clone();
        clustered(&at) || self.periodic(&at)
    }

    /// Whether the last occurrences form an equally spaced run over a region that is periodic.
    fn periodic(&self, at: &[usize]) -> bool {
        if at.len() < PERIODIC_MIN_TRUNCATED_OCCURRENCES {
            return false;
        }
        let last = at.len() - 1;
        let stride = at[last] - at[last - 1];
        let mut first = last;
        while first > 0 && at[first] - at[first - 1] == stride {
            first -= 1;
        }
        let run = last - first + 1;
        let end = at[last] + CONTENT_CHUNK_SIZE;
        if run >= PERIODIC_OCCURRENCES_REQUIRED {
            return self.periodic_region(at[first], end, stride);
        }
        // A run whose first occurrences fell out of the kept text.
        run >= PERIODIC_MIN_TRUNCATED_OCCURRENCES
            && self.history.len() >= MAX_HISTORY_LENGTH
            && self.periodic_region(0, end, stride)
    }

    /// Whether `history[start..end]` spans [`MIN_PERIODIC_REGION_LENGTH`] characters and repeats
    /// with period `stride`.
    fn periodic_region(&self, start: usize, end: usize, stride: usize) -> bool {
        let length = end - start;
        length >= MIN_PERIODIC_REGION_LENGTH
            && (0..length.saturating_sub(stride))
                .all(|i| self.history[start + i] == self.history[start + i + stride])
    }
}

/// Whether the last [`CONTENT_LOOP_THRESHOLD`] occurrences of a chunk lie within 1.5 chunks of
/// each other on average.
fn clustered(at: &[usize]) -> bool {
    if at.len() < CONTENT_LOOP_THRESHOLD {
        return false;
    }
    let recent = &at[at.len() - CONTENT_LOOP_THRESHOLD..];
    let span = (recent[recent.len() - 1] - recent[0]) as f64;
    span / (CONTENT_LOOP_THRESHOLD - 1) as f64 <= CONTENT_CHUNK_SIZE as f64 * 1.5
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_call_counts_up_and_a_different_one_starts_again() {
        let mut streak = CallStreak::default();
        for n in 1..=4 {
            assert_eq!(streak.record("read a"), n);
        }
        assert_eq!(streak.record("read b"), 1);
        assert_eq!(streak.record("read a"), 1);
    }

    #[test]
    fn a_sentence_streamed_again_and_again_is_a_loop() {
        let mut content = ContentLoop::default();
        let sentence = "I will now read the file again to check it. ";
        let looped = (0..40).any(|_| content.answer(sentence));
        assert!(looped);
    }

    #[test]
    fn a_varied_answer_is_not_a_loop() {
        let mut content = ContentLoop::default();
        let looped = (0..200).any(|i| content.answer(&format!("Step {i} reads file number {i}. ")));
        assert!(!looped);
    }

    /// A unit longer than the clustered rule admits is caught by its period.
    #[test]
    fn a_long_paragraph_streamed_again_and_again_is_a_loop() {
        let mut content = ContentLoop::default();
        let paragraph: String = (0..30).map(|i| format!("word{i} ")).collect();
        assert!(paragraph.chars().count() > 2 * CONTENT_CHUNK_SIZE);
        let looped = (0..20).any(|_| content.answer(&paragraph));
        assert!(looped);
    }

    #[test]
    fn a_repeated_code_block_is_not_compared() {
        let mut content = ContentLoop::default();
        assert!(!content.answer("```rust\n"));
        let looped =
            (0..40).any(|_| content.answer("let x = 1; let y = 2; let z = 3; println!();\n"));
        assert!(!looped);
    }

    #[test]
    fn a_list_starts_the_comparison_again() {
        let mut content = ContentLoop::default();
        let looped =
            (0..40).any(|_| content.answer("- the same item repeated in a long bulleted list\n"));
        assert!(!looped);
    }

    #[test]
    fn repeated_reasoning_is_a_loop() {
        let mut content = ContentLoop::default();
        let looped = (0..40).any(|_| content.reasoning("Wait, let me reconsider the approach. "));
        assert!(looped);
    }
}
