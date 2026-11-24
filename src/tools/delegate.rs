//! Handing a self-contained piece of work to a session of its own.
//!
//! The delegated work has a window of its own.
//!
//! What comes back is a summary, never the sub-session's history.
//! The caller's window holds the answer and not the search.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::tools::registry::{Registry, Tool, ToolCtx, ToolOutput};

/// Numbers the agents left running in the background, for the screen to tell apart.
static BACKGROUND: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Everything a delegated turn needs to be built, kept from the session that owns it.
///
/// Held as a builder rather than as an `Agent`.
/// A sub-session is made and dropped per call, so no history is shared.
#[derive(Clone)]
pub struct Delegation {
    pub backend: Arc<dyn crate::backend::provider::Provider>,
    /// The other backends an agent can run on, by their name in `[backends]`.
    pub backends: std::collections::HashMap<String, Arc<dyn crate::backend::provider::Provider>>,
    /// The session's tools, without the delegation.
    /// Each agent gets its share of them.
    pub registry: Arc<Registry>,
    pub agents: Vec<crate::agent::agents::AgentSpec>,
    /// The model of an agent that names none and changes nothing: the search role, or the
    /// session's model.
    pub search_model: String,
    /// The model of an agent that names none and may change things: the edit role, or the
    /// session's model.
    pub edit_model: String,
    pub roles: crate::agent::roles::Roles,
    /// What each named model needs, for the window of an agent's model.
    pub models: std::collections::BTreeMap<String, crate::config::ModelSection>,
    /// The window of a model the configuration says nothing about.
    pub context_tokens: usize,
    pub max_answer_tokens: usize,
    /// Whether an agent's answer may take the room its prompt leaves in the window.
    pub answer_by_room: bool,
    /// How much a reasoning model is asked to think, for the agents too.
    pub effort: crate::config::Effort,
    pub protocol: crate::agent::protocol::SharedProtocol,
    pub grammar_enabled: bool,
    /// The session's step limit, which no agent goes past.
    pub max_steps: usize,
    /// How many delegated turns run at once.
    /// The others wait for a place.
    pub slots: Arc<tokio::sync::Semaphore>,
    /// How many places there are.
    pub parallel: usize,
    /// The hooks an agent that may change things runs, as the session does.
    pub hooks: crate::config::HooksSection,
    /// The language servers that check what an agent writes.
    pub lsp: Option<Arc<crate::lsp::LspPool>>,
    /// Where the answer of an agent working in the background is handed to the session.
    pub answers: Option<tokio::sync::mpsc::Sender<String>>,
    /// How many levels of agents may be under this one, itself included.
    /// An agent that names `delegate` among its tools has it when there is a level under it.
    pub depth: usize,
    /// The work agents did in their own copies, waiting for the session to take it.
    pub works: crate::tools::worktree::Pending,
}

/// The tools a delegated session never has: the caller's task list and plan, and the
/// delegation.
pub const NEVER: &[&str] = &["update_plan", "submit_plan", "delegate"];

/// The steps of an agent that changes nothing and names no limit.
const READING_STEPS: usize = 8;

impl Delegation {
    /// The tools `spec` may use.
    fn tools_of(&self, spec: &crate::agent::agents::AgentSpec) -> Registry {
        match &spec.tools {
            None => self.registry.read_only(NEVER),
            Some(names) => {
                let mut out = Registry::new();
                for name in names.iter().filter(|n| !NEVER.contains(&n.as_str())) {
                    if let Some(tool) = self.registry.get(name) {
                        out.add(tool);
                    }
                }
                if self.depth > 1 && names.iter().any(|n| n == "delegate") {
                    out.register(Delegate::new(Arc::new(self.under())));
                }
                out
            }
        }
    }

    /// The delegation an agent hands work on with: one level less, and places of its own.
    /// An agent waiting on its own agents never holds the place they wait for.
    fn under(&self) -> Delegation {
        Delegation {
            depth: self.depth - 1,
            slots: Arc::new(tokio::sync::Semaphore::new(self.parallel.max(1))),
            ..self.clone()
        }
    }

