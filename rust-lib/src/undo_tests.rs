use super::*;
use crate::error::core_id;
use crate::generated::nool_module_types::nool as t;
use crate::kb_edit::*;
use crate::{md, space};
use hashseq::Value;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0";

const ANN: Actor = Actor { author: "ann", at_ms: 1 };
const MAX: usize = 150_000;

/// One gesture, as `Hub::author` makes it.
fn step<R>(sp: &mut SpaceState, scope: Scope, kind: Kind, f: impl FnOnce(&mut SpaceState) -> HubResult<R>) -> HubResult<R> {
    sp.undo.begin(scope, kind);
    let r = f(sp);
    sp.drain_deltas(MAX);
    r
}

fn back(sp: &mut SpaceState, scope: Scope, redo: bool) -> Option<Went> {
    let mut went = None;
    while let Some((to, more)) = undo(sp, scope, redo, went.is_some()).unwrap() {
        sp.drain_deltas(MAX);
        went = Some(to);
        if !more {
            break;
        }
    }
    went
}

fn node(n: &t::KbNode, leaves: &[t::KbLeaf]) -> String {
    match n {
        t::KbNode::MapLeaf(l) => {
            let l = &leaves[l.leaf as usize];
            let mut runs: Vec<(String, Vec<String>)> = Vec::new();
            for s in &l.spans {
                let mut marks: Vec<String> = s.marks.iter().map(|m| format!("{m:?}")).collect();
                marks.sort();
                match runs.last_mut() {
                    Some((text, m)) if *m == marks => text.push_str(&s.text),
                    _ => runs.push((s.text.to_string(), marks)),
                }
            }
            let spans: String = runs.iter().map(|(text, m)| if m.is_empty() { text.clone() } else { format!("<{text} {m:?}>") }).collect();
            let embeds: String = l
                .embeds
                .iter()
                .map(|e| match e {
                    t::KbEmbed::Table(t) => format!("{:?}", t.rows.iter().map(|r| r.iter().map(|c| c.text.to_string()).collect::<Vec<_>>()).collect::<Vec<_>>()),
                    e => format!("{e:?}"),
                })
                .collect();
            format!("{}:{spans}{embeds}", l.kind)
        }
        t::KbNode::MapChildrenContainer(c) => format!("[{}]", c.children.iter().map(|n| node(n, leaves)).collect::<Vec<_>>().join(" | ")),
    }
}

fn look(sp: &SpaceState, page: &Id) -> String {
    let r = kb::page_blocks(&sp.web, page).unwrap();
    format!("{}\n{}", r.title, r.tree.iter().map(|n| node(n, &r.leaves)).collect::<Vec<_>>().join("\n"))
}

fn leaves(sp: &SpaceState, page: &Id) -> Vec<(Id, Id, String)> {
    let r = kb::page_blocks(&sp.web, page).unwrap();
    r.leaves.iter().map(|l| (core_id(&l.block.obj), core_id(&l.block.origin), l.text.to_string())).collect()
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 33) as usize) % n.max(1)
    }
}

/// A gesture at random; it may be refused.
fn gesture(sp: &mut SpaceState, rng: &mut Rng, page: Id, other: Id) -> String {
    let all = leaves(sp, &page);
    let (b, origin, text) = all[rng.below(all.len())].clone();
    let (b2, o2, _) = all[rng.below(all.len())].clone();
    let len = text.encode_utf16().count();
    let (at, to) = (rng.below(len + 1), rng.below(len + 1));
    let (at, to) = (at.min(to), at.max(to));
    let new = random_origin().unwrap();
    let what = rng.below(21);
    let r = step(sp, Scope::Page(page), Kind::Other, |sp| match what {
        0..=2 => edit(sp, &b, at, 0, ["hey", "é😀", "x\ny"][what]),
        3 | 4 => edit(sp, &b, at, to - at, ""),
        5 => edit(sp, &b, at, to - at, "over"),
        6 | 7 => split_block(sp, &page, &b, None, at, new).map(drop),
        8 | 9 => join_block(sp, &page, &b, None, &b2, None).map(drop),
        10 => delete_block(sp, &page, &b),
        11 => set_block_kind(sp, &page, &b, ["bullet", "number", "", "quote"][at % 4]),
        12 => mark_range(sp, &b, at, to, ["bold", "italic"][len % 2], "on"),
        13 => unmark_range(sp, &b, at, to, ["bold", "italic"][len % 2]),
        14 => {
            use t::KbDropBlockRequest_Dir as D;
            drop_block(sp, &page, &origin, &o2, &[D::Top, D::Left, D::Right, D::Bottom][at % 4]).map(drop)
        }
        15 => move_block(sp, &page, &b, [1, -1][at % 2]).map(drop),
        16 => insert_table(sp, &b, at),
        18 => insert_image(sp, &page, &b, &Value::Bytes(PNG.to_vec()), "").map(drop),
        19 => {
            let tag = kb::comments(&sp.web, &page)?.first().map(|c| core_id(&c.tag));
            tag.map_or(Ok(()), |tag| resolve_comment(sp, &page, &tag, false))
        }
        17 => insert_page_link(sp, &b, at, &other),
        _ => paste_markdown(sp, &page, &b, at, &md::parse(&format!("- one\n  - **two**\n\nthree [x](nool:{}) *y*\n\n# four", hex::encode(other.0)))).map(drop),
    });
    format!("{what} on {:?} {at}..{to}: {}", text, if r.is_ok() { "ok" } else { "refused" })
}

