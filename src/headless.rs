//! One turn, no interface.
//!
//! It makes an agent usable from a git hook, a pipeline or a shell script.
//! There is nobody to answer an approval, so the policy is stated up front and stated narrowly.
//! The exit code has to mean something.

use std::io::Write;

use anyhow::Result;
use serde::Serialize;

use crate::agent::agent_loop::AgentEvent;
use crate::app::AppConfig;
use crate::boot;
use crate::sandbox::approval::ApprovalDecision;

/// What a run with nobody watching may agree to.
///
/// Read-only tools never prompt.
/// This governs only the tools that change something, run something or leave the machine.
/// The default refuses all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ApprovePolicy {
    /// Decline everything that would change anything.
    /// The agent can still read and search.
    None,
    /// Allow file writes, edits and patches.
    /// Not the shell, the test suite or the network.
    Edits,
    /// Allow everything, including running commands.
    All,
}

impl ApprovePolicy {
    fn decide(self, tool: &str) -> ApprovalDecision {
        let allowed = match self {
            ApprovePolicy::None => false,
            ApprovePolicy::Edits => {
                matches!(
                    tool,
                    "write_file" | "edit_file" | "edit_lines" | "apply_patch"
                )
            }
            ApprovePolicy::All => true,
        };
        if allowed {
            // `Once`, not `Always`.
            // Every call is judged against the policy on its own.
            // One approved write cannot widen into a standing agreement.
            ApprovalDecision::Once
        } else {
            ApprovalDecision::Deny(None)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum OutputFormat {
    Text,
    Json,
}

/// What the run did, for a caller that has to decide something from it.
#[derive(Debug, Serialize)]
struct Report {
    session: String,
    model: String,
    protocol: String,
    /// The model's last prose, which is the answer to the prompt.
    result: String,
    tool_calls: Vec<ToolRecord>,
    notices: Vec<String>,
    /// True when a tool was refused by the policy, so a caller can tell "it decided not to"
    /// from "it was not allowed to".
    blocked: bool,
    ok: bool,
    /// The energy the backend measured for the turn, when it measured any.
    #[serde(skip_serializing_if = "Option::is_none")]
    energy: Option<crate::backend::meter::Spent>,
}

#[derive(Debug, Serialize)]
struct ToolRecord {
    name: String,
    error: bool,
    output: String,
    /// What the check after a write came to, for a write.
    #[serde(skip_serializing_if = "Option::is_none")]
    check: Option<crate::lsp::check::Outcome>,
}

/// Exit codes, so a script can branch without parsing anything.
pub mod exit {
    /// The turn finished and the model stopped asking for tools.
    pub const OK: i32 = 0;
    /// The turn ran but something in it failed.
    /// That is a backend error or the step limit.
    pub const FAILED: i32 = 1;
    /// A tool was refused by the approval policy.
    pub const BLOCKED: i32 = 2;
}

pub async fn run(
    cfg: AppConfig,
    prompt: String,
    policy: ApprovePolicy,
    format: OutputFormat,
) -> Result<i32> {
    let boot::Booted {
        mut agent,
        lsp,
        mut approval_rx,
        shutdown,
        recorder,
        session_id,
        model,
        protocol,
        checkpoint_error,
        mut mcp,
        instruction_notes,
        ..
    } = boot::boot(&cfg).await?;

    let checkpoint_notice = checkpoint_error.as_ref().map(|why| {
        tracing::warn!(%why, "running without a change history");
        format!("no change history for this session: {why}")
    });

    let mut blocked = false;
    // Answering from the policy rather than from a person.
    // Every prompt is still raised and still recorded.
    // The log says what was asked and what the policy said to it.
    let (blocked_tx, mut blocked_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let approver = tokio::spawn(async move {
        while let Some(prompt) = approval_rx.recv().await {
            let decision = policy.decide(&prompt.req.tool);
            tracing::info!(
                tool = %prompt.req.tool,
                ?decision,
                summary = %prompt.req.summary,
                "headless approval"
            );
            if matches!(decision, ApprovalDecision::Deny(_)) {
                let _ = blocked_tx.send(prompt.req.tool.clone());
            }
            let _ = prompt.reply.send(decision);
        }
    });

    let (tx, mut rx) = tokio::sync::mpsc::channel::<AgentEvent>(128);
    // Asked before the turn rather than discovered during it.
    // A run with one prompt has no second chance.
    // A step spent finding out that the backend drops the tool definitions is a step of the budget.
    // Its answer is a fragment of a tool call presented as prose.
    // A positive answer is held too.
    // A later call that comes back as text is then taken for the model's slip.
    if cfg.tool_protocol == crate::app::ProtocolChoice::Auto {
        let found = crate::backend::probe::native_tools(
            agent.backend.clone(),
            &agent.cfg.model.clone(),
            shutdown.child_token(),
        )
        .await;
        if let Some(protocol) = found.protocol() {
            agent
                .control(crate::agent::agent_loop::Control::Protocol(protocol), &tx)
                .await;
        }
        if found == crate::backend::probe::NativeTools::Ignored {
            mcp.notices.push(
                "the backend accepts tool definitions and ignores them; tool calls travel as \
                 the JSON envelope"
                    .to_string(),
            );
        }
    }

    let cancel = shutdown.child_token();
    let driver = tokio::spawn(async move {
        let done = agent.run_user_turn(prompt, cancel, tx).await;
        agent.end_session().await;
        done
    });

    let mut report = Report {
        session: session_id,
        model,
        protocol: protocol.label().into(),
        result: String::new(),
        tool_calls: Vec::new(),
        notices: Vec::new(),
        blocked: false,
        ok: true,
        energy: None,
    };
    let text_output = format == OutputFormat::Text;

    // What settling the session decided: which window the backend offers, where the standing
    // instructions came from, what was capped.
    // The report carries these.
    // A caller can learn that its window was settled at something other than what it asked for.
    if let Some(notice) = checkpoint_notice {
        if text_output {
            eprintln!("· {notice}");
        }
        report.notices.push(notice);
    }

    for notice in &instruction_notes {
        tracing::info!(%notice, "settled");
        if text_output {
            eprintln!("· {notice}");
        }
        report.notices.push(notice.clone());
    }

    // Said before the turn rather than after it.
    // A tool server that would not start, or a tool that was refused, explains what the model then
    // failed to do.
    // It belongs in the report too, so a caller reading only JSON can see it.
    for notice in &mcp.notices {
        tracing::warn!(%notice, "mcp");
        if text_output {
            eprintln!("· {notice}");
        }
        report.notices.push(notice.clone());
    }

    while let Some(event) = rx.recv().await {
        match event {
            // Where the turn is, for somebody watching a pipeline.
            // It is narration, so it goes to stderr with the rest and never into the report.
            AgentEvent::Phase(phase) => {
                if text_output {
                    eprintln!("· {}", phase.label());
                }
            }
            // Deltas are the raw stream.
            // Under the envelope protocol that is a JSON object being typed out.
            // The prose is reported once it is known.
            AgentEvent::AssistantDelta(_) => {}
            // A scratchpad is not a result.
            // It goes to stderr with the rest of the narration under `text`.
            // It never goes into the report a caller parses.
            AgentEvent::Reasoning(s) => {
                if text_output {
                    eprint!("{s}");
                }
            }
            AgentEvent::AssistantText(s) => {
                if text_output && !s.trim().is_empty() {
                    println!("{s}");
                }
                report.result = s;
            }
            AgentEvent::ToolCall {
                name, args_pretty, ..
            } => {
                if text_output {
                    eprintln!("→ {name} {}", one_line(&args_pretty));
                }
            }
            AgentEvent::ToolResult { name, output, .. } => {
                if text_output {
                    eprintln!("← {name}{}", if output.is_error { " [error]" } else { "" });
                }
                report.tool_calls.push(ToolRecord {
                    name,
                    error: output.is_error,
                    check: crate::lsp::check::read(&output.content).map(|(o, _)| o),
                    output: output.for_person().to_string(),
                });
            }
            // A headless run has nobody typing.
            // This can only arrive from a caller that steered on purpose.
            // It is narrated like the rest.
            AgentEvent::Asked(_) | AgentEvent::Begun(_) => {}
            AgentEvent::Steered(s) => {
                if text_output {
                    eprintln!("» {}", one_line(&s));
                }
            }
            // What the backend turned out to do changes how the turn was run.
            // It belongs with the rest of what the run has to say for itself.
            //
            // A number for a status line nobody is watching.
            AgentEvent::Window(_)
            | AgentEvent::Rate(_)
            | AgentEvent::Background(_)
            | AgentEvent::Models(_)
            | AgentEvent::Mode(_) => {}
            AgentEvent::Protocol(protocol) => {
                report
                    .notices
                    .push(format!("tool calls travel as the {}", protocol.label()));
            }
            AgentEvent::Notice(s) => {
                if text_output {
                    eprintln!("· {s}");
                }
                if fails_the_run(&s) {
                    report.ok = false;
                }
                report.notices.push(s);
            }
            AgentEvent::Prefill { .. } | AgentEvent::Engine(_) => {}
            AgentEvent::Receipt(receipt) => {
                report.energy = receipt.energy;
                let line = receipt.describe();
                if text_output {
                    eprintln!("· {line}");
                }
                report.notices.push(line);
            }
            AgentEvent::TurnDone => break,
        }
    }

    while let Ok(tool) = blocked_rx.try_recv() {
        blocked = true;
        report
            .notices
            .push(format!("refused by --approve policy: {tool}"));
    }
    report.blocked = blocked;

    let turn = driver.await;
    if let Ok(Err(e)) = &turn {
        report.ok = false;
        report.notices.push(format!("agent error: {e:#}"));
    }
    if turn.is_err() {
        report.ok = false;
        report.notices.push("the agent task did not finish".into());
    }

    shutdown.cancel();
    approver.abort();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), lsp.shutdown()).await;
    for client in &mcp.clients {
        client.shutdown().await;
    }
    // The agent is finished, so the transcript is closed.
    // Waiting for the writer gets the last records onto disk before the process leaves.
    if let Some(recorder) = recorder {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), recorder).await;
    }