    /// What the agents name that this session does not have, said once at startup.
    pub fn unknown(&self) -> Vec<String> {
        let mut out = Vec::new();
        for spec in &self.agents {
            match (&spec.backend, &spec.model) {
                (Some(b), _) if !self.backends.contains_key(b) => out.push(format!(
                    "the agent {} names the backend {b}, which [backends] does not have",
                    spec.name
                )),
                (Some(b), None) => out.push(format!(
                    "the agent {} runs on the backend {b} and names no model for it",
                    spec.name
                )),
                _ => {}
            }
            for name in spec.tools.iter().flatten() {
                if name == "delegate" && self.depth > 1 {
                    continue;
                }
                if self.registry.get(name).is_none() || NEVER.contains(&name.as_str()) {
                    out.push(format!(
                        "the agent {} names a tool it cannot have: {name}",
                        spec.name
                    ));
                }
            }
        }
        out
    }
}

pub struct Delegate {
    pub what: Arc<Delegation>,
    /// What the model reads about it, with the agents it can hand work to.
    description: String,
}

impl Delegate {
    pub fn new(what: Arc<Delegation>) -> Self {
        let agents: Vec<String> = what
            .agents
            .iter()
            .map(|a| format!("{} ({})", a.name, a.description))
            .collect();
        let description = format!(
            "Hand one self-contained task to an agent, in a session with its own context \
             window, and get back only its answer. Use it for a search that would read many \
             files, or for work an agent is named for. agent is one of: {}. Without agent, {}. \
             With background, the agent works while the turn goes on and its answer comes \
             later. A file it changes is its own until it answers.",
            agents.join("; "),
            crate::agent::agents::DEFAULT
        );
        Self { what, description }
    }

    /// Whether any of its agents may change something.
    fn any_writes(&self) -> bool {
        self.what
            .agents
            .iter()
            .any(|a| self.what.tools_of(a).iter().any(|(_, t)| t.mutates()))
    }
}

#[derive(Deserialize)]
struct Args {
    #[serde(default)]
    agent: Option<String>,
    task: String,
    #[serde(default)]
    background: bool,
}

#[async_trait]
impl Tool for Delegate {
    fn name(&self) -> &str {
        "delegate"
    }

    /// The sub-session's own tools ask for what they need.
    /// The call itself changes nothing and is not gated twice.
    fn mutates(&self) -> bool {
        false
    }

