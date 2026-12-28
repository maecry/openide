//! One language server: the handshake, requests with a limit, and its end.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::TryRecvError;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use lsp_types::ServerCapabilities;
use serde_json::{Value, json};

use super::Synced;
use super::transport::{Conn, Incoming, short};
use super::uri::uri_of;
use crate::output::clean_start;

const INITIALIZE_LIMIT: Duration = Duration::from_secs(60);
/// For the reply to `shutdown`, and again for the program to end by itself.
const END_LIMIT: Duration = Duration::from_secs(2);
const MAX_WAITING: usize = 64 * 1024 * 1024;
const MAX_PUMP: usize = 200;
/// Of a request of the server for settings.
const MAX_ITEMS: usize = 1000;
/// Of the id of a request of the server, in bytes: it is sent back.
const MAX_ID: usize = 200;

const MAX_CAPABILITIES: usize = 200;
/// Of the text of an error that is looked at, in bytes.
const MAX_ERROR: usize = 8 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Starting,
    Ready,
    /// Why, fit to be shown.
    Stopped(String),
}

/// What a request was for. It comes back with the reply.
pub enum Ask {
    Initialize,
    /// `sent` is the text that the server had, `at` the byte of the caret in it.
    Completion {
        path: PathBuf,
        sent: String,
        at: usize,
    },
    Signature {
        path: PathBuf,
        sent: String,
        at: usize,
    },
    /// Here `at` is where the pointer or the caret is.
    Hover {
        path: PathBuf,
        sent: String,
        at: usize,
    },
    Definition {
        path: PathBuf,
        sent: String,
    },
    References {
        path: PathBuf,
        sent: String,
    },
    /// `docs` is the version and the text of every document that the server had at `asked`.
    Rename {
        path: PathBuf,
        name: String,
        docs: Vec<(PathBuf, i32, String)>,
        asked: SystemTime,
    },
    Format {
        path: PathBuf,
        sent: String,
    },
    #[cfg(test)]
    Test(u8),
}

pub enum Event {
    Ready,
    /// None comes for a request that was cancelled, ran out of time, or was about an older text.
    Reply(Ask, Result<Value, String>),
    Notification(String, Value),
    Stopped,
}

pub struct Client {
    pub name: String,
    pub state: State,
    pub caps: ServerCapabilities,
    /// The documents that it was told are open. See `Ide::sync_docs`.
    pub docs: HashMap<PathBuf, Synced>,
    /// It asked to hear of changes on disk. Which files it meant is not looked at.
    pub watches: bool,
    /// `None` once it is stopped.
    conn: Option<Conn>,
    /// The thread that ends the program of a stopped server.
    ending: Option<JoinHandle<()>>,
    root: PathBuf,
    next_id: i64,
    /// Until when each may be answered.
    pending: HashMap<i64, (Ask, Instant)>,
}

impl Client {
    pub fn new(name: String, conn: Conn, root: PathBuf, now: Instant) -> Client {
        let mut client = Client {
            name,
            state: State::Starting,
            caps: ServerCapabilities::default(),
            docs: HashMap::new(),
            watches: false,
            conn: Some(conn),
            ending: None,
            root,
            next_id: 0,
            pending: HashMap::new(),
        };
        let params = json!({
            // So that the server ends by itself if we crash.
            "processId": std::process::id(),
            "rootUri": uri_of(&client.root),
            "workspaceFolders": client.folders(),
            "capabilities": capabilities(),
        });
        client.request("initialize", params, Ask::Initialize, INITIALIZE_LIMIT, now);
        client
    }

    /// Before the server is `Ready` it takes nothing but `initialize`: the caller waits for that.
    pub fn request(
        &mut self,
        method: &str,
        params: Value,
        ask: Ask,
        limit: Duration,
        now: Instant,
    ) {
        debug_assert!(
            self.state != State::Starting || method == "initialize",
            "{method} before it is ready"
        );
        let Some(conn) = &self.conn else { return };
        let id = self.next_id;
        self.next_id += 1;
        conn.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        self.pending.insert(id, (ask, now + limit));
    }

    pub fn notify(&mut self, method: &str, params: Value) {
        debug_assert!(self.state != State::Starting, "{method} before it is ready");
        if let Some(conn) = &self.conn {
            conn.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
        }
    }

    /// When `pump` has to run at the latest: the limit that is next.
    pub fn next_limit(&self) -> Option<Instant> {
        self.pending.values().map(|(_, until)| *until).min()
    }

    pub fn is_waiting(&self, which: impl Fn(&Ask) -> bool) -> bool {
        self.pending.values().any(|(ask, _)| which(ask))
    }

    /// Tells the server, and drops the answers should they come all the same.
    pub fn cancel(&mut self, which: impl Fn(&Ask) -> bool) {
        // Without its limit a server that never gets ready would stay for good.
        self.forget(|ask, _| !matches!(ask, Ask::Initialize) && which(ask));
    }

