//! Streaming client for OpenAI-compatible chat completion APIs.

use std::collections::BTreeMap;
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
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
    /// Where in `calls` the last call sent with an `index` is, if not there.
    moved: BTreeMap<u64, u64>,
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
            let last = self.calls.last_key_value();
            let index = match call["index"].as_u64() {
                Some(sent) => {
                    let mut at = self.moved.get(&sent).copied().unwrap_or(sent);
                    let taken = |c: &ToolCall| !c.id.is_empty() && !id.is_empty() && c.id != id;
                    if self.calls.get(&at).is_some_and(taken) {
                        let named = call["function"]["name"]
                            .as_str()
                            .is_some_and(|n| !n.is_empty());
                        if let Some((&known, _)) = self.calls.iter().find(|(_, c)| c.id == id) {
                            at = known;
                        } else if named {
                            // Some providers give every call the same `index`. Others give every
                            // piece of one call another id, but only the first piece has the name.
                            at = last.map_or(0, |(&i, _)| i + 1);
                        }
                        self.moved.insert(sent, at);
                    }
                    at
                }
                // Some omit it: a new id then means a new call.
                None => match last {
                    Some((&i, last)) if !id.is_empty() && last.id != id => i + 1,
                    Some((&i, _)) => i,
                    None => 0,
                },
            };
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
                if call.arguments.trim().is_empty() {
                    call.arguments = "{}".into();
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
        let mut request = agent()
            .get(self.url("models"))
            .config()
            .timeout_global(Some(Duration::from_secs(30)))
            .build();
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
        scrub(self.key.as_deref(), text)
    }

    fn unreachable(&self, error: ureq::Error) -> LlmError {
        LlmError::Unreachable(self.scrub(&error.to_string()))
    }

    fn http_error(&self, status: u16, body: &str) -> LlmError {
        // Scrub before classify truncates (half a key would not match) and after it decodes JSON.
        scrub_error(self.key.as_deref(), classify(status, &self.scrub(body)))
    }
}

fn scrub(key: Option<&str>, text: &str) -> String {
    match key.filter(|k| !k.is_empty()) {
        Some(key) => text.replace(key, "[key]"),
        None => text.to_string(),
    }
}

fn scrub_error(key: Option<&str>, error: LlmError) -> LlmError {
    use LlmError::*;
    let scrub = |m: String| scrub(key, &m);
    match error {
        Auth(m) => Auth(scrub(m)),
        Unreachable(m) => Unreachable(scrub(m)),
        RateLimit(m) => RateLimit(scrub(m)),
        NoTools(m) => NoTools(scrub(m)),
        Stream(m) => Stream(scrub(m)),
        Other(m) => Other(scrub(m)),
        Cancelled => Cancelled,
    }
}

