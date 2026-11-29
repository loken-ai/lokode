use std::collections::HashSet;

use anyhow::Result;
use async_trait::async_trait;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use url::Url;

use crate::sandbox::approval::{Approval, ApprovalRequest, ApprovalScope};
use crate::sandbox::egress::public_addrs;
use crate::tools::registry::{Tool, ToolCtx, ToolOutput};

/// How many redirects to follow before giving up.
const MAX_HOPS: usize = 5;

/// Bytes to pull off the wire before abandoning the response.
///
/// The extracted text is clamped to the conversation's budget afterwards.
/// That happens once the whole body is in memory, so a ceiling that only applies to the text
/// does nothing about a server that offers a body of any size.
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// What an address that does not exist is answered with.
const GONE: &str = "\nThis address does not exist. Another guessed address will not find the \
                    fact: search the project, or decide it and say so.";

pub struct WebFetch;

#[derive(Deserialize)]
struct Args {
    url: String,
}

#[async_trait]
impl Tool for WebFetch {
    fn name(&self) -> &str {
        "web_fetch"
    }
    fn description(&self) -> &str {
        "GET a URL and return the response body (text). For a fact the task and the project do \
         not hold, at an address the task, the project or a search result gave: a guessed \
         address usually does not exist. A long page comes back as its first and last lines. \
         Requires user approval (network egress)."
    }

    fn args_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"url": {"type": "string", "format": "uri"}},
            "required": ["url"],
            "additionalProperties": false
        })
    }

    async fn run(&self, ctx: &ToolCtx, args: Value) -> Result<ToolOutput> {
        let a: Args = serde_json::from_value(args)?;
        let (mut url, mut addrs) = match parse_public(&a.url, &ctx.allow_hosts).await {
            Ok(u) => u,
            Err(e) => return Ok(ToolOutput::err(e)),
        };

        let mut approved: HashSet<String> = HashSet::new();
        let mut status;
        let body;
        let mut hop = 0;

        loop {
            let host = url.host_str().unwrap_or_default().to_string();
            // Asked once per host rather than once per request.
            // A redirect that stays inside the site the user agreed to is the same agreement.
            // A redirect that leaves it is a different question.
            if approved.insert(host.clone()) {
                match ctx
                    .approve(ApprovalRequest {
                        tool: self.name().into(),
                        summary: if hop == 0 {
                            format!("GET {url}")
                        } else {
                            format!("redirected to {url}")
                        },
                        diff_preview: None,
                        scope: ApprovalScope::Host(host),
                    })
                    .await
                {
                    Approval::Proceed => {}
                    Approval::Denied(why) => {
                        return Ok(ToolOutput::err(crate::sandbox::approval::denial(why)))
                    }
                    Approval::Interrupted => return Ok(ToolOutput::err("interrupted by user")),
                }
            }

            // The addresses that were checked are the ones connected to.
            let http = match (&addrs, url.host_str()) {
                (addrs, Some(host)) if !addrs.is_empty() => {
                    match crate::tools::registry::pinned_http_client(host, addrs) {
                        Ok(client) => client,
                        Err(e) => return Ok(ToolOutput::err(format!("request failed: {e}"))),
                    }
                }
                _ => ctx.http.clone(),
            };
            let resp = tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => return Ok(ToolOutput::err("interrupted by user")),
                r = http.get(url.clone()).send() => match r {
                    Ok(r) => r,
                    Err(e) => return Ok(ToolOutput::err(format!("request failed: {e}"))),
                },
            };

            status = resp.status();
            if status.is_redirection() {
                // Redirects are followed here rather than by the HTTP client.
                // The client would follow them without asking where they lead.
                // An approved public URL that answers 302 to 169.254.169.254 or to a service on
                // loopback is the shape of the attack.
                // The address guard runs again on every hop.
                hop += 1;
                if hop > MAX_HOPS {
                    return Ok(ToolOutput::err(format!("more than {MAX_HOPS} redirects")));
                }
                let Some(location) = resp.headers().get(reqwest::header::LOCATION) else {
                    return Ok(ToolOutput::err(format!("{status} with no Location header")));
                };
                let Ok(location) = location.to_str() else {
                    return Ok(ToolOutput::err("Location header is not valid text"));
                };
                let Ok(next) = url.join(location) else {
                    return Ok(ToolOutput::err(format!(
                        "unusable redirect target: {location}"
                    )));
                };
                (url, addrs) = match check_public(next, &ctx.allow_hosts).await {
                    Ok(u) => u,
                    Err(e) => return Ok(ToolOutput::err(format!("refused redirect: {e}"))),
                };
                continue;
            }

            body = match read_capped(resp, &ctx.cancel).await {
                Ok(b) => b,
                Err(e) => return Ok(ToolOutput::err(e)),
            };
            break;
        }

        // A page takes the step's share of the window, as a file read without a range does.
        let text = ctx.clamp(crate::tools::text::ends_of(
            strip_html(&body),
            ctx.step_share_chars,
            "fetch a narrower page to see them.",
        ));
        let gone = match status {
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::GONE => GONE,
            _ => "",
        };
        Ok(ToolOutput::ok(format!("status: {status}{gone}\n\n{text}")))
    }
}

