//! Undo of what this hub's own people did, in the page and on the canvas.
//!
//! A gesture is a list of ops of a few kinds, and each kind has its opposite, so undo knows
//! nothing of gestures: letters and refs that went in are removed, those that were removed go in
//! again where they were, and registers (placements, keys, marks) get the value they had before.
//! An undo is a gesture like any other to peers, and to itself: its opposite is the redo.
//!
//! Only what still stands as the gesture left it is undone. What a peer has written, moved or
//! renamed since stays, and steps undone out of turn (the page's while a canvas step came later)
//! do no harm.
//!
//! An element never comes back under its own id. `alias` says which one stands for it now, so
//! that older steps find it. All of this is this replica's own, and is gone with the space.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use hashseq::hashweb::DeltaGroup;
use hashseq::value::{KIND_KV, KIND_SEQ, TOMBSTONE, object_id};
use hashseq::{Anchor, HashNode, HashSeq, HashWeb, Id, Op, Payload};

use crate::error::{HubResult, core_id};
use crate::kb;
use crate::kb_edit::{self, Focus};
use crate::moved;
use crate::seen::Gone;
use crate::space::SpaceState;

/// Whose steps an undo goes back through: a page's, when asked for in it, or the canvas's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    Page(Id),
    Canvas,
    /// What an agent did on a page: its own to undo, and nobody else's.
    Agent(u64, Id),
}

/// What kind of step it is, for those that go together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Typing in a block: a run of it, or of deleting, is one step.
    Type(Id),
    /// Moving something about: a run of nudges is one step.
    Nudge(Id),
    /// Text that went to another block: the caret goes back to where it was cut.
    Split,
    /// A file put in a block: undone together with the making of that block, just before.
    Fill(Id),
    /// The first name of what was made just before: undone together with that.
    Name(Id),
    /// What is done to a block, wherever that is written.
    At(Id),
    /// A comment that nothing is said in yet.
    Comment(Id),
    /// Something said in one: the first of it is undone together with the making of the comment.
    Said(Id),
    /// A page taken out of the trash: undone, it goes back there, whatever is in it.
    PutBack,
    Other,
}

/// Steps of one kind this close together are one.
const PAUSE: Duration = Duration::from_millis(1000);
const LATELY: Duration = Duration::from_secs(10);
const FILLED: Duration = Duration::from_secs(3);
const NAMED: Duration = Duration::from_secs(60);
const MAX_STEPS: usize = 500;
/// Elements all steps may name together: about 32 MB of ids.
const MAX_ELEMENTS: usize = 1_000_000;

/// A register's value before and after: of the last write, and before the first.
#[derive(Debug, Clone)]
struct Reg<K> {
    key: K,
    was: Option<Id>,
    now: Id,
}

#[derive(Debug, Clone)]
struct Marked {
    obj: Id,
    kind: Id,
    now: Id,
    /// Each element marked, with the value it had.
    was: Vec<(Id, Option<Id>)>,
}

#[derive(Debug, Clone)]
struct Moved {
    obj: Id,
    target: Id,
    left: Option<Id>,
    right: Option<Id>,
}

/// What a gesture wrote.
#[derive(Debug, Clone, Default)]
struct Writes {
    /// By object, in the order they were made.
    inserted: Vec<(Id, Vec<Id>)>,
    gone: Vec<Gone>,
    /// Elements that went to another text: as they were there, and as they are here.
    carried: Vec<(Id, Id)>,
    places: Vec<Reg<Id>>,
    keys: Vec<Reg<(Id, Id)>>,
    marks: Vec<Marked>,
    moves: Vec<Moved>,
}

fn of(list: &mut Vec<(Id, Vec<Id>)>, obj: Id) -> &mut Vec<Id> {
    let i = list.iter().position(|(o, _)| *o == obj).unwrap_or_else(|| {
        list.push((obj, Vec::new()));
        list.len() - 1
    });
    &mut list[i].1
}

fn reg<K: PartialEq>(list: &mut Vec<Reg<K>>, r: Reg<K>) {
    match list.iter_mut().find(|x| x.key == r.key) {
        Some(x) => x.now = r.now,
        None => list.push(r),
    }
}

impl Writes {
    fn elements(&self) -> usize {
        self.inserted.iter().map(|(_, ids)| ids.len()).sum::<usize>()
            + self.gone.iter().map(|g| g.ids.len()).sum::<usize>()
            + self.marks.iter().map(|m| m.was.len()).sum::<usize>()
    }

    fn is_empty(&self) -> bool {
        self.elements() == 0 && self.places.is_empty() && self.keys.is_empty() && self.moves.is_empty()
    }

    fn note(&mut self, groups: &[DeltaGroup]) {
        for (kind, origin, nodes) in groups {
            let obj = object_id(*kind, origin);
            for node in nodes {
                // The rest is noted as it is written (`Undo::placed` and the like, `Seen::gone`),
                // with what was there.
                if let Op::Insert { .. } = &node.op {
                    of(&mut self.inserted, obj).push(node.id());
                }
            }
        }
    }

