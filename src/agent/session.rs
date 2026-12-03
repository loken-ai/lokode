use std::collections::HashMap;

use uuid::Uuid;

use crate::agent::transcript::{Record, Transcript};
use crate::backend::wire::Message;

/// Roughly how many characters one token covers on English prose and code.
/// The agent has no tokenizer, and does not depend on a backend that would supply one.
/// The figure only decides when to compact.
/// Being off moves the trigger point and never corrupts the conversation.
pub(crate) const CHARS_PER_TOKEN: usize = 4;

/// Fraction of the estimated capacity actually used.
/// The estimate is corrected against the server's own count.
/// A correction arrives only after a request has been sent.
/// The figure that decides whether to send is therefore pessimistic.
/// Compacting early costs a few dropped steps.
/// Compacting late costs the system message, which this module exists to keep.
const SAFETY: f64 = 0.9;

/// Bounds on the corrected ratio.
/// A ratio outside these bounds means the arithmetic went wrong, not that the tokenizer is
/// unusual.
/// One malformed usage report cannot collapse the budget to nothing or inflate it past the
/// window.
///
/// A character takes at most 4 bytes of UTF-8, and a token holds at least 1 byte.
/// Hex digits, numbers and symbols come close to 1 character a token.
const MIN_RATIO: f64 = 0.25;
const MAX_RATIO: f64 = 8.0;

/// How far below the budget a compaction trims.
/// Compacting invalidates the server's prefix cache, so the whole prompt is processed again.
/// Trimming to just under the line makes the next step cross it and pay that cost again.
/// Trimming well under it lets several steps fit before the next compaction.
pub(crate) const COMPACT_TO: f64 = 0.6;

/// How much of a new observation to believe.
/// Each request's ratio varies with what is in the history, so corrections are smoothed.
const SMOOTHING: f64 = 0.3;

/// Messages at the end of the history that are never dropped.
///
/// A turn that cannot see the step it just took cannot carry on from it.
/// It re-reads what it read, or answers about something it can no longer see.
/// The kept messages are the last call, its result, and the exchange before them.
const KEEP_RECENT: usize = 4;

/// Note left in place of what was dropped.
/// It tells the model that the conversation it can see is not the whole of it.
const ELISION: &str = "[earlier steps of this session were elided to fit the context window]";

/// Note left in place of an old tool result, to fit the context window.
const ELIDED_RESULT: &str =
    "[result elided to fit the context window; call the tool again if you need it]";

/// The tools whose call names a file that a later read supersedes.
const NAMES_A_FILE: [&str; 4] = ["read_file", "write_file", "edit_file", "edit_lines"];

/// The note for the tool result at `at` when a later call made it stale.
///
/// A read is stale once the same file is read or changed again.
/// A command's output is stale once the same command runs again.
fn superseded(calls: &HashMap<usize, (String, serde_json::Value)>, at: usize) -> Option<String> {
    let (name, args) = calls.get(&at)?;
    let mut later = calls.iter().filter(|(&i, _)| i > at).map(|(_, call)| call);
    match name.as_str() {
        "read_file" => {
            let path = args.get("path")?;
            later
                .any(|(n, a)| NAMES_A_FILE.contains(&n.as_str()) && a.get("path") == Some(path))
                .then(|| {
                    format!(
                        "[superseded: {} was read or changed again later]",
                        path.as_str().unwrap_or_default()
                    )
                })
        }
        "bash" | "run_tests" => later
            .any(|(n, a)| n == name && a == args)
            .then(|| "[superseded: the same command ran again later]".to_string()),
        _ => None,
    }
}

/// What the history holds against its budget, in characters, and who wrote it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Occupancy {
    /// The share of the budget in use, as [`Session::fullness_percent`] says it.
    pub percent: u8,
    pub used: usize,
    pub budget: usize,
    /// The standing instructions, what the person said, what the model said and what the
    /// tools returned, in that order.
    pub parts: Vec<(&'static str, usize)>,
}

/// The tokens a server counted for a prompt, and the tokens its window holds, read from a
/// refusal that says the prompt is longer than the window.
///
/// Each number is the first run of digits after the word that names what it counts.
/// A refusal that names no numbers gives `None`.
pub fn refused_for_length(text: &str) -> Option<(usize, usize)> {
    /// The first run of digits after `words`, or 0 when the sentence never got one.
    fn number_after(text: &str, words: &str) -> usize {
        text.find(words)
            .map(|at| &text[at + words.len()..])
            .and_then(|rest| {
                rest.find(|c: char| c.is_ascii_digit())
                    .map(|start| &rest[start..])
            })
            .map(|digits| {
                let end = digits
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(digits.len());
                digits[..end].parse().unwrap_or(0)
            })
            .unwrap_or(0)
    }
    // The sentence names the prompt first and the window after it, so the window is searched
    // for only in what follows the count of the prompt.
    let counted = number_after(text, "prompt");
    let window = match text.find("prompt") {
        Some(at) => number_after(&text[at..], "window"),
        None => 0,
    };
    // A refusal only means something when the prompt is the longer of the two.
    if counted > window && window > 0 {
        Some((counted, window))
    } else {
        None
    }
}

/// Conversation state for a single TUI session.
pub struct Session {
    pub id: String,
    pub history: Vec<Message>,
    /// Characters the history may occupy before older steps are dropped.
    budget_chars: usize,
    /// Tokens the history may occupy, which is the figure the budget is derived from.
    usable_tokens: usize,
    /// Characters one token is currently believed to cover.
    ///
    /// Starts at the constant and is corrected from what the server reports.
    /// The guess under-counts on dense code.
    /// Under-counting hurts: the client believes the history fits and sends it.
    /// The server then truncates from the front, which takes the preamble.
    chars_per_token: f64,
    /// Durable record of everything said, if one is being kept.
    ///
    /// Attached here because `push` is the single place a message enters the conversation.
    /// Nothing can join the history without also being written down.
    transcript: Option<Transcript>,
    /// What the elision note carries besides saying so.
    carry: Option<String>,
    /// Characters the history is held under for one compaction, below the window's budget.
    ///
    /// Set when re-reading the history costs more than compacting it.
    /// The budget is the lower of the 2 while it is set.
    held: Option<usize>,
}

/// The most of the window the answer may be promised, as a fraction of it.
///
/// The reserve is subtracted from the window before anything else is budgeted.
/// A reserve equal to the window leaves no history, and every tool result is clamped to its
/// own truncation notice.
/// The client then cannot read, and the model answers from what it invents.
/// Asking for a shorter answer than configured is the recoverable half of that trade.
const RESERVE_OF_WINDOW: usize = 2;

/// What the answer may be promised, given the window it has to be promised out of.
///
/// The configured figure, unless the window cannot afford it.
pub fn answer_reserve(context_tokens: usize, asked: usize) -> usize {
    asked.min(context_tokens / RESERVE_OF_WINDOW)
}

