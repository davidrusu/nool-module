//! Per-space state: the replica, its persistence, and frame application: sync-server's relay
//! semantics (sync-server/src/main.rs) on module soil. Disk gets the FULL encoding (artifacts
//! included: the state file is the artifact store); the wire carries ops-only snapshots.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hashseq::encoding::{
    ARTIFACT_TAG, DELTA_TAG, apply_delta, decode_delta, decode_hashweb, encode_hashweb, encode_hashweb_ops,
};
use hashseq::hashweb::DeltaGroup;
use hashseq::{HashWeb, Id};

use crate::access::{Access, Key};
use crate::cipher::{Cipher, Stream};
use crate::cursor::HubCursor;
use crate::seen::Seen;
use crate::exchange::{CONTROL_TAG, Exchange, Out};
use crate::index::Index;
use crate::requests::Requests;
use crate::sync;
use crate::error::{HubError, HubResult};

pub(crate) struct SpaceState {
    pub web: HashWeb,
    /// Ops or artifacts landed since the state file was last written; cleared when the network
    /// worker's persist tick takes a snapshot of the space.
    pub dirty: bool,
    /// Hub-held caret state (cursor.rs). Replica-local, never encoded: cursors end with the space.
    pub cursors: HashMap<u64, HubCursor>,
    pub next_cursor: u64,
    /// The versions of blocks that views are looking at (seen.rs). Replica-local, like cursors.
    pub seen: Seen,
    /// The formatting pages here are set with.
    pub look: Look,
    /// Pages as agents read them (agents.rs). Replica-local, like cursors.
    pub reads: crate::agents::Reads,
    /// Who was said to write what lately (hands.rs). Replica-local, like cursors.
    pub hands: crate::hands::Hands,
    /// Documents as of versions of them, as last read (version.rs).
    pub versions: crate::version::Versions,
    /// What was done here, to be undone. Replica-local, like cursors.
    pub undo: crate::undo::Undo,
    /// Pages where what was written here may have to go after what it was written in (moved.rs).
    pub strays: HashSet<Id>,
    /// Value artifacts minted here since the last drain. Small ones (titles, mark kinds and
    /// values, keys) ride in the delta that names them; a large one is published as a 0xAF
    /// frame ahead of it.
    pub new_artifacts: Vec<Id>,
    /// Frames kept off the network for exceeding the frame cap (an oversize artifact or, past
    /// the cliff, every snapshot hello), and the last one's size.
    pub dropped_frames: u64,
    pub last_dropped_bytes: u64,
    /// What it sends and hears with. Without one it does neither.
    pub cipher: Option<Arc<Cipher>>,
    /// Where its key is asked for, if it goes by a list on the chain (cipher.rs).
    pub door: Option<Arc<Cipher>>,
    /// Who may edit. Shared, so a seal can be made or checked without the state lock.
    pub access: Arc<Access>,
    /// Who asks to be added to those, or this hub asking (requests.rs).
    pub requests: Requests,
    /// Ops and artifacts dropped because no editor sealed them.
    pub refused_frames: u64,
    /// Sends delivery refused.
    pub send_failures: u64,
    /// What is new since it was last looked at, and by whom (index.rs): a drain takes what was
    /// authored here, so nothing inbound is ever re-broadcast as ours.
    pub index: Index,
    /// Its files; None for a space kept in memory alone.
    disk: Option<Disk>,
    /// Authored ops not yet on the network, merged per object in apply order. Delivery
    /// takes one frame at a time and pushes back when its queue is full, so a frame per
    /// keystroke fell seconds behind; the network worker drains this whole buffer per send
    /// instead (`take_net_frames`), and each send carries everything typed meanwhile.
    net_pending: Vec<DeltaGroup>,
    /// A `NetCmd::Flush` for this space is queued and not yet taken.
    pub flush_queued: bool,
    /// The id ranges being answered, with how many frames of each are still queued for the
    /// network. An ask for a range that overlaps one draws no second answer: the first is
    /// still arriving (on the shared topic, at every peer), and answering again only re-sent
    /// it, several times over, behind delivery's queue (found live: ~520 frames for a 97-frame
    /// catch-up). By range, as a large space is asked for in dozens of them: refusing all while one
    /// was answered healed a slice per hello (found live: a catch-up that seemed to stall).
    pub answering: Vec<(sync::Range, usize)>,
    /// When a frame for this space last arrived: a gap's hello waits for the stream to quiet.
    pub last_inbound: Option<std::time::Instant>,
    /// Hashes of the last delta frames this hub put on the wire. The relay echoes our own
    /// publishes back; a byte-identical inbound delta is that echo (already applied, already
    /// emitted), so it is dropped instead of costing every local peer a second rebuild.
    recent_sent: VecDeque<u64>,
    /// Hellos, and who answers them.
    pub exchange: Exchange,
}