#[test]
fn a_paste_is_one_step() {
    let mut sp = space::in_memory();
    let page = create_page(&mut sp, None).unwrap();
    let first = leaves(&sp, &page)[0].0;
    let scope = Scope::Page(page);
    let texts = |sp: &SpaceState| -> Vec<String> { leaves(sp, &page).into_iter().map(|l| l.2).collect() };
    let new: Vec<(Id, &str)> = ["one", "two", "three"].map(|t| (random_origin().unwrap(), t)).into();
    step(&mut sp, scope, Kind::Other, |sp| open_blocks(sp, &page, first, &new)).unwrap();
    assert_eq!(texts(&sp), ["", "one", "two", "three"]);
    assert!(back(&mut sp, scope, false).is_some());
    assert_eq!(texts(&sp), [""]);
    assert!(back(&mut sp, scope, true).is_some());
    assert_eq!(texts(&sp), ["", "one", "two", "three"]);
    assert!(step(&mut sp, scope, Kind::Other, |sp| open_blocks(sp, &page, first, &new[..1])).is_err(), "there already");
}

/// Everything undone is the page as it was, by way of the pages it has been; and done again.
#[test]
fn undo_goes_back_the_way_it_came() {
    for seed in 0..400u64 {
        let mut sp = space::in_memory();
        let mut rng = Rng(seed * 7919 + 1);
        let page = create_page(&mut sp, None).unwrap();
        let other = create_page(&mut sp, None).unwrap();
        let first = leaves(&sp, &page)[0].0;
        edit(&mut sp, &first, 0, 0, "the quick brown fox").unwrap();
        sp.drain_deltas(MAX);
        let scope = Scope::Page(page);
        let (mut was, mut told) = (vec![look(&sp, &page)], Vec::new());
        for _ in 0..12 {
            // Now and then several that go together.
            let n = [1, 1, 1, 3][rng.below(4)];
            sp.undo.group(n > 1);
            told.extend((0..n).map(|_| gesture(&mut sp, &mut rng, page, other)));
            sp.undo.group(false);
            let now = look(&sp, &page);
            if was.last() != Some(&now) {
                was.push(now);
            }
        }
        for round in 0..2 {
            for redo in [false, true] {
                let mut at = if redo { 0 } else { was.len() - 1 };
                while back(&mut sp, scope, redo).is_some() {
                    let now = look(&sp, &page);
                    if now == was[at] {
                        continue;
                    }
                    at = if redo { at + 1 } else { at.checked_sub(1).unwrap_or_else(|| panic!("past the start, seed {seed}")) };
                    assert_eq!(was.get(at), Some(&now), "seed {seed}, round {round}, redo {redo}: {told:#?}");
                }
                assert_eq!(at, if redo { was.len() - 1 } else { 0 }, "seed {seed}, round {round}, redo {redo}, stopped at {}: {told:#?}", look(&sp, &page));
            }
        }
    }
}

fn meet(a: &mut SpaceState, b: &mut SpaceState) {
    let web = a.web.clone();
    a.web.merge(b.web.clone());
    b.web.merge(web);
    a.index.note_heard(&mut a.web);
    b.index.note_heard(&mut b.web);
}

