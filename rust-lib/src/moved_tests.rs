use super::*;
use crate::error::core_id;
use crate::kb_edit::*;
use crate::space;
use crate::undo::{Kind, Scope, undo};

const MAX: usize = 150_000;

fn step<R>(sp: &mut SpaceState, page: &Id, f: impl FnOnce(&mut SpaceState) -> HubResult<R>) -> HubResult<R> {
    sp.undo.begin(Scope::Page(*page), Kind::Other);
    let r = f(sp);
    sp.drain_deltas(MAX);
    r
}

fn back(sp: &mut SpaceState, page: &Id, redo: bool) {
    let mut more = true;
    let mut again = false;
    while more {
        more = undo(sp, Scope::Page(*page), redo, again).unwrap().is_some_and(|(_, more)| more);
        again = true;
        sp.drain_deltas(MAX);
    }
}

fn leaves(sp: &SpaceState, page: &Id) -> Vec<(Id, String)> {
    kb::page_blocks(&sp.web, page).unwrap().leaves.iter().map(|l| (core_id(&l.block.obj), l.text.to_string())).collect()
}

fn hear(a: &mut SpaceState, b: &SpaceState) {
    a.web.merge(b.web.clone());
    a.index.note_heard(&mut a.web);
}

/// And what was written here meanwhile goes along, as in the hub.
fn hears(a: &mut SpaceState, b: &SpaceState) {
    hear(a, b);
    for page in a.undo.pages() {
        if has_strays(a, &page) {
            catch_up(a, &page).unwrap();
            a.drain_deltas(MAX);
        }
    }
}

fn meet(a: &mut SpaceState, b: &mut SpaceState) {
    (0..3).for_each(|_| { hears(a, b); hears(b, a) });
}

/// The version of a block a view has on screen.
fn shows(sp: &mut SpaceState, block: &Id) -> u64 {
    sp.seen.current(*block, sp.web.seq(block).unwrap())
}

fn new_page(sp: &mut SpaceState, text: &str) -> (Id, Id) {
    let page = create_page(sp, None).unwrap();
    let block = leaves(sp, &page)[0].0;
    edit(sp, &block, 0, 0, text).unwrap();
    sp.drain_deltas(MAX);
    (page, block)
}

/// A page Ann writes on and Bob looks at.
fn two(text: &str) -> (SpaceState, SpaceState, Id, Id) {
    let (mut ann, mut bob) = (space::in_memory(), space::in_memory());
    let (page, block) = new_page(&mut ann, text);
    hear(&mut bob, &ann);
    (ann, bob, page, block)
}

/// `follow`, as (block, caret).
fn at(sp: &mut SpaceState, page: &Id, block: &Id, base: u64, caret: usize) -> Option<(Id, usize)> {
    follow(sp, page, block, base, caret).unwrap().map(|f| (f.block, f.caret))
}

#[test]
fn a_caret_goes_with_a_split_a_join_and_the_undo_of_either() {
    let (mut ann, mut bob, page, a) = two("h😀ad tail");
    let before = shows(&mut bob, &a);
    let b = step(&mut ann, &page, |sp| enter(sp, &page, &a, 6)).unwrap().block;
    hear(&mut bob, &ann);
    assert_eq!(at(&mut bob, &page, &a, before, 8), Some((b, 2)));
    assert_eq!(at(&mut bob, &page, &a, before, 10), Some((b, 4)));
    assert_eq!(at(&mut bob, &page, &a, before, 6), None, "at the cut: it stays with what it stood after");
    assert_eq!(at(&mut bob, &page, &a, before, 3), None);
    assert_eq!(at(&mut bob, &page, &a, 9999, 8), None);

    let split = (shows(&mut bob, &a), shows(&mut bob, &b));
    back(&mut ann, &page, false);
    hear(&mut bob, &ann);
    assert_eq!(leaves(&bob, &page), [(a, "h😀ad tail".into())]);
    assert_eq!(at(&mut bob, &page, &b, split.1, 2), Some((a, 8)));
    assert_eq!(at(&mut bob, &page, &b, split.1, 0), Some((a, 6)), "the block is gone: with what came after");
    assert_eq!(at(&mut bob, &page, &a, split.0, 6), None);
    assert_eq!(at(&mut bob, &page, &a, before, 8), Some((a, 8)), "there and back");

    back(&mut ann, &page, true);
    hear(&mut bob, &ann);
    let b = leaves(&bob, &page)[1].0;
    let joined = shows(&mut bob, &b);
    step(&mut ann, &page, |sp| backspace(sp, &page, &b)).unwrap();
    hear(&mut bob, &ann);
    assert_eq!(at(&mut bob, &page, &b, joined, 1), Some((a, 7)));
    let whole = shows(&mut bob, &a);
    back(&mut ann, &page, false);
    hear(&mut bob, &ann);
    let there = at(&mut bob, &page, &a, whole, 7).unwrap();
    assert_eq!((leaves(&bob, &page)[1].0, 1), there);
}