/// What a single tool result may contribute to the conversation.
///
/// A fixed share of the history's budget, so the several results of one step coexist with the
/// exchange that asked for them.
/// One result never displaces all of it.
/// The share is derived here beside the history budget, not chosen inside each tool.
pub fn tool_output_chars(context_tokens: usize, reserve_tokens: usize) -> usize {
    context_tokens.saturating_sub(reserve_tokens) * CHARS_PER_TOKEN / 4
}

/// The share of [`tool_output_chars`], at a measured ratio of characters to tokens.
fn tool_output_chars_at(usable_tokens: usize, chars_per_token: f64) -> usize {
    (usable_tokens as f64 * chars_per_token) as usize / 4
}

/// What a whole file or a command's output may give one step: the history's budget shared
/// among the steps a turn is expected to take.
///
/// The budget is in characters at the measured ratio, so it follows the window and the
/// tokenizer.
/// The expected steps are the stated step limit, or its default when the turn ends by its
/// progress.
/// A turn that reads one whole file a step takes that many steps before it fills the window.
pub fn step_share_chars(budget_chars: usize, expected_steps: usize) -> usize {
    budget_chars / expected_steps.max(1)
}

/// What a reply's token count said about the request that produced it.
///
/// The count is the only thing a backend says about how it read the prompt.
/// It carries 2 facts: the tokenizer's ratio, which sizes the history, and whether the prompt
/// arrived whole.
pub enum Observed {
    /// Nothing that changes what the caller does.
    Quiet,
    /// The history budget moved enough to be worth saying.
    Budget(String),
    /// The backend read only this many tokens of what was sent, so it cut the prompt.
    /// What it read is the window it serves.
    Cut(usize),
}

/// What the standing instructions may hold of the window.
///
/// A fixed share of the budget, and half of what one tool result may take.
/// This text is in the system message, which compaction never drops.
/// It is paid on every request of the session.
pub fn instruction_chars(context_tokens: usize, reserve_tokens: usize) -> usize {
    context_tokens.saturating_sub(reserve_tokens) * CHARS_PER_TOKEN / 8
}

impl Session {
    /// `context_tokens` is the window the backend is expected to offer, and
    /// `reserve_tokens` what to leave free for the answer.
    pub fn new(system_prompt: String, context_tokens: usize, reserve_tokens: usize) -> Self {
        let usable_tokens = context_tokens.saturating_sub(reserve_tokens);
        Self {
            id: Uuid::new_v4().to_string(),
            history: vec![Message::system(system_prompt)],
            budget_chars: (usable_tokens as f64 * CHARS_PER_TOKEN as f64 * SAFETY) as usize,
            usable_tokens,
            chars_per_token: CHARS_PER_TOKEN as f64,
            transcript: None,
            carry: None,
            held: None,
        }
    }

    /// Keep a durable record of this session, and adopt the identity it was written under.
    ///
    /// The id comes from the transcript.
    /// A resumed session therefore keeps appending to the file it came from.
    pub fn with_transcript(mut self, transcript: Transcript, id: String) -> Self {
        self.id = id;
        self.transcript = Some(transcript);
        self
    }

    /// Take over an earlier session: its record, its identity and what was said in it.
    ///
    /// The conversation is replaced, not added to: coming back to a session means being in
    /// that one.
    pub fn adopt(&mut self, transcript: Transcript, id: String, messages: Vec<Message>) {
        self.clear();
        self.id = id;
        self.transcript = Some(transcript);
        self.history.extend(messages);
    }

    /// Put back the messages of an earlier session, after the system message.
    pub fn restore(&mut self, messages: Vec<Message>) {
        // Straight onto the history: these are already in the transcript.
        // Writing them again would double the file on every resume.
        self.history.extend(messages);
    }

    /// Start the conversation again, keeping the contract and what was measured.
    ///
    /// The record keeps what was said, and choosing to start again does not unsay anything.
    /// The record carries a mark so that resuming it later does not bring back what was
    /// dropped.
    ///
    /// The note left where steps were elided carries the given text besides saying so, as of
    /// the next elision.
    pub fn set_carry(&mut self, carry: Option<String>) {
        self.carry = carry;
    }

    /// The note left where steps were elided.
    fn elision(&self) -> String {
        match &self.carry {
            Some(carry) => format!("{ELISION}\n\n{carry}"),
            None => ELISION.to_string(),
        }
    }

    pub fn clear(&mut self) -> usize {
        let dropped = self.history.len().saturating_sub(1);
        self.history.truncate(1);
        if let Some(t) = &self.transcript {
            t.append(Record::Cleared);
        }
        dropped
    }

    pub fn transcript(&self) -> Option<&Transcript> {
        self.transcript.as_ref()
    }

    /// Take the window of another model, and forget what the last one taught.
    ///
    /// The chars-per-token ratio was measured against one tokenizer.
    /// It goes back to the constant and is corrected again from the first reply the new model
    /// sends.
    pub fn set_window(&mut self, context_tokens: usize, reserve_tokens: usize) {
        self.usable_tokens = context_tokens.saturating_sub(reserve_tokens);
        self.chars_per_token = CHARS_PER_TOKEN as f64;
        self.budget_chars = (self.usable_tokens as f64 * self.chars_per_token * SAFETY) as usize;
    }

    /// Replace the preamble in place.
    ///
    /// Used when the protocol changes mid-session.
    /// The system message states the contract the model is held to, so it changes with it.
    /// It is rewritten, not appended, because 2 contradictory contracts are worse than either.
    pub fn set_system_prompt(&mut self, prompt: String) {
        if let Some(first) = self.history.first_mut() {
            if first.role == "system" {
                first.content = prompt;
                return;
            }
        }
        self.history.insert(0, Message::system(prompt));
    }

    /// Add `note` to the newest message when it is a tool result, and say whether it was.
    ///
    /// A note on a result the server has not read yet leaves the prefix it holds unchanged.
    /// The transcript keeps the result as the tool returned it.
    pub fn note_on_last_result(&mut self, note: &str) -> bool {
        match self.history.last_mut() {
            Some(m) if m.role == "tool" => {
                m.content = format!("{}\n\n{note}", m.content);
                true
            }
            _ => false,
        }
    }

    pub fn push(&mut self, m: Message) {
        if let Some(t) = &self.transcript {
            t.append(Record::Message(m.clone()));
        }
        self.history.push(m);
    }

    pub fn size_chars(&self) -> usize {
        self.history
            .iter()
            .map(|m| {
                let mut total = m.content.len() + m.role.len();
                total += m.reasoning_content.as_ref().map_or(0, String::len);
                if let Some(calls) = &m.tool_calls {
                    for call in calls {
                        total += call.function.arguments.len();
                    }
                }
                total
            })
            .sum()
    }

    /// The tokens `window` leaves for the answer after the prompt.
    ///
    /// The prompt is the history and `extra_chars` sent beside it, at the measured ratio.
    /// The estimate is raised by the safety margin the history budget keeps.
    ///
    /// The room is at least `reserve`, within what the unraised estimate leaves.
    /// It is at least one token.
    pub fn answer_room(&self, window: usize, extra_chars: usize, reserve: usize) -> usize {
        let tokens = (self.size_chars() + extra_chars) as f64 / self.chars_per_token;
        let room = window.saturating_sub((tokens / SAFETY).ceil() as usize);
        let floor = reserve.min(window.saturating_sub(tokens.ceil() as usize));
        room.max(floor).max(1)
    }