/// Two people at one page: undoing everything takes nothing of the other's, and both end up with
/// the same page.
#[test]
fn undo_leaves_a_peers_work() {
    for seed in 0..600u64 {
        let mut ann = space::in_memory();
        let mut bob = space::in_memory();
        let mut rng = Rng(seed * 104_729 + 5);
        let page = create_page(&mut ann, None).unwrap();
        let other = create_page(&mut ann, None).unwrap();
        let first = leaves(&ann, &page)[0].0;
        edit(&mut ann, &first, 0, 0, "the quick brown fox").unwrap();
        ann.drain_deltas(MAX);
        meet(&mut ann, &mut bob);
        let mut told = Vec::new();
        // Bob's letters are nobody else's, each one once.
        let mut letters = ('\u{4e00}'..).take(200);
        let has = |sp: &SpaceState| -> Vec<char> {
            let mut all: Vec<char> = leaves(sp, &page).iter().flat_map(|l| l.2.chars().collect::<Vec<_>>()).filter(|c| ('\u{4e00}'..'\u{5000}').contains(c)).collect();
            all.sort_unstable();
            all
        };
        let twice = |all: &[char]| all.windows(2).any(|w| w[0] == w[1]);
        let mut dropped = Vec::new(); // by Bob
        let mut doubled = false; // both carried the same text off, to two places
        for _ in 0..16 {
            match rng.below(5) {
                0 | 1 => told.push(format!("ann {}", gesture(&mut ann, &mut rng, page, other))),
                2 => {
                    let all = leaves(&bob, &page);
                    let (b, _, text) = &all[rng.below(all.len())];
                    let (at, c) = (rng.below(text.encode_utf16().count() + 1), letters.next().unwrap());
                    step(&mut bob, Scope::Page(page), Kind::Other, |sp| edit(sp, b, at, 0, &c.to_string())).unwrap();
                    told.push(format!("bob {c} in {text:?} at {at}"));
                }
                3 => {
                    let had = has(&bob);
                    told.push(format!("bob {}", gesture(&mut bob, &mut rng, page, other)));
                    let now = has(&bob);
                    dropped.extend(had.into_iter().filter(|c| !now.contains(c)));
                }
                _ => {
                    meet(&mut ann, &mut bob);
                    doubled |= twice(&has(&ann));
                    told.push("meet".into());
                }
            }
        }
        meet(&mut ann, &mut bob);
        let before = has(&ann);
        doubled |= twice(&before);
        for redo in [false, true, false] {
            while back(&mut ann, Scope::Page(page), redo).is_some() {}
            let after = has(&ann);
            if !redo {
                for c in before.iter().filter(|c| !dropped.contains(c)) {
                    assert!(after.contains(c), "seed {seed}: {c} is lost\n{}\n{told:#?}", look(&ann, &page));
                }
            }
            assert!(doubled || !twice(&after), "seed {seed}, redo {redo}: twice\n{}\n{told:#?}", look(&ann, &page));
            assert!(!leaves(&ann, &page).is_empty(), "seed {seed}");
        }
        meet(&mut ann, &mut bob);
        assert_eq!(look(&ann, &page), look(&bob, &page), "seed {seed}");
    }
}

fn board(sp: &SpaceState) -> String {
    // In the order they are listed in: a card nobody placed goes by it.
    let nodes: Vec<String> = kb::canvas(&sp.web)
        .iter()
        .map(|n| format!("{:?} {} at {},{} in {:?} refs {:?} {}", core_id(&n.obj), n.title, n.x, n.y, n.parent.as_ref().map(core_id), n.refs, n.placed))
        .collect();
    nodes.join("\n")
}

/// The same on the canvas: cards and boards made, named, moved about, put in others, shown on
/// them, tidied and deleted.
#[test]
fn canvas_steps_undo() {
    for seed in 0..200u64 {
        let mut sp = space::in_memory();
        let mut rng = Rng(seed * 31 + 3);
        create_board(&mut sp, None, Some((0, 0)), &ANN).unwrap();
        create_doc(&mut sp, None, Some((300, 0)), &ANN).unwrap();
        sp.drain_deltas(MAX);
        let page_gone = core_id(&kb::canvas(&sp.web)[0].obj);
        let (mut was, mut told) = (vec![board(&sp)], Vec::new());
        for i in 0..14 {
            let all = kb::canvas(&sp.web);
            let mut pick = || all.get(rng.below(all.len())).map_or(page_gone, |n| core_id(&n.obj));
            let (a, b) = (pick(), pick());
            let (x, y, what) = (rng.below(900) as i32, rng.below(900) as i32, rng.below(12));
            let trash = crate::trash::pages(&sp.web);
            let kind = if what == 10 { Kind::PutBack } else { Kind::Other };
            let r = step(&mut sp, Scope::Canvas, kind, |sp| match what {
                0 => create_board(sp, Some(a), Some((x, y)), &ANN).map(drop),
                1 => create_doc(sp, Some(a), Some((x, y)), &ANN).map(drop),
                2 => create_doc(sp, None, Some((x, y)), &ANN).map(drop),
                3 => set_title(sp, &a, &format!("name {i}"), Some(&ANN)),
                4 => delete_page(sp, &a, &ANN),
                5 => reparent(sp, &a, &b, Some((x, y)), &ANN),
                6 => add_ref(sp, &a, &b, x, y, &ANN),
                7 => remove_ref(sp, &a, &b, &ANN),
                8 => tidy(sp, Some(a), &ANN),
                9 => move_page(sp, &a, &b, &[t::KbMovePageRequest_Zone::Above, t::KbMovePageRequest_Zone::Into][x as usize % 2]),
                10 => trash.get(x as usize % trash.len().max(1)).map_or(Ok(()), |p| crate::trash::put_back(sp, &core_id(&p.obj), &ANN)),
                _ => set_pos(sp, &a, &b, x, y, &ANN),
            });
            told.push(format!("{what} a {a:?} b {b:?} {}", if r.is_ok() { "ok" } else { "refused" }));
            let now = board(&sp);
            if was.last() != Some(&now) {
                was.push(now);
            }
        }
        for redo in [false, true, false, true] {
            let mut at = if redo { 0 } else { was.len() - 1 };
            while back(&mut sp, Scope::Canvas, redo).is_some() {
                let now = board(&sp);
                if now != was[at] {
                    at = if redo { at + 1 } else { at.wrapping_sub(1) };
                    assert_eq!(was.get(at), Some(&now), "seed {seed}, redo {redo}: {told:#?}");
                }
            }
            assert_eq!(at, if redo { was.len() - 1 } else { 0 }, "seed {seed}, redo {redo}: {told:#?}");
        }
    }
}