    fn forget(&mut self, which: impl Fn(&Ask, Instant) -> bool) {
        let gone = self
            .pending
            .extract_if(|_, (ask, until)| which(ask, *until));
        let ids: Vec<_> = gone.map(|(id, _)| id).collect();
        for id in ids {
            self.notify("$/cancelRequest", json!({"id": id}));
        }
    }

    /// Takes in at most 200 messages; true if there may be more. Limits are looked at only here.
    pub fn pump(&mut self, now: Instant) -> (Vec<Event>, bool) {
        let mut events = Vec::new();
        let mut late = self.pending.values().filter(|(_, until)| *until <= now);
        if late.any(|(ask, _)| matches!(ask, Ask::Initialize)) {
            self.stopped("It did not answer in time.".into(), &mut events);
        }
        self.forget(|_, until| until <= now);
        for _ in 0..MAX_PUMP {
            let Some(conn) = &self.conn else {
                return (events, false);
            };
            if conn.waiting() > MAX_WAITING {
                self.stopped("It does not read what it is sent.".into(), &mut events);
                return (events, false);
            }
            match conn.incoming.try_recv() {
                Ok(Incoming::Message(message, unread)) => {
                    drop(unread);
                    self.take_in(message, &mut events);
                }
                Ok(Incoming::Closed(why)) => self.stopped(why, &mut events),
                Err(TryRecvError::Empty) => return (events, false),
                Err(TryRecvError::Disconnected) => self.stopped("It ended.".into(), &mut events),
            }
        }
        (events, self.conn.is_some())
    }

    fn take_in(&mut self, mut message: Value, events: &mut Vec<Event>) {
        if !message.is_object() {
            return;
        }
        let params = message["params"].take();
        if let Some(method) = message["method"].as_str() {
            match message.get("id") {
                Some(id) if id.is_number() || id.as_str().is_some_and(|s| s.len() <= MAX_ID) => {
                    self.answer(id, method, &params);
                }
                Some(_) => {}
                None if matches!(method, "window/logMessage" | "window/showMessage")
                    && !params["message"].is_string() => {}
                None => events.push(Event::Notification(method.to_owned(), params)),
            }
            return;
        }
        let ask = message["id"]
            .as_i64()
            .and_then(|id| self.pending.remove(&id));
        let Some((ask, _)) = ask else { return };
        let error = &message["error"];
        let result = if error.is_null() {
            Ok(message["result"].take())
        } else {
            Err(error)
        };
        if matches!(ask, Ask::Initialize) {
            let ready = match result {
                Ok(result) => self.initialized(result),
                Err(error) => Err(error_text(error)),
            };
            match ready {
                Ok(()) => events.push(Event::Ready),
                Err(why) => self.stopped(why, events),
            }
            return;
        }
        let result = match result {
            // Cancelled, or the text has changed since.
            Err(error) if matches!(error["code"].as_i64(), Some(-32800 | -32801)) => return,
            Err(error) => Err(error_text(error)),
            Ok(result) => Ok(result),
        };
        events.push(Event::Reply(ask, result));
    }

    fn initialized(&mut self, mut result: Value) -> Result<(), String> {
        let caps = result.get_mut("capabilities").map(Value::take);
        let Some(Value::Object(mut caps)) = caps else {
            return Err("It did not say what it can do.".into());
        };
        if caps.len() > MAX_CAPABILITIES {
            return Err("It lists too many capabilities.".into());
        }
        let encoding = caps.get("positionEncoding").filter(|e| !e.is_null());
        if encoding.is_some_and(|e| e != "utf-16") {
            return Err("It does not count positions in UTF-16.".into());
        }
        let read = |caps: Value| serde_json::from_value::<ServerCapabilities>(caps);
        self.caps = read(json!(caps)).unwrap_or_else(|_| {
            // Without those that are not as `lsp_types` has them: the rest still works.
            caps.retain(|name, value| read(json!({name: value})).is_ok());
            read(Value::Object(caps)).unwrap_or_default()
        });
        self.state = State::Ready;
        self.notify("initialized", json!({}));
        Ok(())
    }

    /// The server's own requests.
    fn answer(&mut self, id: &Value, method: &str, params: &Value) {
        if method == "client/registerCapability" {
            let all = params["registrations"].as_array().into_iter().flatten();
            self.watches |= all
                .into_iter()
                .any(|r| r["method"] == "workspace/didChangeWatchedFiles");
        }
        let result = match method {
            "workspace/configuration" => match params["items"].as_array().map_or(0, Vec::len) {
                items @ ..=MAX_ITEMS => Ok(json!(vec![Value::Null; items])),
                _ => Err(json!({"code": -32602, "message": "Too many items"})),
            },
            "client/registerCapability"
            | "client/unregisterCapability"
            | "window/workDoneProgress/create"
            | "window/showMessageRequest" => Ok(Value::Null),
            "workspace/workspaceFolders" => Ok(self.folders()),
            "workspace/applyEdit" => Ok(json!({"applied": false})),
            _ => Err(json!({"code": -32601, "message": "Method not found"})),
        };
        let (name, value) = match result {
            Ok(result) => ("result", result),
            Err(error) => ("error", error),
        };
        if let Some(conn) = &self.conn {
            conn.send(&json!({"jsonrpc": "2.0", "id": id, name: value}));
        }
    }

