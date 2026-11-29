//! What re-reading the history costs on the server that serves it, and when compacting it pays.
//!
//! Every step sends the whole history again.
//! A server with a prefix cache reads only what was added, but the history still costs it time:
//! each new token attends to every cached one, and a cache the server loses is a read of the whole
//! prompt from the start.
//! That cost grows with the history, so the window alone says nothing about when to compact.
//!
//! Compacting has a price too.
//! It changes the history near its start, so the server reads the compacted prompt anew.
//!
//! Compaction is due when what compacting would have saved since it was last done reaches what
//! one compaction costs.
//! This is the break-even rule of renting against buying.
//! It never spends more than twice what the best choice made in hindsight would have spent, and it
//! needs no constant: both sides are measured on the server in use.

/// What the server reported of one step's request.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reading {
    /// The tokens of the prompt, as the server counted them.
    pub prompt_tokens: u32,
    /// The tokens of the prompt the server already held.
    pub cached_tokens: u32,
    /// Seconds the server spent on the prompt before the first token of the answer.
    pub prompt_secs: f64,
}

/// The measurements the decision rests on, kept across the steps of a session.
#[derive(Debug, Clone, Default)]
pub struct Reread {
    /// Tokens of the prompts the server read mostly anew.
    cold_tokens: f64,
    /// Seconds those prompts took.
    cold_secs: f64,
    /// The prompt of the previous step, `None` after a compaction.
    last_prompt: Option<u32>,
    /// Seconds a compacted history would have saved since the last compaction.
    saved: f64,
}

impl Reread {
    /// Tokens per second the server reads a prompt it does not hold, once one has been measured.
    pub fn rate(&self) -> Option<f64> {
        (self.cold_secs > 0.0 && self.cold_tokens > 0.0).then(|| self.cold_tokens / self.cold_secs)
    }

    /// Take in one step's request.
    ///
    /// `keep` is the share of the history a compaction keeps.
    ///
    /// A prompt the server read more anew than from its cache measures the read rate.
    /// The step's history cost is its prompt time less the time its added tokens take at that rate.
    /// A history cut to `keep` of its size would have cost `keep` of that, so `1 - keep` of it is
    /// what compacting would have saved on this step.
    pub fn observe(&mut self, reading: Reading, keep: f64) {
        if !reading.prompt_secs.is_finite() || reading.prompt_secs <= 0.0 {
            return;
        }
        let prompt = reading.prompt_tokens;
        let new = prompt.saturating_sub(reading.cached_tokens);
        if new > reading.cached_tokens {
            self.cold_tokens += f64::from(new);
            self.cold_secs += reading.prompt_secs;
        }
        // The first step after a compaction pays the compaction's own read.
        // It is the price, not a cost of carrying the history.
        let added = match self.last_prompt.replace(prompt) {
            Some(before) => prompt.saturating_sub(before),
            None => return,
        };
        let Some(rate) = self.rate() else { return };
        let history = (reading.prompt_secs - f64::from(added) / rate).max(0.0);
        self.saved += history * (1.0 - keep);
    }

    /// Seconds one compaction costs: the compacted prompt read anew.
    pub fn price(&self, keep: f64) -> Option<f64> {
        Some(keep * f64::from(self.last_prompt?) / self.rate()?)
    }

    /// Whether compacting now costs no more than it would have saved since the last one.
    pub fn due(&self, keep: f64) -> bool {
        self.price(keep).is_some_and(|price| self.saved >= price)
    }

    /// Seconds a compacted history would have saved since the last compaction.
    pub fn saved(&self) -> f64 {
        self.saved
    }

    /// The history was compacted, or a compaction found nothing to take out.
    ///
    /// The savings start again either way.
    /// Only a history that changed makes the next prompt a read anew.
    pub fn compacted(&mut self, changed: bool) {
        self.saved = 0.0;
        if changed {
            self.last_prompt = None;
        }
    }