fn typed(sp: &mut SpaceState, page: Id, block: Id, at: usize, removed: usize, text: &str) {
    step(sp, Scope::Page(page), Kind::Type(block), |sp| {
        type_seen(sp, &block, None, at, removed, text)
    })
    .unwrap();
}

/// Typing goes on where it was: somewhere else it is another step.
#[test]
fn typing_elsewhere_is_another_step() {
    let mut sp = space::in_memory();
    let page = create_page(&mut sp, None).unwrap();
    let block = leaves(&sp, &page)[0].0;
    typed(&mut sp, page, block, 0, 0, "one");
    typed(&mut sp, page, block, 3, 0, " two");
    typed(&mut sp, page, block, 0, 0, "a");
    typed(&mut sp, page, block, 1, 0, " ");
    assert_eq!(leaves(&sp, &page)[0].2, "a one two");
    back(&mut sp, Scope::Page(page), false);
    assert_eq!(leaves(&sp, &page)[0].2, "one two");
}

/// What is typed over something is one step with what follows.
#[test]
fn typing_over_a_word_undoes_at_once() {
    let mut sp = space::in_memory();
    let page = create_page(&mut sp, None).unwrap();
    let block = leaves(&sp, &page)[0].0;
    typed(&mut sp, page, block, 0, 0, "a cat");
    typed(&mut sp, page, block, 2, 3, "d");
    typed(&mut sp, page, block, 3, 0, "o");
    typed(&mut sp, page, block, 4, 0, "g");
    let read = |sp: &SpaceState| leaves(sp, &page)[0].2.clone();
    assert_eq!(read(&sp), "a dog");
    back(&mut sp, Scope::Page(page), false);
    assert_eq!(read(&sp), "a cat");
}

/// A run of typing is one step, of deleting another; a line's end ends one. The caret goes to
/// where the text changed.
#[test]
fn typing_undoes_by_the_run() {
    let mut sp = space::in_memory();
    let page = create_page(&mut sp, None).unwrap();
    let block = leaves(&sp, &page)[0].0;
    sp.drain_deltas(MAX);
    let scope = Scope::Page(page);
    for (i, c) in ["é", "😀", "c"].iter().enumerate() {
        typed(&mut sp, page, block, [0, 1, 3][i], 0, c);
    }
    typed(&mut sp, page, block, 3, 1, "");
    typed(&mut sp, page, block, 1, 2, "");
    typed(&mut sp, page, block, 1, 0, "x");
    typed(&mut sp, page, block, 2, 0, "\n");
    typed(&mut sp, page, block, 3, 0, "y");
    let read = |sp: &SpaceState| leaves(sp, &page)[0].2.clone();
    let caret = |caret| Some(Went::Text(Focus { block, caret }));
    assert_eq!(read(&sp), "éx\ny");
    assert_eq!((back(&mut sp, scope, false), read(&sp)), (caret(3), "éx\n".into()));
    assert_eq!((back(&mut sp, scope, false), read(&sp)), (caret(2), "éx".into()));
    assert_eq!((back(&mut sp, scope, false), read(&sp)), (caret(1), "é".into()));
    assert_eq!((back(&mut sp, scope, false), read(&sp)), (caret(4), "é😀c".into()));
    assert_eq!((back(&mut sp, scope, true), read(&sp)), (caret(1), "é".into()));
    assert_eq!((back(&mut sp, scope, false), read(&sp)), (caret(4), "é😀c".into()));
    assert_eq!((back(&mut sp, scope, false), read(&sp)), (caret(0), "".into()));
    assert_eq!(back(&mut sp, scope, false), None);
    assert_eq!((back(&mut sp, scope, true), read(&sp)), (caret(4), "é😀c".into()));
    // Something new, and what was undone is gone.
    typed(&mut sp, page, block, 0, 0, "z");
    assert_eq!(back(&mut sp, scope, true), None);
    // Another scope has its own.
    assert_eq!(back(&mut sp, Scope::Canvas, false), None);
}

