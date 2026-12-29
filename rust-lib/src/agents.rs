//! AI agents on this computer, at work in the joined spaces beside the people.
//!
//! An agent starts `nool-mcp` (../mcp), which hands each of its calls over here on a connection of
//! its own: one line of JSON there, one back. Nobody is let in until the user says so. Then the
//! folder `agents` of the state directory has the program, by a link, and the `door`: the port, on
//! this computer alone, and the key to say, which only the user's own programs can read.
//!
//! The user says for each space what they may do in it: nothing until then (`May`).
//!
//! An agent is one of those in a space: it is seen where it works, its comments have its name, and
//! it undoes what it did itself. All it does goes the way of a UI's gestures (`Shared::author`).
//!
//! An agent thinks for seconds between reading a page and changing it, and people go on writing
//! meanwhile. So what it changes it changes at a cursor (`Reading`): the page as it was told of it,
//! with the version of each block (seen.rs). An edit is made to the characters it saw and lands
//! among what others wrote since; what cannot be meant any more is refused. Each change answers
//! with the next cursor, and what is new since a cursor is what others did.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hashseq::value::{KIND_SEQ, Value, object_id};
use hashseq::hashweb::HashWebClock;
use hashseq::{Clock, HashWeb, Id, Op};
use nool_typeset::process::{Page, program};
use nool_typeset::{Block, Bytes, Drawn, Mistake, Screen, What};
use serde_json::{Value as Json, json};

use crate::access::write_whole;
use crate::error::{HubError, HubResult, core_id};
use crate::hub::{Shared, unix_ms};
use crate::kb::{self, TreeNode};
use crate::kb_edit::{self, Actor};
use crate::{hands, md, version};
use crate::seen::{self, Version};
use crate::space::SpaceState;
use crate::undo::{self, Kind, Scope};

mod boards;
mod edit;
mod links;
mod more;
use more::{by, difference};

/// What one call may say.
const MAX_CALL: u64 = 8 << 20;
/// So many calls at once.
const MAX_CALLS: usize = 64;
/// How long an agent is seen where it last was.
const STAYS: Duration = Duration::from_secs(60);
/// How long the process that sets its pages is kept for the next.
const IDLE: Duration = Duration::from_secs(120);
/// How long a page may take to be set.
const SET: Duration = Duration::from_secs(40);
/// How long a picture may take to be stored.
const STORED: Duration = Duration::from_secs(300);
/// Others are done when nothing has changed for so long.
const DONE: Duration = Duration::from_millis(2000);
/// The longest it waits for something new, in seconds.
const LONGEST: u64 = 600;
/// What is read of a page at once, in bytes.
const PART: usize = 60_000;
const FOUND: usize = 40;
/// The letters of an id that are shown.
const SHORT: usize = 8;

/// Cursors kept in a space: so many, with so many bytes of text.
const CURSORS: usize = 1000;
const CURSORS_TEXT: usize = 16 << 20;
/// Checkpoints kept in a space: of so many objects in all.
const POINTS: usize = 500_000;
/// How much of a block is told when it is new.
const GIST: usize = 200;
/// As many blocks of a new page are told of among what is new.
const BEGINS: usize = 4;

/// The width of the text, in points: what it is in Nool.
const WIDTH: f64 = 540.0;
/// Pictures of a page: so many pixels to a point, so high, so many at once.
const SCALE: f32 = 1.6;
const HIGH: u32 = 1200;
const SHEETS: usize = 4;

/// A picture as it goes on a page, or why there is none.
type Made = Result<Vec<u8>, String>;

/// What agents may do in a space; each has what is before it too.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum May {
    #[default]
    Nothing,
    Read,
    Comment,
    Edit,
}

impl May {
    pub(crate) const ALL: [(May, &str); 4] = [(May::Nothing, "nothing"), (May::Read, "read"), (May::Comment, "comment"), (May::Edit, "edit")];

    pub(crate) fn name(self) -> &'static str {
        May::ALL[self as usize].1
    }

    pub(crate) fn named(name: &str) -> Option<May> {
        May::ALL.iter().find(|m| m.1 == name).map(|m| m.0)
    }
}

#[derive(Default)]
pub(crate) struct Agents {
    dir: Option<PathBuf>,
    /// By space; kept in the file `spaces.json`.
    may: Mutex<BTreeMap<String, May>>,
    open: Mutex<Option<Door>>,
    known: Mutex<HashMap<String, Agent>>,
    calls: AtomicUsize,
    /// Pictures that are being made ready, by the number of each, and who waits for it.
    pictures: Mutex<HashMap<u64, mpsc::Sender<Made>>>,
    asked: AtomicU64,
    /// The page set last, by a process of its own: the one the user looks at is left alone.
    set: Mutex<Option<(Id, Page, Instant)>>,
}

struct Door {
    port: u16,
    listens: JoinHandle<()>,
}

struct Agent {
    name: String,
    /// Tells it from the others, in presence and in what it can undo.
    n: u64,
    at: Instant,
    at_ms: u64,
    did: String,
    place: Option<Place>,
}

/// Where an agent was last: a block of a page, by its origin, and what its caret stands at there, as
/// presence has them.
struct Place {
    space: String,
    page: Id,
    at: Option<(Id, String)>,
}

/// A page, as far as an agent is told of it.
#[derive(Clone, Default, PartialEq)]
struct Seen {
    title: String,
    kind: Option<String>,
    blocks: Vec<(Id, String)>,
    /// How many seconds a block has to run, of those for which it was said.
    limits: Vec<(Id, u32)>,
    threads: Vec<Thread>,
}

/// What a cursor stands for: a page as an agent was told of it.
#[derive(Clone)]
struct Reading {
    page: Id,
    seen: Seen,
    /// The version of each block that text is.
    versions: HashMap<Id, Arc<Version>>,
    /// The blocks that somebody's caret is in, while it is being changed.
    taken: HashSet<Id>,
}

/// What agents know of a space.
#[derive(Default)]
pub(crate) struct Reads {
    /// The readings of its pages that cursors stand for, the latest last.
    pages: VecDeque<(String, Arc<Reading>)>,
    /// What checkpoints stand for, the latest last: which agent's, and the tips of every object, as
    /// a hello has them (sync.rs), but that what the agent has done itself since is in them.
    points: VecDeque<(String, u64, HashWebClock)>,
    /// The comments the user of this hub wrote since it started, by the last letter of each.
    users: HashSet<Id>,
}

#[derive(Clone, PartialEq)]
struct Thread {
    tag: Id,
    block: Option<Id>,
    quote: String,
    messages: Vec<Message>,
}

#[derive(Clone, PartialEq)]
struct Message {
    who: String,
    text: String,
    id: Id,
}

/// An answer, as MCP has it.
type Content = Vec<Json>;

fn say(text: impl Into<String>) -> Content {
    vec![json!({ "type": "text", "text": text.into() })]
}

fn lock<T>(it: &Mutex<T>) -> MutexGuard<'_, T> {
    it.lock().unwrap_or_else(|p| p.into_inner())
}

// --- the door ------------------------------------------------------------------------------------

impl Agents {
    pub(crate) fn new(dir: Option<PathBuf>) -> Self {
        let agents = Agents { dir, ..Agents::default() };
        let kept = agents.file("spaces.json").and_then(std::fs::read).unwrap_or_default();
        let kept: BTreeMap<String, String> = serde_json::from_slice(&kept).unwrap_or_default();
        *lock(&agents.may) = kept.into_iter().filter_map(|(space, may)| Some((space, May::named(&may)?))).collect();
        agents
    }

    pub(crate) fn may(&self, space: &str) -> May {
        lock(&self.may).get(space).copied().unwrap_or_default()
    }

    pub(crate) fn let_do(&self, space: &str, may: May) -> std::io::Result<()> {
        lock(&self.may).insert(space.into(), may);
        self.keep()
    }

    fn keep(&self) -> std::io::Result<()> {
        let all = lock(&self.may);
        let names: BTreeMap<&str, &str> = all.iter().filter(|a| *a.1 > May::Nothing).map(|(s, m)| (s.as_str(), m.name())).collect();
        let file = self.file("spaces.json")?;
        std::fs::create_dir_all(file.with_file_name(""))?;
        write_whole(&file, json!(names).to_string().as_bytes(), true)
    }

    fn file(&self, name: &str) -> std::io::Result<PathBuf> {
        self.dir.as_ref().map(|d| d.join(name)).ok_or_else(|| std::io::Error::other("there is no folder to keep them in"))
    }

    pub(crate) fn were_let_in(&self) -> bool {
        self.file("door").is_ok_and(|d| d.exists())
    }

    pub(crate) fn let_in(&self) -> bool {
        lock(&self.open).is_some()
    }

    /// What an agent starts.
    pub(crate) fn program(&self) -> String {
        self.file("nool-mcp").map(|p| p.display().to_string()).unwrap_or_default()
    }

    /// The agents heard of, the latest first: the name, when, and what each did.
    pub(crate) fn known(&self) -> Vec<(String, u64, String)> {
        let mut all: Vec<_> = lock(&self.known).values().map(|a| (a.name.clone(), a.at_ms, a.did.clone())).collect();
        all.sort_by_key(|a| std::cmp::Reverse(a.1));
        all
    }

    pub(crate) fn open(shared: &Arc<Shared>) -> std::io::Result<()> {
        let agents = &shared.agents;
        let mut open = lock(&agents.open);
        if open.is_some() {
            return Ok(());
        }
        let (door, link) = (agents.file("door")?, agents.file("nool-mcp")?);
        std::fs::create_dir_all(door.with_file_name(""))?;
        // Where the program is changes with every version of Nool; the link is where it was.
        std::fs::remove_file(&link).ok();
        std::os::unix::fs::symlink(program("nool-mcp"), &link)?;
        let mut key = [0u8; 32];
        getrandom::getrandom(&mut key).map_err(std::io::Error::other)?;
        let key = hex::encode(key);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let hub = shared.clone();
        let listens = std::thread::Builder::new().name("nool-agents".into()).spawn({
            let key = key.clone();
            move || listen(&hub, &listener, &key)
        })?;
        write_whole(&door, json!({ "port": port, "key": key }).to_string().as_bytes(), true)?;
        *open = Some(Door { port, listens });
        Ok(())
    }