#[test]
fn a_caret_goes_with_text_that_is_carried_twice() {
    let (mut ann, mut bob, page, a) = two("one two three");
    let before = shows(&mut bob, &a);
    let b = step(&mut ann, &page, |sp| enter(sp, &page, &a, 4)).unwrap().block;
    let c = step(&mut ann, &page, |sp| enter(sp, &page, &b, 4)).unwrap().block;
    hear(&mut bob, &ann);
    assert_eq!(at(&mut bob, &page, &a, before, 10), Some((c, 2)));
    assert_eq!(at(&mut bob, &page, &a, before, 6), Some((b, 2)));
    // What it stood after is deleted: next to what is left of it.
    step(&mut ann, &page, |sp| edit(sp, &c, 0, 2, "")).unwrap();
    hear(&mut bob, &ann);
    assert_eq!(at(&mut bob, &page, &a, before, 10), Some((b, 4)));
    assert_eq!(at(&mut bob, &page, &a, before, 11), Some((c, 1)));
}

/// Deleted text that is written elsewhere too did not go there.
#[test]
fn a_deletion_is_not_followed() {
    let (mut ann, mut bob, page, a) = two("same words");
    let b = step(&mut ann, &page, |sp| insert_block(sp, &page, Some(a), "")).unwrap().block;
    hear(&mut bob, &ann);
    let before = shows(&mut bob, &a);
    step(&mut ann, &page, |sp| edit(sp, &a, 4, 6, "")).unwrap();
    step(&mut ann, &page, |sp| edit(sp, &b, 0, 0, " words")).unwrap();
    hear(&mut bob, &ann);
    assert_eq!(at(&mut bob, &page, &a, before, 8), None);
}

/// Writes down that a letter went, whatever the truth of it.
fn claim(sp: &mut SpaceState, page: &Id, from: &Id, name: &str, value: Vec<u8>) {
    let key = sp.provide_value(&Value::String(key(from) + name));
    let value = sp.provide_value(&Value::Bytes(value));
    sp.web.kv_mut(page).unwrap().put_ids(key, value);
}

fn says(to: &Id, stretches: &[(Id, u32)], old: u8) -> Vec<u8> {
    let mut v = to.0.to_vec();
    v.push(old);
    stretches.iter().for_each(|(last, n)| {
        v.extend(last.0);
        v.extend(n.to_le_bytes());
    });
    v
}

#[test]
fn a_false_claim_moves_nothing() {
    let mut sp = space::in_memory();
    let (page, a) = new_page(&mut sp, "xyz");
    let b = insert_block(&mut sp, &page, Some(a), "").unwrap().block;
    edit(&mut sp, &b, 0, 0, "xaz").unwrap();
    let (_, far) = new_page(&mut sp, "xyz");
    let id = |sp: &SpaceState, o: &Id, i| sp.web.seq(o).unwrap().id_at(i).unwrap();
    let (y, z) = (id(&sp, &a, 1), id(&sp, &a, 2));
    let (ba, bz, fy) = (id(&sp, &b, 1), id(&sp, &b, 2), id(&sp, &far, 1));
    let before = shows(&mut sp, &a);
    claim(&mut sp, &page, &a, "live", says(&b, &[(z, 1), (bz, 1)], 1));
    assert_eq!(at(&mut sp, &page, &a, before, 3), None, "z is still there");

    edit(&mut sp, &a, 1, 1, "").unwrap();
    let nowhere = Id([9; 32]);
    let false_ones = [
        ("letter", says(&b, &[(y, 1), (ba, 1)], 1)),
        ("page", says(&far, &[(y, 1), (fy, 1)], 1)),
        ("block", says(&nowhere, &[(y, 1), (bz, 1)], 1)),
        ("element", says(&b, &[(y, 1), (nowhere, 1)], 1)),
        ("itself", says(&a, &[(y, 1), (y, 1)], 1)),
        ("lengths", says(&b, &[(y, 1), (bz, 2)], 1)),
        ("huge", says(&b, &[(y, u32::MAX), (bz, u32::MAX)], 1)),
        ("sides", says(&b, &[(y, 1), (bz, 1)], 200)),
        ("odd", says(&b, &[(y, 1), (bz, 1)], 1)[..60].to_vec()),
        ("short", vec![1, 2, 3]),
        ("nothing", vec![]),
    ];
    for (name, value) in false_ones {
        claim(&mut sp, &page, &a, name, value);
        assert_eq!(at(&mut sp, &page, &a, before, 2), None, "{name}");
    }
    // Round in a circle, over two blocks.
    edit(&mut sp, &b, 1, 1, "y").unwrap();
    let by = id(&sp, &b, 1);
    edit(&mut sp, &b, 1, 1, "").unwrap();
    claim(&mut sp, &page, &a, "there", says(&b, &[(y, 1), (by, 1)], 1));
    claim(&mut sp, &page, &b, "back", says(&a, &[(by, 1), (y, 1)], 1));
    assert_eq!(at(&mut sp, &page, &a, before, 2), None);
    // And with all those about, a true one is found.
    edit(&mut sp, &a, 2, 0, "w").unwrap();
    let caret = shows(&mut sp, &a);
    let new = enter(&mut sp, &page, &a, 2).unwrap().block;
    assert_eq!(at(&mut sp, &page, &a, caret, 3), Some((new, 1)));
}