    /// Characters the history may currently occupy.
    pub fn budget_chars(&self) -> usize {
        self.budget()
    }

    /// What a single tool result may contribute, at the ratio measured so far.
    pub fn tool_output_chars(&self) -> usize {
        tool_output_chars_at(self.usable_tokens, self.chars_per_token)
    }

    /// The window's budget, or the hold under it while one is set.
    fn budget(&self) -> usize {
        self.held
            .map_or(self.budget_chars, |held| held.min(self.budget_chars))
    }

    /// Hold the history under its present size until [`Session::release`].
    ///
    /// The next compaction then takes it down to `COMPACT_TO` of that size, whatever the window.
    pub fn hold_under_current_size(&mut self) {
        self.held = Some(self.size_chars().saturating_sub(1));
    }

    /// Give the window's budget back.
    pub fn release(&mut self) {
        self.held = None;
    }

    /// How full the window is, as a percentage of the budget.
    ///
    /// It is measured against the budget, not the raw window, because compaction defends the
    /// budget.
    /// At 100% the next step starts dropping messages.
    pub fn fullness_percent(&self) -> u8 {
        if self.budget_chars == 0 {
            return 0;
        }
        ((self.size_chars() * 100 / self.budget_chars) as u64).min(255) as u8
    }

    /// What the history holds against its budget, and who wrote it.
    pub fn measure(&self) -> Occupancy {
        let mut parts = [
            ("instructions", 0usize),
            ("you", 0),
            ("model", 0),
            ("tools", 0),
        ];
        for m in &self.history {
            let at = match m.role.as_str() {
                "system" => 0,
                "user" => 1,
                "assistant" => 2,
                _ => 3,
            };
            parts[at].1 += m.content.len() + m.role.len();
            parts[at].1 += m.reasoning_content.as_ref().map_or(0, String::len);
        }
        Occupancy {
            percent: self.fullness_percent(),
            used: self.size_chars(),
            budget: self.budget_chars,
            parts: parts.to_vec(),
        }
    }

    /// What is holding the window, by kind, largest first.
    pub fn occupancy(&self) -> Vec<(String, usize)> {
        let mut by_kind: std::collections::BTreeMap<&str, usize> = Default::default();
        for m in &self.history {
            let kind = match m.role.as_str() {
                "system" => "standing instructions and the tool manifest",
                "user" => "what you said",
                "assistant" => "what the model said",
                "tool" => "tool results",
                other => other,
            };
            *by_kind.entry(kind).or_default() += m.content.len();
        }
        let mut rows: Vec<(String, usize)> = by_kind
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        rows.sort_by_key(|(_, chars)| std::cmp::Reverse(*chars));
        rows
    }

    /// Take the conversation back to just before the last thing the user asked, and hand
    /// that back.
    ///
    /// What the agent did after it goes, so the question is asked again from where it was
    /// asked the first time.
    /// The transcript keeps both, because what was tried is part of what happened.
    pub fn rewind_to_last_ask(&mut self) -> Option<String> {
        let at = self
            .history
            .iter()
            .rposition(|m| m.role == "user" && !m.content.is_empty())?;
        let asked = self.history[at].content.clone();
        self.history.truncate(at);
        Some(asked)
    }

    /// Compact now, whatever the budget says, down to the same target a full window would be
    /// taken to.
    ///
    /// Returns how many messages went.
    pub fn compact_now(&mut self) -> usize {
        let budget = self.budget_chars;
        // Compaction is a comparison against the budget.
        // Asking for it early lowers the budget for one pass.
        self.budget_chars = (self.size_chars() as f64 * COMPACT_TO) as usize;
        let dropped = self.compact();
        self.budget_chars = budget;
        dropped
    }

    /// Correct the estimate from what the server actually counted.
    ///
    /// `sent_chars` is what this client measured before the request.
    /// `prompt_tokens` is what the server made of it.
    /// Their ratio is the one measurement of the model's tokenizer available without shipping
    /// one.
    ///
    /// Returns a note for the user when the correction moves the budget enough to matter.
    pub fn observe(&mut self, sent_chars: usize, prompt_tokens: u32) -> Observed {
        if sent_chars == 0 || prompt_tokens == 0 {
            return Observed::Quiet;
        }
        let measured = sent_chars as f64 / prompt_tokens as f64;
        if !measured.is_finite() {
            return Observed::Quiet;
        }
        // Far more characters than the tokens the server counted: no text tokenises that
        // compactly, so the server did not read all of what was sent.
        // It cuts from the front, which is where the standing instructions are.
        // What it did read is the window it serves.
        if measured > MAX_RATIO {
            return Observed::Cut(prompt_tokens as usize);
        }
        if measured < MIN_RATIO {
            return Observed::Quiet;
        }

        let before = self.budget_chars;
        self.chars_per_token = self.chars_per_token * (1.0 - SMOOTHING) + measured * SMOOTHING;
        self.budget_chars = (self.usable_tokens as f64 * self.chars_per_token * SAFETY) as usize;

        // Only worth saying when the change is large enough to alter behaviour.
        // The ratio drifts a little on every request.
        let moved = before.abs_diff(self.budget_chars);
        match moved * 10 > before.max(1) {
            true => Observed::Budget(format!(
                "context budget now {} chars ({:.1} chars/token, measured against the server)",
                self.budget_chars, self.chars_per_token
            )),
            false => Observed::Quiet,
        }
    }

    /// Whether compacting now would cut into the messages from `from` on.
    ///
    /// Compaction drops whole earlier turns first, down to a share of the budget.
    /// Only what is still over that share costs the messages from `from` on.
    pub fn would_cut_from(&self, from: usize) -> bool {
        if self.budget() == 0 || self.size_chars() <= self.budget() {
            return false;
        }
        let target = (self.budget() as f64 * COMPACT_TO) as usize;
        let kept: usize = self
            .history
            .iter()
            .take(1)
            .chain(self.history.iter().skip(from.max(1)))
            .map(|m| m.content.len() + m.role.len())
            .sum();
        kept > target
    }

    /// The call each tool result answers, by the index of the result: its name and arguments.
    ///
    /// A call whose arguments do not parse is left out.
    fn calls_answered(&self) -> HashMap<usize, (String, serde_json::Value)> {
        let mut by_id = HashMap::new();
        for call in self
            .history
            .iter()
            .flat_map(|m| m.tool_calls.iter().flatten())
        {
            if let Ok(args) = serde_json::from_str(&call.function.arguments) {
                by_id.insert(call.id.as_str(), (call.function.name.clone(), args));
            }
        }
        self.history
            .iter()
            .enumerate()
            .filter(|(_, m)| m.role == "tool")
            .filter_map(|(at, m)| Some((at, by_id.get(m.tool_call_id.as_deref()?)?.clone())))
            .collect()
    }