    fn folders(&self) -> Value {
        let name = self.root.file_name().unwrap_or(self.root.as_os_str());
        match uri_of(&self.root) {
            Some(uri) => json!([{"uri": uri, "name": name.to_string_lossy()}]),
            None => Value::Null,
        }
    }

    /// Ends the program at once, on a thread, as that takes a moment.
    fn stopped(&mut self, why: String, events: &mut Vec<Event>) {
        self.state = State::Stopped(why);
        self.pending.clear();
        self.docs.clear();
        if let Some(conn) = self.conn.take() {
            self.ending = Some(thread::spawn(move || drop(conn)));
        }
        events.push(Event::Stopped);
    }

    /// Lets the server end by itself, for four seconds at most. Once the thread is done no process
    /// is left, unless the program was just being started: then the starting thread ends it.
    pub fn stop(self) -> JoinHandle<()> {
        let Some(conn) = self.conn else {
            return self.ending.unwrap_or_else(|| thread::spawn(|| ()));
        };
        let (ready, id) = (self.state == State::Ready, self.next_id);
        thread::spawn(move || {
            if ready {
                conn.send(&json!({"jsonrpc": "2.0", "id": id, "method": "shutdown"}));
                let until = Instant::now() + END_LIMIT;
                let left = || until.saturating_duration_since(Instant::now());
                // At zero it would still give what is there.
                while Instant::now() < until
                    && let Ok(Incoming::Message(message, _)) = conn.incoming.recv_timeout(left())
                {
                    if message["method"].is_null() && message["id"] == id {
                        break;
                    }
                }
                conn.send(&json!({"jsonrpc": "2.0", "method": "exit"}));
                conn.wait(END_LIMIT);
            }
            drop(conn);
        })
    }
}

fn error_text(error: &Value) -> String {
    let text = error["message"].as_str().unwrap_or_default();
    let text = short(&clean_start(text, MAX_ERROR));
    match error["code"].as_i64() {
        _ if !text.is_empty() => text,
        Some(code) => format!("error {code}"),
        None => "error".to_owned(),
    }
}

