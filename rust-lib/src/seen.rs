//! The versions of blocks that views are looking at, so an edit means what its author saw.
//!
//! A view edits the text it last showed while peers' ops land here. Its positions count
//! characters in that text, not in ours, so applying them to the current text put typing in
//! the wrong place and deleted the wrong characters. hashseq's answer is the `Cursor`: an
//! anchor and the tips visible when it was placed, from which an insert lands where it was
//! meant to however the sequence has moved on.
//!
//! A `Version` is what every cursor in one text needs: the ids of its elements in order, and
//! its tips. The hub numbers the ones it hands out; an edit names the number it was made
//! against (`base`), and gets back the number of that version with the edit made: the text the
//! view shows now, which is not the current text when a peer has edited too. So a view types on
//! from its own last keystroke, and never waits for ours.
//!
//! Replica-local and in memory. A version that is no longer kept, or no `base`, means the
//! current text.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use hashseq::hash_node::{Anchor, Payload};
use hashseq::hashseq::Loc;
use hashseq::hashseq::ATOM_CHAR;
use hashseq::value::TOMBSTONE;
use hashseq::{Cursor, HashNode, HashSeq, Id, InternedId, Op};

/// Versions kept of one block: a view that shows an older one is that many foreign edits behind.
const KEEP: usize = 64;
/// Elements kept over all versions (8 bytes each); the blocks used longest ago go first.
const BUDGET: usize = 4 << 20;

/// One text of a block, as a view shows it.
pub(crate) struct Version {
    /// Handles into the sequence's id table, which only grows.
    elems: Vec<InternedId>,
    chars: Vec<char>,
    tips: BTreeSet<Id>,
}

impl Version {
    pub(crate) fn of(seq: &HashSeq) -> Self {
        let handle = |id: &Id| seq.interns.get(id).expect("a rendered element is interned");
        Version { elems: seq.iter_ids().map(handle).collect(), chars: seq.iter().collect(), tips: seq.tips() }
    }

    /// It is the text of the sequence now.
    pub(crate) fn is(&self, seq: &HashSeq) -> bool {
        self.tips == seq.tips()
    }

    /// Elements before UTF-16 position `pos` (clamped; inside a surrogate pair floors).
    fn index(&self, pos: usize) -> usize {
        let mut units = 0;
        self.chars.iter().take_while(|c| { units += c.len_utf16(); units <= pos }).count()
    }
}

struct Block {
    versions: VecDeque<(u64, Arc<Version>)>,
    /// When it was last used, by `Seen::clock`.
    used: u64,
}

pub(crate) struct Seen {
    blocks: HashMap<Id, Block>,
    /// The last version number. Starts past any an earlier run of the hub gave out, so a view
    /// that outlived it names nothing rather than something else. Below 2^53: views keep it in
    /// a double.
    last: u64,
    clock: u64,
    kept: usize,
    /// What the gesture being made removes, for undo.rs.
    pub gone: Vec<Gone>,
    /// What it carries from one text to another: each element's id there and here.
    pub carried: Vec<(Id, Id)>,
    /// What was written here last in each block; the block itself, when it was made here.
    ours: HashMap<Id, Id>,
}

/// A stretch removed, as it read, between what stood next to it.
#[derive(Debug, Clone)]
pub(crate) struct Gone {
    pub obj: Id,
    pub ids: Vec<Id>,
    /// The (kind, value) marks each had; empty when none had any. Read now: a later mark across
    /// the gap covers what was in it too.
    pub marks: Vec<Vec<(Id, Id)>>,
    pub left: Option<Id>,
    pub right: Option<Id>,
}

impl Seen {
    /// Removes elements [at, at+n) and notes them.
    pub(crate) fn remove(&mut self, obj: Id, seq: &mut HashSeq, at: usize, n: usize) {
        self.going(obj, seq, at, n);
        seq.remove_batch(at, n);
    }

    fn going(&mut self, obj: Id, seq: &HashSeq, at: usize, n: usize) {
        let ids: Vec<Id> = (at..at + n).filter_map(|i| seq.id_at(i)).collect();
        if !ids.is_empty() {
            let left = at.checked_sub(1).and_then(|i| seq.id_at(i));
            let mut marks: Vec<Vec<(Id, Id)>> = ids.iter().map(|i| crate::undo::marks_of(seq, i)).collect();
            if marks.iter().all(Vec::is_empty) {
                marks = Vec::new();
            }
            self.gone.push(Gone { obj, ids, marks, left, right: seq.id_at(at + n) });
        }
    }