    /// Replace old tool results of the turn that starts at `from` by a short note, until the
    /// history fits under the compaction target.
    ///
    /// Returns how many characters went.
    ///
    /// Superseded results go first, oldest first: a read of a file read or changed again since,
    /// the output of a command run again since.
    /// Then any old result longer than its note.
    /// Then the reasoning of old steps, oldest first.
    /// The calls stay, so the model still sees what it did.
    /// The last `KEEP_RECENT` messages are never touched.
    pub fn lighten(&mut self, from: usize) -> usize {
        let start = self.size_chars();
        if self.budget() == 0 || start <= self.budget() {
            return 0;
        }
        let target = (self.budget() as f64 * COMPACT_TO) as usize;
        let calls = self.calls_answered();
        let end = self.history.len().saturating_sub(KEEP_RECENT);
        let old: Vec<usize> = (from.max(1)..end)
            .filter(|&at| self.history[at].role == "tool")
            .collect();
        let mut size = start;
        for superseded_pass in [true, false] {
            for &at in &old {
                if size <= target {
                    return start - size;
                }
                let content = &self.history[at].content;
                if content.starts_with('[') {
                    continue;
                }
                let note = match superseded_pass {
                    true => match superseded(&calls, at) {
                        Some(note) => note,
                        None => continue,
                    },
                    false => ELIDED_RESULT.to_string(),
                };
                if note.len() < content.len() {
                    size -= content.len() - note.len();
                    self.history[at].content = note;
                }
            }
        }
        // The reasoning a later step wrote supersedes the reasoning of an earlier one.
        for m in self.history.iter_mut().take(end).skip(from.max(1)) {
            if size <= target {
                break;
            }
            if let Some(reasoning) = m.reasoning_content.take() {
                size -= reasoning.len();
            }
        }
        start - size
    }

    /// Drop the oldest steps until the history is comfortably inside the budget, and
    /// report how many messages went.
    ///
    /// 2 invariants make this safe to do behind the model's back.
    ///
    /// The system message stays.
    /// It carries the tool manifest and the response contract.
    /// A server that has to truncate keeps the tail, which removes the preamble.
    ///
    /// A step is dropped whole: an assistant turn together with the tool results it produced.
    /// A tool result whose call is gone describes an action the model cannot see itself
    /// having taken.
    ///
    /// It trims well past the line, not to it.
    /// The server keeps a prefix cache keyed on the conversation.
    /// Dropping anything from the front changes the prefix at the second message.
    /// Every compaction therefore throws that cache away, and the whole prompt is processed
    /// again.
    /// Trimming well past the line makes compaction rare.
    pub fn compact(&mut self) -> usize {
        if self.budget() == 0 || self.size_chars() <= self.budget() {
            return 0;
        }
        let target = (self.budget() as f64 * COMPACT_TO) as usize;
        let mut dropped = 0;
        // Whole turns first.
        // The conversation the model reads still opens on somebody asking for something.
        while self.size_chars() > target {
            let Some(next) = self.next_user_boundary() else {
                break;
            };
            if next >= self.history.len() {
                break;
            }
            self.history.drain(1..next);
            dropped += next - 1;
            self.mark_elision();
        }
        // Then the steps of the turn still running.
        // One long turn has no second user message to cut at.
        if self.size_chars() > target {
            // Try to lighten tool results before dropping steps
            let from = self
                .history
                .iter()
                .rposition(|m| m.role == "user" && !m.content.starts_with(ELISION))
                .unwrap_or(1);
            self.lighten(from);
            if self.size_chars() <= target {
                return dropped;
            }
            dropped += self.drop_oldest_steps();
        }
        dropped
    }

    /// Drop the oldest steps of the turn in one cut, keeping the ask and the last few.
    ///
    /// One cut rather than a loop.
    /// A loop has to leave the history well formed after every pass, and can fail to make
    /// progress.
    ///
    /// A tool result whose call has gone is a reply to nothing, which some backends refuse.
    /// The cut lands where the next message is not one.
    fn drop_oldest_steps(&mut self) -> usize {
        // Index 0 is the contract and index 1 is what was asked, and neither can go.
        // The last few steps are what the turn is carrying on from.
        const KEEP_FIRST: usize = 2;
        let keep_from = self.history.len().saturating_sub(KEEP_RECENT);
        if keep_from <= KEEP_FIRST {
            return 0;
        }
        let mut cut = keep_from;
        while cut < self.history.len() && self.history[cut].role == "tool" {
            cut += 1;
        }
        if cut <= KEEP_FIRST {
            return 0;
        }
        let dropped = cut - KEEP_FIRST;
        self.history.drain(KEEP_FIRST..cut);
        let note = self.elision();
        match self.history.get_mut(KEEP_FIRST) {
            Some(m) if m.content.starts_with(ELISION) => m.content = note,
            _ => self.history.insert(KEEP_FIRST, Message::user(note)),
        }
        dropped
    }

    /// Say once, where the cut was made, that something was cut.
    fn mark_elision(&mut self) {
        let note = self.elision();
        match self.history.get_mut(1) {
            Some(m) if m.content.starts_with(ELISION) => m.content = note,
            _ => self.history.insert(1, Message::user(note)),
        }
    }

    /// Index of the second retained user message, where the history would resume after
    /// dropping the oldest step.
    /// `None` when there is nothing left to drop.
    fn next_user_boundary(&self) -> Option<usize> {
        let first = (1..self.history.len()).find(|&i| {
            self.history[i].role == "user" && !self.history[i].content.starts_with(ELISION)
        })?;
        (first + 1..self.history.len()).find(|&i| self.history[i].role == "user")
    }

    /// Correct the ratio from what the server counted, with no smoothing.
    ///
    /// `sent_chars` is what this client sent and `counted_tokens` what the server counted.
    /// The measured ratio replaces the estimate, inside the bounds `observe` keeps.
    pub fn measure_ratio(&mut self, sent_chars: usize, counted_tokens: usize) {
        if sent_chars == 0 || counted_tokens == 0 {
            return;
        }
        let measured = (sent_chars as f64 / counted_tokens as f64).clamp(MIN_RATIO, MAX_RATIO);
        self.chars_per_token = measured;
        self.budget_chars = (self.usable_tokens as f64 * measured * SAFETY) as usize;
    }
}

#[cfg(test)]
mod tests {
    /// Starting again keeps the contract and drops everything said under it.
    /// A cleared session still carrying the conversation is not cleared.
    #[test]
    fn starting_again_keeps_the_contract_and_nothing_else() {
        let mut s = Session::new("the contract".into(), 8192, 1024);
        s.push(Message::user("first"));
        s.push(Message::assistant("second"));
        assert_eq!(s.clear(), 2);
        assert_eq!(s.size_chars(), "the contract".len() + "system".len());
        // And again, with nothing said, is not an error.
        assert_eq!(s.clear(), 0);
    }