    fn join(&mut self, later: Writes) {
        for (obj, ids) in later.inserted {
            of(&mut self.inserted, obj).extend(ids);
        }
        self.gone.extend(later.gone);
        self.carried.extend(later.carried);
        later.places.into_iter().for_each(|r| reg(&mut self.places, r));
        later.keys.into_iter().for_each(|r| reg(&mut self.keys, r));
        self.marks.extend(later.marks);
        self.moves.extend(later.moves);
    }
}

#[derive(Debug, Clone)]
struct Step {
    scope: Scope,
    kind: Kind,
    at: Instant,
    /// Nothing more goes into it (a line was ended).
    whole: bool,
    /// Goes with the step under it: they are undone at once.
    joined: bool,
    writes: Writes,
}

/// Where a gesture being made goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum To {
    New,
    /// Undone, or done again; with the one before.
    Undone(bool),
    Redone(bool),
}

#[derive(Default)]
pub(crate) struct Undo {
    done: Vec<Step>,
    undone: Vec<Step>,
    open: Option<(Scope, Kind, To)>,
    writes: Writes,
    alias: HashMap<Id, Id>,
    /// Where text came back to, in the steps that go together.
    back: Vec<Focus>,
    /// Those that came back so: they may be anybody's words.
    again: HashSet<Id>,
    /// By text, with its page: what was written here before the space was last opened.
    before: HashMap<Id, (Id, HashSet<Id>)>,
    /// Steps are being made that go together: whether there is one yet.
    group: Option<bool>,
    /// What is made is part of the step that wrote what it is put beside.
    mends: bool,
    /// What the last typing stood between, and whether what comes is somewhere else.
    run: (Option<Id>, Option<Id>),
    /// And what it wrote.
    last: Vec<Id>,
    elsewhere: bool,
}

/// What was undone, for the view to go to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Went {
    Text(Focus),
    /// A block, or a page or board of the canvas.
    To(Id),
    Somewhere,
    /// Nowhere: of all it did nothing is left, as somebody else has changed it since.
    Overruled,
}

impl Undo {
    /// The gesture about to be made can be undone.
    pub(crate) fn begin(&mut self, scope: Scope, kind: Kind) {
        self.writes = Writes::default();
        self.open = Some((scope, kind, To::New));
        self.elsewhere = false;
    }

    /// Of the typing just announced: the elements it goes between. (By where they are counted it
    /// would seem to be elsewhere whenever a peer writes above it.)
    pub(crate) fn typing(&mut self, left: Option<Id>, right: Option<Id>) {
        let in_it = |id: Option<Id>| id.is_some_and(|id| self.last.contains(&id));
        self.elsewhere = self.run.0 != left && self.run.1 != right && !in_it(left) && !in_it(right);
        self.run = (left, right);
    }

    /// What it is, now that that is known.
    pub(crate) fn is_kind(&mut self, kind: Kind) {
        if let Some(open) = &mut self.open {
            open.1 = kind;
        }
    }

    /// Nothing was said in it after all.
    pub(crate) fn unsaid(&mut self, tag: Id) {
        self.done.retain(|s| s.kind != Kind::Comment(tag));
    }

    pub(crate) fn group(&mut self, on: bool) {
        self.group = on.then_some(false);
    }

    pub(crate) fn mend(&mut self, on: bool) {
        self.mends = on;
    }

    /// The step that wrote what `writes` were put beside.
    fn beside(&self, web: &HashWeb, scope: Scope, writes: &Writes) -> Option<usize> {
        let (obj, ids) = writes.inserted.first()?;
        let seq = web.seq(obj)?;
        let (first, last) = (seq.position_of(ids.first()?)?, seq.position_of(ids.last()?)?);
        let by: Vec<Id> = [first.checked_sub(1), Some(last + 1)].into_iter().flatten().filter_map(|i| seq.id_at(i)).collect();
        self.done.iter().rposition(|s| s.scope == scope && s.writes.inserted.iter().any(|(o, ids)| o == obj && ids.iter().any(|id| by.contains(&self.now(*id)))))
    }

    /// Whether steps go together, as it was, and from now on is `on`: an agent's steps are none of
    /// those a person is making.
    pub(crate) fn swap_group(&mut self, on: Option<bool>) -> Option<bool> {
        std::mem::replace(&mut self.group, on)
    }

    pub(crate) fn placed(&mut self, obj: Id, was: Option<Id>, now: Id) {
        if self.open.is_some() {
            reg(&mut self.writes.places, Reg { key: obj, was, now });
        }
    }

    pub(crate) fn put(&mut self, kv: Id, key: Id, was: Option<Id>, now: Id) {
        if self.open.is_some() {
            reg(&mut self.writes.keys, Reg { key: (kv, key), was, now });
        }
    }

    /// Chars [start, end) of `seq` are about to be marked.
    pub(crate) fn marking(&mut self, obj: Id, seq: &HashSeq, start: usize, end: usize, kind: Id, now: Id) {
        if self.open.is_some() {
            let was = (start..end).filter_map(|i| seq.id_at(i)).map(|e| (e, marked(seq, &e, &kind))).collect();
            self.writes.marks.push(Marked { obj, kind, now, was });
        }
    }