/// How many published delta hashes the echo filter remembers per space.
const RECENT_SENT_CAP: usize = 256;

fn frame_hash(frame: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    frame.hash(&mut h);
    h.finish()
}

/// An artifact's 0xAF frame: `[ARTIFACT_TAG] ‖ canonical bytes`.
pub(crate) fn artifact_frame(canonical: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(1 + canonical.len());
    frame.push(ARTIFACT_TAG);
    frame.extend_from_slice(canonical);
    frame
}

impl SpaceState {
    fn new(mut web: HashWeb) -> Self {
        SpaceState {
            index: Index::new(&mut web),
            disk: None,
            net_pending: Vec::new(),
            flush_queued: false,
            answering: Vec::new(),
            last_inbound: None,
            web,
            dirty: false,
            cursors: HashMap::new(),
            next_cursor: 1,
            seen: Seen::new(),
            look: Look::default(),
            reads: Default::default(),
            hands: Default::default(),
            versions: Default::default(),
            undo: Default::default(),
            strays: Default::default(),
            new_artifacts: Vec::new(),
            dropped_frames: 0,
            last_dropped_bytes: 0,
            send_failures: 0,
            cipher: None,
            door: None,
            access: Arc::new(Access::open()),
            requests: Requests::default(),
            refused_frames: 0,
            recent_sent: VecDeque::new(),
            exchange: Exchange::new(),
        }
    }

    /// The topics it is on.
    pub(crate) fn topics(&self) -> Vec<String> {
        let of = |c: &Option<Arc<Cipher>>, s| c.as_ref().map(|c| c.topic(s).to_string());
        let all = [of(&self.cipher, Stream::Frames), of(&self.cipher, Stream::Presence), of(&self.door, Stream::Frames)];
        all.into_iter().flatten().collect()
    }

    /// Goes by the key its list says is in force. The topics it was on, when that is another.
    pub(crate) fn rekey(&mut self) -> Option<Vec<String>> {
        let now = self.access.anchor()?.cipher();
        let topic = |c: Option<&Cipher>| c.map(|c| c.topic(Stream::Frames).to_string());
        if topic(now.as_ref()) == topic(self.cipher.as_deref()) {
            return None;
        }
        let door = self.door.take();
        let left = self.topics();
        (self.cipher, self.door) = (now.map(Arc::new), door);
        Some(left)
    }

    /// The ops-only wire snapshot (hello, bootstrap, quiesce compare).
    pub(crate) fn snapshot(&self) -> Vec<u8> {
        encode_hashweb_ops(&self.web)
    }

    /// Stores a value artifact, remembering it for the next drain if this replica did not
    /// hold it before. Every authoring path that mints a value goes through here.
    pub(crate) fn provide_value(&mut self, v: &hashseq::value::Value) -> Id {
        let id = v.value_id();
        if self.web.artifact_bytes(&id).is_none() {
            self.new_artifacts.push(id);
        }
        self.web.provide_value(v)
    }

    /// Whether a range that overlaps this one is still being answered.
    pub(crate) fn is_answering(&self, range: sync::Range) -> bool {
        self.answering.iter().any(|((lo, hi), _)| *lo <= range.1 && range.0 <= *hi)
    }

    /// One more frame of the answer to `range` is queued for the network.
    pub(crate) fn answer_queued(&mut self, range: sync::Range) {
        match self.answering.iter_mut().find(|(r, _)| *r == range) {
            Some((_, n)) => *n += 1,
            None => self.answering.push((range, 1)),
        }
    }

    /// One left the queue (sent or refused).
    pub(crate) fn answer_sent(&mut self, range: sync::Range) {
        if let Some((_, n)) = self.answering.iter_mut().find(|(r, _)| *r == range) {
            *n -= 1;
        }
        self.answering.retain(|(_, n)| *n > 0);
    }