    /// A prompt the server only partly read is said, not swallowed.
    ///
    /// The client cannot always learn the window a backend serves.
    /// The remaining sign is the token count coming back for a prompt that should have
    /// produced far more.
    /// The server cuts from the front, which is where the standing instructions are.
    /// An answer to a truncated prompt is fluent and about the wrong thing.
    #[test]
    fn a_prompt_the_backend_only_partly_read_is_reported() {
        let mut s = Session::new("sys".into(), 32_768, 4096);
        // 10 characters a token: no text does that, so the prompt was cut.
        // What was read is the window the backend serves.
        assert!(matches!(s.observe(100_000, 10_000), Observed::Cut(10_000)));
        // An ordinary ratio is measured, not read as damage.
        let ordinary = Session::new("sys".into(), 32_768, 4096).observe(40_000, 10_000);
        assert!(!matches!(ordinary, Observed::Cut(_)));
    }

    /// A reserve equal to the window leaves nothing to read with.
    /// The window is subtracted to zero, every tool result clamps to its own truncation
    /// notice, and nothing says so.
    #[test]
    fn the_answer_never_takes_the_whole_window() {
        // What a backend offering 4096 tokens did with the default reserve.
        assert_eq!(answer_reserve(4096, 4096), 2048);
        assert!(tool_output_chars(4096, answer_reserve(4096, 4096)) > 0);
        // A window that can afford what was asked keeps it.
        assert_eq!(answer_reserve(32_768, 4096), 4096);
    }

    /// The answer has the room the prompt leaves in the window, never less than the reserve
    /// the history budget keeps free.
    #[test]
    fn the_answer_has_the_room_the_prompt_leaves() {
        let mut s = Session::new("x".repeat(4000), 32_768, 4096);
        // 4006 characters at 4 a token, raised by the safety margin.
        let room = s.answer_room(32_768, 0, 4096);
        assert_eq!(room, 32_768 - (1001.5_f64 / SAFETY).ceil() as usize);
        // What is sent beside the history counts as prompt.
        assert_eq!(
            s.answer_room(32_768, 4000, 4096),
            32_768 - (2001.5_f64 / SAFETY).ceil() as usize
        );
        // The reasoning sent back with an answer is part of the prompt.
        s.push(Message::assistant("").with_reasoning(&"y".repeat(4000)));
        assert!(s.answer_room(32_768, 0, 4096) < room - 1000);
        // A prompt near the window still leaves the reserve, within the window.
        let full = Session::new("x".repeat(120_000), 32_768, 4096);
        assert_eq!(full.answer_room(32_768, 0, 4096), 2766);
        assert_eq!(full.answer_room(29_000, 0, 4096), 1);
    }

    use super::*;

    /// One long turn has no second user message to cut at.
    /// The history must not grow past the budget and stay there.
    #[test]
    fn a_single_long_turn_can_still_be_cut_back() {
        let mut s = Session::new("system".into(), 2048, 1024);
        s.push(Message::user("do the thing"));
        for i in 0..40 {
            s.push(Message::assistant(format!("step {i}")));
            s.push(Message::tool("x".repeat(400), format!("c{i}")));
        }
        let before = s.size_chars();
        assert!(
            before > s.budget_chars(),
            "the test has to start over budget"
        );

        let dropped = s.compact();
        assert!(dropped > 0, "nothing was dropped");
        assert!(
            s.size_chars() <= s.budget_chars(),
            "still over: {} > {}",
            s.size_chars(),
            s.budget_chars()
        );
        // The system message and the last steps survive, and the cut is said once.
        assert_eq!(s.history.first().map(|m| m.role.as_str()), Some("system"));
        assert_eq!(s.history.get(2).map(|m| m.content.as_str()), Some(ELISION));
        assert!(s.history.len() >= KEEP_RECENT);
    }

    /// A tool result whose call has been dropped is a reply to nothing.
    /// Some backends refuse it outright.
    #[test]
    fn a_cut_never_leaves_a_reply_to_nothing() {
        let mut s = Session::new("system".into(), 2048, 1024);
        s.push(Message::user("do the thing"));
        for i in 0..40 {
            s.push(Message::assistant(format!("step {i}")));
            s.push(Message::tool("x".repeat(400), format!("c{i}")));
        }
        s.compact();
        // What follows the marker must not be a reply to a call that has gone.
        assert_ne!(s.history.get(3).map(|m| m.role.as_str()), Some("tool"));
    }

    /// Asking again means asking from where it was asked.
    /// It does not ask a model that has already read its own failed attempt.
    #[test]
    fn rewinding_gives_back_the_question_and_drops_what_followed() {
        let mut s = Session::new("system".into(), 8192, 1024);
        s.push(Message::user("do the thing"));
        s.push(Message::assistant("I will"));
        s.push(Message::user("actually do this instead"));
        s.push(Message::assistant("trying"));
        s.push(Message::tool("it failed", "c1".to_string()));

        assert_eq!(
            s.rewind_to_last_ask().as_deref(),
            Some("actually do this instead")
        );
        assert_eq!(s.history.last().map(|m| m.content.as_str()), Some("I will"));
        // The one before it is still there to ask again after that.
        assert_eq!(s.rewind_to_last_ask().as_deref(), Some("do the thing"));
        assert!(s.rewind_to_last_ask().is_none());
    }

    fn msg(role: &str, n: usize) -> Message {
        let body = "x".repeat(n);
        match role {
            "user" => Message::user(body),
            "assistant" => Message::assistant(body),
            _ => Message::tool(body, "id"),
        }
    }

    /// One result must never fill the window on its own.
    /// Otherwise compaction has nothing left to drop and the server truncates the preamble.
    #[test]
    fn a_single_tool_result_cannot_fill_the_budget() {
        let (ctx_tok, reserve) = (8192, 4096);
        let s = Session::new("sys".into(), ctx_tok, reserve);
        assert!(tool_output_chars(ctx_tok, reserve) * 2 < s.budget_chars());
    }

    /// The ratio is corrected towards what the server counted, not replaced by it.
    /// One request's ratio depends on what is in the history.
    #[test]
    fn the_budget_follows_the_server_count() {
        let mut s = Session::new("sys".into(), 8192, 4096);
        let started_at = s.budget_chars();

        // A tokenizer that gets ~2 chars to the token: dense code.
        // The constant is wrong there, in the direction that loses the preamble.
        for _ in 0..20 {
            s.observe(20_000, 10_000);
        }
        assert!(
            s.budget_chars() < started_at,
            "a denser tokenizer must shrink the budget: {} vs {started_at}",
            s.budget_chars()
        );
        assert!(
            (s.chars_per_token - 2.0).abs() < 0.1,
            "ratio: {}",
            s.chars_per_token
        );
    }

    /// A nonsense report must not be able to collapse the budget or inflate it.
    #[test]
    fn an_impossible_measurement_is_ignored() {
        let mut s = Session::new("sys".into(), 8192, 4096);
        let before = s.budget_chars();
        for (chars, tokens) in [(0, 100), (100, 0), (1, 1_000_000), (1_000_000, 1)] {
            s.observe(chars, tokens);
            assert_eq!(
                s.budget_chars(),
                before,
                "{chars} chars / {tokens} tokens moved the budget"
            );
        }
    }

