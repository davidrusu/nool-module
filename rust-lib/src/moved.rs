//! Where text went that was carried from one block to another.
//!
//! A split or a join takes elements out of one block and writes copies of them in another, and
//! nothing in those ops says which became which. So the gesture (and the undo of one) writes that
//! down too, on the page: `moved:<block>:<first copy>` holds the block they went to, the ids that
//! were taken and those of the copies. A view whose caret was among them asks here where it is.
//!
//! What such a key says is only a peer's word. It is believed of an element that is gone from
//! where it was, when the copy reads the same and is in a block of the page: the worst a false
//! one does is misplace a caret.

use std::collections::{HashMap, HashSet};

use hashseq::hashkv::Read;
use hashseq::value::TOMBSTONE;
use hashseq::{Anchor, HashSeq, HashWeb, Id, Op, Payload, Value};

use crate::error::{HubResult, core_id};
use crate::kb;
use crate::kb_edit::{self, Focus};
use crate::space::SpaceState;

/// Text in more pieces than this, both sides counted, moves unrecorded.
const MAX_STRETCHES: usize = 128;
/// The most ids read, and moves followed, to answer one question.
const MAX_IDS: usize = 1 << 20;
const MAX_HOPS: usize = 64;

/// The id of a stretch's last element, and how many it has.
const STRETCH: usize = 32 + 4;

/// The element `id` was written right after, if it was after one, and what it is.
fn written(seq: &HashSeq, id: &Id) -> Option<(Option<Id>, Payload)> {
    match seq.node(id)?.op {
        Op::Insert { at: Anchor::After(before), payload } => Some((Some(before), payload)),
        Op::Insert { payload, .. } => Some((None, payload)),
        _ => None,
    }
}

/// Ids as stretches, each element of one written right after the one before it: the last id then
/// stands for all, on any replica.
fn stretches<'a>(seq: &HashSeq, ids: impl Iterator<Item = &'a Id>) -> Vec<(Id, u32)> {
    let mut out: Vec<(Id, u32)> = Vec::new();
    for id in ids {
        let before = written(seq, id).and_then(|w| w.0);
        match out.last_mut() {
            Some((last, n)) if before == Some(*last) => (*last, *n) = (*id, *n + 1),
            _ => out.push((*id, 1)),
        }
    }
    out
}

/// The ids those were made of; None when they are not all here, or more than `left`.
fn ids_of(seq: &HashSeq, stretches: &[[u8; STRETCH]], left: &mut usize) -> Option<Vec<Id>> {
    let mut out = Vec::new();
    for s in stretches {
        let (last, n) = s.split_at(32);
        let n = u32::from_le_bytes(n.try_into().expect("4 bytes")) as usize;
        *left = left.checked_sub(n)?;
        let from = out.len();
        let mut at = Some(Id(last.try_into().expect("32 bytes")));
        for _ in 0..n {
            let id = at?;
            at = written(seq, &id)?.0;
            out.push(id);
        }
        out[from..].reverse();
    }
    Some(out)
}

/// What was written here, for the next time the space is opened: it still goes with the text around
/// it then. A record is the page, the text and a stretch; the last `MAX_KEPT` of them.
const RECORD: usize = 64 + STRETCH;
const MAX_KEPT: usize = 512;

pub(crate) fn kept(sp: &SpaceState) -> Vec<u8> {
    let mut out: Vec<[u8; RECORD]> = Vec::new();
    for (page, block, words) in sp.undo.words() {
        let Some(seq) = sp.web.seq(&block) else { continue };
        for (last, n) in stretches(seq, seq.iter_ids().filter(|id| words.contains(id))) {
            let r = [&page.0[..], &block.0, &last.0, &n.to_le_bytes()].concat();
            out.push(r.try_into().expect("a record"));
        }
    }
    out.split_off(out.len().saturating_sub(MAX_KEPT)).concat()
}