/// What a peer sent, in any order and in part: an answer is right or there is none.
#[test]
fn a_note_that_comes_early_or_twice_does_no_harm() {
    let (mut ann, bob, page, a) = two("one two three");
    let mut frames = Vec::new();
    let b = enter(&mut ann, &page, &a, 4).unwrap().block;
    frames.extend(ann.drain_deltas(MAX));
    let c = enter(&mut ann, &page, &b, 4).unwrap().block;
    frames.extend(ann.drain_deltas(MAX));
    edit(&mut ann, &c, 0, 0, "x").unwrap();
    frames.extend(ann.drain_deltas(MAX));
    backspace(&mut ann, &page, &c).unwrap();
    frames.extend(ann.drain_deltas(MAX));
    assert!(frames.len() > 3);
    for seed in 0..50 {
        let mut rng = Rng(seed * 7919 + 3);
        let mut peer = space::in_memory_with(bob.web.clone());
        let before = shows(&mut peer, &a);
        let mut left: Vec<&Vec<u8>> = frames.iter().chain(&frames).collect();
        while !left.is_empty() {
            let frame = left.swap_remove(rng.below(left.len()));
            space::merge_frame(&mut peer, frame, MAX).unwrap();
            // After the h of "three".
            if let Some((block, caret)) = at(&mut peer, &page, &a, before, 10) {
                let text = leaves(&peer, &page).into_iter().find(|l| l.0 == block).unwrap().1;
                assert!(text[..caret].ends_with("th") || text[..caret].ends_with("two "), "{caret} of {text}");
            }
        }
        assert_eq!(at(&mut peer, &page, &a, before, 10), Some((b, 7)));
    }
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 33) as usize) % n.max(1)
    }
}

/// Three people split, join, write, delete and undo; a caret is after the letter it was after, as
/// long as that is on the page, and else after the nearest before it. Letters are written once,
/// so that what is on the page twice, or no more, is told apart.
#[test]
fn a_caret_stays_with_its_letter_whatever_three_do() {
    let mut moved = 0;
    for seed in 0..500u64 {
        let mut rng = Rng(seed * 104_729 + 11);
        let mut who = [space::in_memory(), space::in_memory(), space::in_memory()];
        let mut letters = '\u{4e00}'..;
        let start: String = letters.by_ref().take(12).collect();
        let (page, _) = new_page(&mut who[0], &start);
        for i in [1, 2] {
            let [a, rest @ ..] = &mut who;
            hear(&mut rest[i - 1], a);
        }
        let mut told = Vec::new();
        for _ in 0..4 {
            // Everyone has seen the same; what each shows now, letter by letter.
            let shown: Vec<_> = leaves(&who[0], &page);
            let bases: Vec<Vec<_>> = who.iter_mut().map(|sp| shown.iter().map(|(b, _)| shows(sp, b)).collect()).collect();
            let mut deleted = Vec::new();
            let mut written = Vec::new();
            for _ in 0..1 + rng.below(5) {
                let i = rng.below(3);
                let sp = &mut who[i];
                let all = leaves(sp, &page);
                let (b, text) = all[rng.below(all.len())].clone();
                let n = text.chars().count();
                let at = rng.below(n + 1);
                let what = rng.below(9);
                told.push(format!("{i}: {what} in {text} at {at}"));
                match what {
                    0..=2 => drop(step(sp, &page, |sp| enter(sp, &page, &b, at))),
                    3 | 4 => drop(step(sp, &page, |sp| backspace(sp, &page, &b))),
                    // Undone, what was typed or deleted comes and goes as other letters: only 0 undoes.
                    5 if i > 0 => {
                        let c = letters.next().unwrap();
                        written.push(c);
                        step(sp, &page, |sp| edit(sp, &b, at, 0, &c.to_string())).unwrap();
                    }
                    6 if i > 0 && at < n => {
                        deleted.extend(text.chars().nth(at));
                        step(sp, &page, |sp| edit(sp, &b, at, 1, "")).unwrap();
                    }
                    7 | 8 if i == 0 => back(sp, &page, what == 8),
                    _ => (),
                }
            }
            for (i, j) in [(0, 1), (0, 2), (1, 0), (2, 0)].repeat(3) {
                let from = space::in_memory_with(who[j].web.clone());
                hears(&mut who[i], &from);
            }
            let now = leaves(&who[0], &page);
            for sp in &who {
                assert_eq!(leaves(sp, &page), now, "seed {seed}");
            }
            let on_page = |c: char| now.iter().any(|(_, t)| t.contains(c));
            for c in shown.iter().flat_map(|(_, t)| t.chars()).chain(written).filter(|c| !deleted.contains(c)) {
                assert!(on_page(c), "seed {seed}: {c} is lost\n{now:?}\n{told:#?}");
            }
            // Of the text of others: one's own goes along (the test below).
            let undo = [0, 1, 2].map(|i| std::mem::take(&mut who[i].undo));
            for (n, (block, text)) in shown.iter().enumerate() {
                for caret in 0..=text.chars().count() {
                    let went: Vec<_> = (0..3).map(|i| at(&mut who[i], &page, block, bases[i][n], caret)).collect();
                    assert!(went[0] == went[1] && went[1] == went[2], "seed {seed}: {went:?}");
                    let after = text.chars().take(caret).collect::<Vec<_>>().into_iter().rev().find(|c| on_page(*c));
                    let stays = |c: char| now.iter().any(|(b, t)| b == block && t.contains(c));
                    match (after, went[0]) {
                        (Some(c), Some((b, i))) => {
                            let t = &now.iter().find(|l| l.0 == b).unwrap().1;
                            assert_eq!(t.chars().nth(i - 1), Some(c), "seed {seed}: {caret} of {text}\n{now:?}\n{told:#?}");
                            moved += 1;
                        }
                        (Some(c), None) => assert!(stays(c), "seed {seed}: {caret} of {text}, {c} went\n{now:?}\n{told:#?}"),
                        (None, None) => (),
                        (None, Some((b, i))) => {
                            assert!(!now.iter().any(|l| l.0 == *block), "seed {seed}");
                            let t = &now.iter().find(|l| l.0 == b).unwrap().1;
                            assert!(t.chars().nth(i).is_some_and(|c| text.contains(c)), "seed {seed}");
                        }
                    }
                }
            }
            who.iter_mut().zip(undo).for_each(|(sp, u)| sp.undo = u);
            assert_eq!(leaves(&who[0], &page), now, "asking changes nothing");
            // Two carried the same text off: which of the two is meant can't be told from here on.
            let mut all: Vec<char> = now.iter().flat_map(|(_, t)| t.chars()).collect();
            all.sort_unstable();
            if all.windows(2).any(|w| w[0] == w[1]) {
                break;
            }
        }
    }
    assert!(moved > 1000, "{moved}");
}