/// Read the body, giving up once it exceeds what any answer could use.
///
/// Streamed rather than taken whole.
/// `text()` materialises everything the server chooses to send before its size can be checked.
async fn read_capped(
    resp: reqwest::Response,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<String, String> {
    if let Some(len) = resp.content_length() {
        if len as usize > MAX_BODY_BYTES {
            return Err(format!(
                "response is {len} bytes, over the {MAX_BODY_BYTES} byte ceiling"
            ));
        }
    }
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("interrupted by user".into()),
            c = stream.next() => match c {
                Some(Ok(c)) => c,
                Some(Err(e)) => return Err(format!("read body failed: {e}")),
                None => break,
            },
        };
        buf.extend_from_slice(&chunk);
        if buf.len() > MAX_BODY_BYTES {
            buf.truncate(MAX_BODY_BYTES);
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Parse a model-supplied string and establish that it points somewhere public.
async fn parse_public(
    raw: &str,
    allow: &HashSet<String>,
) -> Result<(Url, Vec<std::net::SocketAddr>), String> {
    let url = Url::parse(raw).map_err(|e| format!("not a usable URL: {e}"))?;
    check_public(url, allow).await
}

/// Refuse a URL that does not name a public http(s) endpoint.
///
/// The host is resolved here rather than trusted as written.
/// A name may point at a loopback or metadata address.
/// The prefix `https://` says nothing about where the packets go.
///
/// The addresses that passed come back with the URL, and the request connects to them.
/// A host the user allowed comes back with none.
async fn check_public(
    url: Url,
    allow: &HashSet<String>,
) -> Result<(Url, Vec<std::net::SocketAddr>), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "only http(s) URLs are allowed, got {}",
            url.scheme()
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| "URL has no host".to_string())?
        .to_string();

    if allow.contains(&host) {
        return Ok((url, Vec::new()));
    }

    let port = url.port_or_known_default().unwrap_or(80);
    let addrs = public_addrs(&host, port).await?;
    Ok((url, addrs))
}

/// Reduce a page to the text a model can read.
///
/// Not a DOM parser.
///
/// It drops the contents of `script` and `style` rather than only their tags.
/// A page's JavaScript is many times the size of its prose and none of it is what was asked for.
///
/// It turns the handful of entities that otherwise arrive as `&amp;` in the middle of a sentence.
fn strip_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    let mut rest = input;

    while !rest.is_empty() {
        // Skip an element whose contents are code rather than text.
        if let Some(end) = skip_element(rest, "script").or_else(|| skip_element(rest, "style")) {
            rest = &rest[end..];
            continue;
        }
        let mut chars = rest.char_indices();
        let Some((_, c)) = chars.next() else { break };
        match c {
            '<' => in_tag = true,
            // A tag is a boundary between words.
            // Otherwise `<h1>Title</h1><p>Some` would read `TitleSome`.
            // The collapse below turns the run of spaces back into one.
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(c),
            _ => {}
        }
        rest = &rest[c.len_utf8()..];
    }
    let out = decode_entities(&out);
    // Collapse runs of whitespace
    let mut collapsed = String::with_capacity(out.len());
    let mut prev_space = false;
    for c in out.chars() {
        if c.is_whitespace() {
            if !prev_space {
                collapsed.push(' ');
                prev_space = true;
            }
        } else {
            collapsed.push(c);
            prev_space = false;
        }
    }
    // The tags at each end of a document leave a space behind them.
    collapsed.trim().to_string()
}

/// How far to skip if `rest` opens `tag`, or `None` if it does not.
fn skip_element(rest: &str, tag: &str) -> Option<usize> {
    let open = format!("<{tag}");
    // `get` is `None` where the tag's length ends inside a character of the page.
    if !rest
        .get(..open.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(&open))
    {
        return None;
    }
    // The character after the name must end it, or `<scripts>` would match `<script`.
    let after = rest[open.len()..].chars().next();
    if !matches!(after, Some(c) if c == '>' || c.is_whitespace()) {
        return None;
    }
    let close = format!("</{tag}");
    let lowered = rest.to_ascii_lowercase();
    match lowered[open.len()..].find(&close) {
        // Past the closing tag's own `>`, or to the end of it if there is none.
        Some(at) => {
            let from = open.len() + at;
            Some(
                lowered[from..]
                    .find('>')
                    .map(|g| from + g + 1)
                    .unwrap_or(rest.len()),
            )
        }
        // An unclosed script runs to the end of the document, and so does this.
        None => Some(rest.len()),
    }
}

