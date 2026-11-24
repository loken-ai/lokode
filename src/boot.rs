//! Assembling an agent from settings.
//!
//! The same work whether an interface or a script is going to drive it.
//! It builds the registry, resolves which session this is, decides how tools will be asked for,
//! and wires the pieces together.
//! Each entry point calls it, so the tool list is declared in 1 place.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::agent::agent_loop::{Agent, AgentConfig};
use crate::agent::protocol::ToolProtocol;
use crate::agent::session::Session;
use crate::agent::transcript::{self, Record, Transcript};
use crate::app::{AppConfig, ProtocolChoice, Resume};
use crate::backend::client::BackendClient;
use crate::checkpoint::Checkpoints;
use crate::lsp::LspPool;
use crate::sandbox::approval::{self, ApprovalReceiver, SessionApprovals};
use crate::tools::registry::{Registry, ToolCtx};

/// An agent and the handles somebody has to hold while it runs.
pub struct Booted {
    pub agent: Agent,
    pub lsp: Arc<LspPool>,
    /// Approval prompts the tools raise.
    /// Somebody has to answer these or the agent waits.
    pub approval_rx: ApprovalReceiver,
    /// Cancelled to bring everything down.
    /// Each turn's token is a child of it.
    pub shutdown: CancellationToken,
    /// The transcript writer, to be awaited before the process exits.
    /// Otherwise the last records never reach the disk.
    pub recorder: Option<JoinHandle<()>>,
    pub session_id: String,
    pub model: String,
    /// What reading the standing instructions, and settling on a model, had to say.
    pub instruction_notes: Vec<String>,
    pub protocol: ToolProtocol,
    /// What the sessions started later read, once something has settled it.
    pub protocol_cell: crate::agent::protocol::SharedProtocol,
    /// What came back from a resumed session, for putting it on screen.
    pub restored: Vec<crate::backend::wire::Message>,
    /// Whether the window the backend serves is still to be found out.
    /// That happens once there is a screen to say it on.
    pub find_window: bool,
    /// The change history, if one could be opened.
    /// What has been agreed to for this session.
    /// The interface can set a standing decision as well as the prompt.
    pub session_approvals: Arc<SessionApprovals>,
    pub checkpoints: Option<Arc<Checkpoints>>,
    /// Why there is no history, when there is not one.
    pub checkpoint_error: Option<String>,
    /// The tool servers that were started, and anything worth saying about them.
    pub mcp: crate::mcp::Loaded,
    /// The servers as the session holds them, a server started again included.
    pub mcp_clients: crate::mcp::Clients,
    /// Hands the agent a line the user typed while a turn was running.
    pub steer: tokio::sync::mpsc::Sender<String>,
    /// Every tool this session can call, named and described, built-ins and the servers'.
    pub tools: Vec<String>,
    /// The task list the model keeps, for the interface to draw.
    pub tasks: Arc<crate::tools::plan::TaskList>,
    /// What is known about this project and what is still to be looked into.
    /// Shared with the background worker, so a session sees what it learns.
    pub digest: Arc<tokio::sync::Mutex<crate::agent::digest::Digest>>,
    /// Answers one question about the project while nobody is waiting.
    /// `None` when the configuration turned it off.
    pub discovery: Option<Arc<crate::agent::background::Discovery>>,
    /// Lines the tools are printing as they print them.
    pub live: tokio::sync::mpsc::Receiver<crate::tools::registry::LiveOutput>,
    /// The forms the tool servers put to the person.
    /// Nothing is sent on it in a run driven by a script, where the servers are declined.
    pub questions: tokio::sync::mpsc::Receiver<crate::mcp::host::Question>,
}