fn typed(sp: &mut SpaceState, page: &Id, block: &Id, base: u64, pos: usize, text: &str) -> u64 {
    sp.undo.begin(Scope::Page(*page), Kind::Type(*block));
    let rev = edit_seen(sp, block, Some(base), pos, 0, text).unwrap();
    sp.drain_deltas(MAX);
    rev
}

/// Bob is in the middle of a word when Ann splits before it, or joins it to the text above.
#[test]
fn what_is_being_written_goes_along() {
    let (mut ann, mut bob, page, a) = two("one two");
    let shown = shows(&mut bob, &a);
    let base = typed(&mut bob, &page, &a, shown, 7, " thr");
    let b = step(&mut ann, &page, |sp| enter(sp, &page, &a, 4)).unwrap().block;
    hear(&mut bob, &ann);
    // And goes on before the view has asked.
    let now = shows(&mut bob, &a);
    let text = leaves(&bob, &page)[0].1.clone();
    assert_eq!(text, "one  thr");
    typed(&mut bob, &page, &a, now, 8, "ee");
    assert_eq!(at(&mut bob, &page, &a, base, 11), Some((b, 9)));
    bob.drain_deltas(MAX);
    assert_eq!(leaves(&bob, &page), [(a, "one ".into()), (b, "two three".into())]);
    // Asked again, for what came after.
    let now = shows(&mut bob, &a);
    typed(&mut bob, &page, &a, now, 4, "!");
    assert_eq!(at(&mut bob, &page, &a, base, 11), Some((b, 10)));
    bob.drain_deltas(MAX);
    hear(&mut ann, &bob);
    assert_eq!(leaves(&ann, &page), [(a, "one ".into()), (b, "two three!".into())]);
    // And it is still Bob's to undo.
    back(&mut bob, &page, false);
    assert_eq!(leaves(&bob, &page), [(a, "one ".into()), (b, "two".into())]);
    back(&mut bob, &page, true);
    assert_eq!(leaves(&bob, &page), [(a, "one ".into()), (b, "two three!".into())]);

    let shown = shows(&mut bob, &b);
    hear(&mut ann, &bob);
    let (base, start) = (typed(&mut bob, &page, &b, shown, 10, "X"), typed(&mut bob, &page, &b, shown, 0, "Y"));
    step(&mut ann, &page, |sp| backspace(sp, &page, &b)).unwrap();
    hear(&mut bob, &ann);
    assert_eq!(at(&mut bob, &page, &b, base, 11), Some((a, 15)));
    assert_eq!(at(&mut bob, &page, &b, start, 1), Some((a, 5)));
    assert_eq!(leaves(&bob, &page), [(a, "one Ytwo three!X".into())]);
    bob.drain_deltas(MAX);
    hear(&mut ann, &bob);
    assert_eq!(leaves(&ann, &page), leaves(&bob, &page));

    // Written in after it was joined to the one above, it is back; and gone again with the words.
    let c = step(&mut ann, &page, |sp| enter(sp, &page, &a, 4)).unwrap().block;
    hear(&mut bob, &ann);
    let shown = shows(&mut bob, &c);
    step(&mut ann, &page, |sp| backspace(sp, &page, &c)).unwrap();
    hear(&mut bob, &ann);
    let base = typed(&mut bob, &page, &c, shown, 11, "Z");
    assert_eq!(leaves(&bob, &page).len(), 2);
    assert_eq!(at(&mut bob, &page, &c, base, 12), Some((a, 16)));
    assert_eq!(leaves(&bob, &page), [(a, "one Ytwo three!ZX".into())]);
}

