//! A page is set in a process of its own: what cannot be stopped is ended with it, and all the
//! memory Typst took is given back. It lives as long as it is of use, for what it remembers makes
//! the next change quick; whenever it ends, the next question starts another.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, OsStr};
use std::io::{BufReader, BufWriter, Write};
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use typst::foundations::Bytes;

use crate::{Block, Drawn, Failed, Files, Key, Look, Mistake, Picture, Screen, Set, Setter, What, bench};

/// It ended for the memory it was about to take (`main.rs`).
pub const TOO_MUCH: i32 = 3;
/// It ended for something still at work that nobody waits for.
const LEFT_OVER: i32 = 4;
/// Not asked for so long it ends for that.
const LEFT: Duration = Duration::from_secs(1);
/// And so with this many at once.
const AT_WORK: usize = 6;
/// Not asked for so long it ends anyway.
const IDLE: Duration = Duration::from_secs(300);

#[derive(Serialize, Deserialize)]
enum Ask {
    Set(Box<Whole>),
    /// As `Looker::look`.
    Look(usize, String, usize, What),
}

#[derive(Clone, Serialize, Deserialize)]
struct Whole {
    screen: Screen,
    formatting: String,
    blocks: Vec<(String, Duration, Option<String>, Option<f64>)>,
    open: HashMap<usize, HashSet<String>>,
    soon: Duration,
    failed: Failed,
    files: Vec<(String, Option<Key>)>,
    /// What is in those it was not told of yet.
    new: Vec<(Key, Vec<u8>)>,
}

#[derive(Serialize, Deserialize)]
enum Say {
    /// What is started: to blame, if it is the last that is heard.
    At(u128),
    Set(Set, Failed),
    Look(Look),
}

const MEMORY: &str = "takes too much memory";

/// The process: answers on its output what it is asked on its input, as long as there is one.
pub fn serve() -> ! {
    fn say(it: &Say) {
        let mut out = std::io::stdout().lock();
        if bincode::serialize_into(&mut out, it).is_err() || out.flush().is_err() {
            std::process::exit(0);
        }
    }
    let mut setter = Setter { at: |key| say(&Say::At(key)), ..Setter::default() };
    let mut looker = setter.looker();
    let (ask, asked) = channel::<Box<Whole>>();
    let (look, looked) = channel();
    std::thread::spawn(move || {
        let mut from = BufReader::new(std::io::stdin());
        while let Ok(it) = bincode::deserialize_from(&mut from) {
            match it {
                Ask::Set(it) => ask.send(it).is_ok(),
                Ask::Look(block, text, at, what) => look.send((block, text, at, what)).is_ok(),
            };
        }
        std::process::exit(0);
    });
    // Who writes does not wait until the page is set.
    std::thread::spawn(move || looked.into_iter().for_each(|(block, text, at, what)| say(&Say::Look(looker.look(block, &text, at, what)))));
    let mut held: HashMap<Key, Bytes> = HashMap::new();
    let mut shown = HashSet::new();
    loop {
        let left = bench::working() > 0;
        let it = match asked.recv_timeout(if left { LEFT } else { IDLE }) {
            Ok(it) if bench::working() < AT_WORK => it,
            Err(RecvTimeoutError::Timeout) if left && bench::working() == 0 => continue,
            Err(RecvTimeoutError::Timeout) if left => std::process::exit(LEFT_OVER),
            _ => std::process::exit(0),
        };
        setter.failed = it.failed;
        held.extend(it.new.into_iter().map(|(key, bytes)| (key, Bytes::new(bytes))));
        let file = |key: Key| Some((key, held.get(&key)?.clone()));
        let files: Files = it.files.into_iter().map(|(name, key)| (name, key.and_then(file))).collect();
        if !setter.files.iter().map(name).eq(files.iter().map(name)) {
            setter.files = Arc::new(files);
        }
        let blocks: Vec<Block> = it.blocks.iter().map(|(text, limit, written, width)| Block { text, limit: *limit, written: written.as_deref(), width: *width }).collect();
        let mut set = setter.set(&it.screen, &it.formatting, &blocks, &it.open, it.soon);
        let mut now = HashSet::new();
        for p in set.0.iter_mut().filter_map(|d| d.picture.as_mut()) {
            if shown.contains(&p.name) {
                (p.png, p.map) = Default::default();
            }
            now.insert(p.name);
        }
        shown = now;
        say(&Say::Set(set, setter.failed.clone()));
    }
}

/// A file as it is told from another.
fn name<'a>((name, file): (&'a String, &Option<(Key, Bytes)>)) -> (&'a String, Option<Key>) {
    (name, file.as_ref().map(|f| f.0))
}

