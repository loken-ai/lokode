//! The Anthropic Messages API.
//!
//! Its wire format differs from the conversation the agent keeps internally.
//! 4 things do not line up, and each is translated here so that nothing above has to know:
//!
//! - The system prompt is a **top-level field**, not a message with a role.
//!   The system message stays at index 0 and is never dropped, which compaction relies on.
//!   The message is lifted out at render time.
//! - A tool result is a **content block inside a `user` message**, not a message with role
//!   `tool`.
//!   Consecutive results coalesce into one user message.
//!   Splitting them across several messages teaches the model to stop making parallel calls.
//! - Tool calls arrive as `tool_use` blocks whose arguments stream as `input_json_delta`
//!   fragments.
//!   The accumulator that reassembles OpenAI's fragments works here too.
//! - Streaming uses its own events: `content_block_start`, `content_block_delta` and
//!   `message_delta`.
//!   The stop reason and output-token count arrive on the last of those.
//!
//! Thinking blocks map onto the same `Reasoning` event as every other dialect.

use std::pin::Pin;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use eventsource_stream::Eventsource;
use futures::stream::{Stream, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::backend::client::{ChunkStream, StreamEvent};
use crate::backend::provider::{Capabilities, Provider, TurnRequest};
use crate::backend::wire::{FunctionDelta, ToolCallDelta, Usage};

/// The API revision this speaks.
/// Anthropic requires it on every request and treats its absence as an error.
const API_VERSION: &str = "2023-06-01";

pub struct AnthropicProvider {
    http: reqwest::Client,
    base: String,
    /// False once the server refused `output_config.effort`.
    effort_supported: std::sync::atomic::AtomicBool,
    /// The most tokens an answer of each model may take, as the server stated it in a refusal.
    answer_caps: std::sync::Mutex<std::collections::HashMap<String, u64>>,
}

/// The most tokens an answer may take, as a refusal of `max_tokens` states it.
///
/// The refusal reads `max_tokens: <asked> > <most>, which is the maximum allowed ...`.
fn stated_answer_cap(refusal: &str) -> Option<u64> {
    let (_, rest) = refusal.split_once("max_tokens: ")?;
    let (asked, rest) = rest.split_once(" > ")?;
    let most: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let (asked, most) = (asked.trim().parse::<u64>().ok()?, most.parse::<u64>().ok()?);
    (most > 0 && most < asked).then_some(most)
}

impl AnthropicProvider {
    /// Build a client that carries the credential on every request.
    ///
    /// The key goes in `x-api-key`, not `Authorization`.
    /// The header is marked sensitive, so nothing that formats the client can echo it.
    pub fn new(base: String, api_key: &str) -> Result<Self> {
        use reqwest::header::{HeaderMap, HeaderValue};
        let mut headers = HeaderMap::new();
        let mut key = HeaderValue::from_str(api_key).context("api key is not a valid header")?;
        key.set_sensitive(true);
        headers.insert("x-api-key", key);
        headers.insert("anthropic-version", HeaderValue::from_static(API_VERSION));
        Ok(Self {
            http: reqwest::Client::builder()
                // A silence, not a duration.
                // A stream the server keeps alive runs as long as it produces.
                // An answer that is not streamed is still bounded.
                .read_timeout(crate::backend::client::READ_TIMEOUT)
                .user_agent(concat!("lokode/", env!("CARGO_PKG_VERSION")))
                .default_headers(headers)
                .build()?,
            base,
            effort_supported: std::sync::atomic::AtomicBool::new(true),
            answer_caps: Default::default(),
        })
    }

    /// Post a request, without the effort level once the server has refused it.
    ///
    /// A 4xx whose body names `effort` or `output_config` is answered by asking again without
    /// the level, and the refusal is remembered for the requests after it.
    ///
    /// A 4xx that states the most tokens an answer of the model may take is answered by asking
    /// again for that many.
    /// The figure is kept for the model's requests after it.
    async fn post(&self, req: &TurnRequest, stream: bool) -> Result<reqwest::Response> {
        use std::sync::atomic::Ordering;
        loop {
            let mut body = render(req, stream);
            let cap = self
                .answer_caps
                .lock()
                .ok()
                .and_then(|caps| caps.get(&req.model).copied());
            let sent_tokens = cap.map_or(u64::from(req.max_tokens), |cap| {
                cap.min(u64::from(req.max_tokens))
            });
            body["max_tokens"] = sent_tokens.into();
            let supported = self.effort_supported.load(Ordering::Relaxed);
            let sent_effort = supported && body.get("output_config").is_some();
            if !supported {
                body.as_object_mut().map(|b| b.remove("output_config"));
            }
            let resp = self
                .http
                .post(self.url())
                .json(&body)
                .send()
                .await
                .context("POST /v1/messages")?;
            let status = resp.status();
            if status.is_success() {
                return Ok(resp);
            }
            let text = resp.text().await.unwrap_or_default();
            if sent_effort
                && status.is_client_error()
                && (text.contains("effort") || text.contains("output_config"))
            {
                tracing::warn!(%status, why = %text, "backend will not take effort; asking without it");
                self.effort_supported.store(false, Ordering::Relaxed);
                continue;
            }
            if status.is_client_error() {
                if let Some(most) = stated_answer_cap(&text).filter(|&most| most < sent_tokens) {
                    tracing::warn!(%status, most, "backend caps the answer; asking for that");
                    if let Ok(mut caps) = self.answer_caps.lock() {
                        caps.insert(req.model.clone(), most);
                        continue;
                    }
                }
            }
            return Err(anyhow!("anthropic {status}: {text}"));
        }
    }

    fn url(&self) -> String {
        format!("{}/v1/messages", self.base.trim_end_matches('/'))
    }
}

/// The content of a user or tool message: its text alone, or with its images a list of blocks.
fn content_of(m: &crate::backend::wire::Message) -> Value {
    if m.images.is_empty() {
        return m.content.clone().into();
    }
    let mut blocks = vec![json!({"type": "text", "text": m.content})];
    blocks.extend(m.images.iter().map(|img| {
        json!({
            "type": "image",
            "source": {"type": "base64", "media_type": img.media_type, "data": img.data},
        })
    }));
    Value::Array(blocks)
}

/// Turn the internal conversation into an Anthropic request body.
///
/// It is separate from the request so it can be tested without a server.
pub fn render(req: &TurnRequest, stream: bool) -> Value {
    let mut system: Option<String> = None;
    let mut messages: Vec<Value> = Vec::new();

    for m in &req.messages {
        match m.role.as_str() {
            // Lifted out of the history entirely: here it is a field, not a turn.
            "system" => {
                let existing = system.take().unwrap_or_default();
                system = Some(if existing.is_empty() {
                    m.content.clone()
                } else {
                    format!("{existing}\n\n{}", m.content)
                });
            }
            // A tool result belongs to the user turn, as a block.
            // Consecutive results join the message already being built.
            // Splitting them stops the model making parallel calls.
            "tool" => {
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": m.tool_call_id.clone().unwrap_or_default(),
                    "content": content_of(m),
                });
                match messages.last_mut() {
                    Some(last)
                        if last["role"] == "user"
                            && last["content"]
                                .as_array()
                                .map(|c| c.iter().all(|b| b["type"] == "tool_result"))
                                .unwrap_or(false) =>
                    {
                        last["content"].as_array_mut().unwrap().push(block);
                    }
                    _ => messages.push(json!({"role": "user", "content": [block]})),
                }
            }
            "assistant" => {
                let mut blocks: Vec<Value> = Vec::new();
                if !m.content.is_empty() {
                    blocks.push(json!({"type": "text", "text": m.content}));
                }
                for call in m.tool_calls.iter().flatten() {
                    // Arguments travel as an object here, not the JSON string OpenAI uses.
                    // Unparseable arguments were repaired or refused upstream.
                    // Arguments still broken are sent as an empty object.
                    // One bad call does not fail the whole turn.
                    let input: Value = serde_json::from_str(&call.function.arguments)
                        .unwrap_or_else(|_| json!({}));
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.function.name,
                        "input": input,
                    }));
                }
                if !blocks.is_empty() {
                    messages.push(json!({"role": "assistant", "content": blocks}));
                }
            }
            _ => {
                messages.push(json!({"role": "user", "content": content_of(m)}));
            }
        }
    }

    let mut body = json!({
        "model": req.model,
        // Required here, and a request without it is rejected.
        "max_tokens": req.max_tokens,
        "messages": messages,
        "stream": stream,
    });
    if let Some(t) = req.temperature {
        body["temperature"] = json!(t);
    }
    // The level goes in `output_config.effort`.
    // A request that does not reason carries none.
    if let (true, Some(effort)) = (req.reason, req.effort) {
        body["output_config"] = json!({"effort": effort.label()});
    }
    if let Some(s) = system {
        body["system"] = json!(s);
    }
    if let Some(tools) = &req.tools {
        body["tools"] = Value::Array(
            tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.function.name,
                        "description": t.function.description,
                        "input_schema": t.function.parameters,
                    })
                })
                .collect(),
        );
    }
    body
}

