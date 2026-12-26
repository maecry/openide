//! Streaming client for OpenAI-compatible chat completion APIs.

use std::collections::BTreeMap;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::sse::SseParser;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Raw JSON text, as the model produced it.
    pub arguments: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub tool_call_id: Option<String>,
}

impl Message {
    fn new(role: Role, content: impl Into<String>) -> Message {
        Message {
            role,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    pub fn system(content: impl Into<String>) -> Message {
        Message::new(Role::System, content)
    }

    pub fn user(content: impl Into<String>) -> Message {
        Message::new(Role::User, content)
    }

    pub fn assistant(content: impl Into<String>) -> Message {
        Message::new(Role::Assistant, content)
    }

    pub fn tool(call_id: impl Into<String>, content: impl Into<String>) -> Message {
        Message {
            tool_call_id: Some(call_id.into()),
            ..Message::new(Role::Tool, content)
        }
    }
}

pub struct Request<'a> {
    pub model: &'a str,
    pub messages: &'a [Message],
    pub tools: Option<&'a Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LlmError {
    Auth(String),
    Unreachable(String),
    RateLimit(String),
    NoTools(String),
    Stream(String),
    Cancelled,
    Other(String),
}

pub trait Llm: Send + Sync {
    /// Streams one reply. Calls on_text for each text fragment. Returns the full assistant message.
    fn stream(
        &self,
        req: &Request,
        on_text: &mut dyn FnMut(&str),
        cancel: &AtomicBool,
    ) -> Result<Message, LlmError>;
}

/// The request body for `POST /chat/completions`.
pub fn to_wire(req: &Request) -> Value {
    let messages: Vec<Value> = req
        .messages
        .iter()
        .map(|m| {
            let mut wire = json!({ "role": m.role, "content": m.content });
            if !m.tool_calls.is_empty() {
                wire["tool_calls"] = m
                    .tool_calls
                    .iter()
                    .map(|c| {
                        json!({
                            "id": c.id,
                            "type": "function",
                            "function": { "name": c.name, "arguments": c.arguments },
                        })
                    })
                    .collect();
            }
            if let Some(id) = &m.tool_call_id {
                wire["tool_call_id"] = json!(id);
            }
            wire
        })
        .collect();
    let mut body = json!({ "model": req.model, "messages": messages, "stream": true });
    if let Some(tools) = req.tools {
        body["tools"] = tools.clone();
    }
    body
}

/// Assembles the streamed deltas of one reply.
#[derive(Default)]
pub struct Accumulator {
    content: String,
    calls: BTreeMap<u64, ToolCall>,
    finished: bool,
}

impl Accumulator {
    /// Takes one SSE payload. Returns true on `[DONE]`.
    pub fn push(&mut self, data: &str, on_text: &mut dyn FnMut(&str)) -> Result<bool, LlmError> {
        if data == "[DONE]" {
            self.finished = true;
            return Ok(true);
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|e| LlmError::Stream(format!("invalid data from provider: {e}")))?;
        if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
            let message = error_message(&value).unwrap_or_else(|| error.to_string());
            return Err(LlmError::Other(message));
        }
        let choice = &value["choices"][0];
        self.finished |= choice["finish_reason"].is_string();
        let delta = &choice["delta"];
        if let Some(text) = delta["content"].as_str().filter(|t| !t.is_empty()) {
            self.content.push_str(text);
            on_text(text);
        }
        for call in delta["tool_calls"].as_array().into_iter().flatten() {
            let id = call["id"].as_str().unwrap_or_default();
            // Some providers omit `index`: a new id then means a new call.
            let index =
                call["index"]
                    .as_u64()
                    .unwrap_or_else(|| match self.calls.last_key_value() {
                        Some((&i, last)) if !id.is_empty() && last.id != id => i + 1,
                        Some((&i, _)) => i,
                        None => 0,
                    });
            let slot = self.calls.entry(index).or_insert_with(|| ToolCall {
                id: String::new(),
                name: String::new(),
                arguments: String::new(),
            });
            if !id.is_empty() {
                slot.id = id.to_string();
            }
            if let Some(name) = call["function"]["name"].as_str().filter(|n| !n.is_empty()) {
                slot.name = name.to_string();
            }
            slot.arguments
                .push_str(call["function"]["arguments"].as_str().unwrap_or_default());
        }
        Ok(false)
    }