    pub(crate) fn new() -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        Seen { blocks: HashMap::new(), last: (now & ((1 << 43) - 1)) << 10, clock: 0, kept: 0, gone: Vec::new(), carried: Vec::new(), ours: HashMap::new() }
    }

    fn get(&mut self, obj: &Id, number: u64) -> Option<Arc<Version>> {
        self.clock += 1;
        let b = self.blocks.get_mut(obj)?;
        b.used = self.clock;
        b.versions.iter().rev().find(|(n, _)| *n == number).map(|(_, v)| Arc::clone(v))
    }

    fn keep(&mut self, obj: Id, v: Arc<Version>) -> u64 {
        self.last += 1;
        self.clock += 1;
        self.kept += v.elems.len();
        let b = self.blocks.entry(obj).or_insert_with(|| Block { versions: VecDeque::new(), used: 0 });
        b.used = self.clock;
        b.versions.push_back((self.last, v));
        if b.versions.len() > KEEP
            && let Some((_, old)) = b.versions.pop_front()
        {
            self.kept -= old.elems.len();
        }
        while self.kept > BUDGET && self.blocks.len() > 1 {
            let oldest = self.blocks.iter().filter(|(o, _)| **o != obj).min_by_key(|(_, b)| b.used).map(|(o, _)| *o);
            let Some(gone) = oldest.and_then(|o| self.blocks.remove(&o)) else { break };
            self.kept -= gone.versions.iter().map(|(_, v)| v.elems.len()).sum::<usize>();
        }
        self.last
    }

    /// The number of the sequence's current version.
    pub(crate) fn current(&mut self, obj: Id, seq: &HashSeq) -> u64 {
        let tips = seq.tips();
        if let Some(b) = self.blocks.get_mut(&obj)
            && let Some((n, _)) = b.versions.iter().rev().find(|(_, v)| v.tips == tips)
        {
            self.clock += 1;
            b.used = self.clock;
            return *n;
        }
        self.keep(obj, Arc::new(Version::of(seq)))
    }

    /// The number of a version somebody has held on to: they name what they saw, however long ago.
    pub(crate) fn hold(&mut self, obj: Id, v: &Arc<Version>) -> u64 {
        let kept = self.blocks.get(&obj).and_then(|b| b.versions.iter().rev().find(|(_, k)| Arc::ptr_eq(k, v)));
        kept.map(|(n, _)| *n).unwrap_or_else(|| self.keep(obj, Arc::clone(v)))
    }

    /// The version `base` names, when it is kept and is not the current text.
    fn older(&mut self, obj: &Id, seq: &HashSeq, base: Option<u64>) -> Option<Arc<Version>> {
        self.get(obj, base?).filter(|v| v.tips != seq.tips())
    }

    /// The elements of version `base`, and how many of them are before UTF-16 position `pos`.
    pub(crate) fn elements(&mut self, obj: &Id, seq: &HashSeq, base: u64, pos: usize) -> Option<(Vec<Id>, usize)> {
        let v = self.get(obj, base)?;
        Some((v.elems.iter().map(|e| *seq.interns.id(*e)).collect(), v.index(pos)))
    }

    /// Where UTF-16 position `pos` of version `base` is in the current text (UTF-16 too): after
    /// the nearest element to its left that is still there.
    pub(crate) fn place(&mut self, obj: &Id, seq: &HashSeq, base: Option<u64>, pos: usize) -> usize {
        match self.older(obj, seq, base) {
            Some(v) => {
                let at = v.index(pos);
                let left = v.elems[..at].iter().rev().find_map(|e| seq.position_of(seq.interns.id(*e)));
                units(seq, left.map_or(0, |p| p + 1))
            }
            None => pos,
        }
    }

    /// What a caret at `pos` of version `base` stands at: right after the character on its left, or
    /// before the first.
    pub(crate) fn anchor(&mut self, obj: &Id, seq: &HashSeq, base: Option<u64>, pos: usize) -> Anchor {
        let v = self.shown(obj, seq, base);
        let id = |e: &InternedId| *seq.interns.id(*e);
        match (v.index(pos), v.elems.first()) {
            (_, None) => Anchor::After(seq.origin()),
            (0, Some(first)) => Anchor::Before(id(first)),
            (n, _) => Anchor::After(id(&v.elems[n - 1])),
        }
    }

    /// The current range of what is left of UTF-16 [start, end) of version `base` (UTF-16 too);
    /// empty when nothing is.
    pub(crate) fn range(&mut self, obj: &Id, seq: &HashSeq, base: Option<u64>, start: usize, end: usize) -> (usize, usize) {
        match self.older(obj, seq, base) {
            Some(v) => {
                let (s, e) = (v.index(start), v.index(end));
                let mut left = v.elems[s..e.max(s)].iter().filter_map(|x| seq.position_of(seq.interns.id(*x)));
                let Some(first) = left.next() else { return (0, 0) };
                (units(seq, first), units(seq, left.next_back().unwrap_or(first) + 1))
            }
            None => (start, end),
        }
    }

    /// Whether something was written in it since version `base`.
    pub(crate) fn written_since(&mut self, obj: &Id, seq: &HashSeq, base: Option<u64>) -> bool {
        let Some(v) = self.older(obj, seq, base) else { return false };
        let known: HashSet<Id> = v.elems.iter().map(|e| *seq.interns.id(*e)).collect();
        seq.iter_ids().any(|id| !known.contains(id))
    }

    /// The elements next to UTF-16 [pos, pos+removed) of version `base`.
    pub(crate) fn between(&mut self, obj: &Id, seq: &HashSeq, base: Option<u64>, pos: usize, removed: usize) -> (Option<Id>, Option<Id>) {
        let v = self.shown(obj, seq, base);
        let id = |i: usize| v.elems.get(i).map(|e| *seq.interns.id(*e));
        (v.index(pos).checked_sub(1).and_then(id), id(v.index(pos.saturating_add(removed))))
    }

    /// A block made here: nobody else can have written the same in it.
    pub(crate) fn made(&mut self, obj: Id) {
        self.ours.insert(obj, obj);
    }

    /// Whether nothing in version `base` says that who writes on from it is here: a peer may be
    /// writing the same.
    pub(crate) fn takes_turn(&mut self, obj: &Id, seq: &HashSeq, base: Option<u64>) -> bool {
        let v = self.shown(obj, seq, base);
        // Only what is all of its end: a peer's beside it, and they stand where we do.
        !self.ours.get(obj).is_some_and(|id| (v.tips.len() == 1 && v.tips.contains(id)) || (id == obj && v.elems.is_empty()))
    }

    /// Says so, by a mark on nothing of the kind `turn`, which is like no other: the version
    /// with it.
    pub(crate) fn turn(&mut self, obj: Id, seq: &mut HashSeq, base: Option<u64>, turn: Id) -> u64 {
        let v = self.shown(&obj, seq, base);
        let nowhere = Anchor::After(seq.origin());
        let pins = v.tips.iter().filter(|t| **t != seq.origin()).copied().collect();
        let node = HashNode { pins, op: Op::Mark { start: nowhere, end: nowhere, kind_v: turn, value: *TOMBSTONE, overwrites: BTreeSet::new() } };
        let id = node.id();
        if seq.apply(node).is_err() {
            return self.keep(obj, v);
        }
        self.ours.insert(obj, id);
        self.keep(obj, Arc::new(Version { elems: v.elems.clone(), chars: v.chars.clone(), tips: BTreeSet::from([id]) }))
    }

    /// Replaces `removed` UTF-16 units at `pos` of version `base` by `inserted`: exactly the
    /// characters the author saw go, and the text goes between the ones they saw it between.
    /// The number of `base` with the edit made.
    pub(crate) fn edit(&mut self, obj: Id, seq: &mut HashSeq, base: Option<u64>, pos: usize, removed: usize, inserted: &str) -> u64 {
        let v = self.shown(&obj, seq, base);
        let (at, end) = (v.index(pos), v.index(pos.saturating_add(removed)));
        let items: Vec<Payload> = inserted.chars().map(Payload::Char).collect();
        let (rev, new) = self.splice(obj, seq, &v, at, end, &items);
        if let Some(last) = new.last() {
            self.ours.insert(obj, *last);
        }
        rev
    }

    /// The version `base` names, or the current one.
    fn shown(&mut self, obj: &Id, seq: &HashSeq, base: Option<u64>) -> Arc<Version> {
        self.older(obj, seq, base).unwrap_or_else(|| {
            let now = self.current(*obj, seq);
            self.get(obj, now).expect("just kept")
        })
    }

    /// Elements [at, end) of `v`, a version of the sequence, replaced by `items`: the number of
    /// `v` with that done, and the new elements.
    fn splice(&mut self, obj: Id, seq: &mut HashSeq, v: &Version, at: usize, end: usize, items: &[Payload]) -> (u64, Vec<Id>) {
        if v.tips == seq.tips() {
            self.remove(obj, seq, at, end - at);
            let mut to = at;
            let mut rest = items;
            while let Some(first) = rest.first() {
                let chars: String = rest.iter().map_while(|p| match p { Payload::Char(c) => Some(*c), Payload::Id(_) => None }).collect();
                let n = chars.chars().count().max(1);
                match first {
                    Payload::Char(_) => seq.insert_batch(to, chars.chars()),
                    Payload::Id(id) => drop(seq.insert_value(to, *id)),
                }
                to += n;
                rest = &rest[n..];
            }
            let new = seq.iter_ids().skip(at).take(items.len()).copied().collect();
            return (self.current(obj, seq), new);
        }
        // The ops know what the author knew: that version, then each other.
        let mut tips = v.tips.clone();
        let mut here: Vec<usize> = v.elems[at..end].iter().filter_map(|e| seq.position_of(seq.interns.id(*e))).collect();
        here.sort_unstable();
        for (from, to) in crate::undo::ranges(here) {
            self.going(obj, seq, from, to - from);
        }
        for e in v.elems[at..end].iter().rev() {
            let target = *seq.interns.id(*e);
            tips.remove(&target);
            let node = HashNode { pins: tips, op: Op::Remove(target) };
            tips = BTreeSet::from([node.id()]);
            let _ = seq.apply(node);
        }
        let mut new: Vec<Id> = Vec::with_capacity(items.len());
        let mut rest = items;
        while let Some(first) = rest.first() {
            let anchor = match new.last() {
                Some(last) => Anchor::After(*last),
                None => anchor(seq, at.checked_sub(1).map(|i| v.elems[i]), v.elems.get(at).copied()),
            };
            tips.remove(anchor.id());
            if let Payload::Char(first) = *first {
                let mut run = Cursor { at: anchor, pins: tips }.into_run(first);
                rest = &rest[1..];
                while let Some(Payload::Char(c)) = rest.first() {
                    run.extend(*c);
                    rest = &rest[1..];
                }
                new.extend(run.elements.iter().copied());
                for (id, node) in run.elements.iter().zip(run.decompress()) {
                    let _ = seq.apply_with_id(*id, node);
                }
            } else {
                let node = HashNode { pins: tips, op: Op::insert(anchor, *first) };
                new.push(node.id());
                let _ = seq.apply(node);
                rest = &rest[1..];
            }
            tips = new.last().copied().into_iter().collect();
        }
        let (mut elems, mut chars) = (v.elems.clone(), v.chars.clone());
        elems.splice(at..end, new.iter().filter_map(|id| seq.interns.get(id)));
        chars.splice(at..end, items.iter().map(char_of));
        (self.keep(obj, Arc::new(Version { elems, chars, tips })), new)
    }

    /// Whether UTF-16 position `pos` was the end of version `base`, though more is there by now.
    pub(crate) fn at_end(&mut self, obj: &Id, seq: &HashSeq, base: Option<u64>, pos: usize) -> bool {
        self.older(obj, seq, base).is_some_and(|v| v.index(pos) == v.elems.len())
    }

    /// Takes the text from `pos` of version `base` on out of a block, with what peers have since
    /// written in it. The number of `base` without it.
    pub(crate) fn cut(&mut self, obj: Id, seq: &mut HashSeq, base: Option<u64>, pos: usize) -> (u64, Taken) {
        let v = self.shown(&obj, seq, base);
        let at = v.index(pos);
        let start = v.elems[..at].iter().rev().find_map(|e| seq.position_of(seq.interns.id(*e))).map_or(0, |p| p + 1);
        let taken = Taken::of(seq, &v, at, start);
        let (rev, _) = self.splice(obj, seq, &v, at, v.elems.len(), &[]);
        // What is left there is only what the view had not seen.
        if seq.len() > start {
            self.remove(obj, seq, start, seq.len() - start);
        }
        (rev, taken)
    }

    /// Puts what was taken at the end of version `base` of a block: as the view shows it first,
    /// which is what the number answered stands for, then as peers have made it since. Where it
    /// starts, in elements.
    pub(crate) fn put(&mut self, obj: Id, seq: &mut HashSeq, base: Option<u64>, taken: &Taken) -> (u64, usize) {
        let v = self.shown(&obj, seq, base);
        let end = v.elems.len();
        let (rev, new) = self.splice(obj, seq, &v, end, end, &taken.seen);
        let start = match (new.first(), v.elems.iter().rev().find_map(|e| seq.position_of(seq.interns.id(*e)))) {
            (Some(first), _) => seq.position_of(first).expect("just written"),
            (None, Some(last)) => last + 1,
            (None, None) => 0,
        };
        let mut at = start;
        for (old, payload, seen) in &taken.now {
            match seen {
                Some(i) => at = seq.position_of(&new[*i]).expect("just written") + 1,
                None => {
                    match payload {
                        Payload::Char(c) => seq.insert_batch(at, [*c]),
                        Payload::Id(id) => drop(seq.insert_value(at, *id)),
                    }
                    at += 1;
                }
            }
            self.carried.push((*old, seq.id_at(at - 1).expect("just written")));
        }
        let kept: BTreeSet<usize> = taken.now.iter().filter_map(|(_, _, seen)| *seen).collect();
        for (_, gone) in new.iter().enumerate().filter(|(i, _)| !kept.contains(i)) {
            let at = seq.position_of(gone).expect("just written");
            self.remove(obj, seq, at, 1);
        }
        (rev, start)
    }
}