/// Reads the event stream of one reply to its end.
fn read_reply(
    mut reader: impl Read,
    on_text: &mut dyn FnMut(&str),
    cancel: &AtomicBool,
    key: Option<&str>,
) -> Result<Message, LlmError> {
    let mut parser = SseParser::default();
    let mut reply = Accumulator::default();
    let mut chunk = [0; 8192];
    let mut ended = false;
    while !ended {
        let read = reader.read(&mut chunk);
        if cancel.load(Ordering::Relaxed) {
            return Err(LlmError::Cancelled);
        }
        let len = match read {
            Ok(0) if reply.finished => break,
            Ok(0) => {
                // The last line may lack its line end.
                ended = true;
                chunk[0] = b'\n';
                1
            }
            Ok(len) => len,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            // The reply was already complete; a sloppy close does not matter.
            Err(_) if reply.finished => break,
            Err(e) => return Err(LlmError::Stream(scrub(key, &e.to_string()))),
        };
        for data in parser.feed(&chunk[..len]) {
            if reply
                .push(&data, on_text)
                .map_err(|e| scrub_error(key, e))?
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

enum Event {
    Text(String),
    Done(Result<Message, LlmError>),
}

/// Runs blocking `work` on its own thread so that `cancel` is honored while it waits.
/// `work` gets a flag that is set once nobody is waiting for it any more.
// shortcut: a connection that stays silent after Stop keeps its thread until the peer closes;
// use an async client if that ever adds up.
fn run_cancellable(
    cancel: &AtomicBool,
    on_text: &mut dyn FnMut(&str),
    work: impl FnOnce(&mut dyn FnMut(&str), &AtomicBool) -> Result<Message, LlmError> + Send + 'static,
) -> Result<Message, LlmError> {
    let (events, inbox) = mpsc::channel();
    let abandoned = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&abandoned);
    thread::spawn(move || {
        let mut forward = |text: &str| {
            let _ = events.send(Event::Text(text.to_string()));
        };
        let result = work(&mut forward, &flag);
        let _ = events.send(Event::Done(result));
    });
    loop {
        let event = inbox.recv_timeout(Duration::from_millis(100));
        // Checked after the wait: once Stop is pressed, no text and no other error gets through.
        if cancel.load(Ordering::Relaxed) {
            abandoned.store(true, Ordering::Relaxed);
            return Err(LlmError::Cancelled);
        }
        match event {
            Ok(Event::Text(text)) => on_text(&text),
            Ok(Event::Done(result)) => return result,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(LlmError::Other(
                    "the request thread stopped unexpectedly".into(),
                ));
            }
        }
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

impl HttpLlm {
    /// The blocking half of `stream`.
    fn request_reply(
        &self,
        body: String,
        on_text: &mut dyn FnMut(&str),
        cancel: &AtomicBool,
    ) -> Result<Message, LlmError> {
        let mut request = agent()
            .post(self.url("chat/completions"))
            .header("Content-Type", "application/json");
        if let Some(key) = &self.key {
            request = request.header("Authorization", format!("Bearer {key}"));
        }
        let mut response = request.send(body).map_err(|e| self.unreachable(e))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.body_mut().read_to_string().unwrap_or_default();
            return Err(self.http_error(status.as_u16(), &body));
        }
        read_reply(
            response.into_body().into_reader(),
            on_text,
            cancel,
            self.key.as_deref(),
        )
    }
}

impl Llm for HttpLlm {
    fn stream(
        &self,
        req: &Request,
        on_text: &mut dyn FnMut(&str),
        cancel: &AtomicBool,
    ) -> Result<Message, LlmError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(LlmError::Cancelled);
        }
        let owned = HttpLlm {
            base_url: self.base_url.clone(),
            key: self.key.clone(),
        };
        let body = to_wire(req).to_string();
        run_cancellable(cancel, on_text, move |on_text, abandoned| {
            owned.request_reply(body, on_text, abandoned)
        })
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
    fn calls_that_share_an_index_stay_separate() {
        let deltas = [
            call_delta(
                json!({"index":0,"id":"a","function":{"name":"read","arguments":"{\"p\":1}"}}),
            ),
            call_delta(json!({"index":0,"id":"b","function":{"name":"list","arguments":"{"}})),
            // More of the second, with and without its id.
            call_delta(json!({"index":0,"id":"b","function":{"arguments":"\"q\""}})),
            call_delta(json!({"index":0,"function":{"arguments":":2}"}})),
            call_delta(json!({"index":1,"id":"c","function":{"name":"find","arguments":"{"}})),
            call_delta(json!({"index":1,"function":{"arguments":"}"}})),
        ];
        let (msg, _) = push_all(&deltas.iter().map(String::as_str).collect::<Vec<_>>());
        let got: Vec<_> = msg
            .tool_calls
            .iter()
            .map(|c| (c.id.as_str(), c.name.as_str(), c.arguments.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("a", "read", "{\"p\":1}"),
                ("b", "list", "{\"q\":2}"),
                ("c", "find", "{}")
            ]
        );
    }

    #[test]
    fn a_new_id_without_a_name_is_more_of_the_same_call() {
        let deltas = [
            call_delta(json!({"index":0,"id":"r1","function":{"name":"read","arguments":""}})),
            call_delta(json!({"index":0,"id":"r2","function":{"arguments":"{\"p\""}})),
            call_delta(json!({"index":0,"id":"r3","function":{"name":"","arguments":":1}"}})),
            call_delta(json!({"index":1,"id":"r4","function":{"name":"list","arguments":"{"}})),
            call_delta(json!({"index":1,"id":"r5","function":{"name":null,"arguments":"}"}})),
        ];
        let (msg, _) = push_all(&deltas.iter().map(String::as_str).collect::<Vec<_>>());
        let got: Vec<_> = msg
            .tool_calls
            .iter()
            .map(|c| (c.name.as_str(), c.arguments.as_str()))
            .collect();
        assert_eq!(got, [("read", "{\"p\":1}"), ("list", "{}")]);
    }

    #[test]
    fn a_call_without_arguments_gets_an_empty_object() {
        let delta = call_delta(json!({"index":0,"id":"a","function":{"name":"x","arguments":""}}));
        assert_eq!(push_all(&[&delta]).0.tool_calls[0].arguments, "{}");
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

    const DELTA: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"yo\"}}]}\n\n";
    const FINISH: &str = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";

    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("reset sk-secret"))
        }
    }

    fn read(reader: impl Read) -> Result<Message, LlmError> {
        read_reply(
            reader,
            &mut |_| {},
            &AtomicBool::new(false),
            Some("sk-secret"),
        )
    }

    #[test]
    fn read_reply_ends() {
        let done = format!("{DELTA}data: [DONE]\n\ndata: not json\n\n");
        assert_eq!(read(done.as_bytes()).unwrap().content, "yo");
        let finished = format!("{DELTA}{FINISH}");
        assert_eq!(read(finished.as_bytes()).unwrap().content, "yo");
        assert!(matches!(read(DELTA.as_bytes()), Err(LlmError::Stream(_))));
        // An empty payload says nothing, and the last line may lack its line end.
        let sloppy = format!("data:\n\ndata: \n\n{DELTA}{}", FINISH.trim_end());
        assert_eq!(read(sloppy.as_bytes()).unwrap().content, "yo");
        // Part of a line after the end of the reply does no harm.
        let cut = format!("{finished}data: {{\"cho");
        assert_eq!(read(cut.as_bytes()).unwrap().content, "yo");
        assert_eq!(
            read(finished.as_bytes().chain(Broken)).unwrap().content,
            "yo"
        );
        assert_eq!(
            read(DELTA.as_bytes().chain(Broken)),
            Err(LlmError::Stream("reset [key]".into()))
        );
        let error = "data: {\"error\":{\"message\":\"bad sk-secret\"}}\n\n";
        assert_eq!(
            read(error.as_bytes()),
            Err(LlmError::Other("bad [key]".into()))
        );
        let cancelled = read_reply(DELTA.as_bytes(), &mut |_| {}, &AtomicBool::new(true), None);
        assert_eq!(cancelled, Err(LlmError::Cancelled));
    }

    #[test]
    fn cancel_does_not_wait_for_a_silent_source() {
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancel);
        let started = std::time::Instant::now();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            stop.store(true, Ordering::Relaxed);
        });
        let got = run_cancellable(&cancel, &mut |_| {}, |_, _| {
            thread::sleep(Duration::from_secs(20));
            Ok(Message::assistant("late"))
        });
        assert_eq!(got, Err(LlmError::Cancelled));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn run_cancellable_forwards_text_and_prefers_cancelled() {
        let mut text = String::new();
        let got = run_cancellable(
            &AtomicBool::new(false),
            &mut |t| text.push_str(t),
            |emit, _| {
                emit("a");
                emit("b");
                Ok(Message::assistant("ab"))
            },
        );
        assert_eq!((got, text.as_str()), (Ok(Message::assistant("ab")), "ab"));
        let failed = run_cancellable(&AtomicBool::new(true), &mut |_| {}, |_, _| {
            Err(LlmError::Unreachable("gone".into()))
        });
        assert_eq!(failed, Err(LlmError::Cancelled));
    }
}
