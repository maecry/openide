//! Speaks the extension host's side of the protocol, for tests. It takes the place of `bun.exe`: the last argument but
//! one is its script, JSON:
//!
//! - `log`: a file. A line of JSON for each thing that happens: `start` (`pid`, `cwd`, `args`, the
//!   variables in `env`), `child` (its process id), `init` (what it is told at first), `request` (service, method,
//!   arguments), `reply` (the number of a call of ours, from 1, and its value), `error` (the same), `sent` (how many of
//!   the flood are written).
//! - `calls`: `[service, method, arguments..]`, made after `$startExtensionHost`. The service may be its number.
//! - `answers`: by method, a value or `{"error": "text"}`. Others get `undefined`.
//! - `silent`: methods that get no answer.
//! - `raw`: bytes to write after `$startExtensionHost`, and `messages`: contents of whole frames.
//! - `values`: n, a call with the arguments `[0]`, n times.
//! - `flood`: `[n, m]`, n calls with m bytes each.
//! - `stderr`: a text to write there at the start.
//! - `exit_on`: a method. The fake ends when that is called, without an answer.
//! - `start_child`, `never_connect`, `ignore_terminate`, `deaf` (reads nothing after the start) and
//!   `exit_after_ready`: true or not there.

use std::fs::File;
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream as Stream;
use std::path::Path;
use std::process::{Command, Stdio, exit};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use exthost::frame::{Frame, FrameReader, FrameType, encode_frame};
#[cfg(windows)]
use exthost::pipe::Stream;
use exthost::rpc::{Arg, Message, Reply, decode, encode};
use exthost::{proxy_id, proxy_name};
use serde_json::{Value, json};

struct Host {
    script: Value,
    log: File,
    out: Mutex<(Stream, u32)>,
}

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let script = std::fs::read(&args[args.len() - 2]).expect("a script");
    let script: Value = serde_json::from_slice(&script).expect("JSON");
    let log = script["log"].as_str().expect("a log");
    let log = File::options().append(true).create(true).open(log).unwrap();
    let text = |part: std::ffi::OsString| part.to_string_lossy().into_owned();
    let env = std::env::vars_os().map(|(name, value)| (text(name), json!(text(value))));
    let env: serde_json::Map<_, _> = env.collect();
    let cwd = std::env::current_dir().unwrap();
    let start = json!({ "pid": std::process::id(), "cwd": cwd, "args": &args[1..], "env": env });
    note(&log, "start", start);
    if let Some(text) = script["stderr"].as_str() {
        eprint!("{text}");
    }
    if script["start_child"] == true {
        let (program, args) = match cfg!(windows) {
            true => ("ping", vec!["-n", "60", "127.0.0.1"]),
            false => ("sleep", vec!["60"]),
        };
        let mut child = Command::new(program);
        child.args(args).stdin(Stdio::null());
        let child = child.stdout(Stdio::null()).stderr(Stdio::null()).spawn();
        note(&log, "child", json!(child.unwrap().id()));
    }
    if script["never_connect"] == true {
        sleep();
    }
    let pipe = std::env::var_os("VSCODE_EXTHOST_IPC_HOOK").expect("the pipe's name");
    let stream = Stream::connect(Path::new(&pipe)).expect("the app listens");
    let input = stream.try_clone().unwrap();
    let out = Mutex::new((stream, 0));
    let host = Arc::new(Host { script, log, out });
    host.send(vec![2]); // ready
    host.read(input);
    // The pipe is closed.
    if host.script["ignore_terminate"] == true {
        sleep();
    }
}

/// Longer than any test waits.
fn sleep() -> ! {
    std::thread::sleep(Duration::from_secs(60));
    exit(0)
}

fn note(mut log: &File, what: &str, value: Value) {
    let line = format!("{}\n", json!({ what: value }));
    log.write_all(line.as_bytes()).unwrap();
}

impl Host {
    fn read(self: &Arc<Self>, mut input: Stream) {
        let (mut frames, mut told) = (FrameReader::default(), false);
        let mut chunk = vec![0; 64 * 1024];
        while let Ok(n @ 1..) = input.read(&mut chunk) {
            frames.push(&chunk[..n]);
            while let Some(frame) = frames.next_frame().expect("a frame") {
                if frame.kind != FrameType::Regular {
                    continue;
                }
                if frame.data == [3] {
                    if self.script["ignore_terminate"] != true {
                        exit(0);
                    }
                } else if told {
                    self.message(decode(&frame.data).expect("a message"));
                } else {
                    told = true;
                    note(
                        &self.log,
                        "init",
                        serde_json::from_slice(&frame.data).unwrap(),
                    );
                    self.send(vec![1]); // initialized
                }
            }
        }
    }