/// Text on its way from one block to another: as a view showed it, and as it is.
pub(crate) struct Taken {
    seen: Vec<Payload>,
    /// With its id, and where it is in `seen` if the view had seen it.
    now: Vec<(Id, Payload, Option<usize>)>,
}

impl Taken {
    /// What version `v` had from its element `at` on, and what the sequence has from `start` on.
    fn of(seq: &HashSeq, v: &Version, at: usize, start: usize) -> Self {
        let payload = |id: &Id| match seq.payload_of(id) {
            Some(value) => Payload::Id(value),
            None => Payload::Char(seq.get_node_char(id)),
        };
        let ids: Vec<Id> = v.elems[at..].iter().map(|e| *seq.interns.id(*e)).collect();
        let place: HashMap<&Id, usize> = ids.iter().enumerate().map(|(i, id)| (id, i)).collect();
        Taken {
            seen: ids.iter().map(payload).collect(),
            now: seq.iter_ids().skip(start).map(|id| (*id, payload(id), place.get(id).copied())).collect(),
        }
    }
}

fn char_of(p: &Payload) -> char {
    match p {
        Payload::Char(c) => *c,
        Payload::Id(_) => ATOM_CHAR,
    }
}

/// UTF-16 units in the first `n` elements of the current text.
/// Where an anchor is in the current text, in UTF-16 units. By a character that is gone it is where
/// one typed right before that would be: after it is all that was written on from it. None: of one not known here (yet).
pub(crate) fn stands(seq: &HashSeq, at: &Anchor) -> Option<usize> {
    if *at.id() == seq.origin() {
        return Some(0);
    }
    let after = usize::from(matches!(at, Anchor::After(_)));
    if let Some(p) = seq.position_of(at.id()) {
        return Some(units(seq, p + after));
    }
    let typed = HashNode { pins: BTreeSet::new(), op: Op::insert(Anchor::Before(*at.id()), Payload::Char('|')) };
    let (id, mut tried) = (typed.id(), seq.clone());
    tried.apply(typed).ok()?;
    tried.position_of(&id).map(|p| units(seq, p))
}