    /// The artifacts minted since the last drain that are too large to ride in a delta under
    /// `cap`, as 0xAF frames, deduplicated, in mint order.
    pub(crate) fn drain_new_artifacts(&mut self, cap: usize) -> Vec<Vec<u8>> {
        let ids = std::mem::take(&mut self.new_artifacts);
        self.dirty |= !ids.is_empty(); // the state file is the artifact store
        let mut seen = HashSet::new();
        ids.into_iter()
            .filter(|id| seen.insert(*id))
            .filter_map(|id| self.web.artifact_bytes(&id))
            .filter(|b| b.len() > sync::inline_max(cap))
            .map(|b| artifact_frame(b))
            .collect()
    }

    /// What was written since the last is one step to undo. It is sent with the rest
    /// (`drain_deltas`). Answers which objects it changed, and what each was.
    pub(crate) fn step_done(&mut self) -> Vec<(Id, Option<hashseq::Clock>)> {
        let changed = self.index.note_authored(&mut self.web);
        let (gone, carried) = (std::mem::take(&mut self.seen.gone), std::mem::take(&mut self.seen.carried));
        self.undo.end(&self.web, self.index.new_step(), gone, carried);
        changed
    }

    /// The ops authored since the last drain, as 0xDB delta frames within `cap`.
    /// Also queues them for the network (`take_net_frames`).
    pub(crate) fn drain_deltas(&mut self, cap: usize) -> Vec<Vec<u8>> {
        self.step_done();
        let groups = self.index.take_authored(&mut self.web);
        if groups.is_empty() {
            return Vec::new();
        }
        // For the log, with every artifact they name, however large.
        if self.disk.is_some() {
            for frame in sync::whole_frames(&self.web, &groups) {
                self.landed(&frame);
            }
        }
        self.dirty = true;
        let frames = sync::delta_frames(&self.web, &groups, cap);
        for (kind, origin, nodes) in groups {
            match self.net_pending.iter_mut().find(|g| g.0 == kind && g.1 == origin) {
                Some(g) => g.2.extend(nodes),
                None => self.net_pending.push((kind, origin, nodes)),
            }
        }
        frames
    }

    /// Everything authored since the last take, as cap-sized 0xDB frames (noted for the echo
    /// filter): what the network worker sends when it gets to this space's flush.
    pub(crate) fn take_net_frames(&mut self, cap: usize) -> Vec<Vec<u8>> {
        self.flush_queued = false;
        let groups = std::mem::take(&mut self.net_pending);
        let frames = sync::delta_frames(&self.web, &groups, cap);
        for f in &frames {
            self.note_sent(f);
        }
        frames
    }

    /// Remembers a delta about to go on the wire (echo filter).
    pub(crate) fn note_sent(&mut self, frame: &[u8]) {
        if self.recent_sent.len() >= RECENT_SENT_CAP {
            self.recent_sent.pop_front();
        }
        self.recent_sent.push_back(frame_hash(frame));
    }

    fn is_echo(&self, frame: &[u8]) -> bool {
        let h = frame_hash(frame);
        self.recent_sent.contains(&h)
    }
}

fn log_path(dir: &Path, space: &str) -> PathBuf {
    dir.join(format!("{space}.log"))
}

/// What was written here (moved.rs): lost, only that is not known.
fn own_path(dir: &Path, space: &str) -> PathBuf {
    dir.join(format!("{space}.own"))
}

pub(crate) fn write_own(dir: &Path, space: &str, own: &[u8]) {
    if let Err(e) = std::fs::write(own_path(dir, space), own) {
        eprintln!("nool_module: what was written in {space:?} is not noted: {e}");
    }
}

fn state_path(dir: &Path, space: &str) -> PathBuf {
    dir.join(format!("{space}.bin"))
}

/// A fresh replica, for an instance without a state directory.
pub(crate) fn in_memory() -> SpaceState {
    SpaceState::new(HashWeb::new())
}

#[cfg(test)]
pub(crate) fn in_memory_with(web: HashWeb) -> SpaceState {
    SpaceState::new(web)
}

/// What a `.bin` begins with that was written before 2026-12-29.
const BEFORE_BUNDLES: &[u8] = b"HWB2";