    /// The element at `from` is about to be moved.
    pub(crate) fn moving(&mut self, obj: Id, seq: &HashSeq, from: usize) {
        if let (true, Some(target)) = (self.open.is_some(), seq.id_at(from)) {
            let left = from.checked_sub(1).and_then(|i| seq.id_at(i));
            self.writes.moves.push(Moved { obj, target, left, right: seq.id_at(from + 1) });
        }
    }

    /// The gesture is made: `groups` are its ops. (One that `begin` did not announce is not
    /// undone.)
    pub(crate) fn end(&mut self, web: &HashWeb, groups: &[DeltaGroup], gone: Vec<Gone>, carried: Vec<(Id, Id)>) {
        let Some((scope, kind, to)) = self.open.take() else { return };
        let mut writes = std::mem::take(&mut self.writes);
        writes.note(groups);
        writes.gone = gone;
        self.last = if matches!(kind, Kind::Type(_)) { writes.inserted.iter().flat_map(|(_, ids)| ids).copied().collect() } else { Vec::new() };
        writes.carried.extend(carried);
        if writes.is_empty() {
            return;
        }
        let whole = writes.inserted.iter().any(|(obj, ids)| {
            web.seq(obj).is_some_and(|s| ids.iter().any(|i| s.payload_of(i).is_none() && s.get_node_char(i) == '\n'))
        });
        let mut step = Step { scope, kind, at: Instant::now(), whole, joined: false, writes };
        match to {
            To::Undone(joined) => {
                step.joined = joined;
                return self.undone.push(step);
            }
            To::Redone(joined) => step.joined = joined,
            To::New if self.mends && let Some(i) = self.beside(web, scope, &step.writes) => {
                return self.done[i].writes.join(step.writes);
            }
            To::New => {
                self.undone.retain(|s| s.scope != scope);
                if let Some(any) = &mut self.group {
                    // A letter typed in place of something goes on as typing, and is undone with it.
                    let letter = matches!(step.kind, Kind::Type(_)) && step.writes.gone.is_empty() && step.writes.elements() == 1;
                    (step.joined, step.whole, *any) = (*any, step.whole || !letter, true);
                } else if self.done.last().is_some_and(|l| makes_room(l, &step)) {
                    step.joined = true;
                } else if let Some(last) = self.done.last_mut().filter(|l| !self.elsewhere && goes_with(l, &step)) {
                    last.at = step.at;
                    last.writes.join(step.writes);
                    return;
                }
            }
        }
        self.done.push(step);
        let mut elements: usize = self.done.iter().map(|s| s.writes.elements()).sum();
        while self.done.len() > MAX_STEPS || (elements > MAX_ELEMENTS && self.done.len() > 1) {
            elements -= self.done.remove(0).writes.elements();
        }
    }

    /// Whether something was done here just now on a page that is `such`.
    pub(crate) fn lately(&self, such: impl Fn(&Id) -> bool) -> bool {
        let recent = |s: &&Step| s.at.elapsed() < LATELY;
        self.done.iter().rev().take_while(recent).chain(self.undone.iter().rev().take_while(recent))
            .any(|s| matches!(&s.scope, Scope::Page(p) | Scope::Agent(_, p) if such(p)))
    }

    /// What was written in `obj` here, and can be undone.
    pub(crate) fn wrote(&self, obj: &Id) -> HashSet<Id> {
        self.wrote_by(obj, |_| true)
    }

    /// The same without what agents wrote.
    pub(crate) fn typed(&self, obj: &Id) -> HashSet<Id> {
        self.wrote_by(obj, |s| !matches!(s, Scope::Agent(..)))
    }

    fn wrote_by(&self, obj: &Id, who: impl Fn(&Scope) -> bool) -> HashSet<Id> {
        self.done.iter().filter(|s| who(&s.scope)).flat_map(|s| &s.writes.inserted).filter(|(o, _)| o == obj).flat_map(|(_, ids)| ids).map(|id| self.now(*id)).collect()
    }

    /// Those of them that are this hub's own words, and not text that it only moved or put back.
    pub(crate) fn worded(&self, obj: &Id) -> HashSet<Id> {
        let copies: HashSet<Id> = self.done.iter().flat_map(|s| &s.writes.carried).map(|c| self.now(c.1)).collect();
        let before = self.before.get(obj).into_iter().flat_map(|(_, ids)| ids).copied();
        self.wrote(obj).into_iter().filter(|id| !copies.contains(id) && !self.again.contains(id)).chain(before).collect()
    }

    /// What is kept for the next time: by page and text, the last words last.
    pub(crate) fn words(&self) -> Vec<(Id, Id, HashSet<Id>)> {
        let mut all: Vec<(Id, Id)> = Vec::new();
        for s in self.done.iter().rev() {
            if let Scope::Page(p) | Scope::Agent(_, p) = s.scope {
                for (obj, _) in &s.writes.inserted {
                    if !all.contains(&(p, *obj)) { all.push((p, *obj)); }
                }
            }
        }
        for (obj, (p, _)) in &self.before {
            if !all.contains(&(*p, *obj)) { all.push((*p, *obj)); }
        }
        all.into_iter().rev().map(|(p, obj)| (p, obj, self.worded(&obj))).collect()
    }

    /// As it was kept.
    pub(crate) fn wrote_before(&mut self, page: Id, obj: Id, ids: Vec<Id>) {
        self.before.entry(obj).or_insert_with(|| (page, HashSet::new())).1.extend(ids);
    }