/// An anchor as presence has it.
pub(crate) fn anchor_text(at: &Anchor) -> String {
    let side = if matches!(at, Anchor::After(_)) { "after" } else { "before" };
    format!("{side}:{}", hex::encode(at.id().0))
}

pub(crate) fn anchor_of(text: &str) -> Option<Anchor> {
    let (side, id) = text.split_once(':')?;
    let id = crate::kb::parse_tag(id)?;
    match side {
        "after" => Some(Anchor::After(id)),
        "before" => Some(Anchor::Before(id)),
        _ => None,
    }
}

fn units(seq: &HashSeq, n: usize) -> usize {
    seq.iter().take(n).map(char::len_utf16).sum()
}

/// Where text typed between two neighbours of a version anchors (the Fugue rule, as of that
/// version). `right` is the element that followed `left`, removed since or not: when it was
/// written somewhere after `left`, the new text goes right before it; when it was not, `left`
/// ended what it was typed in, and the text carries on from it.
fn anchor(seq: &HashSeq, left: Option<InternedId>, right: Option<InternedId>) -> Anchor {
    let id = |e: InternedId| *seq.interns.id(e);
    match (left, right) {
        (None, None) => Anchor::After(seq.origin()),
        (None, Some(r)) => Anchor::Before(id(r)),
        (Some(l), Some(r)) if follows(seq, l, r) => Anchor::Before(id(r)),
        (Some(l), _) => Anchor::After(id(l)),
    }
}