/// A page set by a process.
pub struct Page {
    program: PathBuf,
    /// What it can read.
    pub files: Files,
    process: Option<Process>,
    failed: Failed,
    /// To its process, to look something up.
    line: Line,
    /// What the last process that broke down was at. The next may do better, with nothing left
    /// over from before; a second time it is to blame.
    broke: Option<u128>,
    /// What was asked last, and the how manieth that was.
    last: Option<Whole>,
    asked: usize,
    /// Told when a process has ended.
    ended: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Looks things up on a page while it is set.
#[derive(Clone, Default)]
pub struct Line(Arc<Mutex<Option<Open>>>);
type Open = (Asks, Receiver<Look>);

/// Questions, one after another.
type Asks = Arc<Mutex<BufWriter<UnixStream>>>;

fn send(asks: &Asks, it: &Ask) -> Option<()> {
    let mut asks = asks.lock().ok()?;
    bincode::serialize_into(&mut *asks, it).ok()?;
    asks.flush().ok()
}

impl Line {
    /// As `Looker::look`, of the page as it was last set. Nothing without a process.
    pub fn look(&self, block: usize, text: &str, at: usize, what: What) -> Look {
        let mut line = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let look = line.as_ref().and_then(|(asks, answers)| {
            send(asks, &Ask::Look(block, text.into(), at, what))?;
            answers.recv().ok()
        });
        look.unwrap_or_else(|| {
            *line = None;
            Look::default()
        })
    }
}

struct Process {
    child: Child,
    asks: Asks,
    answers: Receiver<Say>,
    at: Option<u128>,
    /// It has set a page to its end: some of what it holds may be from before.
    done: bool,
    /// The files it was told what is in.
    told: HashSet<Key>,
    /// The pictures of its last answer, by name: in the next, one of them is only named.
    shown: HashMap<u128, Picture>,
}

impl Page {
    /// `program` is one that calls `serve`.
    pub fn new(program: PathBuf) -> Self {
        Page { program, files: Files::new(), process: None, line: Line::default(), failed: Failed::new(), broke: None, last: None, asked: 0, ended: None }
    }

    /// The number of its process.
    pub fn id(&self) -> Option<u32> {
        self.process.as_ref().map(|p| p.child.id())
    }

    /// Whoever holds it `freshen`s it when it is told that a process has ended.
    pub fn when_ended(&mut self, f: impl Fn() + Send + Sync + 'static) {
        self.ended = Some(Arc::new(f));
    }

    /// Of a process that ended for what was left at work, all that it knew is worked out again,
    /// for the next change to be quick. To be asked until it is done, or nothing: `at` is what it
    /// answered before, and with anything else asked meanwhile there is no need.
    pub fn freshen(&mut self, at: Option<usize>) -> Option<usize> {
        match at {
            Some(at) if at != self.asked => return None,
            Some(_) => {}
            None => {
                let process = self.process.as_mut()?;
                if process.child.try_wait().ok()??.code() != Some(LEFT_OVER) {
                    return None;
                }
                self.process = None;
            }
        }
        let ask = Whole { soon: Duration::from_millis(50), ..self.last.clone()? };
        self.put(ask).0.iter().any(|d| d.waits).then_some(self.asked)
    }

    /// As `Setter::set`.
    pub fn set(&mut self, screen: &Screen, formatting: &str, blocks: &[Block], open: &HashMap<usize, HashSet<String>>, soon: Duration) -> Set {
        self.asked += 1;
        let ask = Whole {
            screen: screen.clone(),
            formatting: formatting.into(),
            blocks: blocks.iter().map(|b| (b.text.into(), b.limit, b.written.map(Into::into), b.width)).collect(),
            open: open.clone(),
            soon,
            failed: Failed::new(),
            files: self.files.iter().map(|f| (f.0.clone(), name(f).1)).collect(),
            new: Vec::new(),
        };
        self.last = Some(ask.clone());
        self.put(ask)
    }

    fn put(&mut self, mut ask: Whole) -> Set {
        let blocks = ask.blocks.len();
        let cannot = |why: String| (vec![Drawn::default(); blocks], vec![Mistake { at: 0..0, what: format!("Typst cannot be run: {why}"), hints: Vec::new(), mended: false }], None, String::new());
        // Twice for one to blame, and once after a process that had ended.
        for _ in 0..3 {
            let mut process = match self.process.take().map_or_else(|| Process::start(&self.program, &self.line, self.ended.clone()), Ok) {
                Ok(process) => process,
                Err(e) => return cannot(e.to_string()),
            };
            ask.failed.clone_from(&self.failed);
            ask.new = self.files.values().flatten().filter(|(key, _)| process.told.insert(*key)).map(|(key, bytes)| (*key, bytes.to_vec())).collect();
            let (answer, again) = process.set(ask);
            ask = again;
            if let Some((set, failed)) = answer {
                self.failed = failed;
                self.process = Some(process);
                if !set.0.iter().any(|d| d.waits) {
                    self.broke = None;
                    self.process.as_mut().expect("just put").done = true;
                }
                return set;
            }
            let (at, fresh) = (process.at, !process.done);
            let what = match process.end() {
                Some(0 | LEFT_OVER) => continue,
                Some(TOO_MUCH) => MEMORY,
                _ => "Typst broke down on this",
            };
            let Some(at) = at else { return cannot(what.into()) };
            // Too much for one that had nothing else in it yet is too much.
            if self.broke.replace(at) == Some(at) || fresh && what == MEMORY {
                self.failed.insert(at, (what.into(), Duration::ZERO));
            }
        }
        (vec![Drawn { waits: true, ..Drawn::default() }; blocks], Vec::new(), None, String::new())
    }