    /// The texts of `page` that were written in here.
    pub(crate) fn written_on(&self, page: &Id) -> HashSet<Id> {
        let on = |s: &&Step| matches!(&s.scope, Scope::Page(p) | Scope::Agent(_, p) if p == page);
        self.done.iter().filter(on).flat_map(|s| &s.writes.inserted).map(|(o, _)| *o)
            .chain(self.before.iter().filter(|(_, (p, _))| p == page).map(|(o, _)| *o)).collect()
    }

    /// The pages something was written on here.
    pub(crate) fn pages(&self) -> HashSet<Id> {
        self.done.iter().filter_map(|s| match s.scope { Scope::Page(p) | Scope::Agent(_, p) => Some(p), Scope::Canvas => None })
            .chain(self.before.values().map(|(p, _)| *p)).collect()
    }

    /// Elements of `from` are in `into` now, as others, and that is no step of its own.
    pub(crate) fn carry(&mut self, from: &Id, into: &Id, pairs: &[(Id, Id)]) {
        let went: HashSet<Id> = pairs.iter().map(|p| p.0).collect();
        for step in self.done.iter_mut().chain(&mut self.undone) {
            let Some((_, ids)) = step.writes.inserted.iter_mut().find(|(o, _)| o == from) else { continue };
            let now = |mut id: Id| {
                while let Some(next) = self.alias.get(&id) {
                    id = *next;
                }
                id
            };
            let (gone, stay): (Vec<Id>, Vec<Id>) = ids.iter().partition(|i| went.contains(&now(**i)));
            if !gone.is_empty() {
                *ids = stay;
                of(&mut step.writes.inserted, *into).extend(gone);
            }
        }
        self.alias.extend(pairs.iter().copied());
    }

    /// What stands for an element now.
    pub(crate) fn now(&self, id: Id) -> Id {
        let mut at = id;
        while let Some(next) = self.alias.get(&at) {
            at = *next;
        }
        at
    }
}

fn makes_room(last: &Step, next: &Step) -> bool {
    if let Kind::Said(tag) = next.kind {
        return last.scope == next.scope && last.kind == Kind::Comment(tag);
    }
    let (block, within) = match next.kind {
        Kind::Fill(block) => (block, FILLED),
        Kind::Name(node) => (node, NAMED),
        _ => return false,
    };
    last.scope == next.scope && next.at.duration_since(last.at) < within && (last.kind == Kind::Split || last.writes.places.iter().any(|p| p.key == block))
}

fn goes_with(last: &Step, next: &Step) -> bool {
    // More of the same: what is typed over something goes on as typing.
    let more = |last: &Writes, next: &Writes| match (next.inserted.is_empty(), next.gone.is_empty()) {
        (false, true) => !last.inserted.is_empty(),
        (true, false) => last.inserted.is_empty(),
        _ => false,
    };
    last.scope == next.scope
        && last.kind == next.kind
        && matches!(next.kind, Kind::Type(_) | Kind::Nudge(_))
        && !last.whole
        && !next.whole
        && next.at.duration_since(last.at) < PAUSE
        && (!matches!(next.kind, Kind::Type(_)) || more(&last.writes, &next.writes))
}

/// The (kind, value) marks at an element.
pub(crate) fn marks_of(seq: &HashSeq, e: &Id) -> Vec<(Id, Id)> {
    let live = |(kind, lives): (Id, Vec<(Id, Id)>)| lives.iter().map(|(_, v)| *v).find(|v| *v != *TOMBSTONE).map(|v| (kind, v));
    seq.marks_at(e).into_iter().filter_map(live).collect()
}

/// The value `kind` has at an element; None when it is not marked with it.
fn marked(seq: &HashSeq, e: &Id, kind: &Id) -> Option<Id> {
    marks_of(seq, e).into_iter().find(|(k, _)| k == kind).map(|(_, v)| v)
}

fn placed_at(web: &HashWeb, obj: &Id) -> Option<Id> {
    let place = web.seq(obj).map(|s| s.placement()).or_else(|| web.kv(obj).map(|k| k.placement()))?;
    place.chain().first().copied()
}

/// Undoes the last step of `scope` that has anything left to undo, or does the last undone one
/// again. None: there is none. `along`: only what goes with the one just undone. With it, whether
/// more goes with this one.
pub(crate) fn undo(sp: &mut SpaceState, scope: Scope, redo: bool, along: bool) -> HubResult<Option<(Went, bool)>> {
    if !along {
        sp.undo.back.clear();
    }
    loop {
        let from = if redo { &mut sp.undo.undone } else { &mut sp.undo.done };
        let Some(i) = from.iter().rposition(|s| s.scope == scope) else { return Ok(None) };
        let step = from.remove(i);
        let before = blocks(sp, scope);
        sp.undo.writes = Writes::default();
        sp.undo.open = Some((scope, step.kind, if redo { To::Redone(along) } else { To::Undone(along) }));
        let mut back = Back { redo, did: false, text: None, to: None };
        // (A name given with it goes with it, or stays.)
        let made = matches!(step.kind, Kind::Name(_)) && step.joined;
        let made = made.then(|| sp.undo.done.iter().rfind(|s| s.scope == scope)).flatten();
        // A comment stays when somebody has answered.
        let answered = !redo && matches!(&step.kind, Kind::Comment(tag) if kb_edit::is_said(sp, tag));
        if !answered && (redo || !lived_in(sp, made.unwrap_or(&step), made.is_some())) {
            back.elements(sp, &step)?;
            back.places(sp, &step)?;
            back.keys(sp, &step)?;
            back.moves(sp, &step)?;
            back.marks(sp, &step)?;
        }
        if back.did {
            sp.undo.group = None;
            if let Kind::At(block) = step.kind {
                back.to = Some(block);
            }
            return Ok(Some((back.went(sp, scope, &before), step.joined)));
        }
        sp.undo.open = None;
        if along && !step.joined {
            return Ok(None);
        }
        // It is said, and not something else undone that nobody is looking at.
        if !along && !step.joined {
            return Ok(Some((Went::Overruled, false)));
        }
    }
}