    /// The picture at `path` as it goes on a page: without what a camera wrote into it, and a large
    /// one as a small one that says where the large one is stored. The view does that (`t::AgentsPictureEvent`).
    fn picture(&self, shared: &Shared, path: &str) -> HubResult<Vec<u8>> {
        let (tell, told) = mpsc::channel();
        let id = self.asked.fetch_add(1, Ordering::Relaxed);
        lock(&self.pictures).insert(id, tell);
        shared.want_picture(id, path);
        let made = told.recv_timeout(STORED);
        lock(&self.pictures).remove(&id);
        match made {
            Ok(Ok(bytes)) => Ok(bytes),
            Ok(Err(why)) => Err(HubError::failed(format!("the picture is not on the page: {why}. One of up to 120 KB needs no storage"))),
            Err(_) => Err(HubError::failed("the picture is not on the page: Nool did not get it ready in time")),
        }
    }

    pub(crate) fn picture_made(&self, id: u64, made: Made) {
        if let Some(waits) = lock(&self.pictures).remove(&id) {
            waits.send(made).ok();
        }
    }

    /// Of every space: whoever lets them into one again has not opened the others.
    pub(crate) fn shut_out(&self) -> std::io::Result<()> {
        self.close();
        lock(&self.may).clear();
        self.keep()?;
        std::fs::remove_file(self.file("door")?)
    }

    /// Nool is closing, and lets them in again when it is opened.
    pub(crate) fn close(&self) {
        let Some(door) = lock(&self.open).take() else { return };
        // It sees that it is closed when somebody comes.
        if TcpStream::connect((Ipv4Addr::LOCALHOST, door.port)).is_ok() {
            door.listens.join().ok();
        }
        lock(&self.set).take();
        lock(&self.known).values_mut().for_each(|a| a.place = None);
    }

    /// Every few seconds: says where they are, and ends what is not used.
    pub(crate) fn tick(&self, shared: &Shared) {
        if let Ok(mut set) = self.set.try_lock()
            && set.as_ref().is_some_and(|s| s.2.elapsed() > IDLE)
        {
            set.take();
        }
        let here: Vec<_> = lock(&self.known).values().filter(|a| a.at.elapsed() < STAYS).filter_map(Agent::state).collect();
        if here.is_empty() {
            return;
        }
        let mut st = shared.lock();
        for (space, state) in here {
            if st.spaces.contains_key(&space) && self.may(&space) >= May::Read {
                st.presence.entry(space).or_default().announce(&state, Instant::now()).ok();
            }
        }
    }
}

impl Agent {
    fn sid(&self) -> String {
        format!("agent-{:x}", self.n)
    }

    /// Where it is, as a UI says it.
    fn state(&self) -> Option<(String, String)> {
        let Place { space, page, at } = self.place.as_ref()?;
        let (block, caret) = at.as_ref().map_or_else(Default::default, |(b, c)| (hex::encode(b.0), c.as_str()));
        let state = json!({ "sid": self.sid(), "name": self.name, "color": "#d8a03d", "page": hex::encode(page.0), "block": block, "caret": caret });
        Some((space.clone(), state.to_string()))
    }
}

fn listen(shared: &Arc<Shared>, listener: &TcpListener, key: &str) {
    for stream in listener.incoming() {
        if !shared.agents.let_in() {
            // Not yet, or no more. The lock is held until it is open.
            break;
        }
        let Ok(stream) = stream else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        if shared.agents.calls.fetch_add(1, Ordering::AcqRel) >= MAX_CALLS {
            shared.agents.calls.fetch_sub(1, Ordering::AcqRel);
            continue;
        }
        let (hub, key) = (shared.clone(), key.to_string());
        let one = std::thread::Builder::new().name("nool-agent".into()).spawn(move || {
            answer(&hub, &stream, &key).ok();
            hub.agents.calls.fetch_sub(1, Ordering::AcqRel);
        });
        if one.is_err() {
            shared.agents.calls.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

fn answer(shared: &Shared, stream: &TcpStream, key: &str) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut line = String::new();
    BufReader::new(stream.take(MAX_CALL)).read_line(&mut line)?;
    let call: Json = serde_json::from_str(&line).unwrap_or_default();
    // As digests, so that how long it takes says nothing of the key.
    if blake3::hash(call["key"].as_str().unwrap_or_default().as_bytes()) != blake3::hash(key.as_bytes()) {
        return Ok(());
    }
    if call["tool"] == "stay" {
        return stay(shared, stream, &call["agent"]["id"]);
    }
    let done = Call::new(shared, &call).and_then(|c| c.run(call["tool"].as_str().unwrap_or_default()));
    let out = match done {
        Ok(content) => json!({ "content": content }),
        Err(e) => json!({ "content": say(e.detail), "isError": true }),
    };
    let mut stream = stream;
    stream.write_all(out.to_string().as_bytes())
}

/// An agent's program holds this open as long as it runs: when it ends, the agent is gone too.
fn stay(shared: &Shared, mut stream: &TcpStream, agent: &Json) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_millis(250)))?;
    while shared.agents.let_in() {
        match stream.read(&mut [0; 16]) {
            Ok(0) => break,
            Err(e) if !matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => break,
            _ => {}
        }
    }
    let gone = agent.as_str().and_then(|id| lock(&shared.agents.known).get_mut(id).and_then(|a| Some((a.place.take()?.space, a.sid()))));
    if let Some((space, sid)) = gone {
        shared.lock().presence.entry(space).or_default().gone(&sid);
    }
    Ok(())
}

// --- the tools -----------------------------------------------------------------------------------

/// The tools, what each did, as the user is told it, and what an agent must be let do for it.
const TOOLS: [(&str, &str, May); 26] = [
    ("list_spaces", "looked at the spaces", May::Nothing),
    ("list_pages", "looked at the pages", May::Read),
    ("read_board", "looked at", May::Read),
    ("search", "searched", May::Read),
    ("read_page", "read", May::Read),
    ("view_page", "looked at", May::Read),
    ("read_file", "read a file of", May::Read),
    ("compute", "computed something on", May::Read),
    ("list_comments", "read the comments", May::Read),
    ("page_history", "looked at the history of", May::Read),
    ("list_trash", "looked in the trash", May::Read),
    ("whats_new", "looked at what is new", May::Read),
    ("wait_for_changes", "is waiting for changes on", May::Read),
    ("comment", "commented on", May::Comment),
    ("reply", "replied on", May::Comment),
    ("create_page", "made", May::Edit),
    ("edit", "wrote on", May::Edit),
    ("add_file", "put a file on", May::Edit),
    ("rename_page", "renamed", May::Edit),
    ("move_page", "moved", May::Edit),
    ("arrange_board", "arranged", May::Edit),
    ("delete_page", "put in the trash", May::Edit),
    ("restore_page", "put back", May::Edit),
    ("undo", "undid something on", May::Edit),
    ("redo", "did something again on", May::Edit),
    ("mark_ready", "marked ready", May::Edit),
];
/// Those that are at no page.
const ANYWHERE: [&str; 6] = ["list_spaces", "list_pages", "search", "list_comments", "list_trash", "whats_new"];

/// One call of an agent.
struct Call<'a> {
    shared: &'a Shared,
    args: &'a Json,
    /// Which agent, in `Agents::known`.
    id: String,
    name: String,
    n: u64,
    /// What it does and what it must be let do for that, as `TOOLS` has it.
    did: &'static str,
    needs: May,
}

/// `id` as it is shown.
fn short(id: &Id) -> String {
    hex::encode(id.0)[..SHORT].into()
}

/// The one of `all` that begins as `said`.
fn meant(all: impl IntoIterator<Item = Id>, said: &str, what: &str) -> HubResult<Id> {
    let said = said.trim().to_lowercase();
    let mut like = all.into_iter().filter(|id| said.len() >= 4 && hex::encode(id.0).starts_with(&said));
    match (like.next(), like.next()) {
        (Some(id), None) => Ok(id),
        (Some(_), Some(_)) => Err(HubError::invalid(format!("more than one {what} begins with {said:?}: give more of the id"))),
        _ if said.chars().all(|c| c.is_ascii_hexdigit()) => Err(HubError::not_found(format!("there is no {what} {said:?} here now"))),
        _ => Err(HubError::invalid(format!("a {what} is named by its id, eight letters and digits, not {said:?}"))),
    }
}

/// What an agent writes, without what stands for something else in a text.
fn clean(text: &str) -> String {
    kb::wire_text(text.replace("\r\n", "\n").replace(md::ATOM, ""))
}

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The kind of a page, in a word.
fn kind_of(kind: Option<&str>) -> &str {
    kind.filter(|k| !k.is_empty()).unwrap_or("markdown")
}

fn is_typst(kind: Option<&str>) -> bool {
    matches!(kind, Some(kb::TYPST | kb::FORMATTING))
}

fn read(sp: &SpaceState, page: &Id) -> HubResult<Seen> {
    let web = &sp.web;
    let kv = web.kv(page).ok_or_else(|| HubError::not_found("no such page"))?;
    let title = kb::strings_of(web, kv, "title").into_iter().next().unwrap_or_default();
    let source = kb::source(web, page);
    let limits = source.iter().filter(|b| b.limit != kb::LIMIT).map(|b| (b.obj, b.limit)).collect();
    let blocks = source.into_iter().map(|b| (b.obj, b.text)).collect();
    Ok(Seen { title, kind: kb::page_kind(web, page), threads: threads_of(sp, page)?, limits, blocks })
}

