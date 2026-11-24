//! Who speaks after an answer that called no tool: the person, or the model again.
//!
//! A model can end an answer on an action it announces and never calls.
//! The loop takes an answer without a call as the end of the turn.
//! Before it does, the model is asked who speaks next, in a short request of its own.
//! When the model says it does, the turn goes on with [`CONTINUE`].

use anyhow::{bail, Result};
use serde_json::{json, Value};

use crate::backend::provider::TurnRequest;
use crate::backend::wire::Message;

/// The question put to the model about its last answer.
pub const QUESTION: &str = "Look only at your last answer above. Decide who speaks next: \
                            the user, or you, the model. Apply these rules in order.\n\
                            1. The model speaks next when your answer states an action you \
                            are about to take, such as a tool call you announced and did not \
                            make, or when it stops before its end.\n\
                            2. The user speaks next when your answer ends on a question to \
                            the user.\n\
                            3. Otherwise your answer is complete and waits for the user: the \
                            user speaks next.\n\
                            Answer with a JSON object: reasoning, one short sentence naming \
                            the rule, then next_speaker, \"user\" or \"model\".";

/// What the model is told when it said it speaks next.
pub const CONTINUE: &str = "Please continue.";

/// How many times in a row a turn goes on this way.
/// The count starts again after a step that calls a tool.
pub const CONTINUED_AT_MOST: usize = 3;

/// The most characters the reasoning of the answer may hold: one short sentence.
const REASONING_CHARS: usize = 200;

/// Who speaks after an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Speaker {
    User,
    Model,
}

/// The shape the answer is held to, when the backend can hold it to one.
pub fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "reasoning": {"type": "string", "maxLength": REASONING_CHARS},
            "next_speaker": {"type": "string", "enum": ["user", "model"]}
        },
        "required": ["reasoning", "next_speaker"],
        "additionalProperties": false
    })
}

/// The longest answer [`schema`] admits, laid out with indentation.
///
/// Each string holds its longest value: `maxLength` characters, or the longest of its `enum`.
fn longest_answer() -> String {
    let schema = schema();
    let longest: serde_json::Map<String, Value> = schema["properties"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, field)| {
            let by_enum = field["enum"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .max_by_key(|v| v.len())
                .map(str::to_string);
            let by_length = field["maxLength"].as_u64().map(|n| "x".repeat(n as usize));
            (
                name.clone(),
                Value::String(by_enum.or(by_length).unwrap_or_default()),
            )
        })
        .collect();
    serde_json::to_string_pretty(&Value::Object(longest)).unwrap_or_default()
}

/// The tokens the answer may take.
///
/// A token holds at least one byte, so the bytes of `longest_answer` bound its tokens.
pub fn answer_tokens() -> u32 {
    longest_answer().len() as u32
}

/// The request that asks `model` who speaks after its `answer` to `asked`.
///
/// It carries the question, the answer and [`QUESTION`], and no tools.
/// The question opens it, because a chat template may refuse a conversation that starts with
/// the model.
/// It asks for no reasoning, and its whole budget is [`answer_tokens`].
pub fn request(
    model: String,
    asked: &str,
    answer: &str,
    grammar: bool,
    session: &str,
) -> TurnRequest {
    TurnRequest {
        model,
        messages: vec![
            Message::user(asked),
            Message::assistant(answer),
            Message::user(QUESTION),
        ],
        tools: None,
        grammar: grammar.then(schema),
        max_tokens: answer_tokens(),
        temperature: None,
        user: Some(format!("{session}-check")),
        reason: false,
        effort: None,
        purpose: crate::backend::meter::Purpose::Check,
    }
}

/// Who the model says speaks next, read from its reply.
///
/// Reasoning the server left inline before the answer is dropped.
/// A reply without `next_speaker` set to `user` or `model` is an error.
pub fn read(reply: &str) -> Result<Speaker> {
    let reply = match reply.rsplit_once("</think>") {
        Some((_, rest)) => rest,
        None => reply,
    };
    let parsed = crate::backend::repair::tolerant_parse(reply.trim())?;
    match parsed.get("next_speaker").and_then(Value::as_str) {
        Some("user") => Ok(Speaker::User),
        Some("model") => Ok(Speaker::Model),
        Some(other) => bail!("next_speaker is {other:?}, not \"user\" or \"model\""),
        None => bail!("the reply has no next_speaker"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_names_the_user_or_the_model() {
        assert_eq!(
            read(r#"{"reasoning": "rule 3", "next_speaker": "user"}"#).unwrap(),
            Speaker::User
        );
        assert_eq!(
            read(r#"{"reasoning": "rule 1", "next_speaker": "model"}"#).unwrap(),
            Speaker::Model
        );
    }

    #[test]
    fn a_reply_is_read_past_inline_reasoning_and_a_fence() {
        let reply = "<think>It says it will verify.</think>\n```json\n\
                     {\"reasoning\": \"rule 1\", \"next_speaker\": \"model\"}\n```";
        assert_eq!(read(reply).unwrap(), Speaker::Model);
    }

    #[test]
    fn a_malformed_reply_is_an_error() {
        assert!(read("the model should continue").is_err());
        assert!(read(r#"{"reasoning": "rule 1"}"#).is_err());
        assert!(read(r#"{"reasoning": "rule 1", "next_speaker": "assistant"}"#).is_err());
        assert!(read("").is_err());
    }

    /// The budget is the longest answer the schema admits, and that answer is a valid one.
    #[test]
    fn the_answer_budget_holds_the_longest_valid_answer() {
        let longest = longest_answer();
        let parsed: Value = serde_json::from_str(&longest).unwrap();
        assert!(jsonschema::validator_for(&schema())
            .unwrap()
            .is_valid(&parsed));
        assert_eq!(parsed["next_speaker"], "model");
        assert_eq!(
            parsed["reasoning"].as_str().unwrap().chars().count(),
            REASONING_CHARS
        );
        assert_eq!(answer_tokens() as usize, longest.len());
        // A reasoning one character longer is refused by the schema.
        let over = json!({"reasoning": "x".repeat(REASONING_CHARS + 1), "next_speaker": "user"});
        assert!(!jsonschema::validator_for(&schema())
            .unwrap()
            .is_valid(&over));
    }

    #[test]
    fn the_request_holds_the_question_the_answer_and_the_check() {
        let req = request("m".into(), "fix the build", "Let me run it:", true, "s1");
        let roles: Vec<&str> = req.messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, ["user", "assistant", "user"]);
        assert_eq!(req.messages[0].content, "fix the build");
        assert_eq!(req.messages[1].content, "Let me run it:");
        assert_eq!(req.messages[2].content, QUESTION);
        assert!(req.tools.is_none());
        assert_eq!(req.grammar, Some(schema()));
        assert_eq!(req.effort, None);
        assert!(!req.reason);
        assert_eq!(req.max_tokens, answer_tokens());
        assert_eq!(req.user.as_deref(), Some("s1-check"));
        // Without grammar support the reply is read as it comes.
        assert!(request("m".into(), "a", "b", false, "s1").grammar.is_none());
    }
}