/// Turn the entities that actually show up in prose.
fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        // Last, or it would turn the ampersand of another entity before that entity is read.
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tag_test_that_ends_inside_a_character_does_not_match() {
        assert_eq!(skip_element("<scrip\u{e027}t>", "script"), None);
        assert_eq!(skip_element("<\u{e9}", "style"), None);
        assert!(skip_element("<SCRIPT>x</script>y", "script").is_some());
    }

    #[tokio::test]
    async fn non_http_schemes_are_refused() {
        let allow = HashSet::new();
        for raw in ["file:///etc/passwd", "ftp://example.com/x", "gopher://x/"] {
            assert!(
                parse_public(raw, &allow).await.is_err(),
                "{raw} should be refused"
            );
        }
    }

    /// A literal address needs no DNS, so this exercises the guard without a network.
    #[tokio::test]
    async fn a_literal_loopback_url_is_refused() {
        let allow = HashSet::new();
        let err = parse_public("http://127.0.0.1:8080/admin", &allow)
            .await
            .unwrap_err();
        assert!(
            err.contains("not a public address"),
            "unexpected message: {err}"
        );
    }

    /// The connection goes to the address that was checked, whatever the name resolves to now.
    #[tokio::test]
    async fn a_request_connects_to_the_address_that_was_checked() {
        let port = serve_once("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let client = crate::tools::registry::pinned_http_client("pinned.invalid", &[addr]).unwrap();
        let resp = client
            .get(format!("http://pinned.invalid:{port}/"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.text().await.unwrap(), "ok");
    }

    /// The escape hatch has to actually open, or anyone with a LAN service is stuck.
    #[tokio::test]
    async fn an_allowed_host_bypasses_the_guard() {
        let allow: HashSet<String> = ["127.0.0.1".to_string()].into_iter().collect();
        assert!(parse_public("http://127.0.0.1:8080/admin", &allow)
            .await
            .is_ok());
    }

    /// Serve one response and hang up.
    /// Enough to be redirected by.
    async fn serve_once(response: &'static str) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut scratch = [0u8; 1024];
                let _ = sock.read(&mut scratch).await;
                let _ = sock.write_all(response.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });
        port
    }

    fn test_ctx(allow: &[&str]) -> ToolCtx {
        use crate::sandbox::approval::{self, ApprovalDecision, SessionApprovals};
        use std::sync::Arc;

        let (tx, mut rx) = approval::channel();
        tokio::spawn(async move {
            while let Some(p) = rx.recv().await {
                let _ = p.reply.send(ApprovalDecision::Once);
            }
        });
        ToolCtx {
            editor: None,
            claims: Default::default(),
            holder: None,
            works: Default::default(),
            asked: Default::default(),
            notify: Default::default(),
            policy: Arc::new(Default::default()),
            auto_used: Arc::new(Default::default()),
            honour_allow: true,
            live: None,
            call: None,
            root: std::env::temp_dir(),
            approval: tx,
            session_approvals: Arc::new(SessionApprovals::new()),
            max_output_chars: 4096,
            step_share_chars: 4096,
            cancel: tokio_util::sync::CancellationToken::new(),
            http: crate::tools::registry::tool_http_client().unwrap(),
            allow_hosts: Arc::new(allow.iter().map(|s| s.to_string()).collect()),
            sandbox: None,
            planning: false,
            known: Default::default(),
            tail: Default::default(),
            sees_images: false,
        }
    }

    /// The attack this guard exists for.
    /// A host the user agreed to answers with a redirect onto the cloud metadata address.
    /// Checking only the URL the user was shown would let it through.
    /// The check has to run again on the hop.
    #[tokio::test]
    async fn a_redirect_towards_metadata_is_refused_at_the_hop() {
        let port = serve_once(
            "HTTP/1.1 302 Found\r\n\
             Location: http://169.254.169.254/latest/meta-data/\r\n\
             Content-Length: 0\r\n\r\n",
        )
        .await;

        // The entry point is allowed explicitly.
        // Only the guard running on the redirect target can refuse the request.
        let ctx = test_ctx(&["127.0.0.1"]);
        let out = WebFetch
            .run(&ctx, json!({ "url": format!("http://127.0.0.1:{port}/") }))
            .await
            .unwrap();

        assert!(
            out.is_error,
            "the redirect should have been refused: {}",
            out.content
        );
        assert!(
            out.content.contains("refused redirect") && out.content.contains("169.254.169.254"),
            "unexpected message: {}",
            out.content
        );
    }

    /// An address that does not exist says so, and says that guessing another will not help.
    #[tokio::test]
    async fn an_address_that_does_not_exist_says_so() {
        let port = serve_once(
            "HTTP/1.1 404 Not Found\r\n\
             Content-Length: 9\r\n\r\n\
             not found",
        )
        .await;
        let ctx = test_ctx(&["127.0.0.1"]);
        let out = WebFetch
            .run(
                &ctx,
                json!({ "url": format!("http://127.0.0.1:{port}/guess") }),
            )
            .await
            .unwrap();
        assert!(out.content.starts_with("status: 404"), "{}", out.content);
        assert!(out.content.contains(GONE), "{}", out.content);
    }

    /// A long page takes the step's share, as a file read without a range does: its 2 ends.
    #[tokio::test]
    async fn a_long_page_takes_the_steps_share() {
        let body: String = (0..2000).map(|i| format!("line {i}\n")).collect();
        let response: &'static str = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_boxed_str(),
        );
        let port = serve_once(response).await;
        let mut ctx = test_ctx(&["127.0.0.1"]);
        ctx.max_output_chars = body.len() * 2;
        ctx.step_share_chars = 1000;
        let out = WebFetch
            .run(&ctx, json!({ "url": format!("http://127.0.0.1:{port}/") }))
            .await
            .unwrap();
        // The text of a page comes back on one line, so it is cut by characters.
        assert!(out.content.contains("line 0 "), "{}", out.content);
        assert!(out.content.contains("line 1999"), "{}", out.content);
        assert!(!out.content.contains("line 1000 "), "{}", out.content);
        assert!(out.content.len() < 1500, "{} characters", out.content.len());
        assert!(!out.content.contains(GONE));
    }

    /// A response that is not a redirect still has to come back intact.
    #[tokio::test]
    async fn an_ordinary_response_is_read() {
        let port = serve_once(
            "HTTP/1.1 200 OK\r\n\
             Content-Length: 26\r\n\r\n\
             <html><b>hello</b></html>\n",
        )
        .await;

        let ctx = test_ctx(&["127.0.0.1"]);
        let out = WebFetch
            .run(&ctx, json!({ "url": format!("http://127.0.0.1:{port}/") }))
            .await
            .unwrap();

        assert!(!out.is_error, "unexpected failure: {}", out.content);
        assert!(
            out.content.contains("hello"),
            "body missing: {}",
            out.content
        );
        assert!(
            !out.content.contains("<b>"),
            "tags should be stripped: {}",
            out.content
        );
    }
}