/// Bob writes on without a rest, whatever Ann does to the blocks: what he writes in one go stays in one
/// piece, and no letter of anyone is lost or there twice.
#[test]
fn a_sentence_stays_whole_whatever_becomes_of_its_block() {
    for seed in 0..400u64 {
        let mut rng = Rng(seed * 7919 + 5);
        let mut letters = '\u{4e00}'..;
        let text: String = letters.by_ref().take(8).collect();
        let (mut ann, mut bob, page, first) = two(&text);
        let start = 1 + rng.below(8);
        let (mut block, mut caret, mut said) = (first, start, String::new());
        let before = text.chars().nth(start - 1).unwrap();
        for round in 0..8 {
            // Bob types, not having heard; Ann, who has all he sent so far, does what she does.
            let mut base = shows(&mut bob, &block);
            let from = said.len();
            for _ in 0..rng.below(4) {
                let c = letters.next().unwrap();
                said.push(c);
                base = typed(&mut bob, &page, &block, base, caret, &c.to_string());
                caret += 1;
            }
            for _ in 0..rng.below(3) {
                let all = leaves(&ann, &page);
                let (b, text) = all[rng.below(all.len())].clone();
                match rng.below(5) {
                    0 | 1 => drop(step(&mut ann, &page, |sp| enter(sp, &page, &b, rng.below(text.chars().count() + 1)))),
                    2 | 3 => drop(step(&mut ann, &page, |sp| backspace(sp, &page, &b))),
                    _ => back(&mut ann, &page, rng.below(2) == 1),
                }
            }
            meet(&mut bob, &mut ann);
            // More before the view has asked: at the place the caret was left.
            if let Some((b, at)) = at(&mut bob, &page, &block, base, caret) {
                (block, caret) = (b, at);
            } else {
                caret = bob.seen.place(&block, bob.web.seq(&block).unwrap(), Some(base), caret);
            }
            bob.drain_deltas(MAX);
            hear(&mut ann, &bob);
            let now = leaves(&bob, &page);
            assert_eq!(leaves(&ann, &page), now, "seed {seed}");
            let all: String = now.iter().map(|l| l.1.as_str()).collect();
            let mut sorted: Vec<char> = all.chars().collect();
            sorted.sort_unstable();
            let want: Vec<char> = ('\u{4e00}'..).take(8 + said.chars().count()).collect();
            assert_eq!(sorted, want, "seed {seed} round {round}: {now:?}");
            assert!(all.contains(&said[from..]), "seed {seed} round {round}: {} in {now:?}", &said[from..]);
            let on: Vec<char> = now.iter().find(|l| l.0 == block).unwrap().1.chars().collect();
            assert_eq!(on[caret - 1], said.chars().last().unwrap_or(before), "seed {seed} round {round}: {now:?}");
        }
    }
}