    /// The estimate decides whether to send, and the correction arrives after sending.
    /// It has to sit under the window, not on it.
    #[test]
    fn the_budget_leaves_room_for_being_wrong() {
        let s = Session::new("sys".into(), 8192, 4096);
        assert!(s.budget_chars() < (8192 - 4096) * CHARS_PER_TOKEN);
    }

    /// A drift too small to change behaviour is not worth interrupting the user over.
    #[test]
    fn only_a_meaningful_correction_is_reported() {
        let mut s = Session::new("sys".into(), 8192, 4096);
        // Exactly the ratio already believed: nothing moves, nothing is said.
        assert!(matches!(s.observe(40_000, 10_000), Observed::Quiet));
        // A tokenizer half as generous moves the budget a long way.
        assert!(matches!(s.observe(20_000, 10_000), Observed::Budget(_)));
    }

    /// A generous budget must leave the conversation exactly as it was.
    #[test]
    fn under_budget_nothing_moves() {
        let mut s = Session::new("sys".into(), 10_000, 0);
        for _ in 0..3 {
            s.push(msg("user", 10));
            s.push(msg("assistant", 10));
        }
        let before = s.history.len();
        assert_eq!(s.compact(), 0);
        assert_eq!(s.history.len(), before);
    }

    /// The system message carries the tool manifest and the response contract.
    /// It survives any budget.
    #[test]
    fn the_system_message_is_never_dropped() {
        let mut s = Session::new("THE CONTRACT".into(), 100, 0);
        for _ in 0..8 {
            s.push(msg("user", 400));
            s.push(msg("assistant", 400));
        }
        s.compact();
        assert_eq!(s.history[0].role, "system");
        assert_eq!(s.history[0].content, "THE CONTRACT");
    }

    /// A tool result whose call was dropped reports an action with no antecedent.
    /// A step therefore leaves whole or not at all.
    #[test]
    fn no_tool_result_is_left_without_its_call() {
        let mut s = Session::new("sys".into(), 200, 0);
        for _ in 0..6 {
            s.push(msg("user", 300));
            s.push(msg("assistant", 300));
            s.push(msg("tool", 300));
        }
        s.compact();
        // Past the system line and the elision note, the transcript opens on a request.
        let first_real = s
            .history
            .iter()
            .skip(1)
            .find(|m| m.content != ELISION)
            .unwrap();
        assert_eq!(
            first_real.role,
            "user",
            "history: {:?}",
            s.history
                .iter()
                .map(|m| m.role.as_str())
                .collect::<Vec<_>>()
        );
    }

    /// Compaction says how much it removed, and leaves one note rather than one per pass.
    #[test]
    fn it_reports_what_went_and_marks_the_gap_once() {
        let mut s = Session::new("sys".into(), 150, 0);
        for _ in 0..10 {
            s.push(msg("user", 200));
            s.push(msg("assistant", 200));
        }
        let dropped = s.compact();
        assert!(
            dropped > 0,
            "nothing was dropped despite exceeding the budget"
        );
        assert_eq!(s.history.iter().filter(|m| m.content == ELISION).count(), 1);
        assert!(s.history.len() < 21);
    }

    /// Trimming past the line rather than up to it.
    /// Compacting invalidates the server's prefix cache.
    /// What matters is how often it happens, not how little it removes each time.
    #[test]
    fn compacting_is_rare_rather_than_minimal() {
        // A conversation that keeps growing past a fixed budget.
        fn compactions(budget_tokens: usize) -> usize {
            let mut s = Session::new("sys".into(), budget_tokens, 0);
            let mut events = 0;
            for _ in 0..200 {
                s.push(msg("user", 100));
                s.push(msg("assistant", 100));
                if s.compact() > 0 {
                    events += 1;
                }
            }
            events
        }

        const STEPS: usize = 200;
        let events = compactions(500);
        assert!(
            events > 0,
            "the conversation never overflowed; the test proves nothing"
        );
        // Trimming to exactly the budget makes the next step cross it again.
        // It then compacts on roughly every step once it is full.
        // Several steps between compactions is what this asserts.
        assert!(
            events * 3 < STEPS,
            "compacted {events} times in {STEPS} steps - fewer than three steps between, so \
             the server's prefix cache is being thrown away almost every step"
        );
    }

    /// Trimming further must not eat the exchange the model needs most.
    #[test]
    fn trimming_past_the_line_still_keeps_the_latest_turn() {
        let mut s = Session::new("sys".into(), 400, 0);
        for i in 0..20 {
            s.push(msg("user", 100));
            s.push(Message::assistant(format!("answer {i}")));
        }
        s.compact();
        assert!(
            s.history.iter().any(|m| m.content == "answer 19"),
            "the most recent answer was trimmed away"
        );
        assert_eq!(s.history[0].role, "system");
    }

    /// The last exchange is what the model needs most.
    /// Compaction must not eat into it even when one message alone exceeds the budget.
    #[test]
    fn the_most_recent_turn_survives_an_impossible_budget() {
        let mut s = Session::new("sys".into(), 10, 0);
        s.push(msg("user", 5_000));
        s.push(msg("assistant", 5_000));
        s.compact();
        assert!(s.history.iter().any(|m| m.role == "user"));
        assert!(s.history.iter().any(|m| m.role == "assistant"));
    }
}

#[cfg(test)]
mod context_tests {
    use super::*;

    fn filled() -> Session {
        let mut s = Session::new("CONTRACT".into(), 8192, 4096);
        s.push(Message::user("a question".repeat(20)));
        s.push(Message::tool("a result".repeat(80), "c1"));
        s
    }

    /// The figure is against the budget, because compaction defends the budget.
    /// 100% is the step at which the session starts forgetting.
    #[test]
    fn fullness_is_measured_against_the_budget() {
        let s = filled();
        let expected = (s.size_chars() * 100 / s.budget_chars()) as u8;
        assert_eq!(s.fullness_percent(), expected);
        assert!(s.fullness_percent() < 100);
    }

    #[test]
    fn occupancy_names_what_holds_the_window_largest_first() {
        let rows = filled().occupancy();
        assert_eq!(rows[0].0, "tool results");
        assert!(rows.iter().any(|(k, _)| k == "what you said"));
        assert!(rows
            .iter()
            .any(|(k, _)| k.contains("standing instructions")));
        assert!(rows.windows(2).all(|w| w[0].1 >= w[1].1));
    }

    /// Compaction cuts into a turn only when dropping the turns before it is not enough.
    #[test]
    fn a_turn_is_cut_only_when_earlier_turns_do_not_make_room() {
        // 1000 tokens less 200 reserved: a budget of about 2900 characters.
        let mut s = Session::new("sys".into(), 1000, 200);
        s.push(Message::user("earlier"));
        s.push(Message::tool("old".repeat(800), "c0"));
        let from = s.history.len();
        s.push(Message::user("now"));
        s.push(Message::tool("new".repeat(200), "c1"));
        assert!(s.size_chars() > s.budget_chars());
        // Dropping the earlier turn makes room.
        assert!(!s.would_cut_from(from));
        s.push(Message::tool("new".repeat(500), "c2"));
        // The turn alone is over what compaction keeps.
        assert!(s.would_cut_from(from));
        // Within the budget, nothing is cut.
        let small = Session::new("sys".into(), 1000, 200);
        assert!(!small.would_cut_from(1));
    }

