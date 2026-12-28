//! What an AI agent starts to work in Nool: the Model Context Protocol on stdin and stdout, with
//! the hub of the Nool that is running behind it (../src/agents.rs).
//!
//! It keeps nothing but who the agent is. Every call goes to the hub on a connection of its own, so
//! Nool can be closed and opened while the agent runs.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value as Json, json};

const TOOLS: &str = include_str!("tools.json");
const INSTRUCTIONS: &str = include_str!("instructions.md");
/// Those that begin with `initialize`, the last first; then those where each request says all.
const OLD: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const NEW: &str = "2026-07-28";
/// Longer than the hub ever takes.
const LONG: Duration = Duration::from_secs(660);

const NOT_JSON: i64 = -32700;
const NO_REQUEST: i64 = -32600;
const NO_METHOD: i64 = -32601;
const NO_PARAMS: i64 = -32602;
const NO_VERSION: i64 = -32022;

fn main() {
    let door = door();
    let stays = Arc::new(AtomicBool::new(false));
    let agent = Arc::new(Mutex::new(json!({ "id": format!("{}-{:?}", std::process::id(), std::time::SystemTime::now()), "name": "Agent" })));
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(asked) = serde_json::from_str::<Json>(&line) else {
            say(&wrong(&Json::Null, NOT_JSON, "not JSON"));
            continue;
        };
        let Some(id) = asked.get("id").filter(|id| !id.is_null()).cloned() else { continue };
        let Some(method) = asked["method"].as_str() else {
            say(&wrong(&id, NO_REQUEST, "no method"));
            continue;
        };
        let params = &asked["params"];
        let meta = &params["_meta"];
        let client = [&params["clientInfo"], &meta["io.modelcontextprotocol/clientInfo"]].into_iter().find(|c| c.is_object());
        if let Some(name) = client.and_then(|c| c["title"].as_str().or(c["name"].as_str())) {
            agent.lock().unwrap()["name"] = name.into();
        }
        let version = meta["io.modelcontextprotocol/protocolVersion"].as_str();
        if let Some(other) = version.filter(|v| *v != NEW && !OLD.contains(v)) {
            let mut no = wrong(&id, NO_VERSION, "unsupported protocol version");
            no["error"]["data"] = json!({ "supported": supported(), "requested": other });
            say(&no);
            continue;
        }
        let new = version == Some(NEW);
        match method {
            "initialize" => {
                let wants = params["protocolVersion"].as_str().filter(|v| OLD.contains(v)).unwrap_or(OLD[0]);
                say(&right(&id, json!({ "protocolVersion": wants, "capabilities": { "tools": {} }, "serverInfo": me(), "instructions": INSTRUCTIONS }), new));
            }
            "server/discover" => {
                say(&right(&id, json!({ "supportedVersions": supported(), "capabilities": { "tools": {} }, "instructions": INSTRUCTIONS, "ttlMs": 3_600_000, "cacheScope": "public" }), true));
            }
            "ping" => say(&right(&id, json!({}), new)),
            "tools/list" => {
                let mut all = json!({ "tools": tools() });
                if new {
                    (all["ttlMs"], all["cacheScope"]) = (3_600_000.into(), "public".into());
                }
                say(&right(&id, all, new));
            }
            "tools/call" => {
                let Some(name) = params["name"].as_str().filter(|n| tools().iter().any(|t| t["name"] == *n)) else {
                    say(&wrong(&id, NO_PARAMS, "no such tool"));
                    continue;
                };
                let mut args = params["arguments"].clone();
                if let Err(no) = with_file(name, &mut args) {
                    say(&right(&id, json!({ "content": [{ "type": "text", "text": no }], "isError": true }), new));
                    continue;
                }
                let call = json!({ "agent": *agent.lock().unwrap(), "tool": name, "args": args });
                let door = door.clone();
                if !stays.swap(true, Ordering::AcqRel) {
                    stay(door.clone(), call["agent"].clone(), stays.clone());
                }
                // One may wait while others are answered.
                std::thread::spawn(move || {
                    let result = ask(&door, call).unwrap_or_else(|no| json!({ "content": [{ "type": "text", "text": no }], "isError": true }));
                    say(&right(&id, result, new));
                });
            }
            _ => say(&wrong(&id, NO_METHOD, "no such method")),
        }
    }
}