/// A split undone puts the caret where it was cut; a page someone wrote in does not go with the
/// undoing of its making.
#[test]
fn undo_of_a_split_and_of_a_page_in_use() {
    let mut sp = space::in_memory();
    let page = step(&mut sp, Scope::Canvas, Kind::Other, |sp| create_doc(sp, None, Some((0, 0)), &ANN)).unwrap();
    let block = leaves(&sp, &page)[0].0;
    edit(&mut sp, &block, 0, 0, "onetwo").unwrap();
    sp.drain_deltas(MAX);
    step(&mut sp, Scope::Page(page), Kind::Split, |sp| split_block(sp, &page, &block, None, 3, random_origin().unwrap())).unwrap();
    assert_eq!(leaves(&sp, &page).len(), 2);
    assert_eq!(back(&mut sp, Scope::Page(page), false), Some(Went::Text(Focus { block, caret: 3 })));
    assert_eq!(leaves(&sp, &page).iter().map(|l| l.2.clone()).collect::<Vec<_>>(), ["onetwo"]);
    // A block that goes leaves the caret at the end of the one above.
    step(&mut sp, Scope::Page(page), Kind::Other, |sp| open_block(sp, &page, Some(block), random_origin().unwrap())).unwrap();
    assert_eq!(back(&mut sp, Scope::Page(page), false), Some(Went::Text(Focus { block, caret: 6 })));
    // What is done to a block goes to it.
    step(&mut sp, Scope::Page(page), Kind::At(block), |sp| set_block_kind(sp, &page, &block, "quote")).unwrap();
    assert_eq!(back(&mut sp, Scope::Page(page), false), Some(Went::To(block)));
    assert_eq!(kb::canvas(&sp.web).len(), 1);
    back(&mut sp, Scope::Canvas, false);
    assert_eq!(kb::canvas(&sp.web).len(), 1);
}

/// A board goes with the name it was given when it was made.
#[test]
fn a_new_board_and_its_name_are_one_step() {
    let mut sp = space::in_memory();
    let board = step(&mut sp, Scope::Canvas, Kind::Other, |sp| create_board(sp, None, Some((0, 0)), &ANN)).unwrap();
    step(&mut sp, Scope::Canvas, Kind::Name(board), |sp| set_title(sp, &board, "People", Some(&ANN))).unwrap();
    back(&mut sp, Scope::Canvas, false);
    assert!(kb::canvas(&sp.web).is_empty());
    back(&mut sp, Scope::Canvas, true);
    assert_eq!(kb::title_of(&sp.web, &board), "People");
}

/// A page that was given a title in it stays, though nothing else is written there: nobody may be looking.
#[test]
fn undo_leaves_a_page_that_has_a_title() {
    let mut sp = space::in_memory();
    let page = step(&mut sp, Scope::Canvas, Kind::Other, |sp| create_typst(sp, None, Some((0, 0)), &ANN)).unwrap();
    step(&mut sp, Scope::Page(page), Kind::Nudge(page), |sp| set_title(sp, &page, "On queues", Some(&ANN))).unwrap();
    assert_eq!(back(&mut sp, Scope::Canvas, false), Some(Went::Overruled));
    assert!(kb::tree_walk(&sp.web).iter().any(|n| n.obj == page));
}

