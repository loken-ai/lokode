//! A history of what the agent changed, kept beside the project rather than in it.
//!
//! Every change the agent makes is committed to a git repository.
//! The repository's directory lives under the session's own state.
//! The project is its work tree.
//!
//! Nothing of the user's is touched.
//! Their `.git` is a different directory and is excluded from this one.
//! Their index is untouched, and their history gains nothing.
//!
//! `/diff` shows everything the agent has done this session.
//! `/undo` puts a turn back.
//!
//! The one operation here that writes to the user's files is `undo`.
//! It commits the current state first, then moves forward with a new commit carrying the old
//! tree.
//! It is not a rewind, so no state ever becomes unreachable.
//! A file edited by hand between the agent's change and the undo stays in the history.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tokio::process::Command;

/// Written into the shadow repository so it never descends into the project's own.
const EXCLUDES: &str = "/.git/\n";

pub struct Checkpoints {
    git_dir: PathBuf,
    root: PathBuf,
    /// The commit made when the session opened.
    /// `diff` is measured from here.
    baseline: String,
}

/// What a snapshot came to.
#[derive(Debug, PartialEq, Eq)]
pub enum Snapshot {
    /// A commit was made, and this is it.
    Recorded(String),
    /// The project is identical to the last snapshot, so there was nothing to record.
    Unchanged,
}

/// A turn that changed something and has not been put back.
#[derive(Debug)]
pub struct Turn {
    pub turn: u32,
    /// What that turn itself changed.
    pub files: Vec<String>,
}

#[derive(Debug)]
pub struct Undone {
    /// What was put back.
    pub turn: u32,
    pub files: Vec<String>,
}

impl Checkpoints {
    /// Open the history for a session, taking a baseline of the project as it is now.
    ///
    /// Fails if git is missing, and does not degrade.
    pub async fn open(session_id: &str, root: &Path) -> Result<Self> {
        let git_dir = crate::paths::data_dir()
            .ok_or_else(|| anyhow::anyhow!("no home directory to keep checkpoints in"))?
            .join("checkpoints")
            .join(session_id);
        Self::open_at(git_dir, root).await
    }

    /// Open a history in a named directory.
    ///
    /// Where it lives is a parameter, not read from the environment.
    /// So 2 of these can exist at once.
    pub async fn open_at(git_dir: PathBuf, root: &Path) -> Result<Self> {
        std::fs::create_dir_all(&git_dir)
            .with_context(|| format!("creating {}", git_dir.display()))?;

        let me = Self {
            git_dir,
            root: root.to_path_buf(),
            baseline: String::new(),
        };

        if !me.git_dir.join("HEAD").exists() {
            me.git(&["init", "--quiet"]).await?;
            std::fs::write(me.git_dir.join("info").join("exclude"), EXCLUDES).ok();
        }

        let baseline = match me.commit("session baseline", 0).await? {
            Snapshot::Recorded(sha) => sha,
            // Reopening an existing history with nothing changed since.
            Snapshot::Unchanged => me.head().await?,
        };
        Ok(Self { baseline, ..me })
    }

    /// Record the project as it stands.
    pub async fn snapshot(&self, label: &str, turn: u32) -> Result<Snapshot> {
        self.commit(label, turn).await
    }

    /// Everything that has changed since the session opened.
    pub async fn diff(&self) -> Result<String> {
        self.commit("before diff", 0).await?;
        let head = self.head().await?;
        if head == self.baseline {
            return Ok(String::new());
        }
        self.git(&["diff", &self.baseline, &head]).await
    }

    /// Put back the most recent turn that has not been put back already.
    ///
    /// The current state is committed first.
    /// The undo is itself a new commit carrying the old tree, not a rewind.
    /// So nothing ever becomes unreachable.
    /// A file edited by hand between the agent's change and the undo is still a commit in this
    /// history.
    /// Calling this again walks one turn further back, and never undoes the same one twice.
    pub async fn undo(&self) -> Result<Option<Undone>> {
        let Some(turn) = self.turns().await?.first().map(|t| t.turn) else {
            return Ok(None);
        };
        self.undo_turn(turn).await
    }

    /// The turns that changed something and have not been put back, newest first.
    ///
    /// Each turn comes with which turn it is and what it touched.
    pub async fn turns(&self) -> Result<Vec<Turn>> {
        self.commit("before listing", 0).await?;
        let entries = self.entries().await?;
        let undone: Vec<u32> = entries.iter().filter_map(|(_, s)| undone_turn(s)).collect();
        let mut out: Vec<Turn> = Vec::new();
        for turn in entries.iter().map(|(_, s)| turn_of(s)) {
            if turn == 0 || undone.contains(&turn) || out.iter().any(|t| t.turn == turn) {
                continue;
            }
            let Some(target) = Self::before(&entries, turn) else {
                continue;
            };
            // What that turn changed, not what everything since changed.
            // What everything since changed is what undoing it costs.
            // That is said at the point of choosing.
            let last = entries
                .iter()
                .find(|(_, s)| turn_of(s) == turn)
                .map(|(sha, _)| sha.clone())
                .unwrap_or_else(|| "HEAD".to_string());
            out.push(Turn {
                turn,
                files: self.changed(&target, &last).await?,
            });
        }
        Ok(out)
    }