fn threads_of(sp: &SpaceState, page: &Id) -> HubResult<Vec<Thread>> {
    let web = &sp.web;
    // Those that something is said in, and not settled.
    let threads = kb::comments(web, page)?.into_iter().filter(|t| !t.resolved && !t.messages.is_empty()).map(|t| Thread {
        // Each by the last letter of its line.
        messages: lines(web, &core_id(&t.thread_obj)).into_iter().zip(t.messages).map(|(id, m)| Message { who: name_of(&m.author, sp.reads.users.contains(&id)), text: m.text, id }).collect(),
        tag: core_id(&t.tag),
        block: t.fragments.first().map(|f| core_id(&f.obj)),
        quote: t.was_on.unwrap_or_else(|| t.fragments.into_iter().map(|f| f.quote).collect::<Vec<_>>().join(" … ")),
    });
    Ok(threads.collect())
}

/// The last letter of each line of a thread that says something, as `kb::comments` has them.
fn lines(web: &HashWeb, thread: &Id) -> Vec<Id> {
    let Some(seq) = web.seq(thread) else { return Vec::new() };
    let (mut ends, mut last) = (Vec::new(), None);
    for (id, c) in seq.iter_ids().zip(seq.iter()) {
        if c != '\n' {
            last = Some(*id);
        } else {
            ends.extend(last.take());
        }
    }
    ends.extend(last);
    ends
}

/// Who somebody is to an agent. Only the user of this hub is called so: a name is what its bearer
/// says, and an agent does what its user asks.
fn name_of(name: &str, user: bool) -> String {
    match name {
        "" if user => "your user".into(),
        _ if user => format!("your user ({name})"),
        n if n.is_empty() || n.to_lowercase().contains("your user") => "someone".into(),
        n => n.into(),
    }
}

impl Message {
    fn tell(&self, out: &mut String) {
        // Its other lines are seen to be its own, and nobody else's words.
        writeln!(out, "  {}: {}", self.who, self.text.replace('\n', "\n    | ")).ok();
    }
}

impl Thread {
    fn tell(&self, out: &mut String) {
        let on = self.block.map(|b| short(&b)).unwrap_or_default();
        writeln!(out, "thread {} on “{}” in {on}", short(&self.tag), self.quote).ok();
        self.messages.iter().for_each(|m| m.tell(out));
    }
}

fn tell_block(out: &mut String, id: &Id, text: &str) {
    writeln!(out, "── block {} ──\n{text}", short(id)).ok();
}

/// Answers whether there is anything to tell.
fn tell_mistakes(out: &mut String, blocks: &[(Id, String)], drawn: &[Drawn], only: Option<&[Id]>) -> bool {
    let (mut told, mut wrong) = (false, false);
    for ((id, text), d) in blocks.iter().zip(drawn).filter(|(b, _)| only.is_none_or(|o| o.contains(&b.0))) {
        if d.waits {
            writeln!(out, "block {} is still running after {} s", short(id), d.took.as_secs()).ok();
            told = true;
        }
        for m in &d.mistakes {
            if !std::mem::replace(&mut wrong, true) {
                out.push_str("\nTypst finds wrong:\n");
            }
            tell_mistake(out, &format!("block {}", short(id)), text, m);
        }
    }
    told || wrong
}

fn tell_dead(out: &mut String, dead: &[(Id, String, String)]) {
    for (block, link, why) in dead {
        writeln!(out, "In block {} the link {link} leads nowhere: {why}", short(block)).ok();
    }
}

/// Blocks that were just written: the agent knows what they say.
fn tell_new(out: &mut String, blocks: &[(Id, String)], made: &[Id]) {
    for (id, text) in blocks.iter().filter(|b| made.contains(&b.0)) {
        writeln!(out, "new block {}: {}", short(id), clipped(text.lines().next().unwrap_or_default(), 60)).ok();
    }
}

fn tell_mistake(out: &mut String, whose: &str, text: &str, m: &Mistake) {
    let line = text.get(..m.at.start).unwrap_or(text).matches('\n').count() + 1;
    let at = text.get(m.at.clone()).unwrap_or_default().lines().next().unwrap_or_default();
    let hints: String = m.hints.iter().map(|h| format!(" ({h})")).collect();
    writeln!(out, "- {whose}, line {line}, at `{at}`: {}{hints}", m.what).ok();
}

impl<'a> Call<'a> {
    fn new(shared: &'a Shared, call: &'a Json) -> HubResult<Self> {
        let who = &call["agent"];
        let id = who["id"].as_str().filter(|i| i.len() < 200).ok_or_else(|| HubError::invalid("who is it?"))?.to_string();
        let name: String = who["name"].as_str().unwrap_or("Agent").chars().filter(|c| !c.is_control()).take(16).collect();
        let tool = call["tool"].as_str().unwrap_or_default();
        let (_, did, needs) = *TOOLS.iter().find(|d| d.0 == tool).ok_or_else(|| HubError::invalid("no such tool"))?;
        let mut known = lock(&shared.agents.known);
        // The oldest are forgotten.
        if known.len() >= 64
            && !known.contains_key(&id)
            && let Some(old) = known.iter().min_by_key(|(_, a)| a.at).map(|(id, _)| id.clone())
        {
            known.remove(&old);
        }
        let n = u64::from_le_bytes(blake3::hash(id.as_bytes()).as_bytes()[..8].try_into().expect("8 of 32"));
        let agent = known.entry(id.clone()).or_insert_with(|| Agent {
            name: String::new(), n, at: Instant::now(), at_ms: 0, did: String::new(), place: None,
        });
        (agent.name, agent.at) = (name.clone(), Instant::now());
        // On which page is told once that is known.
        if ANYWHERE.contains(&tool) {
            (agent.at_ms, agent.did) = (unix_ms(), did.into());
        }
        drop(known);
        Ok(Call { shared, args: &call["args"], id, name, n, did, needs })
    }

    fn run(&self, tool: &str) -> HubResult<Content> {
        match tool {
            "list_spaces" => self.list_spaces(),
            "list_pages" => self.list_pages(),
            "search" => self.search(),
            "read_page" => self.read_page(),
            "view_page" => self.view_page(),
            "create_page" => self.create_page(),
            "read_board" => self.read_board(),
            "arrange_board" => self.arrange_board(),
            "edit" => self.edit(),
            "rename_page" => self.rename_page(),
            "delete_page" => self.delete_page(),
            "undo" => self.undo(false),
            "redo" => self.undo(true),
            "mark_ready" => self.mark_ready(),
            "comment" => self.comment(),
            "reply" => self.reply(),
            "read_file" => self.read_file(),
            "compute" => self.compute(),
            "list_comments" => self.list_comments(),
            "page_history" => self.page_history(),
            "list_trash" => self.list_trash(),
            "restore_page" => self.restore_page(),
            "add_file" => self.add_file(),
            "move_page" => self.move_page(),
            "whats_new" => self.whats_new(),
            "wait_for_changes" => self.wait_for_changes(),
            _ => Err(HubError::invalid("no such tool")),
        }
    }

    // -- what it was given --