    /// Forget what was measured, for a model or a server that reads at another rate.
    pub fn forget(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The share of the history a compaction keeps, as the session module defines it.
    const KEEP: f64 = crate::agent::session::COMPACT_TO;

    fn read(prompt: u32, cached: u32, secs: f64) -> Reading {
        Reading {
            prompt_tokens: prompt,
            cached_tokens: cached,
            prompt_secs: secs,
        }
    }

    /// A cold prompt measures the rate, and a warm one does not move it.
    #[test]
    fn the_rate_is_measured_on_prompts_read_anew() {
        let mut r = Reread::default();
        assert_eq!(r.rate(), None);
        r.observe(read(6000, 0, 3.0), KEEP);
        assert_eq!(r.rate(), Some(2000.0));
        // Mostly from the cache: the time is the history's, not the read rate's.
        r.observe(read(7000, 6000, 1.5), KEEP);
        assert_eq!(r.rate(), Some(2000.0));
    }

    /// A small history read quickly never pays for a compaction.
    #[test]
    fn a_cheap_history_is_never_compacted() {
        let mut r = Reread::default();
        r.observe(read(6000, 0, 3.0), KEEP);
        let mut prompt = 6000;
        for _ in 0..1000 {
            // Each step adds 200 tokens and takes just the time they need.
            prompt += 200;
            r.observe(read(prompt, prompt - 200, 0.1), KEEP);
        }
        assert!(!r.due(KEEP), "saved {} of {:?}", r.saved(), r.price(KEEP));
    }

    /// A long history whose every step costs seconds pays for a compaction after a while, and the
    /// while is the price divided by the saving.
    #[test]
    fn a_costly_history_is_compacted_once_it_has_cost_the_price() {
        let mut r = Reread::default();
        r.observe(read(1000, 0, 1.0), KEEP);
        // A history of 100000 tokens: a compaction costs reading 60000 tokens at 1000 a second.
        r.observe(read(100_000, 1000, 99.0), KEEP);
        assert_eq!(r.price(KEEP), Some(KEEP * 100_000.0 / r.rate().unwrap()));
        let price = r.price(KEEP).unwrap();
        r.compacted(false);
        // Each step adds nothing and costs 5 s of history.
        let per_step = 5.0 * (1.0 - KEEP);
        let mut steps = 0;
        while !r.due(KEEP) {
            r.observe(read(100_000, 100_000, 5.0), KEEP);
            steps += 1;
            assert!(steps < 1000, "never due");
        }
        // Due within one step of the price divided by the saving.
        assert!(
            (steps as f64 - price / per_step).abs() <= 1.0,
            "{steps} steps"
        );
    }

    /// A cache the server lost is a read of the whole history, which counts as its cost.
    #[test]
    fn a_lost_cache_counts_against_the_history() {
        let mut r = Reread::default();
        r.observe(read(1000, 0, 1.0), KEEP);
        r.observe(read(160_000, 1000, 160.0), KEEP);
        r.compacted(false);
        assert!(!r.due(KEEP));
        // The same history, read again from nothing.
        r.observe(read(160_100, 0, 160.0), KEEP);
        r.observe(read(160_200, 0, 160.0), KEEP);
        assert!(r.due(KEEP));
    }

    /// The step after a compaction reads the compacted prompt anew: that is the price, already
    /// paid, and it does not count as a cost of the history.
    #[test]
    fn the_read_after_a_compaction_is_not_held_against_the_history() {
        let mut r = Reread::default();
        r.observe(read(1000, 0, 1.0), KEEP);
        r.observe(read(2000, 1000, 1.0), KEEP);
        r.compacted(true);
        r.observe(read(60_000, 0, 60.0), KEEP);
        assert_eq!(r.saved(), 0.0);
    }

    /// The prompt, cached tokens and prefill seconds of the first 30 steps of a recorded session
    /// with a window of 262144 tokens, whose history was never compacted.
    const RECORDED: [(u32, u32, f64); 30] = [
        (6054, 0, 3.45),
        (12340, 6053, 3.68),
        (13808, 12339, 1.27),
        (16532, 13807, 1.94),
        (22020, 16531, 3.54),
        (35854, 22019, 8.91),
        (51528, 35853, 11.78),
        (70067, 51527, 15.01),
        (93711, 70066, 20.93),
        (113120, 93710, 31.07),
        (113225, 113119, 4.36),
        (113440, 113224, 4.39),
        (114908, 113439, 6.20),
        (118666, 114907, 9.42),
        (120099, 118665, 6.38),
        (137139, 120098, 28.45),
        (138031, 137138, 6.01),
        (139217, 138030, 7.17),
        (139505, 139216, 5.62),
        (140211, 139504, 6.38),
        (141622, 140210, 7.41),
        (142936, 141621, 7.41),
        (143592, 142935, 6.31),
        (144201, 143591, 6.29),
        (146242, 144200, 8.50),
        (146401, 146241, 5.50),
        (147277, 146400, 6.64),
        (148922, 147276, 8.04),
        (150327, 148921, 7.77),
        (151559, 150326, 7.36),
    ];

    /// The recorded session is compacted once its steps cost seconds each, long before the
    /// window would have asked for it.
    #[test]
    fn a_recorded_session_is_compacted_once_its_steps_cost_seconds() {
        let mut r = Reread::default();
        let due_at = RECORDED.iter().position(|&(prompt, cached, secs)| {
            r.observe(read(prompt, cached, secs), KEEP);
            r.due(KEEP)
        });
        let due_at = due_at.expect("never due") + 1;
        // Steps 11 to 24 each spent 4 to 9 s re-reading over 113K to 144K tokens.
        assert!((20..=26).contains(&due_at), "due at step {due_at}");
        // Smaller even than what a compaction for the window would have kept.
        assert!(f64::from(RECORDED[due_at - 1].0) < 262_144.0 * KEEP);
    }

    /// A server that reports no time teaches nothing.
    #[test]
    fn a_request_without_a_time_is_ignored() {
        let mut r = Reread::default();
        r.observe(read(6000, 0, 0.0), KEEP);
        r.observe(read(6000, 0, f64::NAN), KEEP);
        assert_eq!(r.rate(), None);
        assert!(!r.due(KEEP));
    }
}