/// Whether a page made in the step has been written in since: then it is not to be unmade, nor what
/// came with it (what kind it is, the space's formatting). Nor a board that something was put on since.
/// The files it was made for are no writing in it, but a title that was given in it is (`named`: it got one
/// where it was made, and that goes with it).
fn lived_in(sp: &SpaceState, step: &Step, named: bool) -> bool {
    let files = sp.undo.done.iter().filter(|s| matches!(s.kind, Kind::Fill(_)) && s.at.duration_since(step.at) < LATELY);
    let made: HashSet<Id> = files.chain([step]).flat_map(|s| &s.writes.inserted).flat_map(|(_, ids)| ids.iter().map(|i| sp.undo.now(*i))).collect();
    let placed = |obj: &Id| step.writes.places.iter().any(|p| p.key == *obj);
    let new = |obj: &Id| step.writes.places.iter().any(|p| p.key == *obj && p.was.is_none());
    let on_it = || kb::tree_walk(&sp.web).iter().any(|n| n.parent.is_some_and(|b| new(&b)) && !placed(&n.obj));
    step.scope == Scope::Canvas
        && (on_it() || step.writes.places.iter().filter(|p| p.was.is_none()).any(|p| {
            let title = hashseq::Value::String("title".into()).value_id();
            let given = step.writes.keys.iter().find(|k| k.key == (p.key, title)).map(|k| k.now);
            let called = !named && !kb::title_of(&sp.web, &p.key).is_empty() && kb_edit::key_value(sp, &p.key, &title) != given;
            called || kb::page_blocks(&sp.web, &p.key).is_ok_and(|page| {
                page.leaves.iter().any(|l| {
                    let Some(seq) = sp.web.seq(&core_id(&l.block.obj)) else { return false };
                    (0..seq.len()).filter_map(|i| seq.id_at(i)).any(|id| !made.contains(&id))
                })
            })
        }))
}

fn blocks(sp: &SpaceState, scope: Scope) -> Vec<Id> {
    match scope {
        Scope::Page(page) | Scope::Agent(_, page) => kb::page_blocks(&sp.web, &page).map_or_else(|_| Vec::new(), |p| p.leaves.iter().map(|l| core_id(&l.block.obj)).collect()),
        Scope::Canvas => Vec::new(),
    }
}

/// One step being undone.
struct Back {
    redo: bool,
    did: bool,
    text: Option<Focus>,
    to: Option<Id>,
}

/// Positions in rising order as ranges [from, to).
pub(crate) fn ranges(at: impl IntoIterator<Item = usize>) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    for i in at {
        match out.last_mut() {
            Some((_, end)) if *end == i => *end += 1,
            _ => out.push((i, i + 1)),
        }
    }
    out
}