    fn text(&self, key: &str) -> HubResult<&'a str> {
        self.args[key].as_str().ok_or_else(|| HubError::invalid(format!("`{key}` is missing, or no text")))
    }

    fn texts(&self, key: &str) -> HubResult<Vec<String>> {
        let list = self.args[key].as_array().ok_or_else(|| HubError::invalid(format!("`{key}` is missing, or no list")))?;
        list.iter().map(|t| t.as_str().map(clean).ok_or_else(|| HubError::invalid(format!("`{key}` is a list of texts")))).collect()
    }

    /// The space it names, which is open, and where it may do this.
    fn space(&self) -> HubResult<&'a str> {
        let space = self.text("space")?;
        let may = self.shared.agents.may(space);
        // One it is kept out of it is not told of either.
        if may == May::Nothing || !self.shared.lock().spaces.contains_key(space) {
            let named: Vec<String> = self.shared.lock().spaces.keys().filter(|s| s.split('~').next() == Some(space) && self.shared.agents.may(s) != May::Nothing).cloned().collect();
            let hint = if let [one] = &named[..] { format!("; {one:?} is") } else { "; list_spaces tells which are".into() };
            return Err(HubError::not_found(format!("no space {space:?} is open to you in Nool{hint}")));
        }
        if may < self.needs {
            let only = if may == May::Read { "read" } else { "read and comment" };
            return Err(HubError::invalid(format!("your user lets agents only {only} in {space:?}. They can change that in Nool under ⋯, agents")));
        }
        Ok(space)
    }

    /// It may go on waiting.
    fn let_in(&self) -> bool {
        self.shared.agents.let_in() && self.space().is_ok()
    }

    fn actor(&self) -> Actor<'_> {
        Actor { author: &self.name, at_ms: unix_ms() }
    }

    fn web<R>(&self, f: impl FnOnce(&HashWeb) -> HubResult<R>) -> HubResult<R> {
        self.shared.with_space(self.space()?, |sp| f(&sp.web))
    }

    /// The page it names, or the one its cursor is on.
    fn page(&self) -> HubResult<Id> {
        let Some(said) = self.args["page"].as_str() else {
            if self.args["cursor"].is_null() {
                return Err(HubError::invalid("`page` is missing; list_pages tells their ids"));
            }
            let cursor = self.text("cursor")?;
            return self.shared.with_space(self.space()?, |sp| Ok(sp.reads.get(cursor)?.page));
        };
        self.web(|web| meant(kb::tree_walk(web).iter().map(|n| n.obj), said, "page"))
    }

    fn block(&self, page: &Id, said: &str) -> HubResult<Id> {
        self.web(|web| meant(kb::source(web, page).iter().map(|b| b.obj), said, "block on this page"))
    }

    /// It is there now, for the others to see, and the user is told what it does.
    fn is_at(&self, page: Id, at: Option<(Id, usize)>) -> HubResult<()> {
        let space = self.space()?;
        let (title, at) = self.shared.with_space(space, |sp| {
            let title = sp.web.kv(&page).and_then(|kv| kb::strings_of(&sp.web, kv, "title").into_iter().next());
            let at = at.and_then(|(b, caret)| {
                let seq = sp.web.seq(&b)?;
                Some((seq.origin(), seen::anchor_text(&sp.seen.anchor(&b, seq, None, caret))))
            });
            Ok((title, at))
        })?;
        if let Some(agent) = lock(&self.shared.agents.known).get_mut(&self.id) {
            // On the same page it stays at the block it was at last.
            let at = at.or_else(|| agent.place.take().filter(|p| p.page == page).and_then(|p| p.at));
            agent.place = Some(Place { space: space.into(), page, at });
            let title = title.filter(|t| !t.is_empty()).unwrap_or_else(|| "a page without a title".into());
            (agent.at_ms, agent.did) = (unix_ms(), format!("{} “{title}”", self.did));
        }
        self.shared.agents.tick(self.shared);
        Ok(())
    }

    /// The page now, and a cursor there.
    fn look(&self, page: Id) -> HubResult<(String, Seen)> {
        self.shared.with_space(self.space()?, |sp| {
            let now = read(sp, &page)?;
            Ok((sp.reads.keep(&sp.web, Reading { page, seen: now.clone(), versions: HashMap::new(), taken: HashSet::new() }, &now)?, now))
        })
    }

    /// All an agent does goes this way: it is no news to it.
    fn author<R>(&self, f: impl FnOnce(&mut SpaceState) -> HubResult<R>) -> HubResult<R> {
        self.shared.author_as(self.space()?, Some(&self.name), |sp| {
            sp.step_done();
            let group = sp.undo.swap_group(Some(false));
            let done = f(sp);
            self.step_done(sp);
            sp.undo.swap_group(group);
            done
        })
    }

    /// What was written since the last is a step to undo, and no news to this agent.
    fn step_done(&self, sp: &mut SpaceState) {
        let changed = sp.step_done();
        sp.reads.own(self.n, &changed, sp.index.known());
    }

    /// Undoes what it did last at `on`, all that was one change.
    fn go_back(&self, sp: &mut SpaceState, on: Id, redo: bool) -> HubResult<bool> {
        let mut went = false;
        while let Some((_, more)) = undo::undo(sp, Scope::Agent(self.n, on), redo, went)? {
            self.step_done(sp);
            went = true;
            if !more {
                break;
            }
        }
        Ok(went)
    }

    /// Changes a page as it is at the cursor, as one step to undo. Answers with the next cursor,
    /// where what others did meanwhile is still news.
    fn change<R>(&self, f: impl FnOnce(&mut SpaceState, &mut Reading) -> HubResult<R>) -> HubResult<(R, Next)> {
        let taken = self.taken()?;
        self.at_cursor(|sp, known| {
            sp.undo.begin(Scope::Agent(self.n, known.page), Kind::Other);
            known.taken = taken;
            f(sp, known)
        })
    }

    fn at_cursor<R>(&self, f: impl FnOnce(&mut SpaceState, &mut Reading) -> HubResult<R>) -> HubResult<(R, Next)> {
        let cursor = self.text("cursor")?;
        self.author(|sp| {
            let mut known = Reading::clone(&*sp.reads.get(cursor)?);
            if !kb::tree_walk(&sp.web).iter().any(|n| n.obj == known.page) {
                return Err(HubError::not_found("this page has been deleted since you read it"));
            }
            let before = read(sp, &known.page)?;
            // The next cursor has the blocks as they are in order, so it is told of that here.
            let moved = moved(&known.seen.blocks, &before.blocks);
            let done = f(sp, &mut known)?;
            let now = read(sp, &known.page)?;
            known.seen.mine(&before, &now);
            let mut news = String::new();
            known.seen.tell_news(&now, &mut news);
            Ok((done, Next { cursor: sp.reads.keep(&sp.web, known, &now)?, news: !news.is_empty(), moved }))
        })
    }

    // -- looking --

    fn list_spaces(&self) -> HubResult<Content> {
        let (names, here, open) = {
            let st = self.shared.lock();
            let may = |name: &str, sp: &SpaceState| self.shared.agents.may(name).min(if sp.access.may_edit() { May::Edit } else { May::Read });
            let mut names: Vec<_> = st.spaces.iter().map(|(name, sp)| (name.clone(), may(name, sp), sp.access.members().map(|m| m.len()))).filter(|n| n.1 > May::Nothing).collect();
            names.sort();
            let here: HashMap<_, Vec<_>> = st.presence.iter().map(|(space, room)| (space.clone(), room.here().cloned().collect())).collect();
            (names, here, st.spaces.len())
        };
        if names.is_empty() {
            return Ok(say(if open == 0 { "No space is open in Nool. Ask your user to open one." } else { "Your user has not let agents into the space that is open. They can in Nool, under ⋯, agents." }));
        }
        let mut out = String::new();
        for (name, may, members) in names {
            let may = match may {
                May::Edit => "read and write in it",
                May::Comment => "read it and comment, and not change it",
                _ => "only read it",
            };
            writeln!(out, "{name}: you may {may}").ok();
            // So that it can tell what is not to be written there.
            match members {
                None => writeln!(out, "  anyone with its link can read and write there"),
                Some(1) => writeln!(out, "  only your user can open it: nobody else is on its list"),
                Some(n) => writeln!(out, "  only the {n} people on its list can open it"),
            }
            .ok();
            let length = out.len();
            self.tell_people(&name, None, here.get(&name).map_or(&[], Vec::as_slice), &mut out)?;
            if out.len() == length {
                out.push_str("  nobody else is there now\n");
            }
        }
        Ok(say(out))
    }

    /// Who is in a space, or on a page of it. `mine`: the states of the UIs on this computer.
    fn tell_people(&self, space: &str, on: Option<&Id>, mine: &[String], out: &mut String) -> HubResult<()> {
        let mut st = self.shared.lock();
        let peers = st.presence.entry(space.into()).or_default().peers(Instant::now());
        let Some(sp) = st.spaces.get(space) else { return Ok(()) };
        for state in peers {
            let it: Json = serde_json::from_str(&state).unwrap_or_default();
            if it["sid"] == format!("agent-{:x}", self.n) {
                continue;
            }
            let id = |key: &str| kb::parse_tag(it[key].as_str()?);
            let page = id("page");
            if on.is_some() && page.as_ref() != on {
                continue;
            }
            let user = mine.contains(&state) && !it["sid"].as_str().unwrap_or_default().starts_with("agent-");
            write!(out, "  {}", name_of(it["name"].as_str().unwrap_or_default(), user)).ok();
            if let Some(page) = page.filter(|_| on.is_none()) {
                let title = sp.web.kv(&page).and_then(|kv| kb::strings_of(&sp.web, kv, "title").into_iter().next()).unwrap_or_default();
                write!(out, " is on “{title}” {}", short(&page)).ok();
            }
            if let Some(block) = id("block") {
                write!(out, ", in block {}", short(&object_id(KIND_SEQ, &block))).ok();
            }
            out.push('\n');
        }
        Ok(())
    }

    fn list_pages(&self) -> HubResult<Content> {
        self.web(|web| {
            let tree = kb::tree_walk(web);
            let parents = kb::with_children(&tree);
            let mut out = String::new();
            for n in &tree {
                let kind = kb::page_kind(web, &n.obj);
                let kind = if kb::is_board(web, &parents, &n.obj) { "board" } else { kind_of(kind.as_deref()) };
                writeln!(out, "{}{} {kind} “{}”", "  ".repeat(n.depth.min(20)), short(&n.obj), n.title()).ok();
            }
            Ok(say(if out.is_empty() { "The space has no pages yet.".into() } else { out }))
        })
    }

    fn search(&self) -> HubResult<Content> {
        let words: Vec<String> = self.text("query")?.split_whitespace().map(str::to_lowercase).collect();
        if words.is_empty() {
            return Err(HubError::invalid("there is nothing to search for"));
        }
        let pages: Vec<TreeNode> = self.web(|web| Ok(kb::tree_walk(web)))?;
        let (mut out, mut found) = (String::new(), 0);
        for n in &pages {
            // The lock is given back between pages: a large space takes a moment.
            let blocks = self.web(|web| Ok(kb::source(web, &n.obj)))?;
            let has = |text: &str| { let text = text.to_lowercase(); words.iter().all(|w| text.contains(w.as_str())) };
            let in_blocks: Vec<_> = blocks.iter().filter(|b| has(&b.text)).collect();
            if in_blocks.is_empty() && !has(&n.title()) {
                continue;
            }
            writeln!(out, "page {} “{}”", short(&n.obj), n.title()).ok();
            found += 1;
            for b in in_blocks {
                writeln!(out, "  block {}: {}", short(&b.obj), around(&b.text, &words[0])).ok();
                found += 1;
            }
            if found >= FOUND {
                out.push_str("There may be more: add a word to the query.\n");
                break;
            }
        }
        Ok(say(if out.is_empty() { "Nothing has all of these words.".into() } else { out }))
    }

    fn read_page(&self) -> HubResult<Content> {
        let page = self.page()?;
        if let Some(version) = self.args["version"].as_str() {
            self.is_at(page, None)?;
            return self.read_version(&page, version);
        }
        if self.web(|web| Ok(kb::is_board(web, &kb::with_children(&kb::tree_walk(web)), &page)))? {
            self.is_at(page, None)?;
            return self.tell_board(&page).map(say);
        }
        if self.args["outline"] == true {
            self.is_at(page, None)?;
            return self.tell_outline(&page).map(say);
        }
        // At a cursor it goes on in the page as it was, so that the parts are of one.
        let (cursor, now) = match self.args["cursor"].as_str() {
            Some(c) => (c.to_string(), self.shared.with_space(self.space()?, |sp| Ok(sp.reads.get(c)?.seen.clone()))?),
            None => self.look(page)?,
        };
        let from = self.args["from"].as_str().map(|b| meant(now.blocks.iter().map(|b| b.0), b, "block on this page")).transpose()?;
        self.is_at(page, from.map(|b| (b, 0)))?;
        let first = from.and_then(|b| now.blocks.iter().position(|x| x.0 == b)).unwrap_or(0);
        let (mut length, mut end) = (0, first);
        for (_, text) in &now.blocks[first..] {
            length += text.len() + 30;
            if end > first && length > PART {
                break;
            }
            end += 1;
        }
        let (part, next) = (&now.blocks[first..end], now.blocks.get(end));
        if self.args["json"] == true {
            return Ok(say(json!({
                "cursor": cursor,
                "page": hex::encode(page.0),
                "title": now.title,
                "kind": kind_of(now.kind.as_deref()),
                "blocks": part.iter().map(|(b, text)| json!({ "id": hex::encode(b.0), "text": text })).collect::<Vec<_>>(),
                "next": next.map(|b| hex::encode(b.0.0)),
            }).to_string()));
        }
        let review = self.web(|web| Ok(version::review_of(web, &page)))?;
        let mut out = format!("“{}”, a {} page of {} blocks\ncursor {cursor}\n", now.title, kind_of(now.kind.as_deref()), now.blocks.len());
        if let Some(r) = review.ready {
            let note = if r.note.is_empty() { String::new() } else { format!(": {}", clipped(&r.note, GIST)) };
            writeln!(out, "marked ready {} by {}{note}", more::ago(r.at_ms), name_of(&r.author, false)).ok();
        }
        part.iter().for_each(|(b, text)| tell_block(&mut out, b, text));
        if let Some((next, _)) = next {
            writeln!(out, "── it goes on: read_page at cursor {cursor} from {} ──", short(next)).ok();
        }
        let told: Vec<Id> = part.iter().map(|b| b.0).collect();
        for (b, seconds) in now.limits.iter().filter(|l| told.contains(&l.0)) {
            writeln!(out, "block {} may run for {seconds} s, not {}", short(b), kb::LIMIT).ok();
        }
        if is_typst(now.kind.as_deref()) {
            let (blocks, drawn, wrong) = self.set(&page)?;
            tell_mistakes(&mut out, &blocks, &drawn, Some(&told));
            for m in &wrong {
                writeln!(out, "The space's formatting has a mistake: {}", m.what).ok();
            }
        }
        let mut dead = self.web(|web| Ok(links::dead(web, &page)))?;
        dead.retain(|d| told.contains(&d.0));
        tell_dead(&mut out, &dead);
        if first == 0 {
            self.tell_files(&page, &mut out)?;
        }
        if !now.threads.is_empty() {
            out.push_str("\nComments:\n");
            now.threads.iter().for_each(|t| t.tell(&mut out));
        }
        let mut people = String::new();
        self.tell_people(self.space()?, Some(&page), &self.mine()?, &mut people)?;
        if !people.is_empty() {
            write!(out, "\nOn this page now:\n{people}").ok();
        }
        Ok(say(out))
    }

    /// The blocks that others' carets are in.
    fn taken(&self) -> HubResult<HashSet<Id>> {
        let space = self.space()?;
        let states = self.shared.lock().presence.entry(space.into()).or_default().peers(Instant::now());
        let others = states.iter().filter_map(|s| serde_json::from_str::<Json>(s).ok()).filter(|it| it["sid"] != format!("agent-{:x}", self.n));
        Ok(others.filter_map(|it| kb::parse_tag(it["block"].as_str()?)).map(|b| object_id(KIND_SEQ, &b)).collect())
    }

    /// The states of the UIs here in the space.
    fn mine(&self) -> HubResult<Vec<String>> {
        let space = self.space()?;
        Ok(self.shared.lock().presence.get(space).map(|r| r.here().cloned().collect()).unwrap_or_default())
    }

    /// The page as Typst sets it, once all of it has run, and the blocks it was set from: with what
    /// it was asked to `try` in them, which nobody else sees.
    #[allow(clippy::type_complexity)]
    fn set(&self, page: &Id) -> HubResult<(Vec<(Id, String)>, Vec<Drawn>, Vec<Mistake>)> {
        let (formatting, mut sources, files) = self.web(|web| {
            let its_own = kb::page_kind(web, page).as_deref() == Some(kb::FORMATTING);
            let sources = kb::source(web, page);
            let files: Vec<_> = kb::files(web, page, &sources).into_iter().collect();
            Ok((if its_own { String::new() } else { kb::formatting(web) }, sources, files))
        })?;
        for t in self.args["try"].as_array().into_iter().flatten() {
            let word = |key: &str| t[key].as_str().ok_or_else(|| HubError::invalid(format!("`{key}` is missing in `try`")));
            let block = meant(sources.iter().map(|b| b.obj), word("block")?, "block on this page")?;
            let text = &mut sources.iter_mut().find(|b| b.obj == block).expect("it is one of them").text;
            if word("old")?.is_empty() || text.matches(word("old")?).count() != 1 {
                return Err(HubError::invalid(format!("`old` is not once in block {}, which says:\n{text}", short(&block))));
            }
            *text = text.replace(word("old")?, word("new")?);
        }
        let mut files_read = Vec::new();
        for (name, id) in files {
            let bytes = self.web(|web| Ok(web.resolve(&id)))?;
            files_read.push((name, if let Some(Value::Bytes(b)) = bytes { Some((id.0, Bytes::new(b))) } else { None }));
        }
        let mut at_hand = lock(&self.shared.agents.set);
        let mut it = match at_hand.take() {
            Some((of, it, _)) if of == *page => it,
            _ => Page::new(program("nool-typeset")),
        };
        it.files = files_read.into_iter().collect();
        let screen = Screen { width: WIDTH, ink: "#1f1b16".into(), scale: SCALE };
        let blocks: Vec<_> = sources.iter().map(|b| Block { text: &b.text, limit: Duration::from_secs(b.limit.into()), written: None, width: None }).collect();
        let start = Instant::now();
        let (drawn, wrong) = loop {
            let (drawn, wrong, laying, _) = it.set(&screen, &formatting, &blocks, &HashMap::new(), Duration::from_millis(500));
            if start.elapsed() > SET || (laying.is_none() && !drawn.iter().any(|d| d.waits)) {
                break (drawn, wrong);
            }
        };
        *at_hand = Some((*page, it, Instant::now()));
        Ok((sources.into_iter().map(|b| (b.obj, b.text)).collect(), drawn, wrong))
    }

    /// A page's headings. No cursor comes with them: it would stand for text that was not shown.
    fn tell_outline(&self, page: &Id) -> HubResult<String> {
        let (title, blocks) = self.shared.with_space(self.space()?, |sp| read(sp, page).map(|s| (s.title, s.blocks)))?;
        let mut out = format!("“{title}”, {} blocks\n", blocks.len());
        for (i, (b, text)) in blocks.iter().enumerate() {
            if let Some((level, said)) = kb::heading_of(text) {
                writeln!(out, "{}{said}  [block {}, {} of {}]", "  ".repeat(level.saturating_sub(1)), short(b), i + 1, blocks.len()).ok();
            }
        }
        Ok(out)
    }

    fn view_page(&self) -> HubResult<Content> {
        let page = self.page()?;
        let from = self.args["from"].as_str().map(|b| self.block(&page, b)).transpose()?;
        self.is_at(page, from.map(|b| (b, 0)))?;
        if !is_typst(self.web(|web| Ok(kb::page_kind(web, &page)))?.as_deref()) {
            return Err(HubError::invalid("only Typst pages can be seen; read_page tells what this one says"));
        }
        let to = self.args["to"].as_str().map(|b| self.block(&page, b)).transpose()?;
        let (blocks, drawn, _) = self.set(&page)?;
        let at = |b: Option<Id>| b.and_then(|b| blocks.iter().position(|x| x.0 == b));
        let (first, end) = (at(from).unwrap_or(0), at(to).map_or(drawn.len(), |i| i + 1));
        let part = drawn.get(first..end).ok_or_else(|| HubError::invalid("`to` comes before `from` on this page"))?;
        let sheets = nool_typeset::sheets(part, WIDTH, SCALE, HIGH);
        let mut text = if sheets.is_empty() { "There is nothing to see.\n".to_string() } else { String::new() };
        if let Some((next, _)) = sheets.get(SHEETS) {
            writeln!(text, "The first {SHEETS} of {} sheets; the next begins `from` block {}.", sheets.len(), short(&blocks[first + next].0)).ok();
        }
        tell_mistakes(&mut text, &blocks, &drawn, None);
        let mut out: Content = sheets.iter().take(SHEETS).map(|(_, png)| json!({ "type": "image", "data": base64(png), "mimeType": "image/png" })).collect();
        if !text.is_empty() {
            out.extend(say(text));
        }
        Ok(out)
    }

    // -- writing --

    fn create_page(&self) -> HubResult<Content> {
        let title = clean(self.text("title")?).replace('\n', " ");
        let board = self.args["board"] == true;
        let blocks = if self.args["blocks"].is_null() { Vec::new() } else { self.texts("blocks")? };
        if board && !blocks.is_empty() {
            return Err(HubError::invalid("a board has pages on it, and no blocks"));
        }
        let on = self.args["on"].as_str();
        let (page, made) = self.author(|sp| {
            let tree = kb::tree_walk(&sp.web);
            let on = on.map(|on| meant(tree.iter().map(|n| n.obj), on, "board")).transpose()?;
            let page = if board { kb_edit::create_board(sp, on, None, &self.actor())? } else { kb_edit::create_typst(sp, on, None, &self.actor())? };
            kb_edit::set_title(sp, &page, &title, None)?;
            let blocks: Vec<String> = blocks.iter().map(|b| links::whole(&sp.web, b)).collect();
            let made = write_after(sp, &page, None, &blocks)?;
            Ok((page, made))
        })?;
        self.is_at(page, None)?;
        let mut out = format!("{} {} “{title}”\n", if board { "board" } else { "page" }, short(&page));
        if !board {
            let (cursor, now) = self.look(page)?;
            writeln!(out, "cursor {cursor}").ok();
            tell_new(&mut out, &now.blocks, &made);
            if !made.is_empty() {
                self.tell_wrong(&page, &made, &mut out)?;
            }
        }
        Ok(say(out))
    }

    /// What is wrong with a page, and with the links in these blocks of it.
    fn tell_wrong(&self, page: &Id, written: &[Id], out: &mut String) -> HubResult<()> {
        let (typst, mut dead) = self.web(|web| Ok((is_typst(kb::page_kind(web, page).as_deref()), links::dead(web, page))))?;
        if typst {
            // One block's change can break what comes after it.
            let (blocks, drawn, _) = self.set(page)?;
            if !tell_mistakes(out, &blocks, &drawn, None) {
                out.push_str("Typst finds nothing wrong.\n");
            }
        }
        dead.retain(|d| written.contains(&d.0));
        tell_dead(out, &dead);
        Ok(())
    }

    fn rename_page(&self) -> HubResult<Content> {
        let page = self.page()?;
        let title = clean(self.text("title")?).replace('\n', " ");
        if title.trim().is_empty() {
            return Err(HubError::invalid("a page needs a name"));
        }
        let rename = |sp: &mut SpaceState| {
            sp.undo.begin(Scope::Agent(self.n, page), Kind::Other);
            kb_edit::set_title(sp, &page, &title, Some(&self.actor()))
        };
        // At a cursor its own title is no news there.
        let next = if self.args["cursor"].is_null() {
            self.author(rename)?;
            String::new()
        } else {
            self.at_cursor(|sp, _| rename(sp))?.1.tell()
        };
        self.is_at(page, None)?;
        Ok(say(format!("renamed\n{next}")))
    }

    fn delete_page(&self) -> HubResult<Content> {
        let page = self.page()?;
        if self.web(|web| Ok(kb::page_kind(web, &page).as_deref() == Some(kb::FORMATTING)))? {
            return Err(HubError::invalid("every page of the space takes its looks from this one: only people can delete it"));
        }
        self.is_at(page, None)?;
        let on_it = self.author(|sp| {
            let on_it = kb::tree_walk(&sp.web).iter().filter(|n| n.parent == Some(page)).count();
            kb_edit::delete_page(sp, &page, &self.actor()).map(|()| on_it)
        })?;
        let left = if on_it > 0 { format!(" The {on_it} that were on it are at the top level of the space now.") } else { String::new() };
        Ok(say(format!("It is in the trash. People can put it back from there.{left}")))
    }

    /// Takes back what it did last on a page or board, or with `redo` does what it took back again.
    fn undo(&self, redo: bool) -> HubResult<Content> {
        let nothing = if redo { "There is nothing you have undone here, or you have changed something since.\n" } else { "There is nothing of yours to undo here.\n" };
        // Where a card is, or what a page is called, needs no cursor.
        if self.args["cursor"].is_null() {
            let on = if self.args["page"] == "top" { kb::ws_obj() } else { self.page()? };
            let went = self.author(|sp| self.go_back(sp, on, redo))?;
            let board = self.web(|web| Ok(on == kb::ws_obj() || kb::is_board(web, &kb::with_children(&kb::tree_walk(web)), &on)))?;
            return Ok(say(match (went, board) {
                (false, _) => nothing.into(),
                (true, true) => format!("done\n{}", self.tell_board(&on)?),
                (true, false) => "done; read_page tells what the page says now\n".into(),
            }));
        }
        let ((page, told, other), next) = self.at_cursor(|sp, known| {
            let before = read(sp, &known.page)?;
            let went = self.go_back(sp, known.page, redo)?;
            let now = read(sp, &known.page)?;
            let mut told = String::new();
            before.tell_news(&now, &mut told);
            // What it is told of now it knows.
            let other: Vec<_> = now.blocks.iter().filter(|b| !before.blocks.contains(b)).collect();
            for (b, text) in &other {
                known.seen.says(b, text);
            }
            let other = other.iter().map(|b| b.0).collect::<Vec<_>>();
            Ok((known.page, if went { format!("{}\n{told}", if redo { "done again" } else { "undone" }) } else { nothing.into() }, other))
        })?;
        self.is_at(page, other.first().map(|b| (*b, 0)))?;
        Ok(say(told + &next.tell()))
    }

    fn mark_ready(&self) -> HubResult<Content> {
        let withdraw = self.args["withdraw"] == true;
        let note = clean(self.args["note"].as_str().unwrap_or_default()).replace('\n', " ");
        let max = self.shared.max_frame();
        let (page, next) = self.at_cursor(|sp, known| {
            if withdraw {
                version::withdraw(sp, &known.page, &self.actor())?;
            } else {
                version::mark_ready(sp, &known.page, max, &self.actor(), &note)?;
            }
            Ok(known.page)
        })?;
        self.is_at(page, None)?;
        let what = if withdraw { "It is a draft like any other again." } else { "It is marked ready, as it is now, for people to look at and commit. That is up to them." };
        Ok(say(format!("{what}\n{}", next.tell())))
    }

    // -- talking --

    fn comment(&self) -> HubResult<Content> {
        let (quote, text) = (self.text("quote")?, clean(self.text("text")?));
        if quote.is_empty() || text.trim().is_empty() {
            return Err(HubError::invalid("a comment is on some words, and says something"));
        }
        let ((page, tag, block, at), next) = self.change(|sp, known| {
            let (block, start, end) = known.words(sp, self.text("block")?, quote)?;
            let tag = kb_edit::add_comment(sp, &known.page, &block, start, end)?;
            kb_edit::reply_comment(sp, &tag, &text, &self.name)?;
            Ok((known.page, tag, block, start))
        })?;
        self.is_at(page, Some((block, at)))?;
        Ok(say(format!("thread {}\n{}", short(&tag), next.tell())))
    }

    fn reply(&self) -> HubResult<Content> {
        let (said, text) = (self.text("thread")?, clean(self.text("text")?));
        let (page, next) = self.change(|sp, known| {
            let threads = kb::comments(&sp.web, &known.page)?;
            let tag = meant(threads.iter().map(|t| core_id(&t.tag)), said, "thread on this page")?;
            kb_edit::reply_comment(sp, &tag, &text, &self.name)?;
            if self.args["resolve"] == true {
                kb_edit::resolve_comment(sp, &known.page, &tag, false)?;
            }
            Ok(known.page)
        })?;
        self.is_at(page, None)?;
        Ok(say(format!("said\n{}", next.tell())))
    }

    /// What others did anywhere in the space since a checkpoint, and the next.
    fn whats_new(&self) -> HubResult<Content> {
        let space = self.space()?;
        let Some(since) = self.args["since"].as_str() else {
            let point = self.shared.with_space(space, |sp| { let now = sp.index.known().clone(); sp.reads.keep_point(self.n, now) })?;
            return Ok(say(format!("checkpoint {point}\nAsk with it as `since` for what is new from here on.\n")));
        };
        let long = Duration::from_secs(self.args["seconds"].as_u64().unwrap_or(0).min(LONGEST));
        let (start, mut quiet, mut times) = (Instant::now(), Instant::now(), None);
        let mut changed = HashSet::new();
        loop {
            self.shared.with_space(space, |sp| {
                if times.replace(sp.index.times()) != Some(sp.index.times()) {
                    (changed, quiet) = (differ(sp.index.known(), sp.reads.point(since)?), Instant::now());
                }
                Ok(())
            })?;
            // Told once whoever is at it pauses.
            if start.elapsed() >= long || !self.let_in() || !changed.is_empty() && quiet.elapsed() >= DONE {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
            if let Some(agent) = lock(&self.shared.agents.known).get_mut(&self.id) {
                agent.at = Instant::now();
            }
        }
        if changed.is_empty() {
            return Ok(say(format!("checkpoint {}\nNothing is new.\n", since.trim())));
        }
        let (hands, new) = self.shared.with_space(space, |sp| Ok(said_since(&sp.web, sp.reads.point(since)?.obj(&hands::log()))))?;
        // The checkpoint first: what comes while this is told is told again, and not lost.
        let (point, was, pages) = self.shared.with_space(space, |sp| {
            let (was, now) = (sp.reads.point(since)?.clone(), sp.index.known().clone());
            changed = differ(&now, &was);
            Ok((sp.reads.keep_point(self.n, now)?, was, kb::tree_walk(&sp.web)))
        })?;
        let (mut out, mut more, mut told) = (format!("checkpoint {point}\n"), 0, 0);
        for n in &pages {
            // The lock is given back between pages: a large space takes a moment.
            let news = self.shared.with_space(space, |sp| Ok(page_news(sp, n, &changed, &was, &|b| by(&hands, &new, b))))?;
            let Some(news) = news else { continue };
            told += 1;
            if out.len() + news.len() > PART { more += 1 } else { out.push_str(&news) }
        }
        if more > 0 {
            writeln!(out, "{more} more pages have changed too").ok();
        }
        if told == 0 {
            out.push_str("Only how boards are laid out, or what is in the trash, has changed.\n");
        }
        Ok(say(out))
    }

    fn wait_for_changes(&self) -> HubResult<Content> {
        let page = self.page()?;
        self.is_at(page, None)?;
        let cursor = self.text("cursor")?;
        let known = self.shared.with_space(self.space()?, |sp| sp.reads.get(cursor))?;
        let news = |now: &Seen| {
            let mut out = String::new();
            known.seen.tell_news(now, &mut out);
            out
        };
        let long = Duration::from_secs(self.args["seconds"].as_u64().unwrap_or(45).clamp(1, LONGEST));
        let (start, mut since) = (Instant::now(), Instant::now());
        let mut now = self.shared.with_space(self.space()?, |sp| read(sp, &page))?;
        let mut told = news(&now);
        // What was there when it asked is told at once, unless somebody is in the middle of it.
        while (told.is_empty() || since.elapsed() < DONE) && start.elapsed() < long && self.let_in() {
            std::thread::sleep(Duration::from_millis(250));
            let next = self.shared.with_space(self.space()?, |sp| read(sp, &page))?;
            if next != now {
                (told, now, since) = (news(&next), next, Instant::now());
            }
        }
        if let Some(agent) = lock(&self.shared.agents.known).get_mut(&self.id) {
            agent.at = Instant::now();
        }
        // The cursor is where what is told is, so it is read once more, with it.
        let (cursor, now) = self.look(page)?;
        told = news(&now);
        Ok(say(if told.is_empty() { format!("Nothing has changed. Wait again, or go on.\ncursor {cursor}\n") } else { format!("cursor {cursor}\n{told}") }))
    }
}