pub(crate) fn keep(sp: &mut SpaceState, kept: &[u8]) {
    let mut left = MAX_IDS;
    for r in kept.as_chunks::<RECORD>().0 {
        let id = |at: usize| Id(r[at..at + 32].try_into().expect("32 bytes"));
        let (page, block) = (id(0), id(32));
        let ids = sp.web.seq(&block).and_then(|seq| ids_of(seq, &[r[64..].try_into().expect("a stretch")], &mut left));
        if let Some(ids) = ids {
            sp.undo.wrote_before(page, block, ids);
        }
    }
}

fn key(block: &Id) -> String {
    format!("moved:{}:", hex::encode(block.0))
}

/// Notes on the page that elements of `from` went to `to`: their ids there and here, in order.
/// It is no part of the gesture for undo, which writes one of its own.
pub(crate) fn note(sp: &mut SpaceState, page: &Id, from: &Id, to: &Id, pairs: &[(Id, Id)]) {
    let (Some((_, first)), Some(a), Some(b)) = (pairs.first(), sp.web.seq(from), sp.web.seq(to)) else { return };
    let (old, new) = (stretches(a, pairs.iter().map(|p| &p.0)), stretches(b, pairs.iter().map(|p| &p.1)));
    if old.len() + new.len() > MAX_STRETCHES {
        return;
    }
    let mut value = to.0.to_vec();
    value.push(old.len() as u8);
    for (last, n) in old.iter().chain(&new) {
        value.extend(last.0);
        value.extend(n.to_le_bytes());
    }
    let key = sp.provide_value(&Value::String(key(from) + &hex::encode(first.0)));
    let value = sp.provide_value(&Value::Bytes(value));
    if let Some(kv) = sp.web.kv_mut(page) {
        kv.put_ids(key, value);
    }
}

/// Follows elements over the moves noted on a page.
struct Trail<'a> {
    web: &'a HashWeb,
    page: &'a Id,
    shown: HashSet<Id>,
    /// What went from each block looked at: to which block, and as what.
    went: HashMap<Id, HashMap<Id, Vec<(Id, Id)>>>,
    left: usize,
}

impl<'a> Trail<'a> {
    fn on(web: &'a HashWeb, page: &'a Id) -> HubResult<Self> {
        let shown = kb::page_blocks(web, page)?.leaves.iter().map(|l| core_id(&l.block.obj)).collect();
        Ok(Trail { web, page, shown, went: HashMap::new(), left: MAX_IDS })
    }

    fn read(&mut self, block: &Id) -> HashMap<Id, Vec<(Id, Id)>> {
        let mut out: HashMap<Id, Vec<(Id, Id)>> = HashMap::new();
        let (Some(kv), Some(from)) = (self.web.kv(self.page), self.web.seq(block)) else { return out };
        let prefix = key(block);
        for key in kv.keys().filter(|k| matches!(self.web.resolve(k), Some(Value::String(s)) if s.starts_with(&prefix))) {
            let values = match kv.read_id(key) {
                Read::Absent => continue,
                Read::One(v) => vec![v],
                Read::Conflict(vs) => vs,
            };
            for value in values {
                let Some(Value::Bytes(value)) = self.web.resolve(&value) else { continue };
                let Some((to, [n, rest @ ..])) = value.split_first_chunk::<32>() else { continue };
                let (to, (all, _)) = (Id(*to), rest.as_chunks::<STRETCH>());
                let (Some((old, new)), Some(there)) = (all.split_at_checked(*n as usize), self.web.seq(&to)) else { continue };
                let (Some(old), Some(new)) = (ids_of(from, old, &mut self.left), ids_of(there, new, &mut self.left)) else { continue };
                if old.len() == new.len() {
                    old.into_iter().zip(new).for_each(|(o, n)| out.entry(o).or_default().push((to, n)));
                }
            }
        }
        // Two people may have carried it off at once: everyone goes the same way.
        out.values_mut().for_each(|w| w.sort_unstable());
        out
    }