    pub fn finish(self) -> Message {
        let mut message = Message::assistant(self.content);
        message.tool_calls = self
            .calls
            .into_iter()
            .map(|(index, mut call)| {
                // Tool results are matched by id, so one must exist.
                if call.id.is_empty() {
                    call.id = format!("call_{index}");
                }
                call
            })
            .collect();
        message
    }
}

fn error_message(body: &Value) -> Option<String> {
    let error = &body["error"];
    error["message"]
        .as_str()
        .or_else(|| error.as_str())
        .map(str::to_string)
}

/// Maps a non-success HTTP response to an error.
pub fn classify(status: u16, body: &str) -> LlmError {
    let message = serde_json::from_str(body)
        .ok()
        .and_then(|v| error_message(&v))
        .unwrap_or_else(|| {
            let mut end = body.len().min(300);
            while !body.is_char_boundary(end) {
                end -= 1;
            }
            body[..end].to_string()
        });
    match status {
        401 | 403 => LlmError::Auth(message),
        429 => LlmError::RateLimit(message),
        400 | 404 if body.to_lowercase().contains("tool") => LlmError::NoTools(message),
        _ => LlmError::Other(message),
    }
}

// No Debug: the key must never reach a log.
pub struct HttpLlm {
    pub base_url: String,
    pub key: Option<String>,
}

impl HttpLlm {
    pub fn new(base_url: String, key: Option<String>) -> HttpLlm {
        let key = key.map(|k| k.trim().to_string()).filter(|k| !k.is_empty());
        HttpLlm { base_url, key }
    }

    pub fn list_models(&self) -> Result<Vec<String>, LlmError> {
        let mut request = agent().get(self.url("models"));
        if let Some(key) = &self.key {
            request = request.header("Authorization", format!("Bearer {key}"));
        }
        let mut response = request.call().map_err(|e| self.unreachable(e))?;
        let status = response.status();
        let body = response
            .body_mut()
            .read_to_string()
            .map_err(|e| self.unreachable(e))?;
        if !status.is_success() {
            return Err(self.http_error(status.as_u16(), &body));
        }
        let value: Value = serde_json::from_str(&body)
            .map_err(|e| LlmError::Other(self.scrub(&format!("invalid model list: {e}"))))?;
        let models = value["data"]
            .as_array()
            .ok_or_else(|| LlmError::Other("invalid model list: no `data` array".into()))?;
        Ok(models
            .iter()
            .filter_map(|m| m["id"].as_str().map(str::to_string))
            .collect())
    }

    fn url(&self, path: &str) -> String {
        format!("{}/{path}", self.base_url.trim_end_matches('/'))
    }

    fn scrub(&self, text: &str) -> String {
        match self.key.as_deref().filter(|k| !k.is_empty()) {
            Some(key) => text.replace(key, "[key]"),
            None => text.to_string(),
        }
    }

    fn scrub_error(&self, error: LlmError) -> LlmError {
        use LlmError::*;
        match error {
            Auth(m) => Auth(self.scrub(&m)),
            Unreachable(m) => Unreachable(self.scrub(&m)),
            RateLimit(m) => RateLimit(self.scrub(&m)),
            NoTools(m) => NoTools(self.scrub(&m)),
            Stream(m) => Stream(self.scrub(&m)),
            Other(m) => Other(self.scrub(&m)),
            Cancelled => Cancelled,
        }
    }

    fn unreachable(&self, error: ureq::Error) -> LlmError {
        LlmError::Unreachable(self.scrub(&error.to_string()))
    }

    fn http_error(&self, status: u16, body: &str) -> LlmError {
        // Scrub before classify truncates (half a key would not match) and after it decodes JSON.
        self.scrub_error(classify(status, &self.scrub(body)))
    }
}

