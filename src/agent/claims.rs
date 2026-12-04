//! The files an answer presents as changed.
//!
//! A model can end a turn on an answer that lists changes it never made.
//! The loop compares the files read here with the files the turn's tools changed.
//!
//! A path is claimed when it stands in a statement of change:
//! - after a label that holds a word of change, as `Files changed: src/a.rs`;
//! - in a list item under a heading or a label that holds a word of change, as `Modified:`;
//! - in a clause of a sentence that holds a word of change, as `I edited src/a.rs`.
//!
//! A line, label or clause that holds a word of negation, of intent or about the user claims
//! nothing.
//! A fenced code block claims nothing.
//!
//! A path is a token with a `/` or a `.` that names a file under the root.
//! It is relative to the root, as the tools print it.
//! A leading `./`, the root itself and a trailing line number are dropped.

use std::path::Path;

/// The words that state a change.
const CHANGE: &[&str] = &[
    "changed",
    "modified",
    "edited",
    "updated",
    "wrote",
    "written",
    "rewrote",
    "rewritten",
    "created",
    "patched",
    "added",
    "fixed",
];

/// The words that make a statement something other than a change made.
///
/// A negation says nothing changed.
/// A word of intent says a change is proposed.
/// A word about the user speaks of the user's own work.
const NOT_A_CLAIM: &[&str] = &[
    "no",
    "not",
    "nothing",
    "none",
    "never",
    "without",
    "unchanged",
    "should",
    "would",
    "could",
    "might",
    "may",
    "can",
    "need",
    "needs",
    "suggest",
    "suggested",
    "propose",
    "proposed",
    "recommend",
    "recommended",
    "you",
    "your",
];

/// The files under `root` that `answer` presents as changed, each once, in the answer's order.
pub fn claimed(answer: &str, root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut claim = |text: &str| {
        for path in paths(text, root) {
            if !out.contains(&path) {
                out.push(path);
            }
        }
    };
    let mut fenced = false;
    let mut in_section = false;
    for line in answer.lines() {
        let line = line.trim();
        if line.starts_with("```") || line.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced || line.is_empty() {
            continue;
        }
        let item = list_item(line);
        if in_section {
            if let Some(item) = item {
                if !refused(item) {
                    claim(item);
                }
                continue;
            }
        }
        in_section = false;
        let text = item.unwrap_or(line);
        if let Some((label, rest)) = text.split_once(':') {
            if states_change(label) {
                match rest.trim_matches(|c: char| c == '*' || c.is_whitespace()) {
                    "" => in_section = true,
                    rest if !refused(rest) => claim(rest),
                    _ => {}
                }
                continue;
            }
        }
        if text.starts_with('#') {
            in_section = states_change(text);
            continue;
        }
        for clause in clauses(text) {
            if states_change(clause) {
                claim(clause);
            }
        }
    }
    out
}

/// Whether `text` holds a word of change and no word that makes it something else.
fn states_change(text: &str) -> bool {
    words(text).any(|w| CHANGE.contains(&w.as_str())) && !refused(text)
}

/// Whether `text` holds a word that makes it something other than a change made.
fn refused(text: &str) -> bool {
    words(text).any(|w| NOT_A_CLAIM.contains(&w.as_str()) || w.ends_with("n't"))
}

/// The words of `text`, in lower case, with the apostrophes of contractions kept.
fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '\u{2019}'))
        .filter(|w| !w.is_empty())
        .map(|w| w.to_lowercase().replace('\u{2019}', "'"))
}

/// The text of a list item, without its marker.
fn list_item(line: &str) -> Option<&str> {
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = line.strip_prefix(marker) {
            return Some(rest);
        }
    }
    let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if digits == 0 {
        return None;
    }
    line[digits..]
        .strip_prefix(". ")
        .or_else(|| line[digits..].strip_prefix(") "))
}

/// The clauses of a sentence or of several.
fn clauses(text: &str) -> impl Iterator<Item = &str> {
    text.split([',', ';', '!', '?'])
        .flat_map(|part| part.split(". "))
}