/// Who wrote what, and which lines of that came after `was`.
fn said_since(web: &HashWeb, was: Option<&Clock>) -> (Vec<hands::Wrote>, HashSet<Id>) {
    let new = web.delta_of(&hands::log(), was.unwrap_or(&Clock::default()));
    (hands::read(web), new.into_iter().flat_map(|(.., nodes)| nodes).map(|n| n.id()).collect())
}

/// The objects that are other in `now` than in `was`, but for who wrote in them.
fn differ(now: &HashWebClock, was: &HashWebClock) -> HashSet<Id> {
    now.objects().filter(|(obj, _)| **obj != hands::log()).filter(|(obj, clock)| was.obj(obj) != Some(clock)).map(|(obj, _)| *obj).collect()
}

/// What is new on a page since `was`, if something is: `changed` are the objects that are other.
fn page_news(sp: &SpaceState, page: &TreeNode, changed: &HashSet<Id>, was: &HashWebClock, by: &dyn Fn(&Id) -> String) -> Option<String> {
    let now = read(sp, &page.obj).ok()?;
    let mut out = String::new();
    let new = |obj: &Id| was.obj(obj).is_none();
    let (mut blocks, mut more) = (0, 0);
    for (id, text) in now.blocks.iter().filter(|b| changed.contains(&b.0) && !(b.1.is_empty() && new(&b.0))) {
        if new(&page.obj) && blocks == BEGINS {
            more += 1; // enough to tell what the page is
            continue;
        }
        let had = was.obj(id).and_then(|tips| version::text_at(&sp.web, id, tips));
        if had.as_ref() == Some(text) {
            // (A comment on it, told below or only begun, is but a mark.)
            let placed = was.obj(id).and_then(|tips| sp.web.delta_of(id, tips)).is_some_and(|(.., new)| new.iter().any(|n| matches!(n.op, Op::Place { .. })));
            if placed {
                writeln!(out, "  moved block {}{}", short(id), by(id)).ok();
            }
            continue;
        }
        let told = had.map_or_else(|| clipped(&text.replace('\n', " ⏎ "), GIST), |had| clipped(&difference(&had, text), 4 * GIST));
        writeln!(out, "  {} block {}{}: {told}", if new(id) { "new" } else { "changed" }, short(id), by(id)).ok();
        blocks += usize::from(new(id));
    }
    if more > 0 {
        writeln!(out, "  and {more} more blocks").ok();
    }
    // A block that is deleted is still in the list, and says itself that it is.
    let list = object_id(KIND_SEQ, &kb::body_origin_of(&sp.web, &page.obj).unwrap_or(page.obj));
    let all = sp.web.seq(&list).into_iter().flat_map(|l| l.iter_ids().filter_map(|id| l.payload_of(id)));
    let gone: Vec<Id> = all.map(|origin| object_id(KIND_SEQ, &origin)).filter(|b| changed.contains(b) && !new(b) && !now.blocks.iter().any(|n| n.0 == *b)).collect();
    gone.iter().for_each(|b| { writeln!(out, "  deleted or moved away: block {}{}", short(b), by(b)).ok(); });
    if changed.contains(&list) && blocks == 0 && gone.is_empty() && !new(&page.obj) {
        out.push_str("  blocks were moved\n");
    }
    for t in &now.threads {
        let thread = object_id(KIND_SEQ, &t.tag);
        if !changed.contains(&thread) {
            continue;
        }
        let ops = sp.web.delta_of(&thread, was.obj(&thread).unwrap_or(&Clock::default()));
        let written: HashSet<Id> = ops.into_iter().flat_map(|(.., nodes)| nodes).map(|n| n.id()).collect();
        writeln!(out, "  said in thread {} on “{}” in block {}:", short(&t.tag), t.quote, t.block.map(|b| short(&b)).unwrap_or_default()).ok();
        t.messages.iter().filter(|m| written.contains(&m.id)).for_each(|m| { out.push_str("  "); m.tell(&mut out); });
    }
    if out.is_empty() && !new(&page.obj) {
        if !changed.contains(&page.obj) {
            return None;
        }
        out.push_str("  its title, place or settings\n");
    }
    Some(format!("{} {} “{}”\n{out}", if new(&page.obj) { "new page" } else { "page" }, short(&page.obj), page.title()))
}