    /// Where element `id` of `block` is on the page now, and as what: itself when it never went.
    fn find(&mut self, block: &Id, id: &Id) -> Option<(Id, Id)> {
        self.go(block, id, &mut HashSet::new())
    }

    fn go(&mut self, block: &Id, id: &Id, been: &mut HashSet<Id>) -> Option<(Id, Id)> {
        let seq = self.web.seq(block)?;
        if !seq.is_removed_id(id) {
            return (self.shown.contains(block) && seq.position_of(id).is_some()).then_some((*block, *id));
        }
        if been.len() == MAX_HOPS || !been.insert(*id) {
            return None;
        }
        if !self.went.contains_key(block) {
            let went = self.read(block);
            self.went.insert(*block, went);
        }
        let reads = written(seq, id)?.1;
        for (to, new) in self.went[block].get(id).cloned().unwrap_or_default() {
            let same = self.web.seq(&to).and_then(|s| written(s, &new)).is_some_and(|w| w.1 == reads);
            if same && let Some(there) = self.go(&to, &new, been) {
                return Some(there);
            }
        }
        None
    }
}

/// Where the caret goes that was at UTF-16 `caret16` of version `base` of a block: with the text
/// it stood after, to the block that is in now. None when it stays, or nobody can say.
/// What was written here where that text was, before it was known to be gone, goes after it too: it
/// would be left behind among words it has nothing to do with.
pub(crate) fn follow(sp: &mut SpaceState, page: &Id, block: &Id, base: u64, caret16: usize) -> HubResult<Option<Focus>> {
    let Some((ids, at)) = sp.web.seq(block).and_then(|seq| sp.seen.elements(block, seq, base, caret16)) else {
        return Ok(None);
    };
    let mut trail = Trail::on(&sp.web, page)?;
    let shown = trail.shown.contains(block);
    let here = |id: &Id| sp.web.seq(block).is_some_and(|s| s.position_of(id).is_some());
    let place = |(b, e): &(Id, Id)| sp.web.seq(b).and_then(|s| s.position_of(e)).map(|i| (*b, i));
    let mine = sp.undo.typed(block);
    let mut late = HashSet::new();
    let mut to = None;
    for id in ids[..at].iter().rev() {
        if here(id) && mine.contains(id) {
            late.insert(*id);
        } else if here(id) && shown {
            return Ok(None);
        } else if let Some(there) = trail.find(block, id) {
            if there.0 == *block && ids[..at].contains(&there.1) {
                return Ok(None);
            }
            to = place(&there).map(|(b, i)| (b, i + 1));
            break;
        }
    }
    // At its start: with what came after, but only when the block is gone.
    // (Deleted, and shown for what was written in it since.)
    let gone = !shown || sp.web.seq(block).is_some_and(|s| kb::deleted(s.placement()) && s.iter_ids().all(|id| mine.contains(id)));
    if to.is_none() && gone {
        to = ids[at..].iter().find_map(|id| trail.find(block, id)).and_then(|there| place(&there));
    }
    let Some((into, mut i)) = to else { return Ok(None) };
    let (before, seen) = (&ids[..at], ids.iter().copied().collect::<HashSet<Id>>());
    // Past what went along when this was asked before, or was carried off with it.
    let written = sp.undo.typed(&into);
    let along: HashSet<Id> = trail.went.remove(block).unwrap_or_default().into_iter().filter(|(old, _)| !seen.contains(old))
        .flat_map(|(old, w)| w.into_iter().map(move |w| (old, w)))
        .filter(|(old, (b, new))| *b == into && (written.contains(new) || mine.contains(old))).map(|(_, w)| w.1).collect();
    while sp.web.seq(&into).and_then(|s| s.id_at(i)).is_some_and(|id| along.contains(&id)) {
        i += 1;
    }
    // All of it, and what follows that the view had not told of.
    let seq = sp.web.seq(block).expect("read above");
    let mut late: Vec<Id> = before.iter().filter(|id| late.contains(id)).copied().collect();
    let last = late.last().or_else(|| before.iter().rev().find(|id| here(id)));
    let next = last.and_then(|id| seq.position_of(id)).map_or(0, |i| i + 1);
    late.extend((next..seq.len()).map_while(|i| seq.id_at(i)).take_while(|id| !seen.contains(id) && mine.contains(id)));
    let from: Vec<usize> = late.iter().filter_map(|id| seq.position_of(id)).collect();
    let stands = from.first().map_or(i == next, |f| *f == i) && from.is_sorted_by(|a, b| a + 1 == *b);
    if into == *block && stands {
        return Ok(None);
    }
    let pairs = carry(sp, page, block, &late, &into, i)?;
    sp.undo.carry(block, &into, &pairs);
    if !late.is_empty() {
        leave(sp, block, &into)?;
    }
    // In the same block, what went from before it leaves it that much further up.
    let gone = if into == *block { from.iter().filter(|f| **f < i).count() } else { 0 };
    Ok(kb_edit::focus_at(sp, &into, i + late.len() - gone))
}