/// The files under `root` that `text` names.
fn paths(text: &str, root: &Path) -> Vec<String> {
    text.split(|c: char| c.is_whitespace() || "`\"()[]<>,;|".contains(c))
        .filter_map(|token| file_path(token, root))
        .collect()
}

/// The path `token` names, relative to `root`, when it names a file there.
fn file_path(token: &str, root: &Path) -> Option<String> {
    let token = token
        .trim_start_matches(['*', '\''])
        .trim_end_matches(['.', ':', '!', '?', '*', '\'']);
    // A trailing line number, as `src/a.rs:42` or `src/a.rs:42:7`.
    let token = match token.split_once(':') {
        Some((path, at))
            if at
                .chars()
                .all(|c| c.is_ascii_digit() || c == ':' || c == '-') =>
        {
            path
        }
        _ => token,
    };
    if !token.contains(['/', '.']) {
        return None;
    }
    let token = token.strip_prefix("./").unwrap_or(token);
    let relative = match Path::new(token).strip_prefix(root) {
        Ok(rel) => rel,
        Err(_) if Path::new(token).is_absolute() => return None,
        Err(_) => Path::new(token),
    };
    let inside = relative
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)));
    if !inside || relative.as_os_str().is_empty() || !root.join(relative).is_file() {
        return None;
    }
    Some(relative.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A root holding `src/a.rs`, `src/b.rs` and `Cargo.toml`.
    fn project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        for f in ["src/a.rs", "src/b.rs", "Cargo.toml"] {
            std::fs::write(dir.path().join(f), "x").unwrap();
        }
        dir
    }

    #[test]
    fn a_label_of_change_claims_the_files_after_it() {
        let dir = project();
        let said = "All tests pass.\n\nFiles changed: src/a.rs, `src/b.rs`.";
        assert_eq!(claimed(said, dir.path()), ["src/a.rs", "src/b.rs"]);
    }

    #[test]
    fn a_list_under_a_heading_of_change_claims_its_items() {
        let dir = project();
        let said = "Done.\n\n**Files modified:**\n\n- `src/a.rs`: retry\n- ./Cargo.toml\n\n\
                    Tests run:\n- src/b.rs";
        assert_eq!(claimed(said, dir.path()), ["src/a.rs", "Cargo.toml"]);
        let said = "## Updated files\n1. src/b.rs:42\n";
        assert_eq!(claimed(said, dir.path()), ["src/b.rs"]);
    }

    #[test]
    fn a_clause_of_change_claims_its_files_alone() {
        let dir = project();
        let said = "I read src/a.rs, then edited src/b.rs to add the retry.";
        assert_eq!(claimed(said, dir.path()), ["src/b.rs"]);
    }

    #[test]
    fn a_file_merely_read_is_not_claimed() {
        let dir = project();
        let said = "I read src/a.rs and src/b.rs and ran the tests. They pass.";
        assert!(claimed(said, dir.path()).is_empty());
    }

    #[test]
    fn a_negation_an_intent_or_the_user_claims_nothing() {
        let dir = project();
        for said in [
            "Files changed: none. src/a.rs already does this.",
            "src/a.rs was not modified.",
            "I didn't change src/a.rs, nothing was edited.",
            "Proposed changes:\n- src/a.rs",
            "src/a.rs should be updated to retry.",
            "You added the retry in src/a.rs.",
        ] {
            assert!(claimed(said, dir.path()).is_empty(), "{said}");
        }
    }

    #[test]
    fn a_path_outside_the_project_or_missing_is_not_claimed() {
        let dir = project();
        let said = "Files changed: src/c.rs, ../x.rs, /etc/hosts, src";
        assert!(claimed(said, dir.path()).is_empty());
    }

    #[test]
    fn a_path_under_the_root_is_claimed_relative_to_it() {
        let dir = project();
        let said = format!("Updated {}.", dir.path().join("src/a.rs").display());
        assert_eq!(claimed(&said, dir.path()), ["src/a.rs"]);
    }

    #[test]
    fn a_code_block_claims_nothing() {
        let dir = project();
        let said = "Here is the fix:\n```\n// changed src/a.rs\n```\n";
        assert!(claimed(said, dir.path()).is_empty());
    }
}