fn supported() -> Vec<&'static str> {
    [NEW].into_iter().chain(OLD).collect()
}

fn me() -> Json {
    json!({ "name": "nool", "title": "Nool", "version": env!("CARGO_PKG_VERSION") })
}

fn tools() -> Vec<Json> {
    serde_json::from_str(TOOLS).expect("tools.json is a list")
}

fn right(id: &Json, mut result: Json, new: bool) -> Json {
    if new {
        result["resultType"] = "complete".into();
        result["_meta"] = json!({ "io.modelcontextprotocol/serverInfo": me() });
    }
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn wrong(id: &Json, code: i64, message: &str) -> Json {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn say(it: &Json) {
    let mut out = std::io::stdout().lock();
    if writeln!(out, "{it}").and_then(|()| out.flush()).is_err() {
        std::process::exit(0); // nobody is there any more
    }
}

/// What may be put on a page. Everybody in a space gets it, so an agent that was talked into it is
/// not to put there what else is on this computer: keys and the like are not of these kinds, and
/// are kept in folders with a dot.
const KINDS: [&str; 17] =
    ["png", "jpg", "jpeg", "gif", "webp", "svg", "csv", "tsv", "json", "toml", "yaml", "yml", "xml", "bib", "txt", "md", "typ"];
/// More than the hub takes; it says how much that is.
const LARGE: u64 = 3 << 20;

/// Reads the file that is to be put on a page: this program can, and the hub need not.
fn with_file(tool: &str, args: &mut Json) -> Result<(), String> {
    let Some(path) = args["path"].as_str().filter(|_| tool == "add_file").map(str::to_owned) else { return Ok(()) };
    let work = std::env::current_dir().and_then(|d| d.canonicalize()).ok().filter(|d| d.parent().is_some());
    let places: Vec<PathBuf> = work.into_iter().chain([std::env::temp_dir(), "/tmp".into()].iter().filter_map(|d| d.canonicalize().ok())).collect();
    let (name, file) = file_at(Path::new(&path), &places)?;
    args["name"] = name.into();
    match file {
        Own::Bytes(bytes) => args["data"] = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>().into(),
        Own::Picture(path) => args["picture"] = path.to_string_lossy().into(),
    }
    Ok(())
}

/// What a file comes to the hub as. A PNG or JPEG goes by where it is, however large: Nool takes out
/// what the camera wrote in it, and stores a large one apart from the page.
#[derive(Debug, PartialEq)]
enum Own {
    Bytes(Vec<u8>),
    Picture(PathBuf),
}

fn file_at(path: &Path, places: &[PathBuf]) -> Result<(String, Own), String> {
    // As it really is, whatever links lead there.
    let real = path.canonicalize().map_err(|e| format!("{}: {e}", path.display()))?;
    let within = places.iter().filter_map(|p| real.strip_prefix(p).ok()).any(|p| !p.iter().any(|n| n.as_encoded_bytes().starts_with(b".")));
    if !within {
        let places: Vec<_> = places.iter().map(|p| p.display().to_string()).collect();
        return Err(format!("{} is not in a folder files can be put on a page from: {}. Nor can hidden ones", path.display(), places.join(", ")));
    }
    let kind = real.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if !KINDS.contains(&kind.as_str()) {
        return Err(format!("only these kinds of files can be put on a page: {}", KINDS.join(", ")));
    }
    let of = |e: std::io::Error| format!("{}: {e}", path.display());
    let about = std::fs::metadata(&real).map_err(of)?;
    let picture = matches!(kind.as_str(), "png" | "jpg" | "jpeg");
    if !about.is_file() || (about.len() > LARGE && !picture) {
        return Err(format!("{} is no file, or far too large", path.display()));
    }
    let name = real.file_name().unwrap_or_default().to_string_lossy().into();
    Ok((name, if picture { Own::Picture(real) } else { Own::Bytes(std::fs::read(&real).map_err(of)?) }))
}

/// The file that says where the hub is: beside this program as it was started, which is by a link
/// that Nool keeps in a folder of its own. Another folder can be given.
fn door() -> PathBuf {
    let mut args = std::env::args_os();
    let own = args.next().map(PathBuf::from).unwrap_or_default();
    let dir = args.next().map(PathBuf::from).or_else(|| own.parent().map(Path::to_path_buf));
    dir.unwrap_or_default().join("door")
}

/// Has a connection open for as long as this program runs, so that the hub sees when it ends: the
/// agent is then gone from where people see it. When Nool is closed that ends, and the next call
/// begins another.
fn stay(door: PathBuf, agent: Json, stays: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        if let Ok(stream) = begin(&door, json!({ "agent": agent, "tool": "stay" })) {
            (&stream).read_exact(&mut [0; 1]).ok(); // it says nothing, and ends
        }
        stays.store(false, Ordering::Release);
    });
}