/// 4xx/5xx come back as responses so their body can be read. No read timeout: replies stream.
fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(15)))
        .build()
        .new_agent()
}

impl Llm for HttpLlm {
    // shortcut: cancel is only seen between chunks, so a silent server delays it; read on a
    // separate thread if Stop must be instant.
    fn stream(
        &self,
        req: &Request,
        on_text: &mut dyn FnMut(&str),
        cancel: &AtomicBool,
    ) -> Result<Message, LlmError> {
        let cancelled = || cancel.load(Ordering::Relaxed);
        if cancelled() {
            return Err(LlmError::Cancelled);
        }
        let mut request = agent()
            .post(self.url("chat/completions"))
            .header("Content-Type", "application/json");
        if let Some(key) = &self.key {
            request = request.header("Authorization", format!("Bearer {key}"));
        }
        let mut response = request
            .send(to_wire(req).to_string())
            .map_err(|e| self.unreachable(e))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.body_mut().read_to_string().unwrap_or_default();
            return Err(self.http_error(status.as_u16(), &body));
        }

        let mut reader = response.into_body().into_reader();
        let mut parser = SseParser::default();
        let mut reply = Accumulator::default();
        let mut chunk = [0; 8192];
        loop {
            let read = reader.read(&mut chunk);
            if cancelled() {
                return Err(LlmError::Cancelled);
            }
            let len = match read {
                Ok(0) => break,
                Ok(len) => len,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                // The reply was already complete; a sloppy close does not matter.
                Err(_) if reply.finished => break,
                Err(e) => return Err(LlmError::Stream(self.scrub(&e.to_string()))),
            };
            for data in parser.feed(&chunk[..len]) {
                if reply
                    .push(&data, on_text)
                    .map_err(|e| self.scrub_error(e))?
                {
                    return Ok(reply.finish());
                }
            }
        }
        if !reply.finished {
            return Err(LlmError::Stream(
                "the reply ended before it was complete".into(),
            ));
        }
        Ok(reply.finish())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn push_all(payloads: &[&str]) -> (Message, Vec<String>) {
        let mut acc = Accumulator::default();
        let mut text = Vec::new();
        for p in payloads {
            acc.push(p, &mut |t| text.push(t.to_string())).unwrap();
        }
        (acc.finish(), text)
    }

    fn call_delta(call: serde_json::Value) -> String {
        json!({"choices":[{"delta":{"tool_calls":[call]}}]}).to_string()
    }