/// What one streaming event carries, before it becomes a `StreamEvent`.
#[derive(Debug, Deserialize)]
struct Event {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    index: usize,
    #[serde(default)]
    content_block: Option<Block>,
    #[serde(default)]
    delta: Option<Delta>,
    #[serde(default)]
    usage: Option<AnthropicUsage>,
    #[serde(default)]
    message: Option<MessageStart>,
    /// Present on an `error` event, which a server sends when it fails during the answer.
    #[serde(default)]
    error: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct MessageStart {
    #[serde(default)]
    usage: Option<AnthropicUsage>,
}

#[derive(Debug, Deserialize)]
struct Block {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Delta {
    // Deliberately not read: which field is present says which kind of delta this is.
    // Branching on presence survives a new delta type being added.
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default)]
    partial_json: Option<String>,
    /// Present on `message_delta`, which is where generation's ending is reported.
    #[serde(default)]
    stop_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct AnthropicUsage {
    #[serde(default)]
    input_tokens: u32,
    #[serde(default)]
    output_tokens: u32,
    /// What a loken server measured, on the usage that closes the message.
    #[serde(default)]
    loken: Option<crate::backend::wire::LokenUsage>,
}

/// Translate one Anthropic event into the events the loop reads.
fn events_of(e: Event) -> Vec<StreamEvent> {
    match e.kind.as_str() {
        // A tool call opens with its id and name, then streams its arguments.
        // The opening event tells the accumulator which index is which call.
        "content_block_start" => match e.content_block {
            Some(b) if b.kind == "tool_use" => vec![StreamEvent::Call(ToolCallDelta {
                index: e.index,
                id: b.id,
                function: Some(FunctionDelta {
                    name: b.name,
                    arguments: None,
                }),
            })],
            _ => Vec::new(),
        },
        "content_block_delta" => match e.delta {
            Some(d) => {
                if let Some(t) = d.text {
                    vec![StreamEvent::Delta(t)]
                } else if let Some(t) = d.thinking {
                    // The same event every other dialect's scratchpad becomes.
                    vec![StreamEvent::Reasoning(t)]
                } else if let Some(fragment) = d.partial_json {
                    vec![StreamEvent::Call(ToolCallDelta {
                        index: e.index,
                        id: None,
                        function: Some(FunctionDelta {
                            name: None,
                            arguments: Some(fragment),
                        }),
                    })]
                } else {
                    Vec::new()
                }
            }
            None => Vec::new(),
        },
        // Where the stop reason and the output count arrive.
        // `tool_use` means the model wants tools run, which the loop reads off the calls.
        // The stop reason that has to survive translation is truncation.
        "message_delta" => {
            let finish_reason = e
                .delta
                .and_then(|d| d.stop_reason)
                .map(|r| match r.as_str() {
                    "max_tokens" => "length".to_string(),
                    "tool_use" => "tool_calls".to_string(),
                    other => other.to_string(),
                });
            vec![StreamEvent::End {
                finish_reason,
                usage: e.usage.map(|u| Usage {
                    prompt_tokens: u.input_tokens,
                    completion_tokens: u.output_tokens,
                    loken: u.loken,
                    ..Default::default()
                }),
            }]
        }
        // The prompt token count arrives up front.
        "message_start" => match e.message.and_then(|m| m.usage) {
            Some(u) if u.input_tokens > 0 => vec![StreamEvent::End {
                finish_reason: None,
                usage: Some(Usage {
                    prompt_tokens: u.input_tokens,
                    ..Default::default()
                }),
            }],
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn label(&self) -> &str {
        "anthropic"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            native_tools: true,
            // Anthropic has a schema-constrained output mode with a different parameter and
            // different restrictions from the one the envelope grammar is built for.
            // Reporting false keeps the agent on native tool calling here.
            grammar: false,
            usage_in_stream: true,
            // The models of this API end their own turns.
            asks_next_speaker: false,
        }
    }

    async fn models(&self) -> Result<Vec<String>> {
        let url = format!("{}/v1/models", self.base.trim_end_matches('/'));
        let resp = self.http.get(&url).send().await.context("GET /v1/models")?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            anyhow::bail!("{url} answered {status}");
        }
        let body: serde_json::Value = serde_json::from_str(&body).context("decoding /v1/models")?;
        Ok(body["data"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter_map(|m| m["id"].as_str())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn sees_images(&self, _model: &str) -> Option<bool> {
        // Anthropic models take images
        Some(true)
    }

    async fn stream(&self, req: TurnRequest) -> Result<ChunkStream> {
        let resp = self.post(&req, true).await?;

        let purpose = req.purpose;
        let sse = crate::backend::client::with_comment_events(resp.bytes_stream()).eventsource();
        let mapped = sse.flat_map(move |ev| {
            let events: Vec<Result<StreamEvent>> = match ev {
                Err(e) => vec![Err(anyhow!("sse: {e}"))],
                Ok(event) if event.event == "alive" => vec![Ok(StreamEvent::Alive)],
                Ok(event) if event.event == "held" => {
                    vec![Ok(crate::backend::client::held_of(&event.data))]
                }
                Ok(event) if event.event == "prefill" => {
                    vec![Ok(crate::backend::client::prefill_of(&event.data))]
                }
                Ok(event) => match serde_json::from_str::<Event>(&event.data) {
                    Ok(Event {
                        error: Some(error), ..
                    }) => vec![Err(crate::backend::client::stream_failure(&error))],
                    Ok(parsed) => {
                        let events = events_of(parsed);
                        for e in &events {
                            if let StreamEvent::End { usage: Some(u), .. } = e {
                                crate::backend::meter::ledger().record(purpose, u);
                            }
                        }
                        events.into_iter().map(Ok).collect()
                    }
                    Err(e) => vec![Err(anyhow!("decode event: {e}: raw={}", event.data))],
                },
            };
            futures::stream::iter(events)
        });
        Ok(Box::pin(mapped) as Pin<Box<dyn Stream<Item = Result<StreamEvent>> + Send>>)
    }

    async fn complete(&self, req: TurnRequest) -> Result<String> {
        let resp = self.post(&req, false).await?;
        let body: Value = resp.json().await.context("decoding response")?;
        if let Ok(u) = serde_json::from_value::<AnthropicUsage>(body["usage"].clone()) {
            let usage = Usage {
                prompt_tokens: u.input_tokens,
                completion_tokens: u.output_tokens,
                loken: u.loken,
                ..Default::default()
            };
            crate::backend::meter::ledger().record(req.purpose, &usage);
        }
        Ok(body["content"]
            .as_array()
            .map(|blocks| {
                blocks
                    .iter()
                    .filter(|b| b["type"] == "text")
                    .filter_map(|b| b["text"].as_str())
                    .collect::<String>()
            })
            .unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::wire::{FunctionCall, Message, ToolCall};

    fn req(messages: Vec<Message>) -> TurnRequest {
        TurnRequest {
            model: "claude-x".into(),
            messages,
            tools: None,
            grammar: None,
            max_tokens: 1024,
            temperature: None,
            user: None,
            reason: true,
            effort: None,

            purpose: crate::backend::meter::Purpose::Step,
        }
    }

    /// The level travels in `output_config.effort`, and only on a request that reasons.
    #[test]
    fn the_effort_goes_in_output_config() {
        use crate::config::Effort;
        for (level, word) in [
            (Effort::Low, "low"),
            (Effort::Medium, "medium"),
            (Effort::High, "high"),
        ] {
            let mut r = req(vec![Message::user("hello")]);
            r.effort = Some(level);
            let body = render(&r, true);
            assert_eq!(body["output_config"]["effort"], word, "{body}");
            assert!(body.get("effort").is_none(), "{body}");
            assert!(body.get("reasoning_effort").is_none(), "{body}");
            r.reason = false;
            assert!(render(&r, true).get("output_config").is_none());
        }
        let body = render(&req(vec![Message::user("hello")]), true);
        assert!(body.get("output_config").is_none(), "{body}");
    }

    /// A temperature is sent only when one is asked for.
    #[test]
    fn a_temperature_is_sent_only_when_asked_for() {
        let body = render(&req(vec![Message::user("hello")]), true);
        assert!(body.get("temperature").is_none(), "{body}");
        let mut asked = req(vec![Message::user("hello")]);
        asked.temperature = Some(0.0);
        assert_eq!(render(&asked, true)["temperature"], 0.0);
    }

    /// An `error` event carries the server's message to the stream's error.
    #[test]
    fn an_error_event_keeps_the_server_message() {
        let e: Event = serde_json::from_str(
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
        )
        .expect("an event");
        let error = e.error.expect("an error");
        assert!(crate::backend::client::stream_failure(&error)
            .to_string()
            .ends_with(": Overloaded"));
    }

    /// The system message is history[0], and compaction rests on that invariant.
    /// Anthropic has no such role, so it is lifted into a field instead of sent as a turn.
    #[test]
    fn the_system_message_becomes_a_field() {
        let body = render(
            &req(vec![
                Message::system("you are a code agent"),
                Message::user("hello"),
            ]),
            true,
        );
        assert_eq!(body["system"], "you are a code agent");
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 1, "the system turn was sent as a message");
        assert_eq!(msgs[0]["role"], "user");
    }

    /// Results split across several user messages teach the model to stop making parallel
    /// calls.
    #[test]
    fn consecutive_tool_results_coalesce_into_one_user_message() {
        let body = render(
            &req(vec![
                Message::user("read them"),
                Message::tool("AAA", "c1"),
                Message::tool("BBB", "c2"),
            ]),
            true,
        );
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2, "{msgs:#?}");
        let blocks = msgs[1]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2, "results were split across messages");
        assert_eq!(blocks[0]["type"], "tool_result");
        assert_eq!(blocks[0]["tool_use_id"], "c1");
        assert_eq!(blocks[1]["tool_use_id"], "c2");
    }

    /// A result that follows a fresh assistant turn starts its own message.
    /// It does not join an unrelated earlier one.
    #[test]
    fn results_do_not_join_across_an_assistant_turn() {
        let body = render(
            &req(vec![
                Message::tool("first", "c1"),
                Message::assistant("thinking about it"),
                Message::tool("second", "c2"),
            ]),
            true,
        );
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3, "{msgs:#?}");
        assert_eq!(msgs[2]["content"][0]["tool_use_id"], "c2");
    }

    /// Arguments are an object here, not the JSON string OpenAI carries them in.
    #[test]
    fn tool_calls_are_rendered_as_blocks_with_parsed_input() {
        let mut m = Message::assistant("");
        m.tool_calls = Some(vec![ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "read_file".into(),
                arguments: r#"{"path":"a.rs"}"#.into(),
            },
        }]);
        let body = render(&req(vec![m]), true);
        let block = &body["messages"][0]["content"][0];
        assert_eq!(block["type"], "tool_use");
        assert_eq!(block["name"], "read_file");
        assert_eq!(
            block["input"]["path"], "a.rs",
            "arguments were left as a string"
        );
    }