/// The space's replica from its state file, or a fresh one when there is no file. A file that
/// cannot be read, or set aside when it does not decode, fails the join: starting empty beside
/// it would have the next persist overwrite it.
pub(crate) fn load_or_create(dir: &Path, space: &str) -> HubResult<SpaceState> {
    let path = state_path(dir, space);
    let mut disk = Disk { base: None, log: 0, pending: Vec::new() };
    let web = match std::fs::read(&path) {
        Ok(bytes) => match decode_hashweb(&bytes) {
            Ok(mut web) => {
                let hash = blake3::hash(&bytes);
                disk.base = Some((hash, bytes.len()));
                match std::fs::read(log_path(dir, space)) {
                    Ok(log) if log.starts_with(hash.as_bytes()) => {
                        disk.log = log.len() as u64;
                        if !replay(&mut web, &log[blake3::OUT_LEN..]) {
                            // Cut short by a crash: what follows would not be read either.
                            disk.base = None;
                        }
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(HubError::failed(format!("the saved space cannot be read: {e}"))),
                }
                web
            }
            Err(_) if bytes.starts_with(BEFORE_BUNDLES) => {
                return Err(HubError::failed("this space was saved by an older Nool, whose files this one cannot read"));
            }
            Err(e) => {
                // Never let the next persist overwrite evidence: set the undecodable file aside
                // under a timestamped name first.
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let aside = path.with_extension(format!("bin.corrupt-{ts}"));
                std::fs::rename(&path, &aside).map_err(|re| {
                    HubError::failed(format!(
                        "the saved space does not decode ({e}) and could not be set aside: {re}"
                    ))
                })?;
                eprintln!(
                    "nool_module: {} undecodable ({e:?}); moved to {}, starting empty",
                    path.display(),
                    aside.display()
                );
                HashWeb::new()
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashWeb::new(),
        Err(e) => return Err(HubError::failed(format!("the saved space cannot be read: {e}"))),
    };
    let mut sp = SpaceState { disk: Some(disk), ..SpaceState::new(web) };
    if let Ok(own) = std::fs::read(own_path(dir, space)) {
        crate::moved::keep(&mut sp, &own);
    }
    Ok(sp)
}

/// The spaces persisted in `dir`, by their state files.
pub(crate) fn persisted(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let stem = name.strip_suffix(".bin")?;
            // A file without an id is of an older Nool, and no link leads to it.
            crate::cipher::parts(stem)?;
            Some(stem.to_string())
        })
        .collect()
}

/// A space's state on disk: `<space>.bin`, all of it when that was written, and `<space>.log`, the
/// frames since. Encoding a large space takes a good part of a second, and typing in one saved
/// it every few seconds.
///
/// The log starts with the hash of the `.bin` it follows (another's is not read), then
/// `len:u32 ‖ check:4 ‖ frame` for each frame.
struct Disk {
    /// The `.bin`'s hash and size; None makes the next write a whole one.
    base: Option<(blake3::Hash, usize)>,
    log: u64,
    /// Not yet written.
    pending: Vec<u8>,
}

/// The log is folded into the `.bin` past this, or a quarter of its size.
const LOG_MAX: usize = 4 << 20;

/// What to write to bring a state file up to date.
pub(crate) enum Save {
    All(Vec<u8>),
    /// These records, on a log of this size after this base.
    More(blake3::Hash, u64, Vec<u8>),
}

fn record(frame: &[u8], to: &mut Vec<u8>) {
    to.extend_from_slice(&(frame.len() as u32).to_le_bytes());
    to.extend_from_slice(&blake3::hash(frame).as_bytes()[..4]);
    to.extend_from_slice(frame);
}

/// Applies a log's records, up to the first that is not whole; whether all were.
fn replay(web: &mut HashWeb, mut log: &[u8]) -> bool {
    while let Some((head, rest)) = log.split_at_checked(8) {
        let len = u32::from_le_bytes(head[..4].try_into().expect("4 bytes")) as usize;
        let Some((frame, rest)) = rest.split_at_checked(len) else { return false };
        if blake3::hash(frame).as_bytes()[..4] != head[4..] {
            return false;
        }
        match frame.first() {
            Some(&DELTA_TAG) if apply_delta(web, frame).is_ok() => {}
            Some(&ARTIFACT_TAG) => drop(web.provide_artifact_bytes(frame[1..].to_vec())),
            _ => return false,
        }
        log = rest;
    }
    log.is_empty()
}

/// What a dirty space has to write, clearing its dirty flag. Taken under the lock, written
/// outside it ([`write_state`]), then `saved` or `not_saved`.
pub(crate) fn take_for_persist(space: &mut SpaceState) -> Option<Save> {
    if !space.dirty {
        return None;
    }
    // Ops authored and not drained (a failed gesture's) are part of the space.
    space.index.note_authored(&mut space.web);
    space.dirty = false;
    let Some(disk) = &mut space.disk else { return Some(Save::All(encode_hashweb(&space.web))) };
    let pending = std::mem::take(&mut disk.pending);
    match disk.base {
        Some((hash, size)) if disk.log as usize + pending.len() <= LOG_MAX.max(size / 4) => {
            Some(Save::More(hash, disk.log, pending))
        }
        _ => Some(Save::All(encode_hashweb(&space.web))),
    }
}

/// All `from` has that a replica lacks which holds `clock` and asks for the artifacts in `want`
/// (`sync::want_body`), as frames of any size.
pub(crate) fn beyond(from: &mut SpaceState, clock: &hashseq::HashWebClock, want: &[u8]) -> Vec<Vec<u8>> {
    from.index.note_authored(&mut from.web);
    let mut frames = sync::answer_want(&from.web, want, usize::MAX);
    frames.extend(sync::whole_frames(&from.web, &from.web.deltas_for(clock)));
    frames
}

/// To write the space under another name.
pub(crate) fn copy(space: &mut SpaceState) -> Save {
    space.index.note_authored(&mut space.web);
    Save::All(encode_hashweb(&space.web))
}

/// The whole space, whatever its log.
pub(crate) fn take_all(space: &mut SpaceState) -> Save {
    space.dirty = false;
    if let Some(disk) = &mut space.disk {
        disk.pending.clear();
    }
    Save::All(encode_hashweb(&space.web))
}

/// Writes a space's state; one writer at a time (`Shared::writer`): an older encoding must not
/// land last. The whole goes to a file of its own, then takes the old one's place.
pub(crate) fn write_state(dir: &Path, space: &str, save: &Save) -> std::io::Result<()> {
    use std::io::Write;
    let (path, log) = (state_path(dir, space), log_path(dir, space));
    match save {
        Save::All(bytes) => {
            let tmp = dir.join(format!("{space}.bin.tmp"));
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(bytes)?;
            // Otherwise a power cut can leave the renamed file empty.
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, &path)?;
            // It follows the file just replaced: not read again, only in the way.
            let _ = std::fs::remove_file(&log);
        }
        Save::More(base, at, records) => {
            let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(*at == 0).open(&log)?;
            if file.metadata()?.len() != *at {
                return Err(std::io::Error::other("the log is not as it was left"));
            }
            std::io::Seek::seek(&mut file, std::io::SeekFrom::End(0))?;
            if *at == 0 {
                file.write_all(base.as_bytes())?;
            }
            file.write_all(records)?;
            file.sync_all()?;
        }
    }
    Ok(())
}