/// Whether `x` sits in what was written after `left`: up `x`'s anchors, a run at a time.
fn follows(seq: &HashSeq, left: InternedId, mut x: InternedId) -> bool {
    loop {
        let Loc::Run { run, pos } = seq.loc_of(x) else { return false };
        if let Loc::Run { run: r, pos: p } = seq.loc_of(left)
            && r == run
        {
            return p < pos;
        }
        let at = &seq.runs[&run].at;
        if at.idx() == left {
            return at.is_after();
        }
        x = at.idx();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &HashSeq) -> String {
        s.iter().collect()
    }

    /// A shared text, a peer's copy of it, and a view that has read ours.
    fn shared(t: &str) -> (HashSeq, HashSeq, Seen, Id, u64) {
        let mut ours = HashSeq::default();
        ours.insert_batch(0, t.chars());
        let mut seen = Seen::new();
        let obj = ours.origin();
        let base = seen.current(obj, &ours);
        (ours.clone(), ours, seen, obj, base)
    }

    /// The review's failure: a view that has not redrawn types on at the end of its text while
    /// a peer types before it. Every key landed at an old offset, inside the word.
    #[test]
    fn typing_behind_a_peer_stays_together() {
        let (mut ours, mut peer, mut seen, obj, mut base) = shared("alpha");
        peer.insert_batch(0, "PPP ".chars());
        ours.merge(peer);
        for (i, c) in "XYZWVUTSR".chars().enumerate() {
            base = seen.edit(obj, &mut ours, Some(base), 5 + i, 0, &c.to_string());
        }
        assert_eq!(text(&ours), "PPP alphaXYZWVUTSR");
    }

    /// The same edits against the current text scramble: the old behaviour, and what no `base`
    /// still means.
    #[test]
    fn without_a_base_positions_are_the_current_texts() {
        let (mut ours, mut peer, mut seen, obj, _) = shared("alpha");
        peer.insert_batch(0, "PPP ".chars());
        ours.merge(peer);
        seen.edit(obj, &mut ours, None, 5, 0, "X");
        assert_eq!(text(&ours), "PPP aXlpha");
    }

    #[test]
    fn deleting_takes_only_what_was_seen() {
        let (mut ours, mut peer, mut seen, obj, base) = shared("keep drop keep");
        peer.insert_batch(7, "NEW".chars()); // inside what the view deletes
        peer.insert_batch(0, "first ".chars());
        peer.remove_batch(text(&peer).find("op ").unwrap(), 1); // one of its characters, too
        ours.merge(peer);
        let next = seen.edit(obj, &mut ours, Some(base), 5, 5, "");
        assert_eq!(text(&ours), "first keep NEWkeep");
        // The view shows its own text still, and backspaces on in it.
        seen.edit(obj, &mut ours, Some(next), 4, 1, "");
        assert_eq!(text(&ours), "first keepNEWkeep");
    }

    #[test]
    fn text_typed_where_a_peer_deleted_lands_there() {
        let (mut ours, mut peer, mut seen, obj, base) = shared("one two three");
        peer.remove_batch(4, 4);
        ours.merge(peer);
        assert_eq!(seen.place(&obj, &ours, Some(base), 6), 4);
        assert_eq!(seen.range(&obj, &ours, Some(base), 5, 10), (4, 6), "what is left of it");
        assert_eq!(seen.range(&obj, &ours, Some(base), 5, 7), (0, 0), "nothing is left of it");
        seen.edit(obj, &mut ours, Some(base), 7, 0, "!");
        assert_eq!(text(&ours), "one !three");
    }

    #[test]
    fn positions_are_utf16() {
        let (mut ours, mut peer, mut seen, obj, base) = shared("a😀b");
        peer.insert_batch(0, "😀".chars());
        ours.merge(peer);
        let base = seen.edit(obj, &mut ours, Some(base), 3, 0, "é");
        assert_eq!(text(&ours), "😀a😀éb");
        assert_eq!(seen.place(&obj, &ours, Some(base), 3), 5);
        seen.edit(obj, &mut ours, Some(base), 1, 2, "");
        assert_eq!(text(&ours), "😀aéb");
    }

    #[test]
    fn a_version_is_kept_for_a_while() {
        let (mut ours, _, mut seen, obj, base) = shared("x");
        for _ in 0..KEEP {
            ours.insert_batch(0, "y".chars());
            seen.current(obj, &ours);
        }
        assert!(seen.older(&obj, &ours, Some(base)).is_none());
        assert_eq!(seen.kept, seen.blocks[&obj].versions.iter().map(|(_, v)| v.elems.len()).sum::<usize>());
        assert_eq!(seen.current(obj, &ours), seen.current(obj, &ours), "the same version, the same number");
    }

    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((self.0 >> 33) as usize) % n
        }
    }

    /// Two people type, paste and delete at random in views that redraw only now and then,
    /// while their replicas trade ops. What each view shows is always the text its version
    /// number stands for, a character nobody deleted is never lost, one somebody deleted is
    /// gone, and the replicas end equal.
    #[test]
    fn views_behind_their_replicas_mean_what_they_show() {
        for seed in 0..400u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) + 1);
            let (a, b, seen, obj, _) = shared("shared text");
            let mut web = [a, b];
            let mut seen = [seen, Seen::new()];
            let mut shown = ["shared text".to_string(), "shared text".to_string()];
            let mut base = [seen[0].current(obj, &web[0]), seen[1].current(obj, &web[1])];
            let mut deleted: BTreeSet<char> = BTreeSet::new();
            let mut typed: BTreeSet<char> = shown[0].chars().collect();
            let mut next = '\u{4E00}'; // every typed character is its own
            for _ in 0..40 {
                let me = rng.below(2);
                match rng.below(6) {
                    0 => {
                        let other = web[1 - me].clone();
                        web[me].merge(other);
                    }
                    1 => {
                        shown[me] = text(&web[me]);
                        base[me] = seen[me].current(obj, &web[me]);
                    }
                    _ => {
                        let chars: Vec<char> = shown[me].chars().collect();
                        let at = rng.below(chars.len() + 1);
                        let n = rng.below(4).min(chars.len() - at);
                        let new: String = (0..rng.below(4))
                            .map(|_| {
                                next = char::from_u32(next as u32 + 1).unwrap();
                                next
                            })
                            .collect();
                        deleted.extend(chars[at..at + n].iter().copied().filter(|c| *c >= '\u{4E00}'));
                        typed.extend(new.chars());
                        base[me] = seen[me].edit(obj, &mut web[me], Some(base[me]), at, n, &new);
                        shown[me] = [chars[..at].iter().collect(), new.clone(), chars[at + n..].iter().collect::<String>()].concat();
                        let v = seen[me].get(&obj, base[me]).unwrap();
                        assert_eq!(v.chars.iter().collect::<String>(), shown[me], "seed {seed}");
                        assert!(text(&web[me]).contains(&new), "seed {seed}: {new} was split");
                    }
                }
            }
            let [mut a, mut b] = web;
            b.merge(a.clone());
            a.merge(b.clone());
            assert_eq!(text(&a), text(&b), "seed {seed}");
            assert_eq!((a.tips(), a.waiting()), (b.tips(), 0), "seed {seed}");
            let left: BTreeSet<char> = text(&a).chars().collect();
            for c in typed.iter().filter(|c| **c >= '\u{4E00}') {
                assert_eq!(left.contains(c), !deleted.contains(c), "seed {seed}: {c}");
            }
        }
    }

    /// One person splits and joins blocks and types in them, in a view that redraws only now and
    /// then, while a peer types and deletes in the same blocks. Each version is always the text
    /// the view shows; nothing typed is lost or there twice.
    #[test]
    fn text_moved_between_blocks_is_what_the_view_shows() {
        for seed in 0..400u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) + 7);
            let mut next = '\u{4E00}';
            let mut fresh = |n: usize| -> String {
                (0..n).map(|_| { next = char::from_u32(next as u32 + 1).unwrap(); next }).collect()
            };
            let mut seen = Seen::new();
            let block = |n: u8| Id([n; 32]);
            let new_seq = |n: u8| HashSeq::new(block(n));
            let mut names = 1u8;
            let (mut ours, mut theirs) = (HashMap::from([(1u8, new_seq(1))]), HashMap::from([(1u8, new_seq(1))]));
            // The view: blocks in order, their text and version (none for one it just made).
            let mut view: Vec<(u8, String, u64)> = vec![(1, String::new(), seen.current(block(1), &ours[&1]))];
            let mut typed: BTreeSet<char> = BTreeSet::new();
            let mut deleted: BTreeSet<char> = BTreeSet::new();
            for _ in 0..60 {
                let i = rng.below(view.len());
                let (b, shown, rev) = view[i].clone();
                let n = shown.chars().count();
                let at = rng.below(n + 1);
                let (head, tail): (String, String) = (shown.chars().take(at).collect(), shown.chars().skip(at).collect());
                match rng.below(9) {
                    0 | 1 => {
                        let new = fresh(1 + rng.below(4));
                        typed.extend(new.chars());
                        let rev = seen.edit(block(b), ours.get_mut(&b).unwrap(), Some(rev), at, 0, &new);
                        view[i] = (b, head + &new + &tail, rev);
                    }
                    2 => {
                        let k = rng.below(3).min(n - at);
                        deleted.extend(tail.chars().take(k));
                        let rev = seen.edit(block(b), ours.get_mut(&b).unwrap(), Some(rev), at, k, "");
                        view[i] = (b, head + &tail.chars().skip(k).collect::<String>(), rev);
                    }
                    3 if names < 200 => {
                        names += 1;
                        let (rev, taken) = seen.cut(block(b), ours.get_mut(&b).unwrap(), Some(rev), at);
                        let mut to = new_seq(names);
                        let (to_rev, _) = seen.put(block(names), &mut to, None, &taken);
                        ours.insert(names, to);
                        view[i] = (b, head, rev);
                        view.insert(i + 1, (names, tail, to_rev));
                    }
                    4 if i > 0 => {
                        let (_, all) = seen.cut(block(b), ours.get_mut(&b).unwrap(), Some(rev), 0);
                        let (into, text, into_rev) = view[i - 1].clone();
                        let (rev, _) = seen.put(block(into), ours.get_mut(&into).unwrap(), Some(into_rev), &all);
                        view[i - 1] = (into, text + &shown, rev);
                        view.remove(i);
                    }
                    5 => {
                        // The peer writes and deletes in one of its blocks.
                        let names: Vec<u8> = { let mut k: Vec<u8> = theirs.keys().copied().collect(); k.sort(); k };
                        let s = theirs.get_mut(&names[rng.below(names.len())]).unwrap();
                        let at = rng.below(s.len() + 1);
                        let new = fresh(1 + rng.below(3));
                        typed.extend(new.chars());
                        s.insert_batch(at, new.chars());
                        if at < s.len() {
                            deleted.insert(s.iter().nth(at).unwrap());
                            s.remove_batch(at, 1);
                        }
                    }
                    6 | 7 => {
                        for (n, s) in &ours {
                            theirs.entry(*n).or_insert_with(|| new_seq(*n)).merge(s.clone());
                        }
                        for (n, s) in &theirs {
                            ours.get_mut(n).unwrap().merge(s.clone());
                        }
                    }
                    _ => view[i] = (b, text(&ours[&b]), seen.current(block(b), &ours[&b])),
                }
                for (b, shown, rev) in &view {
                    let v = seen.get(&block(*b), *rev).unwrap();
                    assert_eq!(v.chars.iter().collect::<String>(), *shown, "seed {seed}");
                }
            }
            for (n, s) in &theirs {
                ours.get_mut(n).unwrap().merge(s.clone());
            }
            let all: Vec<char> = ours.values().flat_map(|s| s.iter().collect::<Vec<_>>()).collect();
            let once: BTreeSet<char> = all.iter().copied().collect();
            assert_eq!(all.len(), once.len(), "seed {seed}: something is there twice");
            for c in typed.iter().filter(|c| !deleted.contains(c)) {
                assert!(once.contains(c), "seed {seed}: {c} is lost");
            }
        }
    }
}
