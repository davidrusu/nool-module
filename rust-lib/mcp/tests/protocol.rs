//! Both ways of speaking the protocol, with a hub that says back what it is asked.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value as Json, json};

struct Agent(Child, ChildStdin, BufReader<ChildStdout>);

impl Agent {
    fn new(dir: &std::path::Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_nool-mcp")).arg(dir).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let (to, from) = (child.stdin.take().unwrap(), BufReader::new(child.stdout.take().unwrap()));
        Agent(child, to, from)
    }

    fn say(&mut self, line: &str) {
        writeln!(self.1, "{line}").unwrap();
    }

    fn ask(&mut self, method: &str, params: Json) -> Json {
        self.say(&json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params }).to_string());
        self.hear()
    }

    fn hear(&mut self) -> Json {
        let mut line = String::new();
        self.2.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

fn dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("nool-mcp-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn as_it_was_until_2026() {
    let dir = dir("old");
    let hub = TcpListener::bind("127.0.0.1:0").unwrap();
    std::fs::write(dir.join("door"), json!({ "port": hub.local_addr().unwrap().port(), "key": "k" }).to_string()).unwrap();
    let mut a = Agent::new(&dir);
    let hello = a.ask("initialize", json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "claude-code", "title": "Claude Code", "version": "3" } }));
    assert_eq!((&hello["id"], &hello["result"]["protocolVersion"]), (&json!(7), &json!("2025-06-18")));
    assert!(hello["result"]["instructions"].as_str().unwrap().contains("Typst") && hello["result"].get("resultType").is_none());
    // Nothing is said to what asks for no answer.
    a.say(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    assert_eq!(a.ask("ping", json!({}))["result"], json!({}));
    let tools = a.ask("tools/list", json!({}))["result"]["tools"].clone();
    assert!(tools.as_array().unwrap().iter().all(|t| t["name"].is_string() && t["description"].is_string() && t["inputSchema"]["type"] == "object"));

    // One connection is held for as long as the agent runs; the other is the call.
    let said = std::thread::spawn(move || {
        let mut both = [(); 2].map(|()| {
            let (stream, _) = hub.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            (stream, serde_json::from_str::<Json>(&line).unwrap())
        });
        both.sort_by_key(|(_, said)| said["tool"] == "stay");
        let [(mut stream, said), (held, stays)] = both;
        assert_eq!((&stays["tool"], &stays["agent"], &stays["key"]), (&json!("stay"), &said["agent"], &said["key"]));
        held.set_nonblocking(true).unwrap();
        assert_eq!((&held).read(&mut [0; 1]).unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        stream.write_all(br#"{"content":[{"type":"text","text":"a\nb"}]}"#).unwrap();
        said
    });
    let got = a.ask("tools/call", json!({ "name": "read_page", "arguments": { "page": "ab" } }));
    assert_eq!(got["result"], json!({ "content": [{ "type": "text", "text": "a\nb" }] }));
    let said = said.join().unwrap();
    assert_eq!((&said["key"], &said["tool"], &said["args"]["page"], &said["agent"]["name"]), (&json!("k"), &json!("read_page"), &json!("ab"), &json!("Claude Code")));

    // The hub is gone by now.
    let got = a.ask("tools/call", json!({ "name": "read_page" }));
    assert!(got["result"]["isError"] == true && got["result"]["content"][0]["text"].as_str().unwrap().contains("not open"));
    assert_eq!(a.ask("tools/call", json!({ "name": "rm" }))["error"]["code"], -32602);
    assert_eq!(a.ask("resources/list", json!({}))["error"]["code"], -32601);
    a.say("{");
    assert_eq!(a.hear()["error"]["code"], -32700);
}

#[test]
fn as_it_is_since() {
    let mut a = Agent::new(&dir("new"));
    let meta = |v: &str| json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": v, "io.modelcontextprotocol/clientCapabilities": {} } });
    let found = a.ask("server/discover", meta("2026-07-28"))["result"].clone();
    assert!(found["supportedVersions"][0] == "2026-07-28" && found["resultType"] == "complete" && found["ttlMs"].is_number() && found["cacheScope"] == "public");
    let list = a.ask("tools/list", meta("2026-07-28"))["result"].clone();
    assert!(list["resultType"] == "complete" && list["ttlMs"].is_number() && list["tools"].as_array().unwrap().len() > 9);
    let no = a.ask("tools/list", meta("2031-01-01"))["error"].clone();
    assert_eq!((&no["code"], &no["data"]["requested"]), (&json!(-32022), &json!("2031-01-01")));
}
