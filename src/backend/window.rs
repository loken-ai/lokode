//! What window the backend actually offers for a model.
//!
//! The window is asked of the backend, never guessed.
//! The OpenAI surface has no field for it.
//! The Ollama surface reports it.
//! A backend that reports nothing is left alone.

use std::time::Duration;

/// How long to wait for the backend to answer.
const TIMEOUT: Duration = Duration::from_secs(3);

/// The window `model` is loaded with, when the backend says.
pub async fn of(http: &reqwest::Client, base: &str, model: &str) -> Option<usize> {
    let body = http
        .get(loaded_url(base))
        .timeout(TIMEOUT)
        .send()
        .await
        .ok()?
        .json::<serde_json::Value>()
        .await
        .ok()?;
    from_listing(&body, model)
}

/// The loaded-models listing of the server at `base`.
/// The listing sits at the server's root, beside the OpenAI routes a base ending in `/v1` names.
fn loaded_url(base: &str) -> String {
    format!(
        "{}/api/models/loaded",
        crate::backend::client::server_root(base)
    )
}

/// The context length for `model` in a loaded-models listing.
fn from_listing(body: &serde_json::Value, model: &str) -> Option<usize> {
    body.get("models")?.as_array()?.iter().find_map(|m| {
        // A model listed in parts carries its name, then the part in brackets.
        let name = m.get("model")?.as_str()?;
        let name = name.split(" (").next().unwrap_or(name).trim();
        (name == model)
            .then(|| m.get("context_length")?.as_u64())
            .flatten()
            .map(|n| n as usize)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The listing is asked of the server's root, whether the base names its OpenAI routes or not.
    #[test]
    fn the_listing_is_asked_at_the_servers_root() {
        let want = "http://host:11434/api/models/loaded";
        assert_eq!(loaded_url("http://host:11434/v1"), want);
        assert_eq!(loaded_url("http://host:11434/v1/"), want);
        assert_eq!(loaded_url("http://host:11434"), want);
    }

    #[test]
    fn the_window_is_read_for_the_model_that_is_asked_about() {
        let body = serde_json::json!({"models": [
            {"model": "small", "context_length": 4096},
            {"model": "big", "context_length": 32768},
        ]});
        assert_eq!(from_listing(&body, "big"), Some(32768));
        assert_eq!(from_listing(&body, "small"), Some(4096));
        assert_eq!(from_listing(&body, "absent"), None);
    }

    /// A model listed in parts is one model, and its window is stated once.
    #[test]
    fn a_model_listed_in_parts_still_answers() {
        let body = serde_json::json!({"models": [
            {"model": "wan (transformer)", "context_length": 8192},
        ]});
        assert_eq!(from_listing(&body, "wan"), Some(8192));
    }

    /// A backend that says nothing is a backend nothing is assumed about.
    #[test]
    fn a_listing_without_a_window_says_nothing() {
        let body = serde_json::json!({"models": [{"model": "big"}]});
        assert_eq!(from_listing(&body, "big"), None);
        assert_eq!(from_listing(&serde_json::json!({}), "big"), None);
    }
}