impl SpaceState {
    /// `save` is on disk.
    pub(crate) fn saved(&mut self, save: &Save) {
        let Some(disk) = &mut self.disk else { return };
        match save {
            Save::All(bytes) => (disk.base, disk.log) = (Some((blake3::hash(bytes), bytes.len())), 0),
            Save::More(_, at, records) => {
                disk.log = at + records.len() as u64 + if *at == 0 { blake3::OUT_LEN as u64 } else { 0 };
            }
        }
    }

    /// It is not: the next write is of the whole.
    pub(crate) fn not_saved(&mut self) {
        self.dirty = true;
        if let Some(disk) = &mut self.disk {
            disk.base = None;
        }
    }

    /// Notes a frame whose content just landed, for the log.
    pub(crate) fn landed(&mut self, frame: &[u8]) {
        self.dirty = true;
        if let Some(disk) = &mut self.disk {
            record(frame, &mut disk.pending);
        }
    }

    /// About how many bytes the space is; 0 when it is not on disk.
    pub(crate) fn disk_size(&self) -> usize {
        self.disk.as_ref().map_or(0, |d| d.base.map_or(0, |(_, n)| n) + d.log as usize)
    }
}

/// What the hub does after merging a frame: sync-server's per-client reply logic, in broadcast
/// form. Snapshot comparisons happen in ops-encoding space: equal op sets give identical
/// snapshots, so byte equality is the convergence test and exchanges provably quiesce.
pub(crate) enum Merged {
    /// A delta or artifact merged: relay the raw frame onward. `gap`: it left ops waiting on
    /// ops this replica never received (a push was lost): time for a hello.
    Relay { gap: bool },
    /// A peer's hello range: these frames answer it (what it lacks there, and our own
    /// frontier for the range when we may lack something it holds).
    Answer(Vec<Vec<u8>>),
    /// Converged: silence ends the exchange.
    Quiet,
}