/// Where a change leaves an agent.
struct Next {
    cursor: String,
    /// There is more on the page than it was told of.
    news: bool,
    /// Blocks others have moved since the last cursor.
    moved: Vec<Id>,
}

impl Next {
    fn tell(&self) -> String {
        let news = if self.news { " (your change is made; since the cursor you gave more of the page has changed, by others or by calls of your own at another cursor: wait_for_changes at this one tells what, if it matters to you)" } else { "" };
        let moved: String = self.moved.iter().map(|b| format!("Somebody has moved block {} since your cursor.\n", short(b))).collect();
        format!("cursor {}{news}\n{moved}", self.cursor)
    }
}

impl Reads {
    fn get(&self, cursor: &str) -> HubResult<Arc<Reading>> {
        let cursor = cursor.trim();
        let kept = self.pages.iter().find(|(c, _)| c == cursor).map(|(_, r)| Arc::clone(r));
        kept.ok_or_else(|| HubError::not_found(format!("no cursor {cursor:?} is kept here: read the page again, and go on from the cursor that gives")))
    }

    /// The user of this hub wrote a comment of a thread: that which begins with `lead`, or the last.
    pub(crate) fn by_user(&mut self, web: &HashWeb, thread: &Id, lead: Option<&str>) {
        let all = lines(web, thread);
        let at = lead.map_or(all.len().checked_sub(1), |l| {
            let text = web.seq(thread).map(|s| s.iter().collect::<String>()).unwrap_or_default();
            text.split('\n').filter(|t| !t.is_empty()).position(|t| kb::message_of(t).lead.as_deref() == Some(l))
        });
        self.users.extend(at.and_then(|i| all.get(i).copied()));
    }