    fn message(self: &Arc<Self>, message: Message) {
        let plain = |arg: Arg| match arg {
            Arg::Json(value) => value,
            other => json!(format!("{other:?}")),
        };
        match message {
            Message::Request {
                req,
                rpc_id,
                method,
                args,
                ..
            } => {
                let args: Vec<_> = args.into_iter().map(plain).collect();
                note(
                    &self.log,
                    "request",
                    json!([proxy_name(rpc_id), method, args]),
                );
                if self.script["exit_on"] == json!(method) {
                    exit(3);
                }
                let silent = self.script["silent"].as_array();
                if !silent.is_some_and(|all| all.contains(&json!(method))) {
                    let answer = match self.script["answers"].get(&method) {
                        None => Message::ReplyOk {
                            req,
                            value: Reply::Empty,
                        },
                        Some(value) => match value["error"].as_str() {
                            Some(text) => Message::ReplyErr {
                                req,
                                error: Some(json!({ "$isError": true, "message": text })),
                            },
                            None => Message::ReplyOk {
                                req,
                                value: Reply::Json(value.clone()),
                            },
                        },
                    };
                    self.send(encode(&answer));
                }
                if method == "$startExtensionHost" {
                    let host = self.clone();
                    // Of its own, as a flood stops when the app reads no more.
                    std::thread::spawn(move || host.act());
                    if self.script["deaf"] == true {
                        sleep();
                    }
                }
            }
            Message::ReplyOk { req, value } => {
                let value = match value {
                    Reply::Json(value) => value,
                    Reply::Empty => Value::Null,
                    other => json!(format!("{other:?}")),
                };
                note(&self.log, "reply", json!([req, value]));
            }
            Message::ReplyErr { req, error } => note(&self.log, "error", json!([req, error])),
            _ => {}
        }
    }

    fn act(&self) {
        if self.script["exit_after_ready"] == true {
            exit(3);
        }
        for bytes in self.script["messages"].as_array().into_iter().flatten() {
            self.send(serde_json::from_value(bytes.clone()).unwrap());
        }
        if let Some(count) = self.script["values"].as_u64() {
            let args = format!("[{}[0]]", "[0],".repeat(count as usize - 1));
            let len = (args.len() as u32).to_be_bytes();
            let head = [
                1,
                0,
                0,
                0,
                200,
                proxy_id("MainThreadCommands"),
                2,
                b'$',
                b'v',
            ];
            self.send([&head[..], &len, args.as_bytes()].concat());
        }
        if let Ok(raw) = serde_json::from_value::<Vec<u8>>(self.script["raw"].clone()) {
            self.out.lock().unwrap().0.write_all(&raw).ok();
        }
        let mut req = 0;
        let mut call = |service: &Value, method: &Value, args: &[Value]| {
            req += 1;
            let rpc_id = match service.as_str() {
                Some(name) => proxy_id(name),
                None => service.as_u64().unwrap() as u8,
            };
            self.send(encode(&Message::Request {
                req,
                rpc_id,
                method: method.as_str().unwrap().into(),
                args: args.iter().cloned().map(Arg::Json).collect(),
                cancellable: false,
            }));
        };
        for one in self.script["calls"].as_array().into_iter().flatten() {
            let one = one.as_array().unwrap();
            call(&one[0], &one[1], &one[2..]);
        }
        if let [Some(count), Some(size)] = [0, 1].map(|i| self.script["flood"][i].as_u64()) {
            let text = json!("x".repeat(size as usize));
            for i in 0..count {
                let args = [json!(i), text.clone()];
                call(&json!("MainThreadCommands"), &json!("$flood"), &args);
                note(&self.log, "sent", json!(i + 1));
            }
        }
    }

    fn send(&self, data: Vec<u8>) {
        let mut out = self.out.lock().unwrap();
        out.1 += 1;
        let (kind, id) = (FrameType::Regular, out.1);
        let mut bytes = Vec::new();
        encode_frame(
            &Frame {
                kind,
                id,
                ack: 0,
                data,
            },
            &mut bytes,
        );
        // The app may be gone: the reader sees that.
        out.0.write_all(&bytes).ok();
    }
}