pub async fn boot(cfg: &AppConfig) -> Result<Booted> {
    let tasks = Arc::new(crate::tools::plan::TaskList::default());
    let ((mut registry, lsp), _) =
        build_registry_with(cfg.root.clone(), tasks.clone(), cfg.lsp.clone());
    // The project's servers start reading it now, while the session opens.
    lsp.warm();
    // Register web search tool if configured.
    if let Some(config) = &cfg.web_search {
        registry.register(crate::tools::web_search::WebSearch {
            config: config.clone(),
        });
    }
    // Third-party tools go in after the built-ins.
    // A server cannot take a name the agent already relies on.
    // What answers the servers' questions is set once the backend is known below.
    let mcp_host: crate::mcp::host::SharedHost = Default::default();
    let mcp = crate::mcp::load(&cfg.mcp_servers, &mut registry, &cfg.root, &mcp_host).await;
    let mcp_clients = crate::mcp::Servers::new(mcp.clients.clone(), mcp_host.clone());
    // The skills, offered by name and loaded when the model needs one.
    let (skills, skill_warnings) = crate::tools::skill::load(&crate::tools::skill::dirs(&cfg.root));
    if let Some(tool) = crate::tools::skill::LoadSkill::new(skills) {
        registry.register(tool);
    }
    // What the agents a turn hands work to choose their tools from.
    // The delegation itself is registered later, so an agent cannot delegate again.
    let registry_for_delegation = Arc::new(registry.clone());
    let registry = Arc::new(registry);
    // Registered last, because it hands work to a session built like this one.
    // The delegation is added to the shared registry below, once the backend is known.
    let (approval_tx, approval_rx) = approval::channel();
    let shutdown = CancellationToken::new();

    let auto_used = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // Small on purpose.
    // What a screen cannot keep up with is dropped instead of queued.
    let (live_tx, live_rx) = tokio::sync::mpsc::channel(64);
    // A script decides by its policy alone, so agreements kept from a person's sessions
    // are not its to use.
    let session_approvals = Arc::new(if cfg.headless {
        SessionApprovals::new()
    } else {
        SessionApprovals::kept_for(&cfg.root)
    });
    let mut sandbox = cfg.sandbox.clone();
    let mut sandbox_notes = Vec::new();
    if let Some(s) = sandbox.as_mut() {
        crate::config::start_egress(
            s,
            Arc::new(cfg.allow_hosts.clone()),
            session_approvals.journal(),
            &mut sandbox_notes,
        )
        .await;
    }
    let mut ctx = ToolCtx {
        editor: None,
        claims: Default::default(),
        holder: None,
        works: Default::default(),
        asked: Default::default(),
        notify: Arc::new(cfg.hooks.notification.clone()),
        policy: Arc::new(cfg.policy.clone()),
        auto_used: auto_used.clone(),
        honour_allow: !cfg.headless,
        // A script reads the result, and a person watches the build.
        // Only the second wants it a line at a time.
        live: (!cfg.headless).then(|| live_tx.clone()),
        call: None,
        root: cfg.root.clone(),
        approval: approval_tx,
        session_approvals: session_approvals.clone(),
        max_output_chars: crate::agent::session::tool_output_chars(
            cfg.context_tokens,
            cfg.max_answer_tokens,
        ),
        // Set from the session's budget at the start of each step.
        step_share_chars: crate::agent::session::tool_output_chars(
            cfg.context_tokens,
            cfg.max_answer_tokens,
        ),
        // Replaced with the turn's own token at the start of each turn.
        // This stands in for the window before the first one arrives.
        cancel: shutdown.child_token(),
        http: crate::tools::registry::tool_http_client()?,
        allow_hosts: Arc::new(cfg.allow_hosts.clone()),
        known: Default::default(),
        tail: Default::default(),
        sandbox: sandbox.map(Arc::new),
        planning: cfg.mode == crate::agent::agent_loop::Mode::Plan,
        sees_images: false,
    };

    let earlier = open_session(cfg)?;
    let backend = provider_for(cfg)?;
    // Nothing has to name a model.
    // The order is: what was asked for, what the session was last using, what the
    // configuration remembers.
    // Failing all that, the backend is asked.
    // A backend that serves exactly one leaves nothing to choose.
    let mut model_notes = Vec::new();
    let model = match cfg.model.clone().or_else(|| {
        earlier
            .as_ref()
            .map(|e| e.model.clone())
            .filter(|m| !m.is_empty())
    }) {
        Some(m) => m,
        None => match backend.models().await {
            Ok(models) if models.len() == 1 => {
                let only = models.into_iter().next().unwrap_or_default();
                model_notes.push(format!(
                    "no model was named; the backend serves only {only}"
                ));
                only
            }
            // An interface can ask, and a script cannot.
            // The headless path refuses an unset model instead of guessing at one of several.
            Ok(models) if !models.is_empty() => {
                model_notes.push(format!(
                    "no model is set: /model to choose one of {}",
                    models.join(", ")
                ));
                String::new()
            }
            Ok(_) => {
                model_notes.push(
                    "no model is set and the backend lists none: name one with /model".into(),
                );
                String::new()
            }
            Err(e) => {
                model_notes.push(format!(
                    "no model is set and the backend does not say what it serves ({e:#}); \
                     name one with /model"
                ));
                String::new()
            }
        },
    };

    // `auto` starts native and drops to the envelope the first time a backend refuses it.
    // The agent makes that decision once and keeps it.
    let protocol = match cfg.tool_protocol {
        ProtocolChoice::Envelope => ToolProtocol::Envelope,
        ProtocolChoice::Auto | ProtocolChoice::Native => ToolProtocol::Native,
    };
    let protocol_cell = crate::agent::protocol::SharedProtocol::new(protocol);
    // A window belongs to a model.
    // The one named for this session takes what the configuration says it needs.
    // The default applies only when the configuration says nothing.
    let per_model = cfg.models.get(&model);
    let context_tokens = per_model
        .and_then(|m| m.context_tokens)
        .unwrap_or(cfg.context_tokens);
    // What the backend actually offers, when nobody has said.
    // A window guessed too small wastes the window that is there.
    // A window guessed too large sends prompts the server cuts.
    //
    // Found out after the interface is on screen.
    // Asking a cold server what window it serves means holding the model ready first.
    // None of this runs until there is a screen to say it on.
    let find_window = !cfg.context_was_set && per_model.and_then(|m| m.context_tokens).is_none();
    let stated_answer_tokens = per_model.and_then(|m| m.max_answer_tokens).or(cfg
        .max_answer_tokens_was_set
        .then_some(cfg.max_answer_tokens));
    let asked_answer_tokens = stated_answer_tokens.unwrap_or(cfg.max_answer_tokens);
    // The reserve comes out of the window before anything else is budgeted.
    // A window that cannot afford the configured answer gets a shorter one.
    // The client is left with something to read with.
    let max_answer_tokens =
        crate::agent::session::answer_reserve(context_tokens, asked_answer_tokens);
    if stated_answer_tokens.is_some() && max_answer_tokens != asked_answer_tokens {
        model_notes.push(format!(
            "the window is {context_tokens} tokens, so the answer is capped at \
             {max_answer_tokens} rather than {asked_answer_tokens}"
        ));
    }

    // A tool result is only large relative to the window it lands in.
    // The ceiling follows the model's window, not the default.
    ctx.max_output_chars =
        crate::agent::session::tool_output_chars(context_tokens, max_answer_tokens);

    // What earlier sessions worked out about this project, and the questions they did not
    // get to.
    // Both outlive the process.
    let mut digest = crate::agent::digest::Digest::open(crate::paths::state_dir(), &cfg.root);
    if digest.is_empty() && digest.questions.is_empty() {
        for question in crate::agent::background::opening_questions() {
            digest.ask(&question);
        }
        digest.save();
    }

    // Bounded against this window.
    // What could not be sent is said, not silently dropped.
    let (instructions, notes) = crate::config::load_instructions(
        &cfg.root,
        crate::agent::session::instruction_chars(context_tokens, max_answer_tokens),
    );
    // A resumed session comes back in the mode it was in, with its task list.
    let mode = match &earlier {
        Some(e) if e.planning => crate::agent::agent_loop::Mode::Plan,
        Some(_) => crate::agent::agent_loop::Mode::Act,
        None => cfg.mode,
    };
    if let Some(e) = &earlier {
        tasks.set(e.tasks.clone()).await;
    }
    ctx.planning = mode == crate::agent::agent_loop::Mode::Plan;
    // The standing instructions a person wrote, then what the background work has found out.
    // The findings come in a paragraph.
    let learned = digest.preamble(crate::agent::digest::MAX_PREAMBLE_CHARS);
    let instructions = match (instructions, learned) {
        (Some(i), Some(l)) => Some(format!("{i}\n\nWhat earlier sessions found out here:\n{l}")),
        (Some(i), None) => Some(i),
        (None, Some(l)) => Some(format!("What earlier sessions found out here:\n{l}")),
        (None, None) => None,
    };
    // And the shape of the tree.
    // A model told nothing about the project asks for a file to be pasted in.
    let instructions = match crate::agent::layout::preamble(&cfg.root) {
        Some(map) => Some(match instructions {
            Some(i) => format!("{i}\n\n{map}"),
            None => map,
        }),
        None => instructions,
    };
    let system = Agent::build_system_prompt(&registry, protocol, mode, instructions.as_deref());
    let mut session = Session::new(system, context_tokens, max_answer_tokens);
    let restored = earlier
        .as_ref()
        .map(|e| e.messages.clone())
        .unwrap_or_default();

    let mut recorder = None;
    let session_id = match earlier {
        Some(e) => {
            // Appends to the file it came from instead of starting a new one.
            // A resumed session stays one story.
            let (transcript, writer) = Transcript::create(session_path(&e.id)?)?;
            recorder = Some(writer);
            session = session.with_transcript(transcript, e.id.clone());
            session.restore(e.messages);
            e.id
        }
        None if cfg.transcripts => {
            let id = session.id.clone();
            let (transcript, writer) = Transcript::create(session_path(&id)?)?;
            recorder = Some(writer);
            transcript.append(Record::Meta {
                id: id.clone(),
                root: cfg.root.clone(),
                model: model.clone(),
                started_at: transcript::now_secs(),
            });
            if mode == crate::agent::agent_loop::Mode::Plan {
                transcript.append(Record::Mode { planning: true });
            }
            session = session.with_transcript(transcript, id.clone());
            id
        }
        None => session.id.clone(),
    };

    tracing::info!(
        session = %session_id,
        model = %model,
        root = %cfg.root.display(),
        protocol = protocol.label(),
        restored_messages = restored.len(),
        "session ready"
    );

    // A history of what the agent changes, so a turn can be shown or taken back.
    // Not fatal if it cannot be opened, for instance when git is missing.
    // The user is told when it cannot be opened.
    let (checkpoints, checkpoint_error) = match Checkpoints::open(&session_id, &cfg.root).await {
        Ok(cp) => (Some(Arc::new(cp)), None),
        Err(e) => {
            tracing::warn!(why = %format!("{e:#}"), "checkpoints unavailable");
            (None, Some(format!("{e:#}")))
        }
    };

    // Read before the registry is handed to the agent, which takes it.
    let tools: Vec<String> = {
        let mut rows: Vec<String> = registry
            .iter()
            .map(|(name, tool)| {
                // A tool from a server carries its server in its name.
                // That is the only place the difference is recorded.
                let from = match name.split_once("__") {
                    Some((server, _)) => format!(" (from {server})"),
                    None => String::new(),
                };
                format!("{name}{from}: {}", tool.description())
            })
            .collect();
        rows.sort();
        rows
    };
    // A turn of its own, with its own window.
    // It serves work whose search would otherwise fill this one.
    let mut registry = Arc::try_unwrap(registry).unwrap_or_else(|shared| (*shared).clone());
    let role_or_session = |role| {
        cfg.roles
            .get(role)
            .map(str::to_string)
            .unwrap_or_else(|| model.clone())
    };
    // What the person types while a turn runs, and what agents working in the background
    // answer.
    // Both reach the session at its next step.
    let (steer_tx, steer_rx) = tokio::sync::mpsc::channel::<String>(8);
    let mut backends = std::collections::HashMap::new();
    for (name, b) in &cfg.backends {
        match provider(b.kind, &b.url, &b.headers) {
            Ok(p) => {
                backends.insert(name.clone(), p);
            }
            Err(e) => model_notes.push(format!("the backend {name} cannot be used: {e:#}")),
        }
    }
    let delegation = Arc::new(crate::tools::delegate::Delegation {
        backend: backend.clone(),
        backends,
        registry: registry_for_delegation.clone(),
        agents: cfg.agents.clone(),
        search_model: role_or_session(crate::agent::roles::Role::Search),
        edit_model: role_or_session(crate::agent::roles::Role::Edit),
        roles: cfg.roles.clone(),
        models: cfg.models.clone(),
        context_tokens,
        max_answer_tokens,
        answer_by_room: stated_answer_tokens.is_none(),
        protocol: protocol_cell.clone(),
        grammar_enabled: cfg.grammar_enabled,
        effort: cfg.effort,
        max_steps: cfg.max_steps,
        slots: Arc::new(tokio::sync::Semaphore::new(cfg.parallel_delegates.max(1))),
        parallel: cfg.parallel_delegates.max(1),
        hooks: cfg.hooks.clone(),
        lsp: Some(lsp.clone()),
        answers: Some(steer_tx.clone()),
        depth: cfg.delegate_depth.max(1),
        works: ctx.works.clone(),
    });
    let (questions_tx, questions_rx) = tokio::sync::mpsc::channel(4);
    let _ = mcp_host.set(crate::mcp::host::Host {
        approval: ctx.approval.clone(),
        session_approvals: session_approvals.clone(),
        backend: backend.clone(),
        model: model.clone(),
        max_tokens: u32::try_from(max_answer_tokens).unwrap_or(u32::MAX),
        questions: (!cfg.headless).then_some(questions_tx),
    });
    model_notes.extend(delegation.unknown());
    model_notes.extend(skill_warnings);
    model_notes.extend(sandbox_notes);
    // What an agent did in its own copy is taken, or left, by the session.
    registry.register(crate::tools::worktree::TakeWork::new(
        delegation.works.clone(),
        Some(crate::tools::worktree::Reviewer {
            backend: backend.clone(),
            model: cfg
                .roles
                .get(crate::agent::roles::Role::Review)
                .map(str::to_string)
                .unwrap_or_else(|| model.clone()),
            session: session_id.clone(),
        }),
    ));
    registry.register(crate::tools::delegate::Delegate::new(delegation));
    let registry = Arc::new(registry);

    let digest = Arc::new(tokio::sync::Mutex::new(digest));
    // Its own client, and the tools that read.
    // A background turn that cannot read the project cannot find anything out about it.
    // None of the tools changes anything or asks the user anything.
    let discovery = cfg
        .discover
        .then(|| -> Result<Arc<crate::agent::background::Discovery>> {
            Ok(Arc::new(crate::agent::background::Discovery {
                backend: background_provider(cfg)?,
                registry: Arc::new(
                    registry_for_delegation.read_only(crate::tools::delegate::NEVER),
                ),
                ctx: ctx.clone(),
                model: cfg
                    .roles
                    .get(crate::agent::roles::Role::Search)
                    .map(str::to_string)
                    .unwrap_or_else(|| model.clone()),
                protocol: protocol_cell.clone(),
                context_tokens,
                max_answer_tokens,
                answer_by_room: stated_answer_tokens.is_none(),
                effort: cfg.effort,
                digest: digest.clone(),
                stalls: Default::default(),
            }))
        })
        .transpose()?;

    let mut agent = Agent {
        this_turn: Default::default(),
        repairs: crate::agent::repairs::Repairs::open(crate::paths::state_dir(), &cfg.root),
        background: background_provider(cfg).ok(),
        checked_this_step: Default::default(),
        check: Default::default(),
        nudged: false,
        native_tools_shown: false,
        window_in_use: context_tokens,
        learn_window: find_window,
        learned_window: None,
        window_asked_for: None,
        barren: Default::default(),
        failures: Default::default(),
        from_guess: Default::default(),
        repeats: Default::default(),
        before_plan: None,
        // What this project has taught about each model, from the writes that did and did
        // not check out.
        // Kept beside the state, never in the repository.
        history: crate::agent::history::ModelHistory::open(crate::paths::state_dir(), &cfg.root),
        escalated_from: None,
        clean_steps: 0,
        warming: Default::default(),
        spend: Default::default(),
        steps: Vec::new(),
        lsp: Some(lsp.clone()),
        steer: steer_rx,
        backend,
        registry,
        session,
        cfg: AgentConfig {
            model: model.clone(),
            mode,
            // Only worth doing against a server whose weights are near.
            // A hosted endpoint has nothing to warm and would bill the attempt.
            preload: cfg.preload && crate::config::backend_is_nearby(&cfg.backend_url),
            guess_with: guess_model(cfg, &model),
            roles: cfg.roles.clone(),
            hooks: cfg.hooks.clone(),
            remember_model_in: crate::config::user_config_path(),
            context_tokens: cfg.context_tokens,
            models: cfg.models.clone(),
            instructions,
            grammar_enabled: cfg.grammar_enabled,
            effort: cfg.effort,
            max_steps: cfg.max_steps,
            max_answer_tokens: cfg.max_answer_tokens,
            answer_by_room: !cfg.max_answer_tokens_was_set,
            protocol,
            allow_fallback: cfg.tool_protocol == ProtocolChoice::Auto,
            shared_protocol: Some(protocol_cell.clone()),
            delegated: false,
            steps_by_progress: !cfg.max_steps_was_set,
        },
        ctx,
        checkpoints: checkpoints.clone(),
        tasks: Some(tasks.clone()),
        mcp: mcp_clients.clone(),
        turn: 0,
    };

    // Learn whether the model takes images.
    agent.learn_vision().await;

    Ok(Booted {
        session_approvals,
        protocol_cell,
        agent,
        lsp,
        approval_rx,
        shutdown,
        recorder,
        session_id,
        model,
        instruction_notes: [notes, model_notes].concat(),
        protocol,
        restored,
        find_window,
        checkpoints,
        checkpoint_error,
        mcp,
        mcp_clients,
        steer: steer_tx,
        tools,
        tasks,
        digest,
        discovery,
        live: live_rx,
        questions: questions_rx,
    })
}