    /// To look things up on it, also while it is set.
    pub fn line(&self) -> Line {
        self.line.clone()
    }
}

impl Process {
    fn start(program: &Path, line: &Line, ended: Option<Arc<dyn Fn() + Send + Sync>>) -> std::io::Result<Self> {
        // A socket, not pipes: writing to a pipe nobody reads would end the process we are in.
        let (ours, theirs) = UnixStream::pair()?;
        quiet(&ours)?;
        let child = Command::new(program)
            .env_clear()
            .stdin(Stdio::from(OwnedFd::from(theirs.try_clone()?)))
            .stdout(Stdio::from(OwnedFd::from(theirs)))
            .spawn()?;
        let asks: Asks = Arc::new(Mutex::new(BufWriter::new(ours.try_clone()?)));
        let ((say, answers), (tell, looks)) = (channel(), channel());
        std::thread::Builder::new().name("typeset".into()).spawn(move || {
            let mut from = BufReader::new(ours);
            while let Ok(it) = bincode::deserialize_from(&mut from) {
                match it {
                    Say::Look(look) => tell.send(look).ok(),
                    it => say.send(it).ok(),
                };
            }
            drop((say, tell));
            if let Some(ended) = ended {
                ended();
            }
        })?;
        *line.0.lock().unwrap_or_else(|p| p.into_inner()) = Some((asks.clone(), looks));
        Ok(Process { child, asks, answers, at: None, done: false, told: HashSet::new(), shown: HashMap::new() })
    }

    /// With what was asked, to be asked again. Nothing, if it ended.
    fn set(&mut self, it: Whole) -> (Option<(Set, Failed)>, Whole) {
        let ask = Ask::Set(Box::new(it));
        let answer = match self.ask(&ask) {
            Some(Say::Set(mut set, failed)) => {
                let mut now = HashMap::new();
                for p in set.0.iter_mut().filter_map(|d| d.picture.as_mut()) {
                    if let Some(was) = self.shown.get(&p.name) {
                        p.clone_from(was);
                    }
                    now.insert(p.name, p.clone());
                }
                self.shown = now;
                Some((set, failed))
            }
            _ => None,
        };
        let Ask::Set(it) = ask else { unreachable!("as made above") };
        (answer, *it)
    }

    fn ask(&mut self, it: &Ask) -> Option<Say> {
        send(&self.asks, it)?;
        loop {
            match self.answers.recv().ok()? {
                Say::At(key) => self.at = Some(key),
                answer => return Some(answer),
            }
        }
    }

    /// It has ended: how.
    fn end(mut self) -> Option<i32> {
        self.child.wait().ok()?.code()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

/// Where a program that comes with this is (`nool-typeset`, `nool-mcp`): beside the library this is part of, or, as Nix installs programs, in `bin` next to its folder.
pub fn program(name: &str) -> PathBuf {
    let here = library().unwrap_or_default();
    let beside = here.with_file_name(name);
    let bin = here.parent().and_then(Path::parent).map(|p| p.join("bin").join(name));
    let program = bin.filter(|p| p.exists()).unwrap_or(beside);
    // What unpacked it may not have kept that it is a program.
    if let Ok(is) = std::fs::metadata(&program).map(|m| m.permissions())
        && is.mode() & 0o100 == 0
    {
        std::fs::set_permissions(&program, PermissionsExt::from_mode(is.mode() | 0o100)).ok();
    }
    program
}

/// The file this code is in.
fn library() -> Option<PathBuf> {
    let mut info = MaybeUninit::<libc::Dl_info>::zeroed();
    // SAFETY: an address in this library, and room for the answer; the name in it lasts as long
    // as the library is loaded.
    unsafe {
        if libc::dladdr(library as *const () as *const _, info.as_mut_ptr()) == 0 {
            return None;
        }
        let name = CStr::from_ptr(info.assume_init().dli_fname);
        Some(PathBuf::from(OsStr::from_bytes(name.to_bytes())))
    }
}

/// Writing to it once the other side is gone is an error, and no signal.
#[cfg(target_vendor = "apple")]
fn quiet(stream: &UnixStream) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let yes: libc::c_int = 1;
    let size = size_of_val(&yes) as libc::socklen_t;
    // SAFETY: an open socket, and an option that is an int.
    match unsafe { libc::setsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_NOSIGPIPE, (&raw const yes).cast(), size) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// Elsewhere the standard library writes to sockets so.
#[cfg(not(target_vendor = "apple"))]
fn quiet(_: &UnixStream) -> std::io::Result<()> {
    Ok(())
}