/// Says something to the hub.
fn begin(door: &Path, mut call: Json) -> std::io::Result<TcpStream> {
    let to: Json = serde_json::from_slice(&std::fs::read(door)?).unwrap_or_default();
    let port = to["port"].as_u64().and_then(|p| u16::try_from(p).ok()).unwrap_or(0);
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
    call["key"] = to["key"].clone();
    stream.write_all(format!("{call}\n").as_bytes())?;
    Ok(stream)
}

fn ask(door: &Path, call: Json) -> Result<Json, String> {
    let closed = |_| "Nool is not open, or agents are not let in. Ask your user to open Nool and look under ⋯, agents.".to_string();
    let stream = begin(door, call).map_err(closed)?;
    let mut answer = String::new();
    let mut talk = || {
        stream.set_read_timeout(Some(LONG))?;
        BufReader::new(&stream).read_to_string(&mut answer)
    };
    let gone = |e: String| format!("Nool did not answer ({e}). It may have been closed; a change may or may not have been made.");
    talk().map_err(|e| gone(e.to_string()))?;
    serde_json::from_str(&answer).map_err(|_| gone("it broke off".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_is_meant_for_it_goes_on_a_page() {
        let dir = std::env::temp_dir().join(format!("nool-mcp-{}", std::process::id()));
        let (work, home) = (dir.join("work"), dir.join("home"));
        for d in [&work.join(".git"), &home] {
            std::fs::create_dir_all(d).unwrap();
        }
        for f in [work.join("a.csv"), work.join("key"), work.join(".git/a.txt"), home.join("b.csv")] {
            std::fs::write(f, "1,2").unwrap();
        }
        std::os::unix::fs::symlink(home.join("b.csv"), work.join("link.csv")).unwrap();
        let places = [work.canonicalize().unwrap()];
        let at = |p: &str| file_at(&work.join(p), &places);
        assert_eq!(at("a.csv").unwrap(), ("a.csv".into(), Own::Bytes(b"1,2".to_vec())));
        for not in ["key", ".git/a.txt", "link.csv", "../home/b.csv", "none.csv", "."] {
            assert!(at(not).is_err(), "{not}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_tools_are_a_list() {
        assert!(tools().len() > 20 && tools().iter().all(|t| t["name"].is_string() && t["inputSchema"]["type"] == "object"));
    }

    /// Claude Code cuts longer ones off without a word to anybody, and other programs may too.
    #[test]
    fn what_is_told_is_short_enough() {
        let long = |s: &str| s.len() > 2000;
        assert!(!long(INSTRUCTIONS), "{}", INSTRUCTIONS.len());
        assert!(tools().iter().all(|t| !long(t["description"].as_str().unwrap())));
    }
}