/// What came of a frame off the network.
pub(crate) enum Heard {
    /// The sync's: what to send for it.
    Sync(Vec<Out>),
    Merged(Merged),
    Ignored,
}

impl SpaceState {
    /// A frame off the network, out of its seal; `sender` is the key that sealed it
    /// (`Access::unseal`). The one place where the network's ops and artifacts come in, so
    /// the one that asks whether they may.
    pub(crate) fn hear(
        &mut self,
        frame: &[u8],
        sender: Option<&Key>,
        now: Instant,
        now_ms: u64,
        group: usize,
        cap: usize,
    ) -> HubResult<Heard> {
        // Asked again here: the list may have changed while the signature was checked.
        let vouched = self.access.takes_from(sender);
        match frame.first() {
            Some(&CONTROL_TAG) => {
                // A stranger's does not count as traffic: it could hold every comparison off.
                if vouched {
                    self.last_inbound = Some(now);
                }
                self.sync_frame(frame, vouched, now, now_ms, group, cap).map(Heard::Sync).map_err(HubError::invalid)
            }
            Some(&(DELTA_TAG | ARTIFACT_TAG)) if !vouched => {
                self.refused_frames += 1;
                Ok(Heard::Ignored)
            }
            Some(&(DELTA_TAG | ARTIFACT_TAG)) => {
                self.last_inbound = Some(now);
                merge_frame(self, frame, cap).map(Heard::Merged)
            }
            _ => Ok(Heard::Ignored),
        }
    }
}

/// Merges one frame; `cap` sizes any answer.
pub(crate) fn merge_frame(space: &mut SpaceState, frame: &[u8], cap: usize) -> HubResult<Merged> {
    // Ours, if not drained yet; what lands is not to go out as ours.
    space.index.note_authored(&mut space.web);
    let waiting = space.index.waiting();
    let merged = merge(space, frame, cap);
    let heard = space.index.note_heard(&mut space.web);
    space.hands.heard(&heard, crate::hub::unix_ms());
    for page in space.undo.pages() {
        if heard.contains(&page) && crate::moved::has_strays(space, &page) {
            space.strays.insert(page);
        }
    }
    let gap = space.index.waiting() > waiting;
    space.index.bound_waiting(&mut space.web);
    Ok(match merged? {
        Merged::Relay { .. } => Merged::Relay { gap },
        other => other,
    })
}