/// What was written here next to text that somebody has carried off since, by where that was: the
/// letter it was written after, or before, and the letters.
fn strays(sp: &SpaceState, block: &Id) -> Vec<(Id, bool, Vec<Id>)> {
    let Some(seq) = sp.web.seq(block) else { return Vec::new() };
    let mine = sp.undo.worded(block);
    let mut out: Vec<(Id, bool, Vec<Id>)> = Vec::new();
    let mut of: HashMap<Id, usize> = HashMap::new();
    for id in seq.iter_ids().filter(|id| mine.contains(id)) {
        let Some(Op::Insert { at, payload: Payload::Char(_) }) = seq.node(id).map(|n| n.op) else { continue };
        let (by, after) = match at { Anchor::After(a) => (a, true), Anchor::Before(a) => (a, false) };
        // Written before it, and behind what is still here: on that it goes on.
        let on = !after && written(seq, &by).and_then(|w| w.0).is_some_and(|b| seq.position_of(&b).is_some());
        let i = match of.get(&by) {
            Some(i) => *i,
            None if seq.is_removed_id(&by) && !on => { out.push((by, after, Vec::new())); out.len() - 1 }
            None => continue,
        };
        of.insert(*id, i);
        out[i].2.push(*id);
    }
    out
}

/// A peer has changed `page`, not knowing of all that was written here: what is written goes with
/// the text it was written in. Whether some may have to.
pub(crate) fn has_strays(sp: &SpaceState, page: &Id) -> bool {
    sp.undo.written_on(page).iter().any(|b| !strays(sp, b).is_empty())
}

pub(crate) fn catch_up(sp: &mut SpaceState, page: &Id) -> HubResult<()> {
    for block in sp.undo.written_on(page) {
        for (by, after, ids) in strays(sp, &block) {
            let Some((into, now)) = Trail::on(&sp.web, page)?.find(&block, &by) else { continue };
            let (Some(there), Some(from)) = (sp.web.seq(&into), sp.web.seq(&block)) else { continue };
            let Some(at) = there.position_of(&now).map(|i| i + usize::from(after)) else { continue };
            // It stands there already.
            let beside = if after { from.position_of(&ids[0]) } else { ids.last().and_then(|i| from.position_of(i)).map(|i| i + 1) };
            if into == block && beside == Some(at) {
                continue;
            }
            let pairs = carry(sp, page, &block, &ids, &into, at)?;
            sp.undo.carry(&block, &into, &pairs);
            leave(sp, &block, &into)?;
        }
    }
    Ok(())
}