    let code = if !report.ok {
        exit::FAILED
    } else if report.blocked {
        exit::BLOCKED
    } else {
        exit::OK
    };

    if format == OutputFormat::Json {
        let mut out = std::io::stdout().lock();
        serde_json::to_writer_pretty(&mut out, &report)?;
        writeln!(out)?;
    }
    Ok(code)
}

/// Tool arguments on one line, for a progress line that is not the point.
fn one_line(s: &str) -> String {
    const WIDTH: usize = 120;
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.len() <= WIDTH {
        return flat;
    }
    // Cutting by byte count lands inside a character on anything but ASCII.
    // A `String` truncated there would be invalid.
    let cut = (0..=WIDTH)
        .rev()
        .find(|&i| flat.is_char_boundary(i))
        .unwrap_or(0);
    format!("{}…", &flat[..cut])
}

/// Whether a notice means the run did not do what was asked.
///
/// A turn the agent stopped and a backend error both reach the caller as notices.
fn fails_the_run(notice: &str) -> bool {
    notice.starts_with("stopped") || notice.contains("backend error")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every stop of a turn fails the run, a detected loop as much as a step limit.
    #[test]
    fn a_stopped_turn_fails_the_run() {
        assert!(fails_the_run(
            "stopped: read_file was called 5 times in a row with the same arguments."
        ));
        assert!(fails_the_run(
            "stopped: the answer kept repeating the same text."
        ));
        assert!(fails_the_run("stopped after 4 steps (max_steps)"));
        assert!(fails_the_run("backend error: connection refused"));
        assert!(!fails_the_run("tool calls travel as the native"));
    }

    #[test]
    fn refusing_everything_is_the_default_shape() {
        for tool in [
            "write_file",
            "bash",
            "web_fetch",
            "web_search",
            "run_tests",
            "apply_patch",
        ] {
            assert_eq!(
                ApprovePolicy::None.decide(tool),
                ApprovalDecision::Deny(None),
                "{tool} was allowed under --approve none"
            );
        }
    }

    /// A middle setting lets a hook rewrite files without letting it run commands or reach the
    /// network.
    #[test]
    fn edits_does_not_include_the_shell_or_the_network() {
        assert_eq!(
            ApprovePolicy::Edits.decide("write_file"),
            ApprovalDecision::Once
        );
        assert_eq!(
            ApprovePolicy::Edits.decide("edit_file"),
            ApprovalDecision::Once
        );
        assert_eq!(
            ApprovePolicy::Edits.decide("apply_patch"),
            ApprovalDecision::Once
        );
        for tool in ["bash", "run_tests", "web_fetch", "web_search"] {
            assert_eq!(
                ApprovePolicy::Edits.decide(tool),
                ApprovalDecision::Deny(None),
                "{tool} was allowed under --approve edits"
            );
        }
    }

    #[test]
    fn all_means_all() {
        for tool in ["write_file", "bash", "run_tests", "web_fetch", "web_search"] {
            assert_eq!(ApprovePolicy::All.decide(tool), ApprovalDecision::Once);
        }
    }

    /// Never `Always`.
    /// One approved call must not widen into a standing agreement made by nobody.
    #[test]
    fn a_policy_never_grants_a_standing_agreement() {
        for policy in [
            ApprovePolicy::None,
            ApprovePolicy::Edits,
            ApprovePolicy::All,
        ] {
            for tool in [
                "write_file",
                "bash",
                "run_tests",
                "web_fetch",
                "web_search",
                "edit_file",
            ] {
                assert_ne!(policy.decide(tool), ApprovalDecision::Always);
            }
        }
    }

    #[test]
    fn long_arguments_are_flattened_and_cut() {
        let out = one_line("{\n  \"path\": \"a.rs\"\n}");
        assert_eq!(out, "{ \"path\": \"a.rs\" }");
        assert!(one_line(&"x".repeat(400)).len() <= 124);
        // A multi-byte character must not be cut through.
        let wide = one_line(&"é".repeat(400));
        assert!(wide.ends_with('…'), "unexpected: {wide}");
    }
}