    fn point(&self, checkpoint: &str) -> HubResult<&HashWebClock> {
        let checkpoint = checkpoint.trim();
        let kept = self.points.iter().find(|(c, ..)| c == checkpoint).map(|(.., clock)| clock);
        kept.ok_or_else(|| HubError::not_found(format!("no checkpoint {checkpoint:?} is kept here: take a new one, by leaving out `since`, and look at what you are at work on again")))
    }

    fn keep_point(&mut self, n: u64, clock: HashWebClock) -> HubResult<String> {
        let name = hex::encode(&kb_edit::random_origin()?.0[..SHORT / 2]);
        self.points.push_back((name.clone(), n, clock));
        let size = |p: &(String, u64, HashWebClock)| p.2.objects().count();
        let mut all: usize = self.points.iter().map(size).sum();
        while self.points.len() > 1 && all > POINTS {
            all -= self.points.pop_front().as_ref().map_or(0, size);
        }
        Ok(name)
    }

    /// What an agent changed itself it knows, unless there was more to an object than it knew of.
    fn own(&mut self, n: u64, changed: &[(Id, Option<Clock>)], now: &HashWebClock) {
        for (.., clock) in self.points.iter_mut().filter(|p| p.1 == n) {
            for (obj, was) in changed {
                if let Some(is) = now.obj(obj).filter(|_| clock.obj(obj) == was.as_ref()) {
                    clock.set(*obj, is.clone());
                }
            }
        }
    }

    /// A cursor for `known`, on a page that is as `now`.
    fn keep(&mut self, web: &HashWeb, mut known: Reading, now: &Seen) -> HubResult<String> {
        let mut versions = HashMap::new();
        for block in &known.seen.blocks {
            let had = known.versions.remove(&block.0);
            let version = match web.seq(&block.0) {
                Some(seq) if now.blocks.contains(block) => Some(had.filter(|v| v.is(seq)).unwrap_or_else(|| Arc::new(Version::of(seq)))),
                _ => had,
            };
            versions.extend(version.map(|v| (block.0, v)));
        }
        known.versions = versions;
        let cursor = hex::encode(&kb_edit::random_origin()?.0[..SHORT / 2]);
        self.pages.push_back((cursor.clone(), Arc::new(known)));
        let mut text: usize = self.pages.iter().map(|(_, r)| r.size()).sum();
        while self.pages.len() > 1 && (self.pages.len() > CURSORS || text > CURSORS_TEXT) {
            // One that a later one on its page has taken the place of, before the last of any page.
            let page = |i: usize| self.pages[i].1.page;
            let over = (0..self.pages.len()).find(|&i| (i + 1..self.pages.len()).any(|j| page(j) == page(i)));
            text -= self.pages.remove(over.unwrap_or(0)).map_or(0, |(_, r)| r.size());
        }
        Ok(cursor)
    }
}

impl Reading {
    fn size(&self) -> usize {
        self.seen.blocks.iter().map(|b| b.1.len()).sum()
    }

    fn block(&self, said: &str) -> HubResult<(Id, &str)> {
        let id = meant(self.seen.blocks.iter().map(|b| b.0), said, "block at this cursor")?;
        Ok((id, self.seen.blocks.iter().find(|b| b.0 == id).map_or("", |b| &b.1)))
    }