    #[test]
    fn wire_has_tools_and_tool_results() {
        let mut reply = Message::assistant("");
        reply.tool_calls.push(ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: "{}".into(),
        });
        let messages = [Message::user("hi"), reply, Message::tool("c1", "ok")];
        let body = to_wire(&Request {
            model: "m",
            messages: &messages,
            tools: None,
        });
        assert_eq!(body["stream"], true);
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(
            body["messages"][1]["tool_calls"][0]["function"]["name"],
            "read"
        );
        assert_eq!(body["messages"][2]["tool_call_id"], "c1");
        assert!(body.get("tools").is_none());
        let tools = json!([{"type": "function"}]);
        let body = to_wire(&Request {
            model: "m",
            messages: &messages,
            tools: Some(&tools),
        });
        assert_eq!(body["tools"], tools);
    }

    #[test]
    fn accumulates_text() {
        let (msg, text) = push_all(&[
            r#"{"choices":[{"delta":{"content":"He"}}]}"#,
            r#"{"choices":[{"delta":{"content":"llo"}}]}"#,
        ]);
        assert_eq!(msg.content, "Hello");
        assert_eq!(msg.role, Role::Assistant);
        assert_eq!(text, ["He", "llo"]);
        assert_eq!(Accumulator::default().push("[DONE]", &mut |_| {}), Ok(true));
    }

    #[test]
    fn accumulates_tool_call_fragments() {
        let deltas = [
            call_delta(json!({"index":0,"id":"a","function":{"name":"read","arguments":""}})),
            call_delta(json!({"index":0,"function":{"arguments":"{\"p\""}})),
            call_delta(json!({"index":0,"function":{"arguments":":1"}})),
            call_delta(json!({"index":0,"function":{"arguments":"}"}})),
            call_delta(json!({"index":1,"id":"b","function":{"name":"list","arguments":"{}"}})),
        ];
        let (msg, _) = push_all(&deltas.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(
            msg.tool_calls,
            [
                ToolCall {
                    id: "a".into(),
                    name: "read".into(),
                    arguments: "{\"p\":1}".into()
                },
                ToolCall {
                    id: "b".into(),
                    name: "list".into(),
                    arguments: "{}".into()
                },
            ]
        );
    }

    #[test]
    fn tool_calls_without_index_or_id_stay_separate() {
        let deltas = [
            call_delta(json!({"id":"a","function":{"name":"read","arguments":"{"}})),
            call_delta(json!({"function":{"arguments":"}"}})),
            call_delta(json!({"id":"b","function":{"name":"list","arguments":"{}"}})),
            call_delta(json!({"index":5,"function":{"name":"noid","arguments":"{}"}})),
        ];
        let (msg, _) = push_all(&deltas.iter().map(String::as_str).collect::<Vec<_>>());
        let got: Vec<_> = msg
            .tool_calls
            .iter()
            .map(|c| (c.id.as_str(), c.arguments.as_str()))
            .collect();
        assert_eq!(got, [("a", "{}"), ("b", "{}"), ("call_5", "{}")]);
    }

    #[test]
    fn sse_error_payload_is_an_error() {
        let err = Accumulator::default().push(r#"{"error":{"message":"overloaded"}}"#, &mut |_| {});
        assert_eq!(err, Err(LlmError::Other("overloaded".into())));
        let ok = Accumulator::default().push(r#"{"error":null,"choices":[]}"#, &mut |_| {});
        assert_eq!(ok, Ok(false));
    }

    #[test]
    fn classify_cases() {
        let bad = r#"{"error":{"message":"bad"}}"#;
        assert_eq!(classify(401, bad), LlmError::Auth("bad".into()));
        assert_eq!(classify(403, bad), LlmError::Auth("bad".into()));
        assert_eq!(classify(429, bad), LlmError::RateLimit("bad".into()));
        assert!(matches!(
            classify(400, "does not support Tools"),
            LlmError::NoTools(_)
        ));
        assert!(matches!(classify(404, "no tool use"), LlmError::NoTools(_)));
        assert_eq!(classify(500, bad), LlmError::Other("bad".into()));
        assert_eq!(
            classify(500, &"é".repeat(400)),
            LlmError::Other("é".repeat(150))
        );
    }

    #[test]
    fn classify_scrubs_echoed_key() {
        let llm = HttpLlm::new("http://127.0.0.1:1".into(), Some(" sk-secret ".into()));
        let body = r#"{"error":{"message":"wrong key sk-secret"}}"#;
        assert_eq!(
            llm.http_error(401, body),
            LlmError::Auth("wrong key [key]".into())
        );
        // A key straddling the 300-byte cut must not leak its first half.
        let long = format!("{}sk-secret", "x".repeat(296));
        assert!(!format!("{:?}", llm.http_error(500, &long)).contains("sk-s"));
        assert_eq!(HttpLlm::new(String::new(), Some("  ".into())).key, None);
    }

    #[test]
    fn error_text_never_contains_key() {
        let llm = HttpLlm::new("http://127.0.0.1:1".into(), Some("sk-secret".into()));
        let messages = [Message::user("hi")];
        let req = Request {
            model: "m",
            messages: &messages,
            tools: None,
        };
        match llm.stream(&req, &mut |_| {}, &AtomicBool::new(false)) {
            Err(LlmError::Unreachable(msg)) => assert!(!msg.contains("sk-secret")),
            other => panic!("expected Unreachable, got {other:?}"),
        }
        assert_eq!(
            llm.stream(&req, &mut |_| {}, &AtomicBool::new(true)),
            Err(LlmError::Cancelled)
        );
    }
}