#[cfg(test)]
mod html_tests {
    use super::*;

    /// A page's JavaScript is many times the size of its prose.
    /// Stripping only the tags would leave every line of it in the answer.
    #[test]
    fn a_script_body_is_dropped_not_just_its_tags() {
        let html = "<p>before</p><script>var x = 1; alert('noise');</script><p>after</p>";
        let text = strip_html(html);
        assert!(text.contains("before"), "{text}");
        assert!(text.contains("after"), "{text}");
        assert!(!text.contains("alert"), "the script body survived: {text}");
    }

    #[test]
    fn a_style_body_is_dropped_too() {
        let text = strip_html("<style>.a{color:red}</style>hello");
        assert!(text.contains("hello"), "{text}");
        assert!(!text.contains("color"), "{text}");
    }

    /// An element whose name merely starts with `script` is a different element.
    #[test]
    fn a_similarly_named_element_is_not_mistaken_for_one() {
        let text = strip_html("<scripting>kept</scripting>");
        assert!(text.contains("kept"), "{text}");
    }

    /// An unclosed script runs to the end of the document, and so must the skip.
    /// Otherwise the rest of the page is code presented as prose.
    #[test]
    fn an_unclosed_script_swallows_the_rest() {
        let text = strip_html("<p>before</p><script>var x = 1;");
        assert!(text.contains("before"), "{text}");
        assert!(!text.contains("var x"), "{text}");
    }

    #[test]
    fn the_entities_that_appear_in_prose_are_turned() {
        assert_eq!(strip_html("a &amp; b"), "a & b");
        assert_eq!(strip_html("&lt;tag&gt;"), "<tag>");
        assert_eq!(strip_html("it&#39;s"), "it's");
    }

    /// `&amp;lt;` is an escaped `&lt;`, not a `<`.
    /// Turning `&amp;` first would make it one.
    #[test]
    fn a_doubly_escaped_entity_is_only_decoded_once() {
        assert_eq!(strip_html("&amp;lt;"), "&lt;");
    }

    #[test]
    fn ordinary_text_survives_unchanged() {
        assert_eq!(
            strip_html("<h1>Title</h1><p>Some words.</p>"),
            "Title Some words."
        );
    }
}