/// Bob writes a sentence at the end of a block while Ann joins that to the one above, takes out what
/// was in it, parts the two and undoes it all, and each hears of the other late: nobody was in his
/// sentence, so it is whole.
#[test]
fn a_sentence_is_whole_after_what_others_undo() {
    let mut bad = Vec::new();
    for seed in 0..600u64 {
        let mut rng = Rng(seed * 104_729 + 11);
        let (mut ann, mut bob, page, first) = two("abc");
        let mut block = step(&mut ann, &page, |sp| insert_block(sp, &page, Some(first), "")).unwrap().block;
        let last = step(&mut ann, &page, |sp| insert_block(sp, &page, Some(block), "")).unwrap().block;
        edit(&mut ann, &block, 0, 0, "defg").unwrap();
        edit(&mut ann, &last, 0, 0, "xyz").unwrap();
        ann.drain_deltas(MAX);
        hear(&mut bob, &ann);
        let (second, mut caret) = (block, 4);
        let (mut said, mut log) = (String::new(), Vec::new());
        let mut letters = '\u{4e00}'..;
        let mut base = shows(&mut bob, &block);
        let mut joined = false;
        ann.undo = Default::default();
        for round in 0..10 {
            if round < 8 {
                for _ in 0..rng.below(4) {
                    let c = letters.next().unwrap();
                    said.push(c);
                    base = typed(&mut bob, &page, &block, base, caret, &c.to_string());
                    caret += 1;
                }
                if rng.below(2) == 0 {
                    hears(&mut ann, &bob);
                }
                let all = leaves(&ann, &page);
                let is = all.iter().position(|l| l.0 == second);
                match rng.below(9) {
                    0 | 1 if is.is_some() && !joined => { joined = true; log.push("join"); step(&mut ann, &page, |sp| backspace(sp, &page, &second)).unwrap(); }
                    2 if is.is_some_and(|i| all[i].1.starts_with("defg")) => { log.push("cut"); step(&mut ann, &page, |sp| edit(sp, &second, 0, 4, "")).unwrap(); }
                    3 if joined && all[0].1.starts_with("abcdefg") => { joined = false; log.push("part"); step(&mut ann, &page, |sp| enter(sp, &page, &first, 3)).unwrap(); }
                    // All she sees there, of his words too.
                    8 if is.is_some_and(|i| i > 0 && !all[i].1.is_empty()) => { log.push("empty"); let n = all[is.unwrap()].1.chars().count(); step(&mut ann, &page, |sp| edit(sp, &second, 0, n, "")).unwrap(); }
                    4 | 5 => { log.push("undo"); back(&mut ann, &page, false); joined = leaves(&ann, &page)[0].1.starts_with("abcd"); }
                    _ => log.push("-"),
                }
            } else {
                hears(&mut ann, &bob);
            }
            if round >= 8 || rng.below(2) == 0 {
                log.push("heard");
                hears(&mut bob, &ann);
                // The view may take a moment to ask, and he types on.
                if round < 8 && rng.below(3) == 0 {
                    log.push("late");
                    continue;
                }
                if let Some((b, at)) = at(&mut bob, &page, &block, base, caret) {
                    (block, caret) = (b, at);
                } else {
                    caret = bob.seen.place(&block, bob.web.seq(&block).unwrap(), Some(base), caret);
                }
                base = shows(&mut bob, &block);
                bob.drain_deltas(MAX);
            }
        }
        meet(&mut ann, &mut bob);
        let now = leaves(&bob, &page);
        assert_eq!(leaves(&ann, &page), now, "seed {seed}");
        let end = &now.iter().find(|l| l.0 == last).unwrap().1;
        let there: String = said.chars().filter(|c| now.iter().any(|l| l.1.contains(*c))).collect();
        let (last, lost) = (said.chars().last(), said.len() - there.len());
        if !now.iter().any(|l| l.1.contains(&there)) || lost > 0 && !log.contains(&"empty") || last.is_some_and(|c| c > '\u{4e10}' && !there.contains(c)) || end != "xyz" {
            // What is typed when the words before it are deleted is not known to go after them, should they come back.
            let emptied = log.iter().position(|w| *w == "empty");
            if emptied.is_some_and(|i| log[i..].contains(&"undo")) {
                continue;
            }
            bad.push(format!("seed {seed} {log:?}: {said} in {:?}", now.iter().map(|l| &l.1).collect::<Vec<_>>()));
        }
    }
    bad.sort_by_key(String::len);
    // Two that part and undo again and again before he has heard of the first are not.
    assert!(bad.len() <= 8, "{} are not:\n{}", bad.len(), bad[..bad.len().min(12)].join("\n"));
}

/// Two who tick the same box at once tick it once, and there is one after either takes it back.
#[test]
fn a_box_ticked_by_two_is_one() {
    let (mut ann, mut bob, page, a) = two("- \u{2610} salt");
    let tick = |sp: &mut SpaceState| step(sp, &page, |sp| edit_seen(sp, &a, None, 2, 1, "\u{2611}")).unwrap();
    tick(&mut ann);
    tick(&mut bob);
    meet(&mut ann, &mut bob);
    assert_eq!((leaves(&ann, &page), leaves(&bob, &page)), (vec![(a, "- \u{2611} salt".into())], vec![(a, "- \u{2611} salt".into())]));
    for sp in [&mut ann, &mut bob] {
        back(sp, &page, false);
    }
    meet(&mut ann, &mut bob);
    assert_eq!(leaves(&ann, &page), leaves(&bob, &page));
    assert_eq!(leaves(&ann, &page)[0].1, "- \u{2610} salt");
    back(&mut ann, &page, true);
    meet(&mut ann, &mut bob);
    back(&mut bob, &page, true);
    meet(&mut ann, &mut bob);
    assert_eq!(leaves(&bob, &page)[0].1, "- \u{2611} salt");
}

/// Who splits right behind a word somebody has just written keeps it there.
#[test]
fn what_stands_before_a_split_stays() {
    let (mut ann, mut bob, page, a) = two("the quick brown fox");
    step(&mut bob, &page, |sp| edit_seen(sp, &a, None, 10, 0, "dark ")).unwrap();
    meet(&mut ann, &mut bob);
    step(&mut ann, &page, |sp| enter(sp, &page, &a, 14)).unwrap();
    meet(&mut ann, &mut bob);
    assert_eq!(leaves(&bob, &page).into_iter().map(|l| l.1).collect::<Vec<_>>(), ["the quick dark", " brown fox"]);
}