    /// Asked for early, compaction does what a full window would have made it do.
    /// It leaves the budget as it found it.
    #[test]
    fn compacting_early_elides_and_restores_the_budget() {
        let mut s = filled();
        for i in 0..8 {
            s.push(Message::user(format!("step {i}")));
            s.push(Message::tool("bulk".repeat(200), format!("c{i}")));
        }
        let budget = s.budget_chars();
        let before = s.size_chars();
        let dropped = s.compact_now();
        assert!(dropped > 0, "nothing was elided");
        assert!(s.size_chars() < before);
        assert_eq!(s.budget_chars(), budget);
        // The contract is never what goes.
        assert_eq!(s.history[0].role, "system");
    }

    /// The note left where steps were elided carries what it is given.
    #[test]
    fn the_elision_note_carries_the_task_list() {
        let mut s = filled();
        for i in 0..8 {
            s.push(Message::user(format!("step {i}")));
            s.push(Message::tool("bulk".repeat(200), format!("c{i}")));
        }
        s.set_carry(Some("The task list as it stood:\n[~] write b".into()));
        assert!(s.compact_now() > 0);
        let notes: Vec<_> = s
            .history
            .iter()
            .filter(|m| m.content.starts_with(ELISION))
            .collect();
        assert_eq!(notes.len(), 1);
        assert!(
            notes[0].content.contains("[~] write b"),
            "{}",
            notes[0].content
        );
    }

    use crate::backend::wire::{FunctionCall, ToolCall};