/// Which model guesses the next read, or `None` for a session that does not guess.
///
/// Only against a backend on this machine or this network.
/// A hosted endpoint bills for a guess the same as for an answer.
/// The model is the one the project names for searching, or the one already answering.
/// The guess is sent once the step's answer has begun to arrive.
fn guess_model(cfg: &AppConfig, answering: &str) -> Option<String> {
    if !cfg.speculate || !crate::config::backend_is_nearby(&cfg.backend_url) {
        return None;
    }
    Some(
        cfg.roles
            .get(crate::agent::roles::Role::Search)
            .unwrap_or(answering)
            .to_string(),
    )
}

/// A second client for the work beside the turn, with the configured headers.
fn background_provider(cfg: &AppConfig) -> Result<Arc<dyn crate::backend::provider::Provider>> {
    if cfg.backend_kind == crate::config::BackendKind::Anthropic {
        return provider_for(cfg);
    }
    Ok(Arc::new(BackendClient::with_headers(
        cfg.backend_url.clone(),
        &cfg.headers,
    )))
}

/// Build the client for whichever API the backend speaks.
///
/// The credential is resolved the same way for both: environment, then a named variable,
/// then a private file.
/// Only where it is put on the wire differs.
/// The OpenAI-compatible family sends `Authorization: Bearer`.
/// Anthropic sends `x-api-key`.
fn provider_for(cfg: &AppConfig) -> Result<Arc<dyn crate::backend::provider::Provider>> {
    provider(cfg.backend_kind, &cfg.backend_url, &cfg.headers)
}