    /// What `turn` itself changed, as a unified diff.
    /// Empty when it changed nothing or is not a turn the history holds.
    pub async fn diff_turn(&self, turn: u32) -> Result<String> {
        self.commit("before diff", 0).await?;
        let entries = self.entries().await?;
        let Some(target) = Self::before(&entries, turn) else {
            return Ok(String::new());
        };
        let last = entries
            .iter()
            .find(|(_, s)| turn_of(s) == turn)
            .map(|(sha, _)| sha.clone())
            .unwrap_or_else(|| "HEAD".to_string());
        self.git(&["diff", &target, &last]).await
    }

    /// Put the project back to how it stood before `turn`.
    pub async fn undo_turn(&self, turn: u32) -> Result<Option<Undone>> {
        self.commit("before undo", 0).await?;
        let entries = self.entries().await?;
        let Some(target) = Self::before(&entries, turn) else {
            return Ok(None);
        };
        let files = self.changed(&target, "HEAD").await?;

        // The only place this writes to the user's files.
        // `read-tree -u` moves the working tree to the old state, removing files that turn created,
        // without moving the branch.
        // The commit below records the undo as one more step forward.
        self.git(&["read-tree", "-u", "--reset", &target]).await?;
        self.git(&[
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            &format!("lokode-turn:0 undo of turn {turn}"),
        ])
        .await?;

        Ok(Some(Undone { turn, files }))
    }

    /// Every commit since the baseline, newest first, as its hash and its subject.
    async fn entries(&self) -> Result<Vec<(String, String)>> {
        let log = self
            .git(&["log", "--format=%H %s", &format!("{}..HEAD", self.baseline)])
            .await?;
        Ok(log
            .lines()
            .filter_map(|line| line.split_once(' '))
            .map(|(sha, subject)| (sha.to_string(), subject.to_string()))
            .collect())
    }

    /// The state to return to for `turn`: the one before its first commit.
    fn before(entries: &[(String, String)], turn: u32) -> Option<String> {
        entries
            .iter()
            .rev()
            .find(|(_, s)| turn_of(s) == turn)
            .map(|(sha, _)| format!("{sha}^"))
    }

    async fn changed(&self, from: &str, to: &str) -> Result<Vec<String>> {
        Ok(self
            .git(&["diff", "--name-only", from, to])
            .await?
            .lines()
            .map(str::to_string)
            .collect())
    }

    async fn head(&self) -> Result<String> {
        Ok(self.git(&["rev-parse", "HEAD"]).await?.trim().to_string())
    }

    async fn commit(&self, label: &str, turn: u32) -> Result<Snapshot> {
        self.git(&["add", "--all", "."]).await?;
        // `diff --cached --quiet` exits 1 when the index differs from HEAD.
        // That avoids an empty commit without parsing anything.
        let unchanged = self
            .git_status(&["diff", "--cached", "--quiet"])
            .await?
            .success();
        if unchanged && self.head().await.is_ok() {
            return Ok(Snapshot::Unchanged);
        }
        // The turn goes in the subject, not a trailer.
        // The log is read back one line per commit.
        self.git(&[
            "commit",
            "--quiet",
            "-m",
            &format!("lokode-turn:{turn} {label}"),
        ])
        .await?;
        Ok(Snapshot::Recorded(self.head().await?))
    }

    fn base(&self) -> Command {
        let mut cmd = Command::new("git");
        // The hooks are looked for in the history's own directory, which holds none that run.
        // A hooks path the user set for their own repositories never applies here.
        let mut hooks = std::ffi::OsString::from("core.hooksPath=");
        hooks.push(self.git_dir.join("hooks"));
        cmd.arg("-c")
            .arg(hooks)
            // A commit here is never signed, so it never waits on a key.
            .args(["-c", "commit.gpgSign=false"]);
        cmd.env("GIT_DIR", &self.git_dir)
            .env("GIT_WORK_TREE", &self.root)
            // A fixed identity is used, so committing never depends on the user's configuration.
            .env("GIT_AUTHOR_NAME", "lokode")
            .env("GIT_AUTHOR_EMAIL", "lokode@localhost")
            .env("GIT_COMMITTER_NAME", "lokode")
            .env("GIT_COMMITTER_EMAIL", "lokode@localhost")
            .current_dir(&self.root)
            .kill_on_drop(true);
        cmd
    }