impl Back {
    fn elements(&mut self, sp: &mut SpaceState, step: &Step) -> HubResult<()> {
        let w = &step.writes;
        // What was carried off and is no longer there was deleted there since, or carried on:
        // it does not come back here.
        let lost: HashSet<Id> = {
            let live = |id: Id| w.inserted.iter().any(|(o, _)| sp.web.seq(o).is_some_and(|s| s.position_of(&id).is_some()));
            w.carried.iter().filter(|(_, new)| !live(sp.undo.now(*new))).map(|(old, _)| *old).collect()
        };
        let own: HashSet<Id> = w.inserted.iter().flat_map(|(_, ids)| ids).map(|id| sp.undo.now(*id)).collect();
        for gone in w.gone.iter().rev() {
            let made = self.insert_again(sp, gone, &lost, &own, step.kind == Kind::Split)?;
            // Under other ids: who has written next to them meanwhile learns which.
            if let Scope::Page(page) | Scope::Agent(_, page) = step.scope {
                moved::note(sp, &page, &gone.obj, &gone.obj, &made);
            }
        }
        // What did not come back, as somebody else has carried it off too, stays where it went.
        let back = |old: &Id| w.gone.iter().any(|g| sp.web.seq(&g.obj).is_some_and(|s| s.position_of(&sp.undo.now(*old)).is_some()));
        let stays: HashSet<Id> = w.carried.iter().filter(|(old, _)| !lost.contains(old) && !back(old)).map(|(_, new)| *new).collect();
        let pairs: Vec<(Id, Id)> =
            w.carried.iter().filter(|(old, new)| !lost.contains(old) && !stays.contains(new)).map(|(old, new)| (sp.undo.now(*new), sp.undo.now(*old))).collect();
        // A step carries text from one block to one other.
        let mut along = None;
        if let (Scope::Page(page) | Scope::Agent(_, page), Some((old, new))) = (step.scope, w.carried.first())
            && let Some((from, _)) = w.inserted.iter().find(|(_, ids)| ids.contains(new))
            && let Some(to) = w.gone.iter().find(|g| g.ids.contains(old))
        {
            moved::note(sp, &page, from, &to.obj, &pairs);
            along = Some((page, *from, to.obj, pairs.clone()));
        }
        sp.undo.writes.carried.extend(pairs);
        if let Some((page, from, to, pairs)) = along {
            let steps = || sp.undo.done.iter().chain(&sp.undo.undone);
            // (What was only carried to and fro is still theirs who wrote it.)
            let carried: HashSet<Id> = steps().flat_map(|s| &s.writes.carried).map(|c| sp.undo.now(c.1)).collect();
            let written = steps().flat_map(|s| &s.writes.inserted).flat_map(|(_, ids)| ids).map(|id| sp.undo.now(*id));
            let mut own: HashSet<Id> = written.chain(sp.undo.alias.values().copied()).filter(|id| !carried.contains(id)).collect();
            own.extend(w.inserted.iter().flat_map(|(_, ids)| ids).map(|id| sp.undo.now(*id)));
            let on = moved::written_on(sp, &page, &from, &to, &pairs, &own)?;
            sp.undo.writes.carried.extend(on);
        }
        for (obj, ids) in &w.inserted {
            let mut at = Vec::new();
            let mut written = false; // some of it is not slots
            for id in ids.iter().filter(|i| !stays.contains(i)) {
                let id = sp.undo.now(*id);
                let Some(seq) = sp.web.seq(obj) else { break };
                // The slot of something placed there stays, for what a peer may have written in
                // it meanwhile (kb.rs `slots`); taking its place away is enough.
                // A row or column stays one: empty, it is not shown.
                let holds = seq.payload_of(&id).is_some_and(|origin| {
                    origin == kb::container_mark_id() || [KIND_SEQ, KIND_KV].iter().any(|k| w.places.iter().any(|p| p.key == object_id(*k, &origin) && sp.undo.now(p.now) == id))
                });
                if !holds {
                    written |= !is_slot(&sp.web, obj, &id);
                    at.extend(seq.position_of(&id).filter(|_| !seq.is_removed_id(&id)));
                }
            }
            at.sort_unstable();
            for (from, to) in ranges(at).into_iter().rev() {
                kb_edit::remove(sp, obj, from, to - from)?;
                self.did = true;
                if self.text.is_none() && written {
                    self.text = kb_edit::focus_at(sp, obj, from);
                }
            }
        }
        Ok(())
    }

    /// Where to go: to the text that changed, else the block that did; when that went, to the end
    /// of the one above it.
    fn went(&self, sp: &SpaceState, scope: Scope, before: &[Id]) -> Went {
        let now = blocks(sp, scope);
        let gone = |b: &Id| before.contains(b) && !now.contains(b);
        // What was pasted is behind the caret again, all of it.
        let last = || sp.undo.back.iter().filter_map(|f| Some((now.iter().position(|b| *b == f.block)?, *f))).max_by_key(|f| f.0);
        if self.redo && sp.undo.back.len() > 1 && let Some((_, f)) = last() {
            return Went::Text(f);
        }
        if let Some(f) = self.text.filter(|f| !gone(&f.block)) {
            return Went::Text(f);
        }
        if let Some(to) = self.to.filter(|b| !gone(b)) {
            return Went::To(to);
        }
        let above = before.iter().position(gone).and_then(|i| before[..i].iter().rev().find(|b| now.contains(b)));
        let end = |b: &Id| kb_edit::focus_at(sp, b, sp.web.seq(b)?.len());
        above.and_then(end).map_or(Went::Somewhere, Went::Text)
    }