/// `block`, joined to another by a peer and back only for what was written in it, which is in `into` now: no longer.
fn leave(sp: &mut SpaceState, block: &Id, into: &Id) -> HubResult<()> {
    let back = |s: &HashSeq| s.is_empty() && !kb::deleted(s.placement()) && s.placement().chain().contains(&TOMBSTONE);
    if into != block && sp.web.seq(block).is_some_and(back) {
        kb_edit::remove_block(sp, block)?;
    }
    Ok(())
}

/// What was written on from text that goes back from `from` to `into` (`pairs`: as it is there and
/// here) goes back with it: it was meant for that. `own`: what is this hub's own,
/// and has steps of its own.
pub(crate) fn written_on(sp: &mut SpaceState, page: &Id, from: &Id, into: &Id, pairs: &[(Id, Id)], own: &HashSet<Id>) -> HubResult<Vec<(Id, Id)>> {
    let mut out = Vec::new();
    let Some(seq) = sp.web.seq(from) else { return Ok(out) };
    let mut back: HashMap<Id, Id> = pairs.iter().copied().collect();
    let mut behind: Vec<(Id, Vec<Id>)> = Vec::new();
    let mut last = None;
    for id in seq.iter_ids().copied() {
        if back.contains_key(&id) {
            last = Some(id);
            continue;
        }
        let on = !own.contains(&id) && match seq.node(&id).map(|n| n.op) {
            Some(Op::Insert { at: Anchor::After(a) | Anchor::Before(a), payload: Payload::Char(_) }) => stands_on(sp, seq, a, &back),
            _ => false,
        };
        let Some(after) = last.filter(|_| on) else { continue };
        // Known now, for what was written on from this.
        back.insert(id, id);
        match behind.last_mut() {
            Some((a, ids)) if *a == after => ids.push(id),
            _ => behind.push((after, vec![id])),
        }
    }
    for (after, ids) in behind {
        let Some(at) = back.get(&after).and_then(|a| sp.web.seq(into)?.position_of(a)) else { continue };
        out.extend(carry(sp, page, from, &ids, into, at + 1)?);
    }
    Ok(out)
}

/// Whether `by` is one of `text`, or, removed, stood behind one of it: as it was there, or as it came back.
fn stands_on(sp: &SpaceState, seq: &HashSeq, mut by: Id, text: &HashMap<Id, Id>) -> bool {
    for _ in 0..MAX_HOPS {
        if text.contains_key(&by) || text.contains_key(&sp.undo.now(by)) {
            return true;
        }
        match written(seq, &by) {
            Some((Some(before), _)) if seq.is_removed_id(&by) => by = before,
            _ => return false,
        }
    }
    false
}

/// Elements `ids` of `from` go to `at` in `into`.
fn carry(sp: &mut SpaceState, page: &Id, from: &Id, ids: &[Id], into: &Id, at: usize) -> HubResult<Vec<(Id, Id)>> {
    let Some(seq) = sp.web.seq(from) else { return Ok(Vec::new()) };
    let items: Vec<Payload> = ids.iter().map(|id| seq.payload_of(id).map_or_else(|| Payload::Char(seq.get_node_char(id)), Payload::Id)).collect();
    let there = sp.web.seq_mut(into).expect("it leads there");
    for (i, item) in items.iter().enumerate() {
        match item {
            Payload::Char(c) => there.insert_batch(at + i, [*c]),
            Payload::Id(id) => drop(there.insert_value(at + i, *id)),
        }
    }
    let pairs: Vec<(Id, Id)> = ids.iter().enumerate().map(|(i, old)| (*old, there.id_at(at + i).expect("just written"))).collect();
    for id in ids {
        let i = sp.web.seq(from).and_then(|s| s.position_of(id)).expect("still there");
        kb_edit::remove(sp, from, i, 1)?;
    }
    note(sp, page, from, into, &pairs);
    Ok(pairs)
}

#[cfg(test)]
#[path = "moved_tests.rs"]
mod tests;