/// Nor does one of Typst turn into a plain one, or lose the space's formatting.
#[test]
fn undo_of_a_typst_page_in_use() {
    let mut sp = space::in_memory();
    let page = step(&mut sp, Scope::Canvas, Kind::Other, |sp| create_typst(sp, None, Some((0, 0)), &ANN)).unwrap();
    let block = leaves(&sp, &page)[0].0;
    typed(&mut sp, page, block, 0, 0, "A morning of notes");
    assert_eq!(back(&mut sp, Scope::Canvas, false), Some(Went::Overruled));
    assert_eq!(kb::page_kind(&sp.web, &page).as_deref(), Some(kb::TYPST));
    assert_eq!(kb::canvas(&sp.web).len(), 2);
    // An empty one goes, and comes back as what it was.
    let empty = step(&mut sp, Scope::Canvas, Kind::Other, |sp| create_typst(sp, None, Some((9, 9)), &ANN)).unwrap();
    assert!(back(&mut sp, Scope::Canvas, false).is_some());
    assert_eq!(kb::canvas(&sp.web).len(), 2);
    assert!(back(&mut sp, Scope::Canvas, true).is_some());
    assert_eq!(kb::page_kind(&sp.web, &empty).as_deref(), Some(kb::TYPST));
}

/// A long marked text comes back as it was.
#[test]
fn undo_of_a_board_in_use() {
    let mut sp = space::in_memory();
    let board = step(&mut sp, Scope::Canvas, Kind::Other, |sp| create_board(sp, None, Some((0, 0)), &ANN)).unwrap();
    create_doc(&mut sp, Some(board), None, &ANN).unwrap();
    sp.drain_deltas(MAX);
    assert_eq!(back(&mut sp, Scope::Canvas, false), Some(Went::Overruled));
    let empty = step(&mut sp, Scope::Canvas, Kind::Other, |sp| create_board(sp, None, Some((9, 9)), &ANN)).unwrap();
    assert!(back(&mut sp, Scope::Canvas, false).is_some());
    assert!(!kb::tree_walk(&sp.web).iter().any(|n| n.obj == empty));
}

#[test]
fn a_copy_of_a_page_says_the_same() {
    let mut sp = space::in_memory();
    for typst in [false, true] {
        let page = if typst { create_typst(&mut sp, None, None, &ANN) } else { create_doc(&mut sp, None, None, &ANN) }.unwrap();
        let mut rng = Rng(7);
        let other = create_doc(&mut sp, None, None, &ANN).unwrap();
        for _ in 0..if typst { 0 } else { 200 } {
            gesture(&mut sp, &mut rng, page, other);
        }
        let new = step(&mut sp, Scope::Canvas, Kind::Other, |sp| copy_of(sp, &page, None, None, &ANN)).unwrap();
        assert_eq!(look(&sp, &page), look(&sp, &new), "but for the title, which it has none of");
        assert!(back(&mut sp, Scope::Canvas, false).is_some());
        assert!(!kb::tree_walk(&sp.web).iter().any(|n| n.obj == new));
    }
}

#[test]
fn a_long_text_comes_back() {
    let mut sp = space::in_memory();
    let page = create_page(&mut sp, None).unwrap();
    let block = leaves(&sp, &page)[0].0;
    edit(&mut sp, &block, 0, 0, &"lorem ipsum ".repeat(4000)).unwrap();
    for i in 0..200 {
        mark_range(&mut sp, &block, i * 200, i * 200 + 60, "bold", "on").unwrap();
    }
    sp.drain_deltas(MAX);
    let before = look(&sp, &page);
    typed(&mut sp, page, block, 0, 48_000, "");
    back(&mut sp, Scope::Page(page), false);
    assert_eq!(look(&sp, &page), before);
}

/// A move puts an element in the slot it was moved to, also by others that were moved before.
#[test]
fn moves_go_where_they_are_sent() {
    let mut rng = Rng(9);
    for _ in 0..3000 {
        let mut sp = space::in_memory();
        let obj = sp.web.create_seq(random_origin().unwrap());
        for i in 0..10u8 {
            let len = sp.web.seq(&obj).unwrap().len();
            let (from, to) = (rng.below(len), rng.below(len + 1));
            match rng.below(3) {
                0 => drop(sp.web.seq_mut(&obj).unwrap().insert_value(to, Id([i; 32]))),
                1 if len > 0 => remove(&mut sp, &obj, from, 1).unwrap(),
                2 if len > 0 => {
                    let list = |sp: &SpaceState| -> Vec<Id> { (0..len).filter_map(|i| sp.web.seq(&obj).unwrap().id_at(i)).collect() };
                    let mut want = list(&sp);
                    let moved = want.remove(from);
                    want.insert(to - usize::from(to > from), moved);
                    move_in_seq(&mut sp, &obj, from, to).unwrap();
                    assert_eq!(list(&sp), want);
                }
                _ => {}
            }
        }
    }
}