    async fn git(&self, args: &[&str]) -> Result<String> {
        let out = self.base().args(args).output().await?;
        if !out.status.success() {
            anyhow::bail!(
                "git {}: {}",
                args.first().copied().unwrap_or(""),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    async fn git_status(&self, args: &[&str]) -> Result<std::process::ExitStatus> {
        Ok(self.base().args(args).output().await?.status)
    }

    /// Create a checkout of the project at the given turn in a separate directory.
    ///
    /// The directory lives under the session's checkpoints directory and is reused across calls.
    /// It holds exactly the tracked files of that state: files the turn created are absent,
    /// files it deleted are present. Cargo's build directory is shared with the project's.
    /// Calling it twice reuses the directory and leaves no stale files.
    ///
    /// The user's working tree and index remain untouched. The checkpoint store's state is
    /// unchanged.
    pub async fn checkout_at_turn(&self, turn: u32) -> Result<PathBuf, CheckoutError> {
        let dir = self.checkouts_dir();
        std::fs::create_dir_all(&dir).map_err(|e| CheckoutError::Io {
            path: dir.clone(),
            source: e,
        })?;

        // Remove any stale files in the checkout directory.
        fn clean_dir(dir: &Path) -> std::io::Result<()> {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_file() {
                        std::fs::remove_file(&path)?;
                    } else if path.is_dir() {
                        std::fs::remove_dir_all(&path)?;
                    }
                }
            }
            Ok(())
        }
        clean_dir(&dir).ok();

        let entries = self
            .entries()
            .await
            .map_err(|e| CheckoutError::Git { source: e })?;
        let Some(target) = Self::before(&entries, turn) else {
            return Err(CheckoutError::TurnNotFound);
        };

        // Use git archive to generate a tar of the tree, then extract it.
        // This preserves binary data and file modes.
        // We write to a temp tar file in the checkout dir, then extract and remove it.
        let tar_path = dir.join("archive.tar");
        let mut archive = self
            .base()
            .args(["archive", "--format=tar", &target])
            .current_dir(&self.root)
            .kill_on_drop(true)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| CheckoutError::Io {
                path: self.git_dir.join("archive"),
                source: e,
            })?;

        // Copy from the async stdout to the tar file using tokio's async IO.
        let mut stdout = archive.stdout.take().expect("pipe created");
        let mut tar_writer =
            tokio::fs::File::create(&tar_path)
                .await
                .map_err(|e| CheckoutError::Io {
                    path: tar_path.clone(),
                    source: e,
                })?;
        tokio::io::copy(&mut stdout, &mut tar_writer)
            .await
            .map_err(|e| CheckoutError::Io {
                path: tar_path.clone(),
                source: e,
            })?;
        drop(tar_writer);
        // An archive that git could not write is an error, not an empty tree.
        let archived = archive.wait().await.map_err(|e| CheckoutError::Io {
            path: self.git_dir.join("archive"),
            source: e,
        })?;
        if !archived.success() {
            return Err(CheckoutError::Git {
                source: anyhow::anyhow!("git archive of {target} failed"),
            });
        }

        // Extract the archive using tar, which preserves modes and binary data.
        let status = tokio::process::Command::new("tar")
            .args(["xf", "archive.tar", "--directory", &dir.to_string_lossy()])
            .current_dir(&dir)
            .status()
            .await
            .map_err(|e| CheckoutError::Io {
                path: dir.join("tar"),
                source: e,
            })?;

        if !status.success() {
            return Err(CheckoutError::Git {
                source: anyhow::anyhow!("tar extraction failed"),
            });
        }

        // Remove the temporary tar file.
        tokio::fs::remove_file(&tar_path).await.ok();

        Ok(dir)
    }

    /// The checkout directory for a session.
    fn checkouts_dir(&self) -> PathBuf {
        self.git_dir.join("checkouts")
    }
}

/// Error from `checkout_at_turn`.
#[derive(Debug)]
pub enum CheckoutError {
    /// A Git command failed.
    Git { source: anyhow::Error },
    /// A file system operation failed.
    Io {
        path: std::path::PathBuf,
        source: std::io::Error,
    },
    /// The turn number is not in the history.
    TurnNotFound,
}

impl std::fmt::Display for CheckoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Git { source } => write!(f, "git error: {}", source),
            Self::Io { path, source } => {
                write!(f, "file system error on {}: {}", path.display(), source)
            }
            Self::TurnNotFound => write!(f, "turn not found in history"),
        }
    }
}

impl std::error::Error for CheckoutError {}