fn merge(space: &mut SpaceState, frame: &[u8], cap: usize) -> HubResult<Merged> {
    match frame.first() {
        // A hello range: answer what the peer lacks there. Our own, echoed, draws nothing.
        Some(&sync::RANGED_FRONTIER_TAG) => {
            let (lo, hi, theirs) = sync::decode_ranged(frame).map_err(HubError::invalid)?;
            let frames = sync::answer(&space.web, &lo, &hi, &theirs, cap);
            Ok(if frames.is_empty() { Merged::Quiet } else { Merged::Answer(frames) })
        }
        // A large space's hello: ask about the ranges where the two differ.
        Some(&sync::DIGEST_TAG) => {
            let frames = sync::answer_digest(&space.web, frame, cap).map_err(HubError::invalid)?;
            Ok(if frames.is_empty() { Merged::Quiet } else { Merged::Answer(frames) })
        }
        // Steady state: a delta of authored ops. Apply (opens unknown objects from kind and
        // origin, idempotent) and relay the raw bytes. Our own frame echoed back by the relay,
        // or an empty delta, taught nothing.
        Some(&DELTA_TAG) => {
            if space.is_echo(frame) {
                return Ok(Merged::Quiet);
            }
            match decode_delta(frame) {
                Ok(delta) if delta.removes() > sync::MAX_REMOVES => {
                    Err(HubError::invalid(format!("a delta of {} removes", delta.removes())))
                }
                Ok(delta) => match delta.apply(&mut space.web) {
                    Ok(0) => Ok(Merged::Quiet),
                    Ok(_) => {
                        space.landed(frame);
                        Ok(Merged::Relay { gap: false }) // the caller counts
                    }
                    Err(e) => Err(HubError::invalid(format!("bad delta ({} bytes): {e:?}", frame.len()))),
                },
                Err(e) => Err(HubError::invalid(format!(
                    "bad delta ({} bytes): {e:?}",
                    frame.len()
                ))),
            }
        }
        // An artifact travels once, at upload: store and relay.
        Some(&ARTIFACT_TAG) => {
            if space.web.artifact_bytes(&hashseq::value::value_id_of_bytes(&frame[1..])).is_some() {
                return Ok(Merged::Quiet);
            }
            space.web.provide_artifact_bytes(frame[1..].to_vec());
            space.landed(frame);
            Ok(Merged::Relay { gap: false })
        }
        Some(tag) => Err(HubError::invalid(format!("no frame begins with {tag:#x}"))),
        None => Err(HubError::invalid("empty frame")),
    }
}

/// The formatting that is in use: what a peer writes counts once they have paused, for a size half
/// typed would have everybody's pages at 1pt.
#[derive(Default)]
pub(crate) struct Look {
    used: Option<String>,
    next: String,
    since: Option<Instant>,
}

impl Look {
    const PAUSE: Duration = Duration::from_millis(2500);

    /// `now`: as it is written. `mine`: by who is here, and to be seen at once.
    pub(crate) fn of(&mut self, now: String, mine: bool, at: Instant) -> String {
        if self.next != now {
            (self.next, self.since) = (now, Some(at));
        }
        let paused = self.since.is_none_or(|t| at.duration_since(t) >= Self::PAUSE);
        match &self.used {
            Some(used) if !mine && !paused => used.clone(),
            _ => self.used.insert(self.next.clone()).clone(),
        }
    }
}

#[test]
fn a_peers_formatting_counts_once_they_pause() {
    let (mut look, t) = (Look::default(), Instant::now());
    let mut at = |text: &str, mine: bool, ms: u64| look.of(text.into(), mine, t + Duration::from_millis(ms));
    assert_eq!(at("12pt", false, 0), "12pt", "the first there is");
    assert_eq!(at("1pt", false, 5000), "12pt");
    assert_eq!(at("1pt", false, 7000), "12pt");
    assert_eq!(at("14pt", false, 7100), "12pt");
    assert_eq!(at("14pt", false, 9700), "14pt");
    assert_eq!(at("1pt", true, 9800), "1pt", "one's own is seen at once");
}