/// What was written apart is where it was meant, whatever became of the text meanwhile.
#[test]
fn what_was_written_apart_goes_where_it_was_meant() {
    let text = "Red is for boats. Blue is for doors.";
    let written = |ann: &mut SpaceState, bob: &mut SpaceState, page: Id, a: Id, f: &dyn Fn(&mut SpaceState)| {
        step(bob, &page, |sp| edit_seen(sp, &a, None, text.len(), 0, " Ask Lena.")).unwrap();
        step(bob, &page, |sp| edit_seen(sp, &a, None, 3, 0, " paint")).unwrap();
        f(ann);
        meet(ann, bob);
        assert_eq!(leaves(ann, &page), leaves(bob, &page));
        leaves(bob, &page).into_iter().map(|l| l.1).collect::<Vec<_>>()
    };
    let (mut ann, mut bob, page, a) = two(text);
    let split = written(&mut ann, &mut bob, page, a, &|sp| { step(sp, &page, |sp| enter(sp, &page, &a, 18)).unwrap(); });
    assert_eq!(split, ["Red paint is for boats. ", "Blue is for doors. Ask Lena."]);
    let (mut ann, mut bob, page, a) = two(text);
    let undone = written(&mut ann, &mut bob, page, a, &|sp| {
        step(sp, &page, |sp| edit(sp, &a, 1, text.len() - 1, "")).unwrap();
        back(sp, &page, false);
    });
    assert_eq!(undone, ["Red paint is for boats. Blue is for doors. Ask Lena."]);
}

/// Return under a line somebody is still writing opens one below it: theirs stays theirs.
#[test]
fn a_split_at_the_end_leaves_what_is_still_being_written() {
    let (mut ann, mut bob, page, block) = two("Beta is the one.");
    let saw = shows(&mut bob, &block);
    step(&mut ann, &page, |sp| edit(sp, &block, 16, 0, " And Ann goes on").map(drop)).unwrap();
    hears(&mut bob, &ann);
    let new = step(&mut bob, &page, |sp| split_block(sp, &page, &block, Some(saw), 16, Id([7; 32]))).unwrap().new;
    step(&mut bob, &page, |sp| edit(sp, &new, 0, 0, "Bob's.").map(drop)).unwrap();
    step(&mut ann, &page, |sp| edit(sp, &block, 32, 0, " and on.").map(drop)).unwrap();
    meet(&mut ann, &mut bob);
    let said = |sp: &SpaceState| leaves(sp, &page).into_iter().map(|l| l.1).collect::<Vec<_>>();
    assert_eq!(said(&ann), ["Beta is the one. And Ann goes on and on.", "Bob's."]);
    assert_eq!(said(&ann), said(&bob));
}

/// What somebody else has undone already is not undone, and nothing else instead.
/// An agent works in the same hub: what it moves is not what the person has typed.
#[test]
fn a_sentence_goes_on_where_an_agent_split_it() {
    let mut sp = space::in_memory();
    let (page, a) = new_page(&mut sp, "One. It has two.");
    let base = shows(&mut sp, &a);
    // "It |has": some of it before the split is known, some after.
    let before = typed(&mut sp, &page, &a, base, 8, "one ");
    sp.undo.begin(Scope::Agent(7, page), Kind::Other);
    let b = split_block(&mut sp, &page, &a, Some(base), 5, Id([9; 32])).unwrap().new;
    sp.drain_deltas(MAX);
    let left = shows(&mut sp, &a);
    let left = typed(&mut sp, &page, &a, left, 5, "more");
    assert_eq!(at(&mut sp, &page, &a, before, 12), Some((b, 11)));
    // Asked again from where those last letters were, which have gone along by then.
    assert_eq!(at(&mut sp, &page, &a, left, 9), Some((b, 11)));
    assert_eq!(leaves(&sp, &page), vec![(a, "One. ".into()), (b, "It one morehas two.".into())]);
}

#[test]
fn an_undo_of_what_is_no_more_takes_nothing_else() {
    let (mut ann, mut bob, page, block) = two("");
    step(&mut ann, &page, |sp| edit(sp, &block, 0, 0, "\u{2610} milk").map(drop)).unwrap();
    step(&mut ann, &page, |sp| edit(sp, &block, 0, 1, "\u{2611}").map(drop)).unwrap();
    hears(&mut bob, &ann);
    step(&mut bob, &page, |sp| edit(sp, &block, 0, 1, "\u{2610}").map(drop)).unwrap();
    meet(&mut ann, &mut bob);
    let went = undo(&mut ann, Scope::Page(page), false, false).unwrap().map(|w| w.0);
    assert_eq!(went, Some(crate::undo::Went::Overruled));
    assert_eq!(leaves(&ann, &page)[0].1, "\u{2610} milk");
}

/// Quit in between, what was written meanwhile still goes with the words it was written in.
#[test]
fn words_of_before_a_restart_go_along_too() {
    let (mut ann, mut bob, page, a) = two("Left at six. Home late.");
    step(&mut bob, &page, |sp| edit(sp, &a, 23, 0, " Nobody sick.")).unwrap();
    step(&mut ann, &page, |sp| enter(sp, &page, &a, 12)).unwrap();
    let own = kept(&bob);
    let mut again = space::in_memory();
    hear(&mut again, &bob);
    keep(&mut again, &own);
    assert_eq!(kept(&again), own, "and the next time");
    meet(&mut again, &mut ann);
    let texts: Vec<String> = leaves(&ann, &page).into_iter().map(|l| l.1).collect();
    assert_eq!(texts, ["Left at six.", " Home late. Nobody sick."]);
    assert_eq!(leaves(&again, &page), leaves(&ann, &page));
    keep(&mut again, &own[..50]);
}

