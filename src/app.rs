use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use anyhow::Result;

use crate::ui;

/// Which recorded session to pick up.
#[derive(Debug, Clone)]
pub enum Resume {
    Id(String),
    /// The most recent one recorded against this root.
    Latest,
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    /// `None` when the model is to come from the session being resumed.
    pub model: Option<String>,
    pub root: PathBuf,
    pub backend_url: String,
    /// Which API the backend speaks, already settled against the URL.
    pub backend_kind: crate::config::BackendKind,
    /// Sent with every backend request, including any `Authorization` resolved from the
    /// environment or a config file.
    pub headers: Vec<(String, String)>,
    pub grammar_enabled: bool,
    pub max_steps: usize,
    /// Whether the step limit was stated.
    /// A stated limit stops a turn at its value.
    /// Otherwise a turn ends by its progress, and the limit is the number of steps it is
    /// expected to take.
    pub max_steps_was_set: bool,
    pub context_tokens: usize,
    pub max_answer_tokens: usize,
    /// Whether the most tokens of one answer was stated.
    /// Otherwise an answer may take the room the prompt leaves in the window.
    pub max_answer_tokens_was_set: bool,
    /// Hosts `web_fetch` may reach even though they resolve to a private address.
    pub allow_hosts: HashSet<String>,
    /// Whether to record this session to disk.
    pub transcripts: bool,
    pub resume: Option<Resume>,
    pub tool_protocol: ProtocolChoice,
    /// How much a reasoning model is asked to think, sent with every request of a turn.
    pub effort: crate::config::Effort,
    /// Things worth telling the user at startup, shown once the screen exists.
    pub warnings: Vec<String>,
    /// Tool servers to start, by name.
    pub mcp_servers: BTreeMap<String, crate::config::McpServer>,
    /// The language servers this session may start.
    pub lsp: crate::lsp::Languages,
    /// What each named model needs, when it differs from the defaults.
    pub models: BTreeMap<String, crate::config::ModelSection>,
    /// Whether the session starts able to change things.
    pub mode: crate::agent::agent_loop::Mode,
    /// Whether the session starts writing without asking.
    pub accept_writes: bool,
    /// How many delegated turns run at once.
    pub parallel_delegates: usize,
    /// How many levels of agents may hand work on.
    pub delegate_depth: usize,
    /// The agents a turn can hand work to.
    pub agents: Vec<crate::agent::agents::AgentSpec>,
    /// The other backends an agent can run on, by name.
    pub backends: BTreeMap<String, crate::config::NamedBackend>,
    /// What is settled in advance about approvals.
    pub policy: crate::sandbox::policy::Policy,
    /// Commands to run at the edges of a tool call and a turn.
    pub hooks: crate::config::HooksSection,
    /// Which model does which kind of work.
    pub roles: crate::agent::roles::Roles,
    /// Whether to hold the next model ready behind other work.
    pub preload: bool,
    /// Whether the window was stated rather than left to be found out.
    pub context_was_set: bool,
    /// Whether to spend an idle card guessing the next read while the model thinks.
    pub speculate: bool,
    /// Whether to look into the project while nobody is waiting.
    pub discover: bool,
    /// Whether this run is driven by a script rather than by a person at a screen.
    pub headless: bool,
    /// What confines the commands the agent runs, or `None` to leave them unconfined.
    pub sandbox: Option<crate::sandbox::confine::Sandbox>,
    /// Whether the screen follows a session of a `lokode serve` rather than one of its own.
    pub remote: bool,
    /// The resolved web search configuration, if configured.
    pub web_search: Option<crate::tools::web_search::SearchConfig>,
}

/// How tools should be asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ProtocolChoice {
    /// Try the server's own tool-calling, and drop to the envelope if it refuses.
    Auto,
    /// Insist on the server's tool-calling.
    Native,
    /// A single JSON object per turn, constrained by a generated grammar.
    /// Needs nothing from the server beyond a completion.
    Envelope,
}

pub async fn run(cfg: AppConfig) -> Result<()> {
    ui::run(cfg).await
}