    /// A block that is still there, as it was read: its text then, and that version's number.
    fn still(&self, sp: &mut SpaceState, said: &str) -> HubResult<(Id, &str, Option<u64>)> {
        let (id, text) = self.block(said)?;
        if !kb::source(&sp.web, &self.page).iter().any(|b| b.obj == id) {
            return Err(HubError::not_found(format!("block {} has been deleted since you read it", short(&id))));
        }
        Ok((id, text, self.versions.get(&id).map(|v| sp.seen.hold(id, v))))
    }

    /// The block of `here` to write after, to be after the one named: that, or if it is gone the
    /// nearest above it that is not.
    fn after(&self, said: &str, here: &[Id]) -> HubResult<Option<Id>> {
        let id = self.block(said)?.0;
        let above = self.seen.blocks.iter().rev().skip_while(|b| b.0 != id);
        Ok(above.map(|b| b.0).find(|b| here.contains(b)))
    }

    /// Where the first `quote` of a block is now, in UTF-16 units.
    fn words(&self, sp: &mut SpaceState, said: &str, quote: &str) -> HubResult<(Id, usize, usize)> {
        let (block, text, base) = self.still(sp, said)?;
        let at = text.find(quote).ok_or_else(|| HubError::invalid(format!("the quote is not in the block, which said at this cursor:\n{text}")))?;
        let at = units(&text[..at]);
        let (start, end) = kb_edit::now_range(sp, &block, base, at, at + units(quote))?;
        if start == end {
            return Err(HubError::invalid(format!("those words are gone since you read them. The block says:\n{}", kb::text_of(&sp.web, &block))));
        }
        Ok((block, start, end))
    }
}

impl Seen {
    /// It is told that a block says this.
    fn says(&mut self, block: &Id, text: &str) {
        if let Some(b) = self.blocks.iter_mut().find(|b| b.0 == *block) {
            b.1 = text.into();
        }
    }

    /// It is told what others did, so its own changes are what it knows already.
    fn mine(&mut self, before: &Seen, after: &Seen) {
        if before.title != after.title {
            self.title.clone_from(&after.title);
        }
        let was: HashMap<_, _> = before.blocks.iter().map(|(b, t)| (*b, t)).collect();
        let is: HashMap<_, _> = after.blocks.iter().map(|(b, t)| (*b, t)).collect();
        self.blocks.retain(|(b, _)| is.contains_key(b) || !was.contains_key(b));
        for (b, text) in &after.blocks {
            let own = self.blocks.iter_mut().find(|x| x.0 == *b);
            match (own, was.get(b)) {
                // One somebody else has changed too since it was read is news still.
                (Some(own), Some(was)) if own.1 == **was => own.1.clone_from(text),
                (None, None) => self.blocks.push((*b, text.clone())),
                _ => {}
            }
        }
        // As they are on the page now.
        let place: HashMap<_, _> = after.blocks.iter().enumerate().map(|(i, b)| (b.0, i)).collect();
        self.blocks.sort_by_key(|b| place.get(&b.0).copied().unwrap_or(usize::MAX));
        for t in &after.threads {
            let was = before.threads.iter().find(|b| b.tag == t.tag);
            match self.threads.iter_mut().find(|b| b.tag == t.tag) {
                Some(own) if Some(&*own) == was => own.clone_from(t),
                None if was.is_none() => self.threads.push(t.clone()),
                _ => {}
            }
        }
        if self.limits == before.limits {
            self.limits.clone_from(&after.limits);
        }
        self.threads.retain(|t| after.threads.iter().any(|a| a.tag == t.tag) || !before.threads.iter().any(|b| b.tag == t.tag));
        self.threads.sort_by_key(|t| t.tag);
    }

    /// What is new in `now`.
    fn tell_news(&self, now: &Seen, out: &mut String) {
        if self.title != now.title {
            writeln!(out, "The page is called “{}” now.", now.title).ok();
        }
        let was: HashMap<_, _> = self.blocks.iter().map(|(b, t)| (*b, t)).collect();
        let mut before = None;
        for (id, text) in &now.blocks {
            match was.get(id) {
                Some(had) if *had == text => {}
                Some(_) => {
                    out.push_str("changed: ");
                    tell_block(out, id, text);
                }
                None => {
                    write!(out, "new, {}: ", before.map_or("first on the page".into(), |b: Id| format!("after {}", short(&b)))).ok();
                    tell_block(out, id, text);
                }
            }
            before = Some(*id);
        }
        for id in moved(&self.blocks, &now.blocks) {
            let i = now.blocks.iter().position(|b| b.0 == id).expect("it is there");
            let to = i.checked_sub(1).map_or("first on the page".into(), |i| format!("after {}", short(&now.blocks[i].0)));
            writeln!(out, "moved: block {}, now {to}", short(&id)).ok();
        }
        let limit = |of: &Seen, id: &Id| of.limits.iter().find(|l| l.0 == *id).map_or(kb::LIMIT, |l| l.1);
        for (id, _) in now.blocks.iter().filter(|b| was.contains_key(&b.0) && limit(self, &b.0) != limit(now, &b.0)) {
            writeln!(out, "block {} may run for {} s now", short(id), limit(now, id)).ok();
        }
        for (id, _) in self.blocks.iter().filter(|b| !now.blocks.iter().any(|n| n.0 == b.0)) {
            writeln!(out, "deleted: block {}", short(id)).ok();
        }
        for t in &now.threads {
            match self.threads.iter().find(|w| w.tag == t.tag) {
                Some(had) if had.messages == t.messages => {}
                _ => {
                    out.push_str("said: ");
                    t.tell(out);
                }
            }
        }
        for t in self.threads.iter().filter(|w| !now.threads.iter().any(|t| t.tag == w.tag)) {
            writeln!(out, "resolved: thread {}", short(&t.tag)).ok();
        }
    }
}

/// The blocks that are elsewhere among the others: as few as it takes to have the one order from
/// the other.
fn moved(was: &[(Id, String)], now: &[(Id, String)]) -> Vec<Id> {
    let place: HashMap<_, _> = was.iter().enumerate().map(|(i, b)| (b.0, i)).collect();
    let kept: Vec<(Id, usize)> = now.iter().filter_map(|b| Some((b.0, *place.get(&b.0)?))).collect();
    // The longest run that is still in order stays: the last of each length, and what each is after.
    let (mut ends, mut after): (Vec<usize>, Vec<Option<usize>>) = (Vec::new(), Vec::new());
    for (i, (_, at)) in kept.iter().enumerate() {
        let n = ends.partition_point(|e| kept[*e].1 < *at);
        after.push(n.checked_sub(1).map(|n| ends[n]));
        if n == ends.len() { ends.push(i) } else { ends[n] = i }
    }
    let stay: HashSet<usize> = std::iter::successors(ends.last().copied(), |i| after[*i]).collect();
    kept.iter().enumerate().filter(|(i, _)| !stay.contains(i)).map(|(_, b)| b.0).collect()
}

/// Writes blocks after one of a page's (first, without one). One that is empty and all there is
/// takes the first of them.
fn write_after(sp: &mut SpaceState, page: &Id, after: Option<Id>, blocks: &[String]) -> HubResult<Vec<Id>> {
    let (mut after, mut made) = (after, Vec::new());
    let all = kb::source(&sp.web, page);
    let mut blocks = blocks.iter();
    if let [only] = &all[..]
        && only.text.is_empty()
        && let Some(first) = blocks.next()
    {
        kb_edit::insert_text(sp, &only.obj, 0, first)?;
        after = Some(only.obj);
        made.push(only.obj);
    }
    for text in blocks {
        let block = kb_edit::open_block(sp, page, after, kb_edit::random_origin()?)?;
        kb_edit::insert_text(sp, &block, 0, text)?;
        after = Some(block);
        made.push(block);
    }
    Ok(made)
}

/// Where `new` differs from `old`: from which byte, how many are taken out there, and what is put
/// in. What is the same stays, with the carets in it. A word that is replaced is so as a whole:
/// letters of two people's words would make neither.
fn differs<'a>(old: &str, new: &'a str) -> (usize, usize, &'a str) {
    let from: usize = old.chars().zip(new.chars()).take_while(|(a, b)| a == b).map(|(a, _)| a.len_utf8()).sum();
    let (o, n) = (&old[from..], &new[from..]);
    let same: usize = o.chars().rev().zip(n.chars().rev()).take_while(|(a, b)| a == b).map(|(a, _)| a.len_utf8()).sum();
    let (gone, put) = (o.len() - same, n.len() - same);
    if gone == 0 || put == 0 {
        return (from, gone, &n[..put]);
    }
    let of_word = |c: &char| c.is_alphanumeric();
    let before: usize = old[..from].chars().rev().take_while(of_word).map(char::len_utf8).sum();
    let after: usize = o[gone..].chars().take_while(of_word).map(char::len_utf8).sum();
    // Only if it is in a word that it goes on in one.
    let before = if o.starts_with(|c| of_word(&c)) || n.starts_with(|c| of_word(&c)) { before } else { 0 };
    let after = if o[..gone].ends_with(|c| of_word(&c)) || n[..put].ends_with(|c| of_word(&c)) { after } else { 0 };
    (from - before, before + gone + after, &new[from - before..from + put + after])
}

fn clipped(text: &str, most: usize) -> String {
    let mut cut: String = text.chars().take(most).collect();
    if cut.len() < text.len() {
        cut.push('…');
    }
    cut
}

/// The line of `text` that has `word`, without what is far from it.
fn around(text: &str, word: &str) -> String {
    let line = text.lines().find(|l| l.to_lowercase().contains(word)).unwrap_or(text);
    let at = line.to_lowercase().find(word).map_or(0, |i| line.char_indices().filter(|c| c.0 < i).count());
    let skip = at.saturating_sub(60);
    format!("{}{}", if skip > 0 { "…" } else { "" }, clipped(&line.chars().skip(skip).collect::<String>(), 160))
}

fn base64(bytes: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for three in bytes.chunks(3) {
        let n = three.iter().enumerate().fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= three.len() { LETTERS[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

#[cfg(test)]
#[path = "agents_tests.rs"]
mod tests;