    /// What an agent wrote is recorded once the call ends, under the caller's turn.
    fn may_change(&self) -> bool {
        self.any_writes()
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn args_schema(&self) -> Value {
        let names: Vec<&str> = self.what.agents.iter().map(|a| a.name.as_str()).collect();
        json!({
            "type": "object",
            "properties": {
                "agent": {"type": "string", "enum": names},
                "task": {"type": "string"},
                "background": {"type": "boolean"}
            },
            "required": ["task"],
            "additionalProperties": false
        })
    }

    async fn run(&self, ctx: &ToolCtx, args: Value) -> Result<ToolOutput> {
        let a: Args = serde_json::from_value(args)?;
        if a.task.trim().is_empty() {
            return Ok(ToolOutput::err("say what to delegate"));
        }
        let w = &self.what;
        let name = a.agent.as_deref().unwrap_or(crate::agent::agents::DEFAULT);
        let Some(spec) = w.agents.iter().find(|s| s.name == name) else {
            let names: Vec<&str> = w.agents.iter().map(|s| s.name.as_str()).collect();
            return Ok(ToolOutput::err(format!(
                "there is no agent {name}; there is {}",
                names.join(", ")
            )));
        };
        // Its own backend when it names one, which it then needs a model for.
        // The way the session's backend takes tools is not that backend's, so it starts native.
        let (backend, protocol, elsewhere) = match &spec.backend {
            None => (w.backend.clone(), w.protocol.get(), false),
            Some(b) => match (w.backends.get(b), &spec.model) {
                (Some(p), Some(_)) => (
                    p.clone(),
                    crate::agent::protocol::ToolProtocol::Native,
                    true,
                ),
                (None, _) => {
                    return Ok(ToolOutput::err(format!(
                        "the agent {name} names the backend {b}, which [backends] does not have"
                    )))
                }
                (Some(_), None) => {
                    return Ok(ToolOutput::err(format!(
                        "the agent {name} runs on the backend {b} and names no model for it"
                    )))
                }
            },
        };
        let registry = Arc::new(w.tools_of(spec));
        let writes = registry.iter().any(|(_, t)| t.mutates());
        // A place among those that run at once, given up if the call is stopped first.
        let slot = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Ok(ToolOutput::err("interrupted by user")),
            slot = w.slots.clone().acquire_owned() => slot?,
        };
        let model = spec.model.clone().unwrap_or_else(|| match writes {
            true => w.edit_model.clone(),
            false => w.search_model.clone(),
        });
        let window = w
            .models
            .get(&model)
            .and_then(|m| m.context_tokens)
            .unwrap_or(w.context_tokens);
        let max_steps = spec
            .max_steps
            .unwrap_or(if writes { w.max_steps } else { READING_STEPS })
            .min(w.max_steps);
        // An agent that may change things changes nothing while its caller plans.
        let mode = match writes && !ctx.planning {
            true => crate::agent::agent_loop::Mode::Act,
            false => crate::agent::agent_loop::Mode::Plan,
        };
        let system = crate::agent::agent_loop::Agent::build_system_prompt(
            &registry,
            protocol,
            crate::agent::agent_loop::Mode::Act,
            Some(&spec.prompt),
        );
        let sub = crate::agent::agent_loop::Agent {
            this_turn: Default::default(),
            repairs: Default::default(),
            background: None,
            checked_this_step: Default::default(),
            check: Default::default(),
            nudged: false,
            native_tools_shown: false,
            window_in_use: 0,
            learn_window: false,
            learned_window: None,
            window_asked_for: None,
            barren: Default::default(),
            failures: Default::default(),
            from_guess: Default::default(),
            repeats: Default::default(),
            before_plan: None,
            history: Default::default(),
            escalated_from: None,
            clean_steps: 0,
            warming: Default::default(),
            spend: Default::default(),
            steps: Vec::new(),
            lsp: w.lsp.clone().filter(|_| writes),
            steer: tokio::sync::mpsc::channel(1).1,
            backend,
            registry,
            session: crate::agent::session::Session::new(system, window, w.max_answer_tokens),
            cfg: crate::agent::agent_loop::AgentConfig {
                model,
                // The sub-session is short and its model is already chosen.
                // Nothing after it is known, so there is nothing to hold ready.
                preload: false,
                guess_with: None,
                roles: w.roles.clone(),
                mode,
                hooks: w.hooks.clone(),
                instructions: None,
                remember_model_in: None,
                context_tokens: window,
                models: Default::default(),
                grammar_enabled: w.grammar_enabled,
                max_steps,
                max_answer_tokens: w.max_answer_tokens,
                answer_by_room: w.answer_by_room,
                effort: w.effort,
                protocol,
                // On a backend of its own, a refusal of native tools drops this session to
                // the envelope, as the main session's probe would have.
                allow_fallback: elsewhere,
                shared_protocol: None,
                delegated: true,
                steps_by_progress: false,
            },
            // The caller's context, so its approvals, its cancellation and its root are
            // the sub-session's too.
            // Its own count of what a policy granted, so its turn does not restart the caller's.
            ctx: crate::tools::registry::ToolCtx {
                auto_used: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                ..ctx.clone()
            },
            checkpoints: None,
            tasks: None,
            mcp: Default::default(),
            turn: 0,
        };

        let task = a.task.clone();
        if a.background {
            // A job of its own: the turn does not wait for it.
            // Stopping the turn does not stop it.
            // The screen lists it with what stops it.
            // Its answer is handed to the session when it comes.
            let stop = tokio_util::sync::CancellationToken::new();
            let id = BACKGROUND.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // An agent that changes files works in a copy of its own when the project is in git.
            // Elsewhere it writes in the project, holding what it writes.
            let copy = match (writes, crate::tools::worktree::home()) {
                (true, Some(home)) => {
                    match crate::tools::worktree::Work::make(&home, &ctx.root, id, name, &task)
                        .await
                    {
                        Ok(copy) => copy,
                        Err(e) => {
                            return Ok(ToolOutput::err(format!(
                                "no copy of the project could be made for {name}: {e:#}"
                            )))
                        }
                    }
                }
                _ => None,
            };
            let ctx = crate::tools::registry::ToolCtx {
                cancel: stop.clone(),
                holder: match &copy {
                    None if writes => Some((id, name.to_string())),
                    _ => None,
                },
                ..ctx.clone()
            };
            let mut sub = sub;
            sub.ctx.holder = ctx.holder.clone();
            sub.ctx.cancel = stop.clone();
            if let Some(copy) = &copy {
                // Its tools and its shell work in the copy, and may write there alone.
                sub.ctx.root = copy.root.clone();
                sub.ctx.sandbox = ctx.sandbox.as_ref().map(|s| {
                    let mut s = (**s).clone();
                    s.writable.retain(|w| !w.starts_with(&ctx.root));
                    s.writable.push(copy.dir.clone());
                    std::sync::Arc::new(s)
                });
                // The project's language servers read the project, not the copy.
                sub.lsp = None;
            }
            let short: String = task.chars().take(60).collect();
            ctx.left_running(
                self.name(),
                id,
                Some((format!("{name} in the background: {short}"), stop.clone())),
            )
            .await;
            let (answers, hooks, agent) = (w.answers.clone(), w.hooks.clone(), name.to_string());
            let works = w.works.clone();
            let asked_from = ctx.asked.lock().map(|a| a.len()).unwrap_or(0);
            tokio::spawn(async move {
                let _slot = slot;
                let out = finish(sub, task.clone(), agent.clone(), ctx.clone(), hooks).await;
                // What it changed is free again for the session and the other agents.
                ctx.claims.release(id);
                ctx.left_running("delegate", id, None).await;
                let answer = match stop.is_cancelled() {
                    true => "nothing: the user stopped it".to_string(),
                    false => out.content,
                };
                let said = match copy {
                    None => format!(
                        "The agent {agent}, started in the background on \"{task}\", answered:\n{answer}"
                    ),
                    // Stopped by the user: its work is not offered, and its copy stays.
                    Some(copy) if stop.is_cancelled() => format!(
                        "The agent {agent}, started in the background on \"{task}\", was \
                         stopped by the user. What it did stays in its copy, {}, and is not \
                         brought in.",
                        copy.dir.display()
                    ),
                    Some(copy) => match copy.patch().await {
                        Ok(patch) if patch.is_empty() => {
                            copy.remove().await;
                            format!(
                                "The agent {agent}, started in the background on \"{task}\", \
                                 answered:\n{answer}\n\nIt changed nothing."
                            )
                        }
                        _ => {
                            let mut copy = copy;
                            copy.answer = answer.clone();
                            copy.asked_from = asked_from;
                            let report = copy.report(&answer, ctx.max_output_chars).await;
                            if let Ok(mut w) = works.lock() {
                                w.insert(id, copy);
                            }
                            report
                        }
                    },
                };
                if let Some(tx) = answers {
                    let _ = tx.send(said).await;
                }
            });
            return Ok(ToolOutput::ok(format!(
                "The agent {name} works on it in the background. Its answer is handed to you \
                 when it is ready: go on with something else meanwhile."
            )));
        }
        Ok(finish(sub, task, name.to_string(), ctx.clone(), w.hooks.clone()).await)
    }
}