fn capabilities() -> Value {
    json!({
        "general": {"positionEncodings": ["utf-16"]},
        "window": {"workDoneProgress": true},
        "workspace": {
            "configuration": true,
            "workspaceFolders": true,
            "applyEdit": false,
            "workspaceEdit": {"documentChanges": true},
            "didChangeWatchedFiles": {"dynamicRegistration": true}
        },
        "textDocument": {
            "synchronization": {"didSave": true},
            "publishDiagnostics": {"versionSupport": true},
            "completion": {
                "contextSupport": true,
                "completionItem": {
                    "snippetSupport": false,
                    "insertReplaceSupport": true,
                    "preselectSupport": true
                }
            },
            "hover": {"contentFormat": ["markdown", "plaintext"]},
            "signatureHelp": {"contextSupport": true, "signatureInformation": {
                "documentationFormat": ["plaintext"],
                "parameterInformation": {"labelOffsetSupport": true},
                "activeParameterSupport": true
            }},
            "definition": {"linkSupport": true},
            "references": {},
            "rename": {},
            "formatting": {}
        }
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::lsp::fake::{read_message, serve, write_message};
    use crate::lsp::transport::Launch;
    use std::io::{BufReader, PipeReader, PipeWriter, Write, pipe};
    use std::path::Path;
    use std::sync::{Arc, Mutex, OnceLock, mpsc};
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

    const LIMIT: Duration = Duration::from_secs(10);

    fn root() -> PathBuf {
        PathBuf::from(if cfg!(windows) { r"C:\a b" } else { "/a b" })
    }

    fn client(conn: Conn, root: PathBuf) -> Client {
        Client::new("fake".into(), conn, root, Instant::now())
    }

    /// The other end of the pipes, in the test's own hands.
    struct Peer(Option<BufReader<PipeReader>>, PipeWriter);

    impl Peer {
        fn read(&mut self) -> Value {
            // On a thread, as a pipe has no limit of its own.
            let (tx, rx) = mpsc::channel();
            let mut read = self.0.take().unwrap();
            thread::spawn(move || {
                let message = read_message(&mut read);
                tx.send((read, message))
            });
            let (read, message) = rx.recv_timeout(LIMIT).expect("nothing was sent");
            self.0 = Some(read);
            message.unwrap().unwrap()
        }

        fn write(&mut self, message: Value) {
            write_message(&mut self.1, &message).unwrap();
        }
    }

    /// A client that has just sent `initialize`, which is `peer`'s next message.
    fn starting() -> (Client, Peer) {
        starting_with(Arc::new(|| ()))
    }

    fn starting_with(wake: crate::app::Wake) -> (Client, Peer) {
        let (read, their_write) = pipe().unwrap();
        let (their_read, write) = pipe().unwrap();
        let client = client(Conn::over(read, write, wake), root());
        (client, Peer(Some(BufReader::new(their_read)), their_write))
    }

    fn ready() -> (Client, Peer) {
        get_ready(starting())
    }

    fn get_ready((mut client, mut peer): (Client, Peer)) -> (Client, Peer) {
        let id = peer.read()["id"].clone();
        peer.write(json!({"id": id, "result": {"capabilities": {}}}));
        assert!(matches!(next(&mut client), Event::Ready));
        assert_eq!(peer.read()["method"], "initialized");
        (client, peer)
    }

    fn next_at(client: &mut Client, now: Instant) -> Event {
        let start = Instant::now();
        loop {
            let (mut events, _) = client.pump(now);
            assert!(events.len() < 2);
            if let Some(event) = events.pop() {
                return event;
            }
            assert!(start.elapsed() < LIMIT, "nothing came");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn next(client: &mut Client) -> Event {
        next_at(client, Instant::now())
    }

    fn ask(client: &mut Client, n: u8, now: Instant) {
        client.request("x/ask", json!({"n": n}), Ask::Test(n), LIMIT, now);
    }

    #[track_caller]
    fn is_reply(event: Event, n: u8) -> Result<Value, String> {
        match event {
            Event::Reply(Ask::Test(got), result) if got == n => result,
            _ => panic!("not the reply to {n}"),
        }
    }

    #[track_caller]
    fn is_stopped(client: &mut Client, now: Instant, why: &str) {
        assert!(matches!(next_at(client, now), Event::Stopped));
        assert!(
            matches!(&client.state, State::Stopped(w) if w.contains(why)),
            "{:?}",
            client.state
        );
        assert!(client.pump(now).0.is_empty() && client.pending.is_empty());
    }

    #[test]
    fn handshake() {
        let (read, their_write) = pipe().unwrap();
        let (their_read, write) = pipe().unwrap();
        let log = Arc::new(Mutex::new(Vec::<Value>::new()));
        let lines = log.clone();
        let script = json!({
            "capabilities": {"hoverProvider": true},
            "replies": {"x/ask": "$ROOT/a.rs"},
            "diagnostics": {"a.rs": [{"message": "bad"}]}
        });
        let server = thread::spawn(move || {
            serve(script, their_read, their_write, |line| {
                lines
                    .lock()
                    .unwrap()
                    .push(serde_json::from_str(line).unwrap());
            })
        });
        let mut c = client(Conn::over(read, write, Arc::new(|| ())), root());
        assert_eq!(c.state, State::Starting);
        assert!(matches!(next(&mut c), Event::Ready));
        assert_eq!(c.state, State::Ready);
        assert!(c.caps.hover_provider.is_some());

        ask(&mut c, 1, Instant::now());
        let uri = uri_of(&root().join("a.rs")).unwrap();
        assert_eq!(is_reply(next(&mut c), 1), Ok(json!(uri)));
        let document = json!({"textDocument": {"uri": uri, "version": 3}});
        c.notify("textDocument/didOpen", document);
        let Event::Notification(method, params) = next(&mut c) else {
            panic!("no notification")
        };
        assert_eq!(method, "textDocument/publishDiagnostics");
        assert_eq!(
            params,
            json!({"uri": uri, "version": 3, "diagnostics": [{"message": "bad"}]})
        );

        c.stop().join().unwrap();
        server.join().unwrap().unwrap();
        let log = log.lock().unwrap();
        let methods: Vec<_> = log.iter().map(|m| m["method"].as_str().unwrap()).collect();
        let sent = [
            "initialize",
            "initialized",
            "x/ask",
            "textDocument/didOpen",
            "shutdown",
            "exit",
        ];
        assert_eq!(methods, sent);
        let params = &log[0]["params"];
        assert_eq!(params["processId"], std::process::id());
        let root = if cfg!(windows) {
            "file:///C:/a%20b"
        } else {
            "file:///a%20b"
        };
        assert_eq!(params["rootUri"], root);
        assert_eq!(
            params["workspaceFolders"],
            json!([{"uri": root, "name": "a b"}])
        );
        let expected: Value = serde_json::from_str(
            r#"{"general": {"positionEncodings": ["utf-16"]},
             "window": {"workDoneProgress": true},
             "workspace": {"configuration": true, "workspaceFolders": true, "applyEdit": false, "workspaceEdit": {"documentChanges": true},
               "didChangeWatchedFiles": {"dynamicRegistration": true}},
             "textDocument": {"synchronization": {"didSave": true}, "publishDiagnostics": {"versionSupport": true},
               "completion": {"contextSupport": true, "completionItem": {"snippetSupport": false, "insertReplaceSupport": true, "preselectSupport": true}},
               "hover": {"contentFormat": ["markdown", "plaintext"]},
               "signatureHelp": {"contextSupport": true, "signatureInformation": {"documentationFormat": ["plaintext"], "parameterInformation": {"labelOffsetSupport": true}, "activeParameterSupport": true}},
               "definition": {"linkSupport": true}, "references": {}, "rename": {}, "formatting": {}}}"#,
        )
        .unwrap();
        assert_eq!(params["capabilities"], expected);
    }

    #[test]
    fn another_position_encoding_is_refused() {
        for (caps, ok) in [
            (json!({"positionEncoding": "utf-16"}), true),
            (json!({"positionEncoding": "utf-8"}), false),
            (Value::Null, false),
        ] {
            let (mut c, mut peer) = starting();
            peer.read();
            peer.write(json!({"id": 0, "result": {"capabilities": caps}}));
            match ok {
                true => assert!(matches!(next(&mut c), Event::Ready)),
                false => is_stopped(&mut c, Instant::now(), ""),
            }
        }
        let (mut c, mut peer) = starting();
        peer.write(json!({"id": 0, "error": {"code": -32800, "message": "no"}}));
        is_stopped(&mut c, Instant::now(), "no");
    }

    #[test]
    fn an_odd_capability_is_left_out() {
        for odd in [
            json!({"executeCommandProvider": {}}),
            json!({"diagnosticProvider": {}}),
            json!({"signatureHelpProvider": true}),
        ] {
            let (mut c, mut peer) = starting();
            let mut caps = odd.clone();
            caps["hoverProvider"] = json!(true);
            peer.write(json!({"id": 0, "result": {"capabilities": caps}}));
            assert!(matches!(next(&mut c), Event::Ready), "{odd}");
            assert!(c.caps.hover_provider.is_some());
            assert!(c.caps.signature_help_provider.is_none());
        }
        // Each is read by itself once one is odd, so there may not be any number of them.
        let many = |n: usize| {
            let mut caps: serde_json::Map<_, _> =
                (1..n).map(|i| (format!("x{i}"), json!(1))).collect();
            caps.insert("signatureHelpProvider".into(), json!(true));
            caps
        };
        let (mut c, mut peer) = starting();
        peer.write(json!({"id": 0, "result": {"capabilities": many(200)}}));
        assert!(matches!(next(&mut c), Event::Ready));
        // The encoding is not one to leave out, and nothing at all is no answer.
        for result in [
            json!({"capabilities": {"positionEncoding": 8}}),
            json!({"capabilities": {"positionEncoding": "utf-8", "diagnosticProvider": {}}}),
            json!({"capabilities": []}),
            json!(5),
            json!({"capabilities": many(201)}),
        ] {
            let (mut c, mut peer) = starting();
            peer.write(json!({"id": 0, "result": result}));
            is_stopped(&mut c, Instant::now(), "It");
        }
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "before it is ready")]
    fn nothing_is_sent_before_ready() {
        starting().0.notify("x/a", Value::Null);
    }

    #[test]
    fn a_large_request_gets_a_small_answer() {
        let (mut c, mut peer) = ready();
        let method = "workspace/configuration";
        for (items, ok) in [(1000, true), (1001, false)] {
            let params = json!({"items": vec![0; items]});
            peer.write(json!({"id": 1, "method": method, "params": params}));
            peer.write(json!({"method": "x/last"}));
            next(&mut c);
            let answer = peer.read();
            match ok {
                true => assert_eq!(answer["result"].as_array().unwrap().len(), items),
                false => assert_eq!(answer["error"]["code"], -32602),
            }
        }
        // It would be sent back whole.
        for id in [
            json!("x".repeat(201)),
            json!([1]),
            json!({}),
            json!(null),
            json!(true),
        ] {
            peer.write(json!({"id": id, "method": "window/workDoneProgress/create"}));
            peer.write(json!({"id": id, "method": "x/unknown"}));
        }
        let long = json!("x".repeat(200));
        peer.write(json!({"id": long, "method": "x/unknown"}));
        peer.write(json!({"method": "x/last"}));
        assert!(matches!(next(&mut c), Event::Notification(m, _) if m == "x/last"));
        assert_eq!(peer.read()["id"], long);
    }

    #[test]
    fn a_server_may_ask_for_changes_on_disk() {
        for (method, asks) in [
            ("workspace/didChangeWatchedFiles", true),
            ("workspace/didChangeConfiguration", false),
        ] {
            let (mut c, mut peer) = ready();
            let all = json!({"registrations": [{"id": "0", "method": "x/a"}, {"id": "1", "method": method}]});
            for params in [json!(null), json!({"registrations": 5}), all] {
                assert!(!c.watches);
                peer.write(
                    json!({"id": 1, "method": "client/registerCapability", "params": params}),
                );
                peer.write(json!({"method": "x/last"}));
                next(&mut c);
                assert_eq!(peer.read()["result"], Value::Null);
            }
            assert_eq!(c.watches, asks);
        }
    }

    #[test]
    fn the_servers_requests_are_answered() {
        let (mut c, mut peer) = ready();
        let folder = json!([{"uri": uri_of(&root()), "name": "a b"}]);
        for (id, method, params, result) in [
            (
                json!(1),
                "workspace/configuration",
                json!({"items": [{}, {}]}),
                json!([null, null]),
            ),
            (
                json!("a"),
                "client/registerCapability",
                json!({}),
                Value::Null,
            ),
            (
                json!(2),
                "client/unregisterCapability",
                json!({}),
                Value::Null,
            ),
            (
                json!(3),
                "window/workDoneProgress/create",
                json!({}),
                Value::Null,
            ),
            (
                json!(4),
                "window/showMessageRequest",
                json!({}),
                Value::Null,
            ),
            (json!(5), "workspace/workspaceFolders", Value::Null, folder),
            (
                json!(6),
                "workspace/applyEdit",
                json!({}),
                json!({"applied": false}),
            ),
        ] {
            peer.write(json!({"id": id, "method": method, "params": params}));
            // Neither is for anyone, nor is what is not a message at all.
            peer.write(json!({"method": "window/logMessage", "params": {}}));
            peer.write(json!({"method": "window/showMessage", "params": {}}));
            peer.write(json!([1]));
            peer.write(json!({"method": "x/last"}));
            assert!(matches!(next(&mut c), Event::Notification(m, _) if m == "x/last"));
            let answer = peer.read();
            assert_eq!(
                answer,
                json!({"jsonrpc": "2.0", "id": id, "result": result}),
                "{method}"
            );
        }
        peer.write(json!({"id": "b", "method": "x/unknown"}));
        peer.write(json!({"method": "x/last"}));
        next(&mut c);
        let answer = peer.read();
        assert_eq!(
            (&answer["id"], &answer["error"]["code"]),
            (&json!("b"), &json!(-32601))
        );
        assert!(answer.get("result").is_none());
    }

    #[test]
    fn a_server_that_never_answers_is_stopped() {
        let (mut c, _peer) = starting();
        let now = Instant::now();
        assert!(c.pump(now + Duration::from_secs(59)).0.is_empty());
        assert_eq!(c.state, State::Starting);
        // Nobody can take the limit of the handshake away.
        c.cancel(|_| true);
        is_stopped(&mut c, now + Duration::from_secs(60), "in time");
    }

    #[test]
    fn a_server_that_does_not_read_is_stopped() {
        struct Stuck(mpsc::Receiver<()>);
        impl Write for Stuck {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                let _ = self.0.recv();
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (read, mut their_write) = pipe().unwrap();
        let (_free, stuck) = mpsc::channel();
        let mut c = client(Conn::over(read, Stuck(stuck), Arc::new(|| ())), root());
        let reply = json!({"id": 0, "result": {"capabilities": {}}});
        write_message(&mut their_write, &reply).unwrap();
        assert!(matches!(next(&mut c), Event::Ready));
        let text = "x".repeat(1024 * 1024);
        for i in 0..65 {
            assert!(i > 60 || c.pump(Instant::now()).0.is_empty());
            c.notify("x/text", json!(text));
        }
        is_stopped(&mut c, Instant::now(), "does not read");
    }

    #[test]
    fn a_closed_pipe_is_stopped() {
        let (mut c, peer) = ready();
        drop(peer);
        is_stopped(&mut c, Instant::now(), "ended");
        // Only its input: noticed with the next message.
        let (mut c, Peer(read, _write)) = ready();
        drop(read);
        c.notify("x/a", Value::Null);
        is_stopped(&mut c, Instant::now(), "does not read");
    }

    #[test]
    fn garbage_is_stopped() {
        let (mut c, mut peer) = ready();
        peer.1.write_all(b"Hello!\r\n\r\n").unwrap();
        is_stopped(&mut c, Instant::now(), "without a length");
    }

    #[test]
    fn an_answer_after_its_limit_is_dropped() {
        let (mut c, mut peer) = ready();
        let now = Instant::now();
        ask(&mut c, 1, now);
        ask(&mut c, 2, now + LIMIT);
        let ids = [peer.read(), peer.read()].map(|m| m["id"].clone());
        assert!(c.pump(now + LIMIT).0.is_empty());
        let cancel = peer.read();
        assert_eq!(cancel["method"], "$/cancelRequest");
        assert_eq!(cancel["params"], json!({"id": ids[0]}));
        for id in &ids {
            peer.write(json!({"id": id, "result": id}));
        }
        let result = is_reply(next_at(&mut c, now + LIMIT), 2);
        assert_eq!(result, Ok(ids[1].clone()));
    }

    #[test]
    fn a_cancelled_request_is_forgotten() {
        let (mut c, mut peer) = ready();
        let now = Instant::now();
        ask(&mut c, 1, now);
        ask(&mut c, 2, now);
        let ids = [peer.read(), peer.read()].map(|m| m["id"].clone());
        c.cancel(|ask| matches!(ask, Ask::Test(1)));
        assert_eq!(peer.read()["params"], json!({"id": ids[0]}));
        for id in &ids {
            peer.write(json!({"id": id, "result": null}));
        }
        is_reply(next(&mut c), 2).unwrap();
    }

    #[test]
    fn cancelled_and_outdated_errors_are_silent() {
        let (mut c, mut peer) = ready();
        for (n, code) in [(1, -32800), (2, -32801), (3, -32803)] {
            ask(&mut c, n, Instant::now());
            let id = peer.read()["id"].clone();
            peer.write(json!({"id": id, "error": {"code": code, "message": "no\u{202e}"}}));
        }
        assert_eq!(is_reply(next(&mut c), 3), Err("no<U+202E>".into()));
        assert!(c.pending.is_empty());
    }

    #[test]
    fn a_long_error_is_cut() {
        let (mut c, mut peer) = ready();
        let home = std::env::home_dir().unwrap();
        for error in [
            json!({"code": 1, "message": "é".repeat(300)}),
            json!({"code": 1, "message": format!("{} {}", home.display(), "x".repeat(300))}),
        ] {
            ask(&mut c, 1, Instant::now());
            let id = peer.read()["id"].clone();
            peer.write(json!({"id": id, "error": error}));
            let text = is_reply(next(&mut c), 1).unwrap_err();
            assert!((199..=200).contains(&text.len()), "{text}");
            assert!(!text.contains(home.to_str().unwrap()), "{text}");
        }
        // Without a text that can be shown.
        for (error, said) in [
            (json!({"code": -5}), "error -5"),
            (json!({"code": -5, "message": " "}), "error -5"),
            (json!({"code": "é".repeat(300)}), "error"),
            (json!({"code": {"a": [1]}, "message": 1}), "error"),
        ] {
            assert_eq!(error_text(&error), said);
        }
    }

    #[test]
    fn a_pump_stops_at_200_and_says_so() {
        let (woke, wakes) = mpsc::channel();
        let wake = Arc::new(move || woke.send(()).unwrap_or_default());
        let (mut c, mut peer) = get_ready(starting_with(wake));
        // More than the reader keeps ready, so that it has to wait for the pump.
        let writer = thread::spawn(move || {
            for i in 0..1000 {
                peer.write(json!({"method": "x/n", "params": i}));
            }
            peer
        });
        // One for the handshake, and one for each message that is there.
        for _ in 0..201 {
            wakes.recv_timeout(LIMIT).unwrap();
        }
        let (events, more) = c.pump(Instant::now());
        assert_eq!((events.len(), more), (200, true));
        let (mut got, start) = (200, Instant::now());
        while got < 1000 {
            let (events, more) = c.pump(Instant::now());
            assert_eq!(more, events.len() == 200);
            for event in events {
                assert!(matches!(event, Event::Notification(_, n) if n == got));
                got += 1;
            }
            assert!(start.elapsed() < LIMIT, "only {got} came");
        }
        writer.join().unwrap();
    }

    /// The path of the example `fake_lsp`, built here: `cargo test <name>` leaves examples as they
    /// were, or out.
    pub(crate) fn fake_lsp() -> PathBuf {
        static BUILT: OnceLock<PathBuf> = OnceLock::new();
        let build = || {
            let args = "build --offline -p openide --example fake_lsp --message-format=json";
            let out = std::process::Command::new(env!("CARGO"))
                .args(args.split(' '))
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{said}");
            let mut lines = out.stdout.split(|b| *b == b'\n');
            let program = lines.find_map(|line| {
                let message: Value = serde_json::from_slice(line).ok()?;
                (message["target"]["name"] == "fake_lsp")
                    .then(|| message["executable"].as_str().map(PathBuf::from))?
            });
            program.expect("cargo names the program")
        };
        BUILT.get_or_init(build).clone()
    }

    /// `fake_lsp` with a script, in a folder of its own.
    struct Real {
        dir: tempfile::TempDir,
        client: Client,
    }

    impl Real {
        fn new(mut script: Value, scrub_env: &[&str]) -> Real {
            let dir = tempfile::tempdir().unwrap();
            script["log"] = json!(dir.path().join("log"));
            let file = dir.path().join("script.json");
            std::fs::write(&file, script.to_string()).unwrap();
            let mut args = vec![file.to_str().unwrap().to_owned()];
            if script["sleep"] == true {
                args.push("sleep".into());
            }
            let launch = Launch {
                program: fake_lsp(),
                args,
                root: dir.path().into(),
                scrub_env: scrub_env.iter().map(|s| s.to_string()).collect(),
            };
            let client = client(Conn::start(launch, Arc::new(|| ())), dir.path().into());
            Real { dir, client }
        }

        fn log(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("log")).unwrap_or_default()
        }
    }

    /// How many programs have the folder in their command line: the server, and what it started.
    fn processes(dir: &Path) -> usize {
        let mut system = System::new().unwrap();
        let what = ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always);
        system.refresh_processes_specifics(ProcessesToUpdate::All, true, what);
        let dir = dir.to_str().unwrap();
        let mut all = system.processes().values().map(|p| p.cmd());
        let is_it =
            |cmd: &[std::ffi::OsString]| cmd.iter().any(|a| a.to_string_lossy().contains(dir));
        all.by_ref().filter(|cmd| is_it(cmd)).count()
    }

    #[track_caller]
    fn wait_for(what: &str, limit: u64, done: impl Fn() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed().as_secs() < limit, "{what}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_server_over_real_pipes() {
        let mut s = Real::new(json!({"replies": {"x/ask": [1]}, "child": true}), &[]);
        assert!(matches!(next(&mut s.client), Event::Ready));
        ask(&mut s.client, 1, Instant::now());
        assert_eq!(is_reply(next(&mut s.client), 1), Ok(json!([1])));
        assert_eq!(processes(s.dir.path()), 2);
        let Real { dir, client } = s;
        client.stop().join().unwrap();
        let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
        let methods: Vec<Value> = log
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let last: Vec<_> = methods
            .iter()
            .rev()
            .take(2)
            .map(|m| m["method"].clone())
            .collect();
        assert_eq!(last, ["exit", "shutdown"]);
        // And its own child, which nobody told, is gone with it.
        wait_for("a process is left", 5, || processes(dir.path()) == 0);
    }

    #[test]
    fn no_process_is_left() {
        // One that ignores its end.
        let deaf = json!({"ignore": ["shutdown", "exit"], "child": true});
        let mut s = Real::new(deaf.clone(), &[]);
        assert!(matches!(next(&mut s.client), Event::Ready));
        assert_eq!(processes(s.dir.path()), 2);
        s.client.stop().join().unwrap();
        wait_for("stopped, but there", 5, || processes(s.dir.path()) == 0);

        let mut s = Real::new(deaf.clone(), &[]);
        assert!(matches!(next(&mut s.client), Event::Ready));
        drop(s.client);
        wait_for("dropped, but there", 5, || processes(s.dir.path()) == 0);

        // One that reads nothing, so that our writer is stuck.
        let s = Real::new(json!({"sleep": true}), &[]);
        wait_for("not started", 5, || processes(s.dir.path()) == 1);
        let conn = s.client.conn.as_ref().unwrap();
        conn.send(&json!("x".repeat(1024 * 1024)));
        thread::sleep(Duration::from_millis(200));
        drop(s.client);
        wait_for("dropped while writing, but there", 5, || {
            processes(s.dir.path()) == 0
        });

        // One that is about to start.
        let s = Real::new(deaf, &[]);
        drop(s.client);
        thread::sleep(Duration::from_secs(1));
        wait_for("dropped early, but there", 5, || {
            processes(s.dir.path()) == 0
        });

        // One that ends and leaves something behind, with the client still there.
        let mut s = Real::new(json!({"exit_on": "x/end", "child": true}), &[]);
        assert!(matches!(next(&mut s.client), Event::Ready));
        s.client.notify("x/end", Value::Null);
        is_stopped(&mut s.client, Instant::now(), "ended");
        wait_for("ended, but its child is there", 5, || {
            processes(s.dir.path()) == 0
        });
    }

    #[test]
    fn a_starting_server_gets_no_shutdown() {
        let s = Real::new(json!({"ignore": ["initialize"]}), &[]);
        wait_for("no initialize", 10, || s.log().contains("\"initialize\""));
        let Real { dir, client } = s;
        client.stop().join().unwrap();
        let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
        assert!(
            !log.contains("shutdown") && !log.contains("\"exit\""),
            "{log}"
        );
        wait_for("a process is left", 5, || processes(dir.path()) == 0);
    }

    #[test]
    fn a_server_does_not_see_the_keys() {
        assert!(
            std::env::var_os("CARGO_PKG_NAME").is_some(),
            "run it with cargo"
        );
        let mut s = Real::new(json!({"log_env": true}), &["CARGO_PKG_NAME"]);
        assert!(matches!(next(&mut s.client), Event::Ready));
        let log = s.log().to_uppercase();
        let has = |name: &str| log.lines().any(|l| l == name);
        assert!(!has("CARGO_PKG_NAME") && has("CARGO_PKG_VERSION"));
        assert!(has("RUSTUP_AUTO_INSTALL") && has("NODEFAULTCURRENTDIRECTORYINEXEPATH"));
    }
}
