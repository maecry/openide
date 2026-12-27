//! A scripted language server over any two pipes. `examples/fake_lsp.rs` takes this file in too, so
//! it uses nothing of the crate. It has its own few lines for the frames, to check ours with.
//!
//! The script, all of it optional; `$ROOT` in it stands for the `rootUri` of `initialize`:
//! `{"capabilities": {..}, "replies": {"<method>": <result>}, "diagnostics": {"<path>": [..]},
//! "send": [<message>, ..], "ignore": ["<method>"], "refuse": ["<method>"], "exit_on": "<method>", "log_env": true}`.
//! What is under `send` goes out after `initialized`.
//! A request without a reply in it is answered with null, one under `refuse` with an error. A path is from the root, or a whole URI.

use std::io::{self, BufRead, BufReader, Read, Write};

use serde_json::{Value, json};

/// `None` at the end of the input.
pub fn read_message(read: &mut impl BufRead) -> io::Result<Option<Value>> {
    let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_owned());
    let mut length = None;
    loop {
        let mut line = String::new();
        if read.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let line = line
            .strip_suffix("\r\n")
            .ok_or_else(|| bad("line without CRLF"))?;
        if line.is_empty() {
            break;
        }
        let number = line
            .strip_prefix("Content-Length: ")
            .ok_or_else(|| bad(line))?;
        length = Some(number.parse().map_err(|_| bad(line))?);
    }
    let mut body = vec![0; length.ok_or_else(|| bad("no length"))?];
    read.read_exact(&mut body)?;
    Ok(Some(serde_json::from_slice(&body)?))
}

pub fn write_message(write: &mut impl Write, message: &Value) -> io::Result<()> {
    let body = message.to_string();
    write!(write, "Content-Length: {}\r\n\r\n{body}", body.len())?;
    write.flush()
}

/// Until the input ends, or `exit`, or the script's `exit_on`. `log` gets each message as one line.
pub fn serve(
    mut script: Value,
    read: impl Read,
    mut write: impl Write,
    mut log: impl FnMut(&str),
) -> io::Result<()> {
    if script["log_env"] == true {
        std::env::vars_os().for_each(|(name, _)| log(&name.to_string_lossy()));
    }
    let mut read = BufReader::new(read);
    while let Some(message) = read_message(&mut read)? {
        log(&message.to_string());
        let method = message["method"].as_str().unwrap_or_default();
        if script["exit_on"] == method {
            break;
        }
        let ignored = script["ignore"].as_array();
        if ignored.is_some_and(|all| all.iter().any(|m| m == method)) {
            continue;
        }
        let params = &message["params"];
        match method {
            "exit" => break,
            "initialize" => {
                let root = params["rootUri"].as_str().unwrap_or_default();
                script = serde_json::from_str(&script.to_string().replace("$ROOT", root))?;
                if script["capabilities"].is_null() {
                    script["capabilities"] = json!({});
                }
                script["replies"]["initialize"] = json!({"capabilities": script["capabilities"]});
            }
            "initialized" => {
                for message in script["send"].as_array().into_iter().flatten() {
                    write_message(&mut write, message)?;
                }
            }
            "textDocument/didOpen" | "textDocument/didChange" => {
                let document = &params["textDocument"];
                let uri = document["uri"].as_str().unwrap_or_default();
                let is_it = |path: &str| {
                    let root = uri.strip_suffix(path);
                    root.is_some_and(|r| r.is_empty() || r.ends_with('/'))
                };
                let all = script["diagnostics"].as_object();
                if let Some((_, found)) = all.and_then(|a| a.iter().find(|(path, _)| is_it(path))) {
                    let params =
                        json!({"uri": uri, "version": document["version"], "diagnostics": found});
                    let method = "textDocument/publishDiagnostics";
                    let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
                    write_message(&mut write, &message)?;
                }
            }
            _ => {}
        }
        if !method.is_empty() && message.get("id").is_some() {
            let result = &script["replies"][method];
            let mut reply = json!({"jsonrpc": "2.0", "id": message["id"], "result": result});
            let refused = script["refuse"].as_array();
            if refused.is_some_and(|all| all.iter().any(|m| m == method)) {
                reply = json!({"jsonrpc": "2.0", "id": message["id"], "error": {"code": -32803, "message": "no"}});
            }
            write_message(&mut write, &reply)?;
        }
    }
    Ok(())
}