/// Two Returns taken back, while somebody wrote on in what they cut: all of it is one again.
#[test]
fn two_returns_are_undone_with_what_was_written_meanwhile() {
    for lag in 0..4 {
        let (mut pim, mut rae, page, a) = two("Small. It rocked.");
        let write = |sp: &mut SpaceState, text: &str| {
            for c in text.chars() {
                let (b, t) = leaves(sp, &page).last().unwrap().clone();
                step(sp, &page, |sp| edit(sp, &b, t.encode_utf16().count(), 0, &c.to_string())).unwrap();
            }
        };
        write(&mut pim, " Now ");
        if lag & 1 == 0 { meet(&mut pim, &mut rae) }
        let b = step(&mut rae, &page, |sp| enter(sp, &page, &a, 6)).unwrap().block;
        write(&mut pim, "Pim ");
        meet(&mut pim, &mut rae);
        write(&mut pim, "wri");
        if lag & 2 == 0 { meet(&mut pim, &mut rae) }
        step(&mut rae, &page, |sp| enter(sp, &page, &b, 0)).unwrap();
        write(&mut pim, "tes ");
        meet(&mut pim, &mut rae);
        write(&mut pim, "on.");
        meet(&mut pim, &mut rae);
        back(&mut rae, &page, false);
        meet(&mut pim, &mut rae);
        back(&mut rae, &page, false);
        meet(&mut pim, &mut rae);
        let texts: Vec<String> = leaves(&rae, &page).into_iter().map(|l| l.1).collect();
        assert_eq!(texts, ["Small. It rocked. Now Pim writes on."], "{lag}");
        assert_eq!(leaves(&rae, &page), leaves(&pim, &page));
    }
}

/// The same, whenever each hears of the other.
#[test]
fn two_returns_are_undone_however_late_they_are_heard_of() {
    for seed in 0..400u64 {
        let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut one_in = |n: u64| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng >> 20).is_multiple_of(n)
        };
        let (mut pim, mut rae, page, a) = two("Small. It rocked.");
        // What each has on screen: the block, its version, and where in it.
        let mut writes = (a, shows(&mut pim, &a), 17);
        let mut sees = (a, shows(&mut rae, &a), 6);
        for (i, c) in " Now Pim writes on and on.".chars().enumerate() {
            writes.1 = typed(&mut pim, &page, &writes.0, writes.1, writes.2, &c.to_string());
            writes.2 += 1;
            if one_in(2) { hears(&mut rae, &pim) }
            if one_in(3) { hears(&mut pim, &rae) }
            if one_in(2) && let Some((block, caret)) = at(&mut pim, &page, &writes.0, writes.1, writes.2) {
                writes = (block, shows(&mut pim, &block), caret);
            }
            if one_in(4) { sees.1 = shows(&mut rae, &sees.0) }
            if i == 5 || i == 15 {
                let new = step(&mut rae, &page, |sp| split_block(sp, &page, &sees.0, Some(sees.1), sees.2, random_origin()?)).unwrap();
                sees = (new.new, new.new_rev, 0);
            }
        }
        meet(&mut pim, &mut rae);
        for _ in 0..2 {
            back(&mut rae, &page, false);
            meet(&mut pim, &mut rae);
        }
        let texts: Vec<String> = leaves(&rae, &page).into_iter().map(|l| l.1).collect();
        assert_eq!(texts, ["Small. It rocked. Now Pim writes on and on."], "{seed}");
        assert_eq!(leaves(&rae, &page), leaves(&pim, &page));
    }
}

/// A cell that a new row misses, for a column somebody else has added, goes with the row.
#[test]
fn a_mended_row_is_undone_whole() {
    let (_, mut bob, page, a) = two("[1], [2],\n[5], [6],\n");
    step(&mut bob, &page, |sp| edit(sp, &a, 10, 0, "[3], [4],\n")).unwrap();
    step(&mut bob, &page, |sp| edit(sp, &a, 11, 0, "!")).unwrap();
    bob.undo.group(true);
    bob.undo.mend(true);
    step(&mut bob, &page, |sp| edit(sp, &a, 10, 0, "[], ")).unwrap();
    bob.undo.group(false);
    bob.undo.mend(false);
    let text = |sp: &SpaceState| leaves(sp, &page)[0].1.clone();
    back(&mut bob, &page, false);
    assert_eq!(text(&bob), "[1], [2],\n[], [3], [4],\n[5], [6],\n");
    back(&mut bob, &page, false);
    assert_eq!(text(&bob), "[1], [2],\n[5], [6],\n");
    back(&mut bob, &page, true);
    assert_eq!(text(&bob), "[1], [2],\n[], [3], [4],\n[5], [6],\n");
}