#[cfg(test)]
mod persist_tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nool-space-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Saves as the hub does; whether the whole was written.
    fn save(d: &Path, sp: &mut SpaceState) -> bool {
        let save = take_for_persist(sp).expect("dirty");
        write_state(d, "s", &save).unwrap();
        sp.saved(&save);
        matches!(save, Save::All(_))
    }

    #[test]
    fn a_space_is_its_file_and_the_log_after_it() {
        use crate::kb_edit;
        let d = dir("log");
        let log = d.join("s.log");
        let mut sp = load_or_create(&d, "s").unwrap();
        let page = kb_edit::create_page(&mut sp, None).unwrap();
        sp.drain_deltas(4096);
        assert!(save(&d, &mut sp), "a new space is written whole");
        let mut peer = in_memory_with(sp.web.clone());
        let mut whole = Vec::new();
        for i in 0..6u8 {
            // Ours: a picture larger than a frame, and text. A peer's: text, and an artifact.
            let block = kb_edit::append_block(&mut sp, &page).unwrap().block;
            kb_edit::edit(&mut sp, &block, 0, 0, "ours").unwrap();
            let mut png = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, i];
            png.resize(9000, i);
            kb_edit::insert_image(&mut sp, &page, &block, &hashseq::value::Value::Bytes(png), "").unwrap();
            sp.drain_deltas(4096);
            kb_edit::append_block(&mut peer, &page).unwrap();
            for frame in peer.drain_deltas(4096) {
                merge_frame(&mut sp, &frame, 4096).unwrap();
            }
            merge_frame(&mut sp, &artifact_frame(&hashseq::value::Value::Bytes(vec![i; 5000]).encoded()), 4096).unwrap();
            assert!(!save(&d, &mut sp));
            whole = std::fs::read(&log).unwrap();
            let read = load_or_create(&d, "s").unwrap();
            // Not byte for byte: a map keeps its ops in the order they came.
            assert_eq!(read.web, sp.web);
            let lacks = |sp: &SpaceState| crate::sync::missing_artifacts(&sp.web, |_| false, usize::MAX).len();
            assert_eq!(lacks(&read), lacks(&sp));
            for n in 0..=i {
                assert!(read.web.artifact_bytes(&hashseq::value::Value::Bytes(vec![n; 5000]).value_id()).is_some());
            }
        }

        // Cut anywhere, it reads up to there, and is written whole next unless that was a record's end.
        let mut ends = vec![blake3::OUT_LEN];
        while let Some(head) = whole.get(ends[ends.len() - 1]..).and_then(|r| r.first_chunk::<4>()) {
            ends.push(ends[ends.len() - 1] + 8 + u32::from_le_bytes(*head) as usize);
        }
        assert_eq!(ends.last(), Some(&whole.len()));
        let half = ends[ends.len() / 2];
        for cut in [whole.len() - 1, half - 1, half, half + 1, half + 9, 33, 32, 10, 0] {
            std::fs::write(&log, &whole[..cut]).unwrap();
            let mut read = load_or_create(&d, "s").unwrap();
            assert!(read.web.object_count() <= sp.web.object_count());
            kb_edit::append_block(&mut read, &page).unwrap();
            read.drain_deltas(4096);
            let bin = std::fs::read(d.join("s.bin")).unwrap();
            assert_eq!(save(&d, &mut read), cut > 32 && !ends.contains(&cut), "cut at {cut}");
            let again = load_or_create(&d, "s").unwrap();
            assert_eq!(again.web.clock(), read.web.clock(), "cut at {cut}");
            std::fs::write(d.join("s.bin"), bin).unwrap();
        }

        // Another file's log is not read.
        std::fs::write(&log, &whole).unwrap();
        std::fs::write(d.join("s.bin"), encode_hashweb(&HashWeb::new())).unwrap();
        assert_eq!(load_or_create(&d, "s").unwrap().web.object_count(), 0);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_space_that_cannot_be_read_is_not_a_new_one() {
        let d = dir("unreadable");
        assert_eq!(load_or_create(&d, "new").unwrap().web.object_count(), 0);

        // A directory in its place fails to read, as a file without permission does.
        std::fs::create_dir(d.join("held~0123456789abcdef.bin")).unwrap();
        assert!(load_or_create(&d, "held~0123456789abcdef").is_err());
        assert!(d.join("held~0123456789abcdef.bin").is_dir());

        let mut web = HashWeb::new();
        web.create_seq(Id([1; 32]));
        write_state(&d, "kept~0123456789abcdef", &Save::All(encode_hashweb(&web))).unwrap();
        assert_eq!(load_or_create(&d, "kept~0123456789abcdef").unwrap().web.object_count(), 1);

        std::fs::write(d.join("bad~0123456789abcdef.bin"), b"not a space").unwrap();
        assert_eq!(load_or_create(&d, "bad~0123456789abcdef").unwrap().web.object_count(), 0);
        // One of an older Nool is left as it is.
        std::fs::write(d.join("past~0123456789abcdef.bin"), b"HWB2 and so on").unwrap();
        assert!(load_or_create(&d, "past~0123456789abcdef").is_err());
        assert_eq!(std::fs::read(d.join("past~0123456789abcdef.bin")).unwrap(), b"HWB2 and so on");
        std::fs::remove_file(d.join("past~0123456789abcdef.bin")).unwrap();
        std::fs::write(d.join("older.bin"), b"no id").unwrap();
        let names: Vec<String> = std::fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        assert!(names.iter().any(|n| n.starts_with("bad~0123456789abcdef.bin.corrupt-")), "set aside: {names:?}");
        assert_eq!(persisted(&d).len(), 2, "held and kept: {names:?}");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