/// A peer who writes above what is being typed does not break it into steps.
#[test]
fn typing_is_one_step_whatever_a_peer_writes_meanwhile() {
    let (mut ann, mut bob) = (space::in_memory(), space::in_memory());
    let page = create_page(&mut ann, None).unwrap();
    ann.drain_deltas(MAX);
    let block = leaves(&ann, &page)[0].0;
    typed(&mut ann, page, block, 0, 0, "Dear all.");
    bob.web.merge(ann.web.clone());
    bob.index.note_heard(&mut bob.web);
    for (i, c) in " Thanks".chars().enumerate() {
        typed(&mut bob, page, block, 0, 0, "oh ");
        ann.web.merge(bob.web.clone());
        ann.index.note_heard(&mut ann.web);
        typed(&mut ann, page, block, 9 + i + 3 * (i + 1), 0, &c.to_string());
    }
    assert!(leaves(&ann, &page)[0].2.ends_with("Dear all. Thanks"));
    undo(&mut ann, Scope::Page(page), false, false).unwrap();
    assert!(leaves(&ann, &page)[0].2.starts_with("oh oh "));
    assert!(!leaves(&ann, &page)[0].2.contains('D'));
}

/// Two who type the same at the same place at once: it is there twice, and each has their own to undo.
#[test]
fn the_same_words_of_two_are_two() {
    for start in ["", "So. "] {
        let (mut ann, mut bob) = (space::in_memory(), space::in_memory());
        let page = create_page(&mut ann, None).unwrap();
    ann.drain_deltas(MAX);
        let block = leaves(&ann, &page)[0].0;
        if !start.is_empty() {
            typed(&mut ann, page, block, 0, 0, start);
        }
        bob.web.merge(ann.web.clone());
        bob.index.note_heard(&mut bob.web);
        for (i, c) in "The same".chars().enumerate() {
            typed(&mut ann, page, block, start.len() + i, 0, &c.to_string());
            typed(&mut bob, page, block, start.len() + i, 0, &c.to_string());
        }
        ann.web.merge(bob.web.clone());
        ann.index.note_heard(&mut ann.web);
        assert_eq!(leaves(&ann, &page)[0].2, format!("{start}The sameThe same"));
        undo(&mut ann, Scope::Page(page), false, false).unwrap();
        bob.web.merge(ann.web.clone());
        // (What Ann typed first of all is hers to undo with it.)
        assert!(leaves(&bob, &page)[0].2.ends_with("The same"));
        assert_eq!(leaves(&bob, &page)[0].2.matches("The same").count(), 1);
    }
}

/// So it is when both have written there by then, and each knows of the other's.
#[test]
fn the_same_letter_after_both_have_written() {
    let (mut ann, mut bob) = (space::in_memory(), space::in_memory());
    let page = create_page(&mut ann, None).unwrap();
    ann.drain_deltas(MAX);
    let block = leaves(&ann, &page)[0].0;
    bob.web.merge(ann.web.clone());
    bob.index.note_heard(&mut bob.web);
    let meet = |ann: &mut space::SpaceState, bob: &mut space::SpaceState| {
        ann.web.merge(bob.web.clone());
        ann.index.note_heard(&mut ann.web);
        bob.web.merge(ann.web.clone());
        bob.index.note_heard(&mut bob.web);
    };
    typed(&mut ann, page, block, 0, 0, "x");
    typed(&mut bob, page, block, 0, 0, "x");
    meet(&mut ann, &mut bob);
    typed(&mut ann, page, block, 2, 0, "b");
    typed(&mut bob, page, block, 2, 0, "b");
    meet(&mut ann, &mut bob);
    assert_eq!(leaves(&ann, &page)[0].2, "xxbb");
    assert_eq!(leaves(&bob, &page)[0].2, "xxbb");
}

/// A block is cut while somebody writes in it: the letters that were not seen go on standing there.
#[test]
fn what_was_not_seen_is_not_cut() {
    let mut ann = space::in_memory();
    let page = create_page(&mut ann, None).unwrap();
    ann.drain_deltas(MAX);
    let block = leaves(&ann, &page)[0].0;
    typed(&mut ann, page, block, 0, 0, "abc");
    let below = open_block(&mut ann, &page, Some(block), random_origin().unwrap()).unwrap();
    typed(&mut ann, page, below, 0, 0, "below");
    let seen = ann.seen.current(block, ann.web.seq(&block).unwrap());
    typed(&mut ann, page, block, 3, 0, "de");
    delete_seen(&mut ann, &page, &block, Some(seen)).unwrap();
    assert_eq!(leaves(&ann, &page)[0].2, "de");
    let seen = ann.seen.current(block, ann.web.seq(&block).unwrap());
    delete_seen(&mut ann, &page, &block, Some(seen)).unwrap();
    assert_eq!(leaves(&ann, &page).len(), 1);
}