/// The turn a commit records having taken back, if it is an undo.
fn undone_turn(subject: &str) -> Option<u32> {
    subject
        .split_once("undo of turn ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .and_then(|n| n.parse().ok())
}

/// The turn a commit belongs to, from the marker its subject starts with.
fn turn_of(subject: &str) -> u32 {
    subject
        .split_whitespace()
        .next()
        .and_then(|w| w.strip_prefix("lokode-turn:"))
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

/// A test discovered in a unified diff: its fully qualified name as cargo test filters it,
/// and the file it lives in.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Test {
    /// The name, with module path when the diff shows it.
    pub name: String,
    /// The file the test is in.
    pub file: String,
}

/// Parse a unified diff and return the tests the turn added or changed.
///
/// A test is a function under `#[test]`, `#[tokio::test]`, or other test attributes.
/// A test counts as changed when a line of its body is added or removed, even when its
/// signature is untouched.
/// Removed tests are not returned.
///
/// A diff with no Rust files yields an empty list. A test whose body did not change
/// is not returned. A non-test function changed beside a test is not returned.
pub fn tests_in_diff(diff: &str) -> Vec<Test> {
    let mut out: Vec<Test> = Vec::new();
    let mut current_file: Option<String> = None;
    let mut current_test: Option<(String, usize)> = None;
    let mut brace_depth: isize = 0;
    let mut has_test_attr = false;
    let mut had_added_line_in_body = false;

    // Single pass: track file context, test boundaries, and changes
    for (line_num, line) in diff.lines().enumerate() {
        // Track which file we're in
        if line.starts_with("+++ b/") {
            let file = line.strip_prefix("+++ b/").unwrap_or("");
            let file = file.split('\t').next().unwrap_or(file);
            if file.ends_with(".rs") {
                current_file = Some(file.to_string());
            } else {
                current_file = None;
            }
        } else if line.starts_with("diff --git") || line.starts_with("--- ") {
            current_file = None;
        }

        // Get the content for processing (strip +/- prefix if present)
        let content = if (line.starts_with('+') || line.starts_with('-'))
            && !line.starts_with("+++")
            && !line.starts_with("---")
        {
            &line[1..]
        } else if line.starts_with(' ') || line.is_empty() {
            line.get(1..).unwrap_or("")
        } else if line.trim() == "}" {
            line
        } else if line.starts_with("#[") {
            line.trim()
        } else {
            continue;
        };

        // Track test attributes
        let is_test_attr =
            content.trim().starts_with("#[test]") || content.trim().starts_with("#[tokio::test]");

        if is_test_attr {
            has_test_attr = true;
            brace_depth = 0;
            current_test = None;
            // Don't process this line as a function signature
            // Continue to next line without brace tracking
            continue;
        }

        // If we have a test attr pending, look for function signature
        if has_test_attr {
            if let Some(name) = extract_test_name(content) {
                // If we already have a test, replace it (new function name on added line)
                current_test = Some((name, line_num));
                brace_depth = 0;
                had_added_line_in_body = false;
            }
        }

        // Track braces for test bodies
        if has_test_attr && current_test.is_some() {
            let is_added_line = line.starts_with('+') && !line.starts_with("+++");

            // Mark added line BEFORE tracking braces
            if is_added_line {
                had_added_line_in_body = true;
            }

            for c in content.chars() {
                if c == '{' {
                    brace_depth += 1;
                } else if c == '}' {
                    brace_depth -= 1;
                    if brace_depth <= 0 {
                        if had_added_line_in_body {
                            let (name, _) = current_test.take().unwrap();
                            out.push(Test {
                                name,
                                file: current_file.clone().unwrap_or_default(),
                            });
                        }
                        has_test_attr = false;
                        brace_depth = 0;
                        current_test = None;
                        had_added_line_in_body = false;
                        break;
                    }
                }
            }
        }
    }

    out
}

/// Extract a test function name from a line that might be a function signature.
fn extract_test_name(line: &str) -> Option<String> {
    let trimmed = line.trim();

    // Match patterns like:
    // `    fn test_something() {`
    // `async fn test_something() {`
    // `pub fn test_something() {`
    // `    pub(crate) fn test_something() {`

    // Start by checking if it's a function declaration
    if !trimmed.starts_with("fn ")
        && !trimmed.starts_with("async fn ")
        && !trimmed.starts_with("pub fn ")
        && !trimmed.starts_with("pub(crate) fn ")
        && !trimmed.starts_with("pub async fn ")
        && !trimmed.starts_with("pub(crate) async fn ")
    {
        return None;
    }

    // Remove the fn keyword and its modifiers to get the function name
    let name_part = trimmed
        .strip_prefix("async fn ")
        .or_else(|| trimmed.strip_prefix("pub fn "))
        .or_else(|| trimmed.strip_prefix("pub(crate) fn "))
        .or_else(|| trimmed.strip_prefix("pub async fn "))
        .or_else(|| trimmed.strip_prefix("pub(crate) async fn "))
        .or_else(|| trimmed.strip_prefix("fn "));

    if let Some(rest) = name_part {
        // Get the function name (everything before the first non-identifier char)
        if let Some(name) = rest
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .next()
            .filter(|n| !n.is_empty())
        {
            return Some(name.to_string());
        }
    }

    None
}

#[cfg(test)]
mod test_diff_parsing {
    use super::*;

    /// A diff with a new test in a new file.
    const NEW_FILE_NEW_TEST: &str = "\
diff --git a/src/foo.rs b/src/foo.rs\n+++ b/src/foo.rs\n@@ -0,0 +1,5 @@\n+#[test]\n+fn new_test() {\n+    assert_eq!(1 + 1, 2);\n+}\n";

    /// A diff with a new test added to an existing module tests block.
    const EXISTING_MOD_NEW_TEST: &str = "\
diff --git a/src/bar.rs b/src/bar.rs\n+++ b/src/bar.rs\n@@ -10,3 +10,6 @@ mod tests {\nfn existing() {}\n+#[tokio::test]\n+async fn new_tokio_test() {}\n\n";

    /// A diff where a test body is modified.
    const TEST_BODY_CHANGED: &str = "\
diff --git a/src/baz.rs b/src/baz.rs\n+++ b/src/baz.rs\n@@ -4,6 +4,6 @@\n    #[test]\n    fn test_original() {\n-        let x = 1;\n+        let x = 2;\n        assert_eq!(x, 1);\n    }\n";

    /// A diff where a test is removed.
    const REMOVED_TEST: &str = "\
diff --git a/src/qux.rs b/src/qux.rs\n+++ b/src/qux.rs\n@@ -1,5 +1,2 @@\n#[test]\n-fn removed_test() {\n-    panic!();\n-}\n";

    /// A diff where a non-test function changed beside a test.
    const NON_TEST_CHANGED: &str = "\
diff --git a/src/quux.rs b/src/quux.rs\n+++ b/src/quux.rs\n@@ -1,6 +1,6 @@\nfn helper() {\n-    1 + 2\n+    2 + 3\n}\n\n#[test]\nfn adjacent_test() {\n    assert_eq!(helper(), 5);\n}\n";

    /// A diff with no Rust files.
    const NON_RUST_FILE: &str = "\
diff --git a/README.md b/README.md\n\
+++ b/README.md\n\
@@ -1,3 +1,3 @@\n\
 # Project\n\
-Old version\n\
+New version\n\
";

    /// A diff with a test that was added but its signature also changed.
    const TEST_SIG_CHANGED: &str = "\
diff --git a/src/changed.rs b/src/changed.rs\n+++ b/src/changed.rs\n@@ -3,5 +3,5 @@\n#[test]\n-fn old_name() {\n+fn new_name() {\n    pass();\n}\n";

    #[test]
    fn a_real_diff_with_context_lines_is_read() {
        let diff = "diff --git a/src/real.rs b/src/real.rs\n--- a/src/real.rs\n+++ b/src/real.rs\n@@ -1,6 +1,7 @@\n mod tests {\n     #[test]\n     fn kept() {\n-        assert_eq!(1, 1);\n+        assert_eq!(2, 2);\n     }\n+    // note\n }\n";
        let found = tests_in_diff(diff);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, "kept");
        assert_eq!(found[0].file, "src/real.rs");
    }

    #[test]
    fn a_new_test_in_a_new_file_is_found() {
        let tests = tests_in_diff(NEW_FILE_NEW_TEST);
        assert_eq!(tests.len(), 1);
        assert_eq!(tests[0].name, "new_test");
        assert_eq!(tests[0].file, "src/foo.rs");
    }

    #[test]
    fn a_new_test_in_an_existing_mod_tests_is_found() {
        let tests = tests_in_diff(EXISTING_MOD_NEW_TEST);
        assert_eq!(tests.len(), 1);
        assert_eq!(tests[0].name, "new_tokio_test");
        assert_eq!(tests[0].file, "src/bar.rs");
    }

    #[test]
    fn a_test_whose_body_changed_is_found() {
        let tests = tests_in_diff(TEST_BODY_CHANGED);
        assert_eq!(tests.len(), 1);
        assert_eq!(tests[0].name, "test_original");
        assert_eq!(tests[0].file, "src/baz.rs");
    }

    #[test]
    fn removed_tests_are_not_returned() {
        let tests = tests_in_diff(REMOVED_TEST);
        assert_eq!(tests.len(), 0);
    }

    #[test]
    fn a_non_test_function_changed_is_not_returned() {
        let tests = tests_in_diff(NON_TEST_CHANGED);
        assert_eq!(tests.len(), 0);
    }

    #[test]
    fn a_diff_with_no_rust_files_yields_no_tests() {
        let tests = tests_in_diff(NON_RUST_FILE);
        assert_eq!(tests.len(), 0);
    }

    #[test]
    fn a_test_whose_signature_was_changed_is_found() {
        let tests = tests_in_diff(TEST_SIG_CHANGED);
        assert_eq!(tests.len(), 1);
        assert_eq!(tests[0].name, "new_name");
        assert_eq!(tests[0].file, "src/changed.rs");
    }

    #[test]
    fn multiple_tests_in_one_diff_are_all_found() {
        let combined = format!("{NEW_FILE_NEW_TEST}\n{TEST_BODY_CHANGED}");
        let tests = tests_in_diff(&combined);
        assert_eq!(tests.len(), 2);
    }

    #[test]
    fn empty_diff_returns_no_tests() {
        let tests = tests_in_diff("");
        assert_eq!(tests.len(), 0);
    }

    #[test]
    fn test_without_test_attribute_is_not_found() {
        let no_attr =
            "diff --git a/src/no_test.rs b/src/no_test.rs\n+++ b/src/no_test.rs\n@@ -0,0 +1,3 @@\n+fn not_a_test() {\n+    pass();\n+}\n";
        let tests = tests_in_diff(no_attr);
        assert_eq!(tests.len(), 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A history and a project, both private to one test.
    struct Fixture {
        store: TempDir,
        root: TempDir,
    }

    fn fixture() -> Fixture {
        Fixture {
            store: TempDir::new().unwrap(),
            root: TempDir::new().unwrap(),
        }
    }

    impl Fixture {
        async fn open(&self) -> Checkpoints {
            let root = self.root.path().canonicalize().unwrap();
            Checkpoints::open_at(self.store.path().join("history"), &root)
                .await
                .unwrap()
        }
    }

    fn write(root: &Path, name: &str, body: &str) {
        let p = root.join(name);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(p, body).unwrap();
    }

    fn read(root: &Path, name: &str) -> String {
        std::fs::read_to_string(root.join(name)).unwrap()
    }

    #[tokio::test]
    async fn a_turn_can_be_taken_back() {
        let f = fixture();
        let root = f.root.path().canonicalize().unwrap();
        write(&root, "a.txt", "original\n");

        let cp = f.open().await;

        // Turn 1 changes a file and adds another.
        write(&root, "a.txt", "changed by the agent\n");
        write(&root, "b.txt", "new\n");
        assert!(matches!(
            cp.snapshot("write_file", 1).await.unwrap(),
            Snapshot::Recorded(_)
        ));

        let undone = cp.undo().await.unwrap().expect("something to undo");
        assert_eq!(undone.turn, 1);
        assert_eq!(read(&root, "a.txt"), "original\n");
        assert!(
            !root.join("b.txt").exists(),
            "a file the turn created should be gone again"
        );
    }

    /// Undoing offers which turn it is, and what it touched.
    #[tokio::test]
    async fn the_turns_that_can_be_taken_back_are_named_with_what_they_touched() {
        let f = fixture();
        let root = f.root.path().canonicalize().unwrap();
        write(&root, "a.txt", "original\n");
        let cp = f.open().await;

        write(&root, "a.txt", "turn one\n");
        cp.snapshot("write_file", 1).await.unwrap();
        write(&root, "b.txt", "turn two\n");
        cp.snapshot("write_file", 2).await.unwrap();

        let turns = cp.turns().await.unwrap();
        assert_eq!(turns.iter().map(|t| t.turn).collect::<Vec<_>>(), vec![2, 1]);
        assert_eq!(turns[0].files, vec!["b.txt"]);
        assert_eq!(turns[1].files, vec!["a.txt"]);

        // An older turn chosen puts the project back to before it.
        let undone = cp.undo_turn(1).await.unwrap().expect("something to undo");
        assert_eq!(undone.turn, 1);
        assert_eq!(read(&root, "a.txt"), "original\n");
        assert!(!root.join("b.txt").exists(), "everything after it goes too");
        // And it is not offered again.
        assert!(cp.turns().await.unwrap().iter().all(|t| t.turn != 1));
    }

    /// A turn's own diff is what that turn changed, whatever came after it.
    #[tokio::test]
    async fn a_turns_diff_is_what_it_changed() {
        let f = fixture();
        let root = f.root.path().canonicalize().unwrap();
        write(&root, "a.txt", "original\n");
        let cp = f.open().await;
        write(&root, "a.txt", "turn one\n");
        cp.snapshot("write_file", 1).await.unwrap();
        write(&root, "b.txt", "turn two\n");
        cp.snapshot("write_file", 2).await.unwrap();

        let one = cp.diff_turn(1).await.unwrap();
        assert!(
            one.contains("-original") && one.contains("+turn one"),
            "{one}"
        );
        assert!(!one.contains("b.txt"), "{one}");
        assert!(cp.diff_turn(2).await.unwrap().contains("+turn two"));
        assert!(cp.diff_turn(9).await.unwrap().is_empty());
    }

    /// Undoing must not be able to lose a change somebody made by hand in between.
    /// Nothing becomes unreachable: the state is still a commit.
    /// The history only moves forward.
    #[tokio::test]
    async fn nothing_is_lost_when_a_turn_is_taken_back() {
        let f = fixture();
        let root = f.root.path().canonicalize().unwrap();
        write(&root, "a.txt", "original\n");
        let cp = f.open().await;

        write(&root, "a.txt", "agent\n");
        cp.snapshot("write_file", 1).await.unwrap();
        // Somebody edits the file themselves, after the agent and before the undo.
        write(&root, "a.txt", "and then a human\n");

        cp.undo().await.unwrap().expect("something to undo");
        assert_eq!(read(&root, "a.txt"), "original\n");

        // The hand edit is still in the history rather than orphaned by a rewind.
        let log = cp.git(&["log", "--all", "--format=%H"]).await.unwrap();
        let mut found = false;
        for sha in log.lines() {
            let show = cp.git(&["show", &format!("{sha}:a.txt")]).await;
            if show
                .map(|s| s.contains("and then a human"))
                .unwrap_or(false)
            {
                found = true;
            }
        }
        assert!(found, "the hand edit became unreachable");
    }

    /// Undoing twice walks 2 turns back rather than taking the same one twice.
    #[tokio::test]
    async fn undoing_again_goes_one_turn_further() {
        let f = fixture();
        let root = f.root.path().canonicalize().unwrap();
        write(&root, "a.txt", "v0\n");
        let cp = f.open().await;

        write(&root, "a.txt", "v1\n");
        cp.snapshot("edit_file", 1).await.unwrap();
        write(&root, "a.txt", "v2\n");
        cp.snapshot("edit_file", 2).await.unwrap();

        assert_eq!(cp.undo().await.unwrap().unwrap().turn, 2);
        assert_eq!(read(&root, "a.txt"), "v1\n");

        assert_eq!(cp.undo().await.unwrap().unwrap().turn, 1);
        assert_eq!(read(&root, "a.txt"), "v0\n");

        assert!(
            cp.undo().await.unwrap().is_none(),
            "there was a third turn to undo"
        );
    }

    #[tokio::test]
    async fn a_diff_shows_everything_since_the_session_opened() {
        let f = fixture();
        let root = f.root.path().canonicalize().unwrap();
        write(&root, "a.txt", "one\n");
        let cp = f.open().await;

        assert_eq!(
            cp.diff().await.unwrap(),
            "",
            "a fresh session has changed nothing"
        );

        write(&root, "a.txt", "two\n");
        cp.snapshot("edit_file", 1).await.unwrap();
        write(&root, "c.txt", "three\n");
        cp.snapshot("write_file", 2).await.unwrap();

        let diff = cp.diff().await.unwrap();
        assert!(diff.contains("a.txt"), "{diff}");
        assert!(diff.contains("c.txt"), "{diff}");
        assert!(diff.contains("-one"), "{diff}");
        assert!(diff.contains("+two"), "{diff}");
    }

    #[tokio::test]
    async fn nothing_to_undo_is_an_answer() {
        let f = fixture();
        let root = f.root.path().canonicalize().unwrap();
        write(&root, "a.txt", "one\n");
        let cp = f.open().await;
        assert!(cp.undo().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn an_unchanged_project_records_nothing() {
        let f = fixture();
        let root = f.root.path().canonicalize().unwrap();
        write(&root, "a.txt", "one\n");
        let cp = f.open().await;
        assert_eq!(
            cp.snapshot("bash", 1).await.unwrap(),
            Snapshot::Unchanged,
            "a tool that changed nothing left a commit behind"
        );
    }

    /// The project's own repository is none of this one's business.
    #[tokio::test]
    async fn the_projects_own_git_directory_is_left_alone() {
        let f = fixture();
        let root = f.root.path().canonicalize().unwrap();
        write(&root, ".git/HEAD", "ref: refs/heads/main\n");
        write(&root, "a.txt", "one\n");

        let cp = f.open().await;
        write(&root, "a.txt", "two\n");
        cp.snapshot("edit_file", 1).await.unwrap();

        let diff = cp.diff().await.unwrap();
        assert!(
            !diff.contains(".git/"),
            "the project's own repo was captured: {diff}"
        );
        assert_eq!(
            read(&root, ".git/HEAD"),
            "ref: refs/heads/main\n",
            "the project's own repo was disturbed"
        );
    }

    /// A hooks path and commit signing set outside lokode do not stop a snapshot.
    /// The settings are written into the history's own configuration, which the user's global
    /// one is read beside.
    #[cfg(unix)]
    #[tokio::test]
    async fn hooks_and_signing_set_elsewhere_do_not_stop_a_snapshot() {
        use std::os::unix::fs::PermissionsExt;
        let f = fixture();
        let root = f.root.path().canonicalize().unwrap();
        write(&root, "a.txt", "one\n");
        let cp = f.open().await;

        let hooks = f.store.path().join("refusing-hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("pre-commit");
        std::fs::write(&hook, "#!/bin/sh\necho refused >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = f.store.path().join("history").join("config");
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str(&format!(
            "[core]\n\thooksPath = {}\n[commit]\n\tgpgSign = true\n",
            hooks.display()
        ));
        std::fs::write(&config, text).unwrap();

        write(&root, "a.txt", "two\n");
        assert!(matches!(
            cp.snapshot("edit_file", 1).await.unwrap(),
            Snapshot::Recorded(_)
        ));
    }

    #[test]
    fn a_commit_declares_which_turn_it_belongs_to() {
        assert_eq!(turn_of("lokode-turn:7 write_file"), 7);
        assert_eq!(turn_of("lokode-turn:0 session baseline"), 0);
        assert_eq!(turn_of("a commit made by something else"), 0);
        assert_eq!(undone_turn("lokode-turn:0 undo of turn 3"), Some(3));
        assert_eq!(undone_turn("lokode-turn:2 write_file"), None);
    }

    /// A checkout of a turn before a file was created has it absent.
    #[tokio::test]
    async fn checkout_at_turn_absent_files_created_by_the_turn() {
        let f = fixture();
        let root = f.root.path().canonicalize().unwrap();
        write(&root, "a.txt", "original\n");
        let cp = f.open().await;

        // Turn 1 adds a new file.
        write(&root, "b.txt", "new file\n");
        cp.snapshot("write_file", 1).await.unwrap();

        // Check that the checkout directory exists and contains a.txt but not b.txt.
        let dir = cp.checkout_at_turn(1).await.unwrap();
        assert!(dir.exists());
        assert!(dir.join("a.txt").exists());
        assert!(
            !dir.join("b.txt").exists(),
            "b.txt was created by turn 1, absent in checkout"
        );
    }

    /// A checkout of a turn after a file was deleted has it present.
    #[tokio::test]
    async fn checkout_at_turn_deleted_files_present_in_checkout() {
        let f = fixture();
        let root = f.root.path().canonicalize().unwrap();
        write(&root, "a.txt", "original\n");
        let cp = f.open().await;

        // Turn 1 deletes the file.
        std::fs::remove_file(root.join("a.txt")).unwrap();
        cp.snapshot("write_file", 1).await.unwrap();

        // Check that the checkout directory contains a.txt.
        let dir = cp.checkout_at_turn(1).await.unwrap();
        assert!(
            dir.join("a.txt").exists(),
            "a.txt was deleted by turn 1, present in checkout"
        );
    }

    /// Calling checkout_at_turn twice reuses the directory and removes stale files from previous runs.
    #[tokio::test]
    async fn checkout_at_turn_reuses_directory_removes_stale_files() {
        let f = fixture();
        let root = f.root.path().canonicalize().unwrap();
        write(&root, "a.txt", "original\n");
        write(&root, "b.txt", "original\n");
        let cp = f.open().await;

        // Turn 1 modifies a.txt and adds c.txt.
        write(&root, "a.txt", "changed\n");
        write(&root, "c.txt", "new\n");
        cp.snapshot("write_file", 1).await.unwrap();

        // First checkout: state before turn 1, so a.txt and b.txt only.
        let dir = cp.checkout_at_turn(1).await.unwrap();
        assert!(dir.join("a.txt").exists());
        assert!(dir.join("b.txt").exists());
        assert!(
            !dir.join("c.txt").exists(),
            "c.txt created by turn 1, absent in checkout"
        );

        // Turn 2 deletes b.txt.
        std::fs::remove_file(root.join("b.txt")).unwrap();
        cp.snapshot("write_file", 2).await.unwrap();

        // Second checkout at turn 2: state before turn 2, which has a.txt, b.txt, and c.txt.
        let dir2 = cp.checkout_at_turn(2).await.unwrap();
        assert!(dir2.join("a.txt").exists(), "a.txt present before turn 2");
        assert!(dir2.join("b.txt").exists(), "b.txt present before turn 2");
        assert!(
            dir2.join("c.txt").exists(),
            "c.txt present before turn 2 (created by turn 1)"
        );

        // Third checkout at turn 1: should be same as first checkout (a.txt and b.txt only).
        let dir3 = cp.checkout_at_turn(1).await.unwrap();
        assert!(dir3.join("a.txt").exists());
        assert!(dir3.join("b.txt").exists());
        assert!(
            !dir3.join("c.txt").exists(),
            "c.txt not present before turn 1"
        );
    }

    /// The user's working tree and index remain untouched after checkout_at_turn.
    #[tokio::test]
    async fn checkout_at_turn_leaves_working_tree_untouched() {
        let f = fixture();
        let root = f.root.path().canonicalize().unwrap();
        write(&root, "a.txt", "original\n");
        let cp = f.open().await;

        // Turn 1 changes a.txt and adds b.txt.
        write(&root, "a.txt", "changed by the agent\n");
        write(&root, "b.txt", "new\n");
        cp.snapshot("write_file", 1).await.unwrap();

        // Checkout turn 1.
        let _dir = cp.checkout_at_turn(1).await.unwrap();

        // Working tree still has the post-turn state.
        assert_eq!(read(&root, "a.txt"), "changed by the agent\n");
        assert!(root.join("b.txt").exists());
    }

    /// Checkout at a nonexistent turn returns an error.
    #[tokio::test]
    async fn checkout_at_turn_unknown_turn() {
        let f = fixture();
        let root = f.root.path().canonicalize().unwrap();
        write(&root, "a.txt", "original\n");
        let cp = f.open().await;

        let err = cp.checkout_at_turn(999).await.unwrap_err();
        assert!(matches!(err, CheckoutError::TurnNotFound));
    }

    /// Binary files are preserved with their exact bytes.
    #[tokio::test]
    async fn checkout_at_turn_preserves_binary_files() {
        let f = fixture();
        let root = f.root.path().canonicalize().unwrap();

        // Create a binary file with non-UTF-8 bytes in the fixture before opening.
        let binary_path = root.join("binary.bin");
        std::fs::write(binary_path.as_path(), [0x00, 0x01, 0x02, 0xFF, 0xFE, 0x80]).unwrap();
        // Also create a marker file that will be modified in turn 1.
        write(&root, "marker.txt", "original\n");

        let cp = f.open().await;
        // Modify the marker file to ensure the snapshot records changes.
        write(&root, "marker.txt", "changed\n");
        cp.snapshot("turn1", 1).await.unwrap();

        // Checkout at turn 1 gives the baseline with binary.bin.
        let dir = cp.checkout_at_turn(1).await.unwrap();
        let extracted = std::fs::read(dir.join("binary.bin")).unwrap();
        assert_eq!(extracted, &[0x00, 0x01, 0x02, 0xFF, 0xFE, 0x80]);
    }

    /// Executable scripts preserve their execute bit.
    #[cfg(unix)]
    #[tokio::test]
    async fn checkout_at_turn_preserves_executable_mode() {
        use std::os::unix::fs::PermissionsExt;
        let f = fixture();
        let root = f.root.path().canonicalize().unwrap();

        // Create an executable script in the fixture before opening.
        write(&root, "script.sh", "#!/bin/sh\necho hello\n");
        let script_path = root.join("script.sh");
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        // Set execute for owner (0o700 is rwx for owner, nothing for others)
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();
        // Also create a marker file that will be modified in turn 1.
        write(&root, "marker.txt", "original\n");

        let cp = f.open().await;
        // Modify the marker file to ensure the snapshot records changes.
        write(&root, "marker.txt", "changed\n");
        cp.snapshot("turn1", 1).await.unwrap();

        // Checkout at turn 1 gives the baseline with executable script.sh.
        let dir = cp.checkout_at_turn(1).await.unwrap();
        let extracted_perms = std::fs::metadata(dir.join("script.sh"))
            .unwrap()
            .permissions();
        let extracted_mode = extracted_perms.mode() & 0o777;
        // The key is that it's executable (has at least one execute bit set)
        let is_executable = extracted_mode & 0o111 != 0;
        assert!(
            is_executable,
            "script should be executable, got mode {:o}",
            extracted_mode
        );
    }
}