/// Run a delegated session on `task` and bring back its answer.
/// The result holds the files it changed, what the agent-end hooks said,
/// and a word when it did not finish.
async fn finish(
    mut sub: crate::agent::agent_loop::Agent,
    task: String,
    name: String,
    ctx: ToolCtx,
    hooks: crate::config::HooksSection,
) -> ToolOutput {
    // Each call the sub-session makes is shown as it is made, under this call's step.
    let cancel = ctx.cancel.clone();
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let shown = ctx.clone();
    let drain = tokio::spawn(async move {
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            use crate::agent::agent_loop::AgentEvent;
            use crate::tools::registry::SubEvent;
            let sub = match &event {
                AgentEvent::ToolCall {
                    id,
                    name,
                    args_pretty,
                } => Some(SubEvent::Called {
                    id: id.clone(),
                    name: name.clone(),
                    args: args_pretty.clone(),
                }),
                AgentEvent::ToolResult {
                    id,
                    output,
                    took,
                    origin,
                    ..
                } => Some(SubEvent::Settled {
                    id: id.clone(),
                    is_error: output.is_error,
                    body: output.content.clone(),
                    took: *took,
                    origin: *origin,
                }),
                AgentEvent::AssistantText(s) if !s.trim().is_empty() => {
                    Some(SubEvent::Answer(s.clone()))
                }
                _ => None,
            };
            if let Some(sub) = sub {
                shown.report("delegate", sub).await;
            }
            events.push(event);
        }
        events
    });
    let outcome = sub.run_user_turn(task.clone(), cancel, tx).await;
    let events = drain.await.unwrap_or_default();
    if let Err(e) = outcome {
        return ToolOutput::err(format!("the delegated turn failed: {e:#}"));
    }
    // The answer is what it said last with nothing called after it.
    // What it said before a call is narration.
    // It is returned as such when nothing came after.
    let mut answer = String::new();
    let mut called_after = false;
    let mut notices = Vec::new();
    for event in events {
        match event {
            crate::agent::agent_loop::AgentEvent::AssistantText(s) => {
                if !s.trim().is_empty() {
                    answer = s;
                    called_after = false;
                }
            }
            crate::agent::agent_loop::AgentEvent::ToolCall { .. } => called_after = true,
            crate::agent::agent_loop::AgentEvent::Notice(s) => notices.push(s),
            _ => {}
        }
    }
    if answer.trim().is_empty() {
        return ToolOutput::err(format!(
            "the delegated turn answered nothing{}",
            if notices.is_empty() {
                String::new()
            } else {
                format!(": {}", notices.join("; "))
            }
        ));
    }
    tracing::info!(
        steps = sub.spend.steps,
        answer_chars = answer.len(),
        "delegated turn finished"
    );
    // What it changed, in the words a write reports.
    // The caller counts the files as its own turn's.
    if !sub.this_turn.files.is_empty() {
        let changed: Vec<String> = sub
            .this_turn
            .files
            .iter()
            .map(|f| format!("edited {f}"))
            .collect();
        answer = format!("{answer}\n\nIt changed:\n{}", changed.join("\n"));
    }
    // What the agent-end hooks make of the answer goes with it.
    let rans = crate::agent::hooks::run_all(
        &hooks.agent_end,
        crate::agent::hooks::Event::AgentEnd,
        &ctx.root,
        None,
        json!({
            "event": "agent-end",
            "root": ctx.root,
            "agent": name,
            "task": task,
            "answer": answer,
        }),
    )
    .await;
    if let Some(text) = crate::agent::hooks::said(crate::agent::hooks::Event::AgentEnd, &rans) {
        answer = format!("{answer}\n\n{text}");
    }
    crate::sound::play(
        crate::sound::Event::AgentEnd,
        if called_after {
            crate::sound::Outcome::Error
        } else {
            crate::sound::Outcome::Success
        },
    );
    if called_after {
        return ToolOutput::ok(ctx.clamp(format!(
            "It did not finish{}. What it said last, which may be partial:\n{answer}",
            if notices.is_empty() {
                String::new()
            } else {
                format!(" ({})", notices.join("; "))
            }
        )));
    }
    ToolOutput::ok(ctx.clamp(answer))
}