/// A first name taken back says whose it was, as whoever has that page open shows it.
#[test]
fn undo_of_a_first_name_says_whose() {
    let mut sp = space::in_memory();
    let page = create_page(&mut sp, None).unwrap();
    sp.drain_deltas(MAX);
    step(&mut sp, Scope::Canvas, Kind::Name(page), |sp| set_title(sp, &page, "Named", Some(&ANN))).unwrap();
    assert_eq!(back(&mut sp, Scope::Canvas, false), Some(Went::To(page)));
    assert_eq!(kb::title_of(&sp.web, &page), "");
    assert_eq!(back(&mut sp, Scope::Canvas, true), Some(Went::To(page)));
}

/// A file dropped on the canvas makes a page, called as it is: one step, until it is written in.
#[test]
fn undo_of_a_dropped_file_takes_its_page_along() {
    for written in [false, true] {
        let mut sp = space::in_memory();
        create_typst(&mut sp, None, None, &ANN).unwrap();
        sp.drain_deltas(MAX);
        let mut page = None;
        step(&mut sp, Scope::Canvas, Kind::Other, |sp| create_typst(sp, None, None, &ANN).map(|p| page = Some(p))).unwrap();
        let page = page.unwrap();
        let block = kb::source(&sp.web, &page)[0].obj;
        step(&mut sp, Scope::Canvas, Kind::Name(page), |sp| set_title(sp, &page, "figure", Some(&ANN))).unwrap();
        step(&mut sp, Scope::Page(page), Kind::Fill(block), |sp| edit(sp, &block, 0, 0, "#image(\"figure.png\")").map(|_| ())).unwrap();
        if written {
            typed(&mut sp, page, block, 0, 0, "x");
        }
        let there = |sp: &space::SpaceState| kb::tree_walk(&sp.web).iter().any(|n| n.obj == page);
        let went = back(&mut sp, Scope::Canvas, false);
        assert_eq!((there(&sp), went == Some(Went::Overruled)), (written, written));
        if written {
            assert_eq!(kb::title_of(&sp.web, &page), "figure");
        } else {
            back(&mut sp, Scope::Canvas, true).unwrap();
            assert!(there(&sp));
            assert_eq!(kb::title_of(&sp.web, &page), "figure");
        }
    }
}

#[test]
fn a_comment_is_undone_and_not_the_words_it_is_on() {
    let mut sp = space::in_memory();
    let page = create_page(&mut sp, None).unwrap();
    let block = leaves(&sp, &page)[0].0;
    let on = Scope::Page(page);
    step(&mut sp, on, Kind::Type(block), |sp| insert_text(sp, &block, 0, "Alpha words")).unwrap();
    let comment = |sp: &mut SpaceState| {
        step(sp, on, Kind::Other, |sp| {
            let tag = add_comment(sp, &page, &block, 0, 5)?;
            sp.undo.is_kind(Kind::Comment(tag));
            Ok(tag)
        }).unwrap()
    };
    let threads = |sp: &SpaceState| kb::comments(&sp.web, &page).unwrap().iter().map(|t| t.messages.iter().map(|m| m.text.to_string()).collect::<Vec<_>>().join("/")).collect::<Vec<_>>();
    let tag = comment(&mut sp);
    assert_eq!(kb::Told::page_of(&sp.web, &tag), Some(page));
    step(&mut sp, on, Kind::Said(tag), |sp| reply_comment(sp, &tag, "why?", "ann")).unwrap();
    step(&mut sp, on, Kind::Said(tag), |sp| reply_comment(sp, &tag, "really", "ann")).unwrap();
    back(&mut sp, on, false).unwrap();
    assert_eq!(threads(&sp), ["why?"]);
    back(&mut sp, on, false).unwrap();
    assert!(threads(&sp).is_empty(), "all of it: {:?}", threads(&sp));
    assert_eq!(kb::text_of(&sp.web, &block), "Alpha words");
    back(&mut sp, on, true).unwrap();
    assert_eq!(threads(&sp), ["why?"]);
    // Somebody has answered: that stays, on its words.
    reply_comment(&mut sp, &tag, "because", "bo").unwrap();
    sp.drain_deltas(MAX);
    back(&mut sp, on, false).unwrap();
    assert_eq!(threads(&sp), ["because"]);
    assert_eq!(kb::comment_ranges(&sp.web, &page, &tag).unwrap().len(), 1);
    // One that nothing was said in is no step.
    let other = comment(&mut sp);
    sp.undo.unsaid(other);
    resolve_comment(&mut sp, &page, &other, false).unwrap();
    sp.drain_deltas(MAX);
    back(&mut sp, on, false).unwrap();
    assert_eq!(kb::text_of(&sp.web, &block), "");
}