    /// Puts a removed stretch back between what it stood between, marked as it was. `own`: what
    /// the step wrote.
    fn insert_again(&mut self, sp: &mut SpaceState, gone: &Gone, lost: &HashSet<Id>, own: &HashSet<Id>, caret_before: bool) -> HubResult<Vec<(Id, Id)>> {
        let obj = &gone.obj;
        let Some(seq) = sp.web.seq_mut(obj) else { return Ok(Vec::new()) };
        // Only what is still gone, and by this step alone: what a peer has removed too (or carried
        // to another block) stays so.
        let mut removes: HashMap<Id, usize> = HashMap::new();
        for target in seq.remove_runs.values().flat_map(|r| &r.targets) {
            *removes.entry(*seq.interns.id(*target)).or_default() += 1;
        }
        let (nth, ids): (Vec<usize>, Vec<Id>) =
            gone.ids.iter().enumerate().filter(|(_, i)| !lost.contains(i)).map(|(n, i)| (n, sp.undo.now(*i))).filter(|(_, i)| seq.is_removed_id(i) && removes.get(i) == Some(&1)).unzip();
        let Some(first) = ids.first() else { return Ok(Vec::new()) };
        let live = |id: Id| seq.position_of(&sp.undo.now(id));
        let payload = |seq: &HashSeq, id: &Id| seq.payload_of(id).map_or_else(|| Payload::Char(seq.get_node_char(id)), Payload::Id);
        let mut made: Vec<(Id, Id)> = Vec::with_capacity(ids.len());
        let mut at = match gone.left.and_then(live).map(|i| i + 1).or_else(|| gone.right.and_then(live)) {
            Some(at) => at,
            None => {
                // A peer has removed both: next to what it was itself.
                let anchor = Anchor::Before(*first);
                let pins = seq.tips().into_iter().filter(|t| t != first).collect();
                let node = HashNode { pins, op: Op::Insert { at: anchor, payload: payload(seq, first) } };
                let new = node.id();
                seq.apply(node).map_err(kb_edit::refused)?;
                made.push((*first, new));
                seq.position_of(&new).expect("just written") + 1
            }
        };
        // Two ticked a box at once and both take it back: one box.
        let boxed = |i: usize| seq.id_at(i).is_some_and(|id| seq.payload_of(&id).is_none() && kb_edit::is_box(&seq.get_node_char(&id).to_string()));
        if let [only] = ids[..] && made.is_empty() && seq.payload_of(&only).is_none() && kb_edit::is_box(&seq.get_node_char(&only).to_string()) {
            let replaced = |i: usize| seq.id_at(i).is_some_and(|id| own.contains(&id));
            if (boxed(at) && !replaced(at)) || (at > 0 && boxed(at - 1) && !replaced(at - 1)) {
                return Ok(Vec::new());
            }
        }
        let mut rest = &ids[made.len()..];
        while let Some(next) = rest.first() {
            let n = if let Payload::Id(value) = payload(seq, next) {
                seq.insert_value(at, value);
                1
            } else {
                let n = rest.iter().take_while(|i| seq.payload_of(i).is_none()).count();
                let text: Vec<char> = rest[..n].iter().map(|i| seq.get_node_char(i)).collect();
                seq.insert_batch(at, text);
                n
            };
            made.extend(rest[..n].iter().enumerate().map(|(i, old)| (*old, seq.id_at(at + i).expect("just written"))));
            at += n;
            rest = &rest[n..];
        }
        sp.undo.alias.extend(made.iter().copied());
        sp.undo.again.extend(made.iter().map(|m| m.1));
        for (old, new) in &made {
            // What was in this slot, and is not known to have been anywhere since.
            let Some(origin) = sp.web.seq(obj).and_then(|s| s.payload_of(new)) else { continue };
            for child in [object_id(KIND_SEQ, &origin), object_id(KIND_KV, &origin)] {
                if placed_at(&sp.web, &child) == Some(*old) {
                    kb_edit::place(sp, &child, *new)?;
                }
            }
        }
        self.did = true;
        let numbered: Vec<(usize, Id)> = nth.iter().copied().zip(made.iter().map(|m| m.1)).collect();
        self.mark_as_before(sp, gone, &numbered)?;
        if made.iter().all(|(old, _)| is_slot(&sp.web, obj, old)) {
            return Ok(made);
        }
        let seq = sp.web.seq(obj).expect("just written");
        let at: Vec<usize> = made.iter().filter_map(|(_, new)| seq.position_of(new)).collect();
        let caret = if caret_before { at.iter().min().copied() } else { at.iter().max().map(|i| i + 1) };
        if let Some(focus) = caret.and_then(|c| kb_edit::focus_at(sp, obj, c)) {
            self.text = Some(focus);
            sp.undo.back.push(focus);
        }
        Ok(made)
    }

    /// Marks cover elements by where they are, and an edge may have been just there. `made`:
    /// what of `gone` is back, each by its number there and its id now.
    fn mark_as_before(&self, sp: &mut SpaceState, gone: &Gone, made: &[(usize, Id)]) -> HubResult<()> {
        let seq = sp.web.seq(&gone.obj).expect("just written");
        let mut wants: Vec<(usize, Id, Id)> = Vec::new(); // (position, kind, value)
        for (nth, new) in made {
            let before = gone.marks.get(*nth).map_or(&[][..], Vec::as_slice);
            let now = marks_of(seq, new);
            let Some(at) = seq.position_of(new).filter(|_| before != now.as_slice()) else { continue };
            wants.extend(before.iter().filter(|m| !now.contains(m)).map(|(k, v)| (at, *k, *v)));
            wants.extend(now.iter().filter(|(k, _)| before.iter().all(|b| b.0 != *k)).map(|(k, _)| (at, *k, *TOMBSTONE)));
        }
        write_marks(sp, &gone.obj, wants)
    }