    /// A call to `name` with `args`, answered by a result holding `result`.
    fn step(s: &mut Session, id: &str, name: &str, args: &str, result: &str) {
        let call = ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: args.into(),
            },
        };
        s.push(Message::assistant_calling("", vec![call]));
        s.push(Message::tool(result, id));
    }

    /// A session over its budget: one big result at index 3, then the steps `more` adds, then
    /// enough small messages that none of those steps is among the last kept.
    fn over_budget(first: (&str, &str), more: impl FnOnce(&mut Session)) -> Session {
        let mut s = Session::new("sys".into(), 1000, 0);
        s.push(Message::user("ask"));
        step(&mut s, "c1", first.0, first.1, &"x".repeat(5000));
        more(&mut s);
        for i in 0..KEEP_RECENT {
            s.push(Message::user(format!("small {i}")));
        }
        assert!(
            s.size_chars() > s.budget_chars(),
            "the setup must be over budget"
        );
        s
    }

    #[test]
    fn a_read_of_a_file_read_again_is_superseded() {
        let mut s = over_budget(("read_file", r#"{"path": "a.rs"}"#), |s| {
            step(s, "c2", "read_file", r#"{"path": "a.rs"}"#, "again");
        });
        assert!(s.lighten(1) > 0);
        assert_eq!(
            s.history[3].content,
            "[superseded: a.rs was read or changed again later]"
        );
        assert_eq!(s.history[5].content, "again");
    }

    #[test]
    fn a_read_of_a_file_changed_since_is_superseded() {
        let mut s = over_budget(("read_file", r#"{"path": "a.rs"}"#), |s| {
            step(s, "c2", "edit_file", r#"{"path": "a.rs"}"#, "edited a.rs");
        });
        s.lighten(1);
        assert!(s.history[3].content.starts_with("[superseded: a.rs"));
    }

    #[test]
    fn a_command_run_again_is_superseded() {
        let mut s = over_budget(("bash", r#"{"cmd": "cargo build"}"#), |s| {
            step(s, "c2", "bash", r#"{"cmd": "cargo build"}"#, "ok");
        });
        s.lighten(1);
        assert_eq!(
            s.history[3].content,
            "[superseded: the same command ran again later]"
        );
    }

    #[test]
    fn a_result_nothing_supersedes_is_elided_only_when_needed() {
        let mut s = over_budget(("read_file", r#"{"path": "a.rs"}"#), |_| {});
        s.lighten(1);
        assert_eq!(s.history[3].content, ELIDED_RESULT);
        assert!(!s.would_cut_from(1));
    }

    #[test]
    fn the_last_messages_and_those_before_the_turn_stay() {
        let mut s = over_budget(("read_file", r#"{"path": "a.rs"}"#), |_| {});
        let before = s.history.clone();
        // The turn starts after the big result.
        s.lighten(4);
        assert_eq!(s.history[3].content, before[3].content);
        let n = s.history.len();
        for (now, was) in s.history[n - KEEP_RECENT..]
            .iter()
            .zip(&before[n - KEEP_RECENT..])
        {
            assert_eq!(now.content, was.content);
        }
    }

    #[test]
    fn a_history_within_its_budget_is_left_as_it_was() {
        let mut s = Session::new("sys".into(), 100_000, 0);
        s.push(Message::user("ask"));
        step(&mut s, "c1", "read_file", r#"{"path": "a.rs"}"#, "text");
        step(&mut s, "c2", "read_file", r#"{"path": "a.rs"}"#, "text");
        let before: Vec<String> = s.history.iter().map(|m| m.content.clone()).collect();
        assert_eq!(s.lighten(1), 0);
        let after: Vec<String> = s.history.iter().map(|m| m.content.clone()).collect();
        assert_eq!(before, after);
    }

    /// A history held under its size is compacted far inside the window, and the window's
    /// budget comes back once the hold is released.
    #[test]
    fn a_held_history_is_compacted_under_its_size_whatever_the_window() {
        let mut s = Session::new("sys".into(), 1_000_000, 0);
        let window_budget = s.budget_chars();
        s.push(Message::user("ask"));
        for i in 0..20 {
            let args = format!(r#"{{"path": "f{i}.rs"}}"#);
            step(
                &mut s,
                &format!("c{i}"),
                "read_file",
                &args,
                &"x".repeat(1000),
            );
        }
        // Far inside the window: nothing to do.
        assert_eq!(s.compact(), 0);
        let before = s.size_chars();
        s.hold_under_current_size();
        assert!(s.budget_chars() < before);
        s.compact();
        assert!(
            s.size_chars() as f64 <= before as f64 * COMPACT_TO,
            "{} of {before}",
            s.size_chars()
        );
        // The calls stay, only their results go.
        assert_eq!(s.history.len(), 2 + 20 * 2);
        s.release();
        assert_eq!(s.budget_chars(), window_budget);
    }

    /// Old reasoning goes after old results, and the reasoning of the last steps stays.
    #[test]
    fn old_reasoning_is_elided_after_old_results() {
        let mut s = Session::new("sys".into(), 1000, 0);
        s.push(Message::user("ask"));
        for i in 0..6 {
            let call = ToolCall {
                id: format!("c{i}"),
                kind: "function".into(),
                function: FunctionCall {
                    name: "read_file".into(),
                    arguments: format!(r#"{{"path": "f{i}.rs"}}"#),
                },
            };
            s.push(Message::assistant_calling("", vec![call]).with_reasoning(&"r".repeat(1000)));
            s.push(Message::tool("y".repeat(1000), format!("c{i}")));
        }
        assert!(s.lighten(1) > 0);
        let end = s.history.len() - KEEP_RECENT;
        // Every old result went before any reasoning did.
        assert!(s.history[2..end]
            .iter()
            .filter(|m| m.role == "tool")
            .all(|m| m.content.starts_with('[')));
        assert!(s.history[2..end]
            .iter()
            .any(|m| m.role == "assistant" && m.reasoning_content.is_none()));
        // The steps being carried on from keep their reasoning.
        assert!(s.history[end..]
            .iter()
            .filter(|m| m.role == "assistant")
            .all(|m| m.reasoning_content.is_some()));
    }

    /// A note joins a result the server has not read yet, and goes nowhere else.
    #[test]
    fn a_note_joins_only_a_tool_result() {
        let mut s = Session::new("sys".into(), 8192, 0);
        s.push(Message::user("ask"));
        assert!(!s.note_on_last_result("note"));
        step(&mut s, "c1", "read_file", r#"{"path": "a.rs"}"#, "text");
        assert!(s.note_on_last_result("note"));
        assert_eq!(s.history.last().unwrap().content, "text\n\nnote");
    }

    /// Test that size_chars counts function.arguments length.
    #[test]
    fn size_chars_counts_arguments() {
        let mut s = Session::new("sys".into(), 8192, 4096);
        s.push(Message::user("ask"));

        let long_args = r#"{"path": "a.rs", "extra": "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"}"#;
        let call = ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "read_file".into(),
                arguments: long_args.into(),
            },
        };
        s.push(Message::assistant_calling("reading", vec![call.clone()]));

        // The size should include the arguments length
        let args_len = long_args.len();
        let expected_min = "reading".len() + "assistant".len() + args_len;
        assert!(
            s.size_chars() >= expected_min,
            "size should include arguments"
        );
    }

    /// The count a server gives for a prompt too long for its window, and the window it names,
    /// are read from the sentence it refuses with.
    /// A refusal that names no numbers cannot be acted on.
    #[test]
    fn a_refusal_for_length_names_its_numbers() {
        let loken = concat!(
            "backend 400 Bad Request: {\"error\":{\"message\":\"the prompt is 341375 tokens ",
            "and the model's context window is 262144; shorten the conversation or load the ",
            "model with a larger num_ctx\"}}"
        );
        assert_eq!(refused_for_length(loken), Some((341_375, 262_144)));
        // A 400 that says nothing of length is left to the caller.
        assert_eq!(
            refused_for_length("backend 400 Bad Request: the model is not found"),
            None,
        );
        // A refusal whose numbers cannot be read is left to the caller too.
        assert_eq!(
            refused_for_length("backend 400 Bad Request: the prompt is too long to send"),
            None,
        );
    }

    /// A request the server refused for length is measured against the count it gave, and the
    /// history the client sends after is smaller than the one it refused.
    #[test]
    fn a_refusal_for_length_fits_the_history_to_fewer_characters() {
        let mut s = Session::new("sys".into(), 1000, 0);
        // Dense code: the estimate of a token's characters under-counts it.
        for _ in 0..6 {
            s.push(Message::user(
                "fn x(i:usize)->usize{match i{0=>1;n=>n*1}}".repeat(5),
            ));
            s.push(Message::assistant(
                "0x1F<<2|3^0xAB&0xCD==~1;let a=b[0];".repeat(5),
            ));
        }
        let sent = s.size_chars();
        // The client believed the history fit, and sent it whole.
        assert!(
            sent <= s.budget_chars(),
            "the history was already cut: {sent}"
        );
        // The server counted the prompt at far more tokens than the estimate, in a window that
        // cannot hold it.
        let (counted, window) = refused_for_length(
            "backend 400 Bad Request: the prompt is 4000 tokens and the window is 1000",
        )
        .expect("the refusal names its numbers");
        s.measure_ratio(sent, counted);
        assert_eq!(window, 1000);
        // The budget now falls under the history, and the history is fitted again.
        let budget = s.budget_chars();
        assert!(budget < sent, "the budget did not fall: {budget}");
        let dropped = s.compact();
        assert!(dropped > 0, "the history was not shrunk");
        assert!(s.size_chars() < sent, "the history did not shrink");
    }

    /// A history held under its size for a compaction would cut a turn that the window holds
    /// once the hold is released.
    #[test]
    fn a_held_history_cuts_a_turn_the_window_holds() {
        let mut s = Session::new("sys".into(), 100_000, 0);
        s.push(Message::user("ask".to_string()));
        for _ in 0..4 {
            s.push(Message::assistant("a step of the turn ".repeat(20)));
        }
        assert!(!s.would_cut_from(1));
        s.hold_under_current_size();
        assert!(s.would_cut_from(1));
        s.release();
        assert!(!s.would_cut_from(1));
    }

    /// A tool result that tokenises near 1 character a token, refused by the server, is fitted
    /// again, and the next result's share follows the measured ratio.
    #[test]
    fn a_dense_tool_result_refused_for_length_is_fitted_again() {
        let mut s = Session::new("sys".into(), 10_000, 0);
        s.push(Message::user("ask".to_string()));
        for i in 0..3 {
            s.push(Message::assistant(format!("step {i}")));
            s.push(Message::tool("0f".repeat(2000), format!("c{i}")));
        }
        let sent = s.size_chars();
        // The history fits a budget at 1.5 characters a token and not one at 1.15.
        assert!(
            sent > 10_000 * 115 * 9 / 1000 && sent < 10_000 * 15 * 9 / 100,
            "{sent}"
        );
        let share = s.tool_output_chars();
        // The server counts the hex near 1 character a token, past the window.
        s.measure_ratio(sent, sent * 100 / 115);
        assert!(s.budget_chars() < sent, "the budget did not fall");
        assert!(
            s.compact() > 0 || s.size_chars() < sent,
            "the history was not fitted again"
        );
        assert!(s.size_chars() < sent, "the history did not shrink");
        assert!(
            s.tool_output_chars() < share,
            "a tool result's share did not follow the ratio"
        );
    }

    /// A history with no older step to drop cannot be made smaller.
    #[test]
    fn a_history_that_cannot_shrink_stays_whole() {
        let mut s = Session::new("sys".into(), 1000, 0);
        s.push(Message::user(
            "fn x(i:usize)->usize{match i{0=>1;n=>n*1}}".repeat(40),
        ));
        // The budget falls under the history, and still nothing can be dropped.
        s.measure_ratio(s.size_chars(), 4000);
        assert_eq!(s.compact(), 0);
        assert_eq!(s.compact(), 0);
    }
}