    /// One malformed call must not take the whole turn down with it.
    #[test]
    fn unparseable_arguments_become_an_empty_object() {
        let mut m = Message::assistant("");
        m.tool_calls = Some(vec![ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "read_file".into(),
                arguments: "{not json".into(),
            },
        }]);
        let body = render(&req(vec![m]), true);
        assert!(body["messages"][0]["content"][0]["input"].is_object());
    }

    /// A refusal that states the most tokens an answer may take is read for that figure.
    #[test]
    fn a_refusal_states_the_most_an_answer_may_take() {
        let refusal = r#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: 120000 > 64000, which is the maximum allowed number of output tokens for claude-x"}}"#;
        assert_eq!(stated_answer_cap(refusal), Some(64_000));
        assert_eq!(stated_answer_cap("max_tokens: field required"), None);
        assert_eq!(stated_answer_cap("max_tokens: 100 > 200"), None);
    }

    /// The reasoning sent back with a turn is not part of what this API reads.
    #[test]
    fn the_reasoning_of_a_turn_is_not_sent() {
        let m = Message::assistant("partial").with_reasoning("thinking");
        let body = render(&req(vec![Message::user("hi"), m]), true);
        assert_eq!(body["messages"][1]["content"][0]["text"], "partial");
        assert!(!body.to_string().contains("thinking"), "{body}");
    }

    #[test]
    fn max_tokens_is_always_present() {
        let body = render(&req(vec![Message::user("hi")]), true);
        assert_eq!(
            body["max_tokens"], 1024,
            "the API rejects a request without it"
        );
    }

    fn ev(json_text: &str) -> Vec<StreamEvent> {
        events_of(serde_json::from_str(json_text).unwrap())
    }

    #[test]
    fn text_deltas_become_prose() {
        let out = ev(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
        );
        assert!(
            matches!(&out[..], [StreamEvent::Delta(t)] if t == "hi"),
            "{out:?}"
        );
    }

    /// A thinking block is the same event every other dialect's scratchpad becomes.
    #[test]
    fn thinking_deltas_become_reasoning() {
        let out = ev(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}"#,
        );
        assert!(
            matches!(&out[..], [StreamEvent::Reasoning(t)] if t == "hmm"),
            "{out:?}"
        );
    }

    /// The opening event carries the id and name.
    /// The arguments arrive after it.
    #[test]
    fn a_tool_call_is_assembled_from_its_start_and_its_fragments() {
        let start = ev(
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"grep"}}"#,
        );
        match &start[..] {
            [StreamEvent::Call(d)] => {
                assert_eq!(d.index, 1);
                assert_eq!(d.id.as_deref(), Some("toolu_1"));
                assert_eq!(d.function.as_ref().unwrap().name.as_deref(), Some("grep"));
            }
            other => panic!("{other:?}"),
        }
        let frag = ev(
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"q\":"}}"#,
        );
        match &frag[..] {
            [StreamEvent::Call(d)] => {
                assert_eq!(d.index, 1, "the fragment must land on the same call");
                assert_eq!(
                    d.function.as_ref().unwrap().arguments.as_deref(),
                    Some("{\"q\":")
                );
            }
            other => panic!("{other:?}"),
        }
    }

    /// Truncation is the stop reason that has to survive translation.
    /// A cut-off answer is otherwise indistinguishable from a model that cannot produce the
    /// shape asked for.
    #[test]
    fn stop_reasons_are_translated_to_the_ones_the_loop_reads() {
        let out = ev(
            r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":7}}"#,
        );
        match &out[..] {
            [StreamEvent::End { finish_reason, .. }] => {
                assert_eq!(finish_reason.as_deref(), Some("length"));
            }
            other => panic!("{other:?}"),
        }
        let out = ev(r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#);
        match &out[..] {
            [StreamEvent::End { finish_reason, .. }] => {
                assert_eq!(finish_reason.as_deref(), Some("tool_calls"));
            }
            other => panic!("{other:?}"),
        }
    }

    /// The prompt count arrives up front here.
    /// It calibrates the context budget, so losing it leaves the chars-per-token estimate
    /// uncorrected.
    #[test]
    fn the_prompt_token_count_is_reported_from_the_opening_event() {
        let out = ev(
            r#"{"type":"message_start","message":{"usage":{"input_tokens":312,"output_tokens":0}}}"#,
        );
        match &out[..] {
            [StreamEvent::End { usage, .. }] => {
                assert_eq!(usage.unwrap().prompt_tokens, 312);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn unknown_events_are_ignored_rather_than_failing_the_turn() {
        assert!(ev(r#"{"type":"ping"}"#).is_empty());
        assert!(ev(r#"{"type":"content_block_stop","index":0}"#).is_empty());
    }

    /// A tool result with 1 image gives a tool_result with content array holding text then image.
    #[test]
    fn tool_result_with_image_has_content_array() {
        let images = vec![crate::backend::wire::Image {
            media_type: "image/png".to_string(),
            data: "AAAA".to_string(),
        }];
        let msg = Message::tool("AAA", "c1").with_images(images);
        let body = render(&req(vec![msg]), true);
        let blocks = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 1);
        let block = &blocks[0];
        assert_eq!(block["type"], "tool_result");
        assert_eq!(block["tool_use_id"], "c1");
        let content = &block["content"];
        assert!(content.is_array(), "content should be array with image");
        let content_arr = content.as_array().unwrap();
        assert_eq!(content_arr.len(), 2);
        assert_eq!(content_arr[0]["type"], "text");
        assert_eq!(content_arr[0]["text"], "AAA");
        assert_eq!(content_arr[1]["type"], "image");
        assert_eq!(content_arr[1]["source"]["type"], "base64");
        assert_eq!(content_arr[1]["source"]["media_type"], "image/png");
        assert_eq!(content_arr[1]["source"]["data"], "AAAA");
    }

    /// Consecutive tool results with images still join one user message.
    #[test]
    fn consecutive_tools_with_images_still_coalesce() {
        let images = vec![crate::backend::wire::Image {
            media_type: "image/png".to_string(),
            data: "AAAA".to_string(),
        }];
        let body = render(
            &req(vec![
                Message::user("read them"),
                Message::tool("AAA", "c1").with_images(images.clone()),
                Message::tool("BBB", "c2"),
            ]),
            true,
        );
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2, "results should still coalesce");
        let blocks = msgs[1]["content"].as_array().unwrap();
        assert_eq!(
            blocks.len(),
            2,
            "both results should be in the same message"
        );
    }

    /// A user message with an image gives a content array.
    #[test]
    fn user_message_with_image_has_content_array() {
        let images = vec![crate::backend::wire::Image {
            media_type: "image/png".to_string(),
            data: "AAAA".to_string(),
        }];
        let msg = Message::user("look").with_images(images);
        let body = render(&req(vec![msg]), true);
        let blocks = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[0]["text"], "look");
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[1]["source"]["type"], "base64");
    }

    /// A server that refuses the effort field is asked again without it, once.
    /// Later requests no longer carry it.
    #[tokio::test]
    async fn a_refused_effort_is_dropped_and_remembered() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<bool>::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 65536];
                let mut n = 0;
                loop {
                    n += sock.read(&mut buf[n..]).await.unwrap();
                    let text = String::from_utf8_lossy(&buf[..n]).to_string();
                    let Some(at) = text.find("\r\n\r\n") else {
                        continue;
                    };
                    let len: usize = text
                        .to_ascii_lowercase()
                        .lines()
                        .find_map(|l| {
                            l.strip_prefix("content-length: ")
                                .map(|v| v.trim().parse().unwrap())
                        })
                        .unwrap_or(0);
                    if n >= at + 4 + len {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&buf[..n]).to_string();
                let with = text.contains("output_config");
                log.lock().unwrap().push(with);
                let (status, body) = match with {
                    true => (
                        "400 Bad Request",
                        r#"{"error":{"message":"output_config.effort: extra inputs are not permitted"}}"#,
                    ),
                    false => ("200 OK", r#"{"content":[{"type":"text","text":"ok"}]}"#),
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let provider = AnthropicProvider::new(base, "key").unwrap();
        let asking = || {
            let mut r = req(vec![Message::user("hello")]);
            r.effort = Some(crate::config::Effort::Low);
            r
        };
        assert_eq!(provider.complete(asking()).await.unwrap(), "ok");
        assert_eq!(provider.complete(asking()).await.unwrap(), "ok");
        assert_eq!(*seen.lock().unwrap(), vec![true, false, false]);
    }
}