    fn places(&mut self, sp: &mut SpaceState, step: &Step) -> HubResult<()> {
        for p in &step.writes.places {
            if p.was.is_none() && sp.web.seq(&p.key).is_some_and(|s| kb::node_is_container(&sp.web, &s.origin())) {
                continue;
            }
            let (was, now) = (p.was.map_or(*TOMBSTONE, |w| sp.undo.now(w)), sp.undo.now(p.now));
            let is = placed_at(&sp.web, &p.key).map(|i| sp.undo.now(i));
            if was == now || is != Some(now) {
                continue; // it came to nothing, or a peer has moved it on
            }
            if was == *TOMBSTONE && !self.redo && step.kind != Kind::PutBack && self.in_use(sp, step.scope, &p.key) {
                continue;
            }
            kb_edit::place(sp, &p.key, was)?;
            self.did = true;
            if was != *TOMBSTONE {
                self.to = Some(p.key);
            }
        }
        Ok(())
    }

    /// Whether undoing that something was made would take more with it: what a peer has put in it,
    /// or the last block of a page.
    fn in_use(&self, sp: &SpaceState, scope: Scope, obj: &Id) -> bool {
        if let Some(s) = sp.web.seq(obj) {
            let alone = match scope {
                Scope::Page(page) | Scope::Agent(_, page) => kb::page_blocks(&sp.web, &page).is_ok_and(|p| p.leaves.len() <= 1),
                Scope::Canvas => false,
            };
            return !s.is_empty() || alone;
        }
        // (What is written on a page `lived_in` has seen to.)
        sp.web.seq(&object_id(KIND_SEQ, &kb::children_list_origin(obj))).is_some_and(|s| {
            (0..s.len()).filter_map(|i| s.id_at(i)).any(|slot| {
                s.payload_of(&slot).is_some_and(|o| placed_at(&sp.web, &object_id(KIND_KV, &o)) == Some(slot))
            })
        })
    }

    fn keys(&mut self, sp: &mut SpaceState, step: &Step) -> HubResult<()> {
        for r in &step.writes.keys {
            let (kv, key) = r.key;
            let was = r.was.unwrap_or(*TOMBSTONE);
            if was != r.now && kb_edit::key_value(sp, &kv, &key).unwrap_or(*TOMBSTONE) == r.now {
                kb_edit::put_key(sp, &kv, key, was)?;
                self.did = true;
            }
        }
        // (The first name of what is unmade next leads nowhere.)
        let there = |k: Kind| match k { Kind::Nudge(n) => Some(n), Kind::Name(n) if self.redo || !step.joined => Some(n), _ => None };
        if let (Some(node), true) = (there(step.kind), self.did) {
            self.to = Some(node);
        }
        Ok(())
    }

    fn moves(&mut self, sp: &mut SpaceState, step: &Step) -> HubResult<()> {
        for m in step.writes.moves.iter().rev() {
            let Some(seq) = sp.web.seq(&m.obj) else { continue };
            let live = |id: Id| seq.position_of(&sp.undo.now(id));
            let to = m.left.and_then(live).map(|i| i + 1).or_else(|| m.right.and_then(live));
            if let (Some(from), Some(to)) = (live(m.target), to) {
                kb_edit::move_in_seq(sp, &m.obj, from, to)?;
                self.did = true;
            }
        }
        Ok(())
    }

    fn marks(&mut self, sp: &mut SpaceState, step: &Step) -> HubResult<()> {
        for m in step.writes.marks.iter().rev() {
            let Some(seq) = sp.web.seq(&m.obj) else { continue };
            let mut wants = Vec::new();
            for (e, was) in &m.was {
                let e = sp.undo.now(*e);
                let is = marked(seq, &e, &m.kind).unwrap_or(*TOMBSTONE);
                let was = was.unwrap_or(*TOMBSTONE);
                if let (true, Some(at)) = (is == m.now && was != m.now, seq.position_of(&e)) {
                    wants.push((at, m.kind, was));
                }
            }
            let Some(end) = wants.iter().map(|w| w.0 + 1).max() else { continue };
            self.did = true;
            write_marks(sp, &m.obj, wants)?;
            if self.text.is_none() {
                self.text = kb_edit::focus_at(sp, &m.obj, end);
            }
        }
        Ok(())
    }
}

/// Marks each (position, kind, value), a stretch at a time.
fn write_marks(sp: &mut SpaceState, obj: &Id, mut wants: Vec<(usize, Id, Id)>) -> HubResult<()> {
    wants.sort_unstable_by_key(|(at, kind, value)| (*kind, *value, *at));
    for one in wants.chunk_by(|a, b| (a.1, a.2) == (b.1, b.2)) {
        for (from, to) in ranges(one.iter().map(|w| w.0)) {
            kb_edit::mark_ids(sp, obj, from, to, one[0].1, one[0].2)?;
        }
    }
    Ok(())
}

/// Whether an element of `obj` is a place of a block, page or board, or the log's: nowhere for a
/// caret to go.
fn is_slot(web: &HashWeb, obj: &Id, id: &Id) -> bool {
    let Some(seq) = web.seq(obj).filter(|s| s.origin() != kb::board_log_origin()) else { return true };
    seq.payload_of(id).is_some_and(|origin| {
        let at = |place: &hashseq::placement::PlacementRegister| place.chain().contains(id);
        web.seq(&object_id(KIND_SEQ, &origin)).is_some_and(|s| at(s.placement()))
            || web.kv(&object_id(KIND_KV, &origin)).is_some_and(|k| at(k.placement()))
    })
}

#[cfg(test)]
#[path = "undo_tests.rs"]
mod tests;