/// The client for a backend at `url` that speaks `kind`, sending `headers`.
fn provider(
    kind: crate::config::BackendKind,
    url: &str,
    headers: &[(String, String)],
) -> Result<Arc<dyn crate::backend::provider::Provider>> {
    match kind {
        crate::config::BackendKind::Anthropic => {
            let key = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                .map(|(_, v)| v.trim_start_matches("Bearer ").to_string())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "the Anthropic API needs a key: set LOKODE_API_KEY, or name a variable \
                         with `api-key-env` in the configuration"
                    )
                })?;
            Ok(Arc::new(crate::backend::anthropic::AnthropicProvider::new(
                url.to_string(),
                &key,
            )?))
        }
        // `auto` is settled against the URL before it reaches here.
        _ => Ok(Arc::new(BackendClient::with_headers(
            url.to_string(),
            headers,
        ))),
    }
}

/// The tools, and the language-server pool some of them share.
pub fn build_registry(root: PathBuf) -> (Registry, Arc<LspPool>) {
    build_registry_with(
        root,
        Arc::new(crate::tools::plan::TaskList::default()),
        crate::lsp::Languages::builtin(),
    )
    .0
}

/// [`build_registry`], keeping the task list the interface has to draw.
pub fn build_registry_with(
    root: PathBuf,
    tasks: Arc<crate::tools::plan::TaskList>,
    languages: crate::lsp::Languages,
) -> ((Registry, Arc<LspPool>), Arc<crate::tools::plan::TaskList>) {
    use crate::tools::{
        bash::Bash,
        fs_read::{Glob, ListDir, ReadFile},
        fs_write::{ApplyPatch, EditFile, EditLines, WriteFile},
        lsp::{LspAt, LspDiagnostics, LspSymbols},
        run_tests::RunTests,
        search::Grep,
        web_fetch::WebFetch,
    };

    let mut reg = Registry::new();
    reg.register(ReadFile);
    reg.register(ListDir);
    reg.register(Glob);
    reg.register(Grep);
    reg.register(WriteFile);
    reg.register(EditFile);
    reg.register(EditLines);
    reg.register(crate::tools::plan::UpdatePlan {
        tasks: tasks.clone(),
    });
    reg.register(crate::tools::plan::SubmitPlan {
        tasks: tasks.clone(),
    });
    reg.register(ApplyPatch);
    reg.register(Bash);
    reg.register(crate::tools::background::ProcessOutput);
    reg.register(crate::tools::background::ProcessStop);
    reg.register(RunTests);
    reg.register(WebFetch);
    // The language-server tools are registered only where a server can answer for the project.
    // Otherwise they cost the model a tool list and calls that fail.
    let pool = LspPool::with(root, languages);
    if !pool.available().is_empty() {
        reg.register(LspDiagnostics { pool: pool.clone() });
        for tool in LspAt::all(&pool) {
            reg.register(tool);
        }
        reg.register(LspSymbols { pool: pool.clone() });
    }
    ((reg, pool), tasks)
}

/// Find the session being resumed, if one was asked for.
fn open_session(cfg: &AppConfig) -> Result<Option<transcript::Replay>> {
    let Some(which) = &cfg.resume else {
        return Ok(None);
    };
    let dir = crate::paths::sessions_dir()
        .ok_or_else(|| anyhow::anyhow!("no home directory, so no sessions to resume"))?;
    let path = match which {
        Resume::Id(id) => dir.join(format!("{id}.jsonl")),
        Resume::Latest => transcript::latest_for_root(&dir, &cfg.root)
            .ok_or_else(|| anyhow::anyhow!("no recorded session for {}", cfg.root.display()))?,
    };
    if !path.exists() {
        anyhow::bail!("no session at {}", path.display());
    }
    Ok(Some(transcript::replay(&path)?))
}

fn session_path(id: &str) -> Result<PathBuf> {
    Ok(crate::paths::sessions_dir()
        .ok_or_else(|| anyhow::anyhow!("no home directory to record a session in"))?
        .join(format!("{id}.jsonl")))
}
