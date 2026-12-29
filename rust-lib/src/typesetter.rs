//! The Typst documents that are open, each set by a process of its own (typeset/): the program
//! `nool-typeset`, which comes with this library.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use hashseq::Id;
use nool_typeset::process::{Line, Page, program};
use nool_typeset::{Block, Bytes, Look, Map, Mistake, Screen, Set, What, Written, formula};

use crate::foreign;
use crate::generated::nool_module_types::nool as t;

/// How soon there is an answer, with what is known by then. What is typed may wait for it: a
/// view's questions are answered one after another.
const SOON: Duration = Duration::from_millis(60);
/// And of a card, which is asked for ahead of time, and shown only when it is whole.
const CARD: Duration = Duration::from_millis(300);
/// So many are kept at hand: going back to one is quick.
const OPEN: usize = 4;
/// And so many of those that were only looked at, as a card of the canvas.
const CARDS: usize = 1;

/// A page, a block of it, and a byte in that.
type Place = (Id, usize, usize);

struct AtHand {
    page: Id,
    /// The side of the window it is on: a page on both can have two widths.
    side: usize,
    /// Only looked at so far.
    card: bool,
    set: Arc<Mutex<Page>>,
    line: Line,
}

#[derive(Default)]
pub(crate) struct Typesetter {
    /// The last one asked for first.
    pages: Mutex<Vec<AtHand>>,
    /// The formula that is written, as it last came to something.
    good: Mutex<Option<(Place, String)>>,
    /// By side.
    said: [Mutex<Said>; 2],
}

/// The last answer about a page that is written in: the next tells only what is not as it was in it.
#[derive(Default)]
pub(crate) struct Said {
    pub n: u32,
    /// Without what is in the pictures.
    pub blocks: HashMap<Id, t::KbSetBlock>,
}

impl Said {
    /// Its number. A `card` is told whole, and once.
    pub fn say(&mut self, blocks: HashMap<Id, t::KbSetBlock>, card: bool) -> u32 {
        if !card {
            *self = Said { n: self.n.wrapping_add(1), blocks };
        }
        self.n
    }
}

impl Typesetter {
    pub(crate) fn said(&self, side: usize) -> MutexGuard<'_, Said> {
        self.said[side].lock().unwrap_or_else(|p| p.into_inner())
    }

    /// `card`: not to be written in now. `files`: what the page can read, by name; `read` answers what is in one, if it is here.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn set(&self, page: Id, side: usize, card: bool, screen: &Screen, formatting: &str, blocks: &[Block], open: &HashMap<usize, HashSet<String>>, files: BTreeMap<String, Id>, read: impl Fn(&Id) -> Option<Vec<u8>>) -> Set {
        let page = self.page(page, side, card);
        let mut page = page.lock().unwrap_or_else(|p| p.into_inner());
        let held: HashMap<_, _> = std::mem::take(&mut page.files).into_values().flatten().collect();
        let file = |id: Id| Some((id.0, held.get(&id.0).cloned().or_else(|| read(&id).map(Bytes::new))?));
        page.files = files.into_iter().map(|(name, id)| (name, file(id))).collect();
        page.set(screen, formatting, blocks, open, if card { CARD } else { SOON })
    }

    /// What can be written at byte `at` of a block, or what is there.
    pub(crate) fn look(&self, page: Id, block: usize, text: &str, at: usize, what: What) -> Look {
        let line = self.pages.lock().unwrap_or_else(|p| p.into_inner()).iter().find(|p| p.page == page).map(|p| p.line.clone());
        line.map(|l| l.look(block, text, at, what)).unwrap_or_default()
    }

    /// One that was a card is opened with all that was worked out for it.
    fn page(&self, page: Id, side: usize, card: bool) -> Arc<Mutex<Page>> {
        let mut pages = self.pages.lock().unwrap_or_else(|p| p.into_inner());
        let here = |p: &AtHand| p.page == page && p.side == side;
        let mut it = match pages.iter().position(here).or_else(|| pages.iter().position(|p| p.page == page && (card || p.card))) {
            Some(i) => pages.remove(i),
            None => {
                let set = Page::new(program("nool-typeset"));
                let line = set.line();
                let set = Arc::new(Mutex::new(set));
                let held = Arc::downgrade(&set);
                set.lock().expect("just made").when_ended(move || freshen(&held));
                AtHand { page, side, card, line, set }
            }
        };
        if it.card && !card {
            (it.card, it.side) = (false, side);
        }
        let set = it.set.clone();
        pages.insert(0, it);
        let mut left = [OPEN, CARDS];
        pages.retain(|p| {
            let left = &mut left[usize::from(p.card)];
            *left = left.wrapping_sub(1);
            *left < OPEN
        });
        set
    }
}

impl Typesetter {
    /// As `set`, with the caret in the formula that begins at byte `at` of a block. While that is
    /// half written there is nothing to show of it: what it was is there until it is right again.
    pub(crate) fn write(&self, page: Id, block: usize, at: usize, blocks: &[Block], set: impl Fn(&[Block]) -> Set) -> (Set, Option<Written>) {
        let text = blocks[block].text;
        let Some(formula) = formula(text, at) else { return (set(blocks), None) };
        let with = |under: &str| {
            let written = formula.written(text, under);
            let mut blocks = blocks.to_vec();
            blocks[block].written = Some(&written.text);
            let set = set(&blocks);
            (set, written)
        };
        let whole = |set: &Set| set.0[block].mistakes.iter().all(|m| m.mended);
        if !formula.shown {
            let (first, written) = with("");
            if !whole(&first) {
                // Code may want a formula there, and no text.
                let plain = set(blocks);
                if whole(&plain) {
                    return (plain, None);
                }
            }
            return (first, Some(written));
        }
        let mut good = self.good.lock().unwrap_or_else(|p| p.into_inner());
        let (here, now) = ((page, block, at), foreign::shown(&text[formula.at.clone()]));
        let (first, written) = with(&now);
        if whole(&first) {
            *good = Some((here, now.into()));
            return (first, Some(written));
        }
        let was = good.as_ref().filter(|g| g.0 == here).map(|g| g.1.as_str());
        for under in was.into_iter().chain([""]) {
            let (mut set, written) = with(under);
            if whole(&set) {
                // It is said of what is written now.
                set.0[block].mistakes.clone_from(&first.0[block].mistakes);
                return (set, Some(written));
            }
        }
        (first, Some(written))
    }
}

/// Unless it is no longer at hand. In between, it can be asked.
fn freshen(page: &Weak<Mutex<Page>>) {
    // It has closed its door, and is about to be gone.
    std::thread::sleep(Duration::from_millis(100));
    let mut at = None;
    while let Some(page) = page.upgrade() {
        at = page.lock().unwrap_or_else(|p| p.into_inner()).freshen(at);
        drop(page);
        if at.is_none() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Lengths go in hundredths of a point.
pub(crate) fn hundredths(points: f64) -> i32 {
    (points * 100.0).round() as i32
}

/// What a block was set from: its text, or that with a formula in it `written`.
pub(crate) fn source<'a>(text: &'a str, written: Option<&'a Written>) -> (&'a str, &'a [Range<usize>]) {
    written.map_or((text, &[]), |w| (&w.text, &w.added))
}

/// The UTF-16 units of the block's text before a byte of its source.
pub(crate) fn units((text, added): (&str, &[Range<usize>])) -> impl Fn(usize) -> u32 {
    let mut before = vec![0; text.len() + 1];
    let mut n = 0;
    for (i, c) in text.char_indices() {
        before[i..i + c.len_utf8()].fill(n);
        if !added.iter().any(|a| a.contains(&i)) {
            n += c.len_utf16() as u32;
        }
    }
    before[text.len()] = n;
    move |at| before[at.min(before.len() - 1)]
}

/// The byte of `text` after so many UTF-16 units.
pub(crate) fn byte(text: &str, units: u32) -> usize {
    let mut n = 0;
    text.char_indices().find(|(_, c)| { n += c.len_utf16() as u32; n > units }).map_or(text.len(), |(i, _)| i)
}

/// Where the text of a block is in its picture, and which of the page's `files`.
pub(crate) fn map(text: (&str, &[Range<usize>]), map: &Map, files: &BTreeMap<String, Id>) -> (Vec<t::KbLine>, Vec<t::KbThing>, Vec<t::KbLink>, Vec<t::KbSay>) {
    let units = units(text);
    let lines = map.lines.iter().map(|l| t::KbLine {
        top: hundredths(l.top),
        height: hundredths(l.height),
        x: l.stops.iter().map(|s| hundredths(s.0)).collect(),
        at: l.stops.iter().map(|s| units(s.1)).collect(),
    });
    // What comes of a formula that is written is no part of the text.
    let things = map.things.iter().filter(|g| units(g.at.start) < units(g.at.end)).map(|g| t::KbThing {
        start: units(g.at.start),
        end: units(g.at.end),
        x: hundredths(g.x),
        y: hundredths(g.y),
        width: hundredths(g.width),
        height: hundredths(g.height),
    });
    let links = map.links.iter().filter_map(|l| Some(t::KbLink {
        to: match l.to.strip_prefix("file:") {
            Some(name) => format!("picture:{}", hex::encode(files.get(name)?.0)),
            None => l.to.clone(),
        },
        x: hundredths(l.x),
        y: hundredths(l.y),
        width: hundredths(l.width),
        height: hundredths(l.height),
    }));
    let says = map.says.iter().filter(|s| units(s.at.start) < units(s.at.end)).map(|s| t::KbSay { start: units(s.at.start), end: units(s.at.end), text: s.text.clone() });
    (lines.collect(), things.collect(), links.collect(), says.collect())
}

/// `mistakes` in the UTF-16 units of the block's text.
/// Each once, in the order of the text: one bracket that is missing makes many say the same.
pub(crate) fn mistakes(text: (&str, &[Range<usize>]), mut mistakes: Vec<Mistake>) -> Vec<t::KbMistake> {
    let units = units(text);
    let mut said = HashSet::new();
    mistakes.sort_by_key(|m| m.at.start);
    mistakes.retain(|m| said.insert(m.what.clone()));
    mistakes.into_iter().map(|m| t::KbMistake { start: units(m.at.start), end: units(m.at.end), what: m.what, hints: m.hints }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_equation_stays_while_it_is_half_written() {
        let (screen, long) = (Screen { width: 400.0, ink: "#000000".into(), scale: 1.0 }, Duration::from_secs(20));
        let (all, setter) = (Typesetter::default(), Mutex::new(nool_typeset::Setter::default()));
        let write = |text: &str, at: usize| {
            let blocks = [Block { text, limit: long, written: None, width: None }];
            let ((drawn, ..), written) = all.write(Id([0; 32]), 0, at, &blocks, |b| setter.lock().unwrap().set(&screen, "", b, &HashMap::new(), long));
            let has = map(source(text, written.as_ref()), &drawn[0].picture.as_ref().unwrap().map, &BTreeMap::new());
            (written.map(|w| w.text), mistakes(source(text, None), drawn[0].mistakes.clone()).len(), has)
        };
        // Its letters are where they are in the text, and what it comes to is no part of that.
        let (set, wrong, (lines, things, ..)) = write("$ x $ b", 0);
        assert_eq!((set.as_deref(), wrong), (Some("`$ x $`$ x $ b"), 0));
        assert!(things.is_empty());
        assert_eq!(lines[0].at, [0, 1, 2, 3, 4, 5]);
        let (set, wrong, _) = write("$ x al $ b", 0);
        assert_eq!((set.as_deref(), wrong), (Some("`$ x al $`$ x al $ b"), 1), "a name nobody knows is shown");
        let (set, wrong, _) = write("$ frac(x) $ b", 0);
        assert_eq!((set.as_deref(), wrong), (Some("`$ frac(x) $`$ x al $ b"), 1));
        // In a line it is only what is written.
        assert_eq!(write("a $x al$ b", 2).0.as_deref(), Some("a `$x al$` b"));
        // Nothing begins there.
        assert_eq!(write("a $x$", 0).0, None);
    }

    #[test]
    fn mistakes_are_where_the_editor_counts() {
        let m = Mistake { at: 5..6, what: String::new(), hints: Vec::new(), mended: false };
        let got = mistakes(("\u{1F9F6}#x", &[]), vec![m]);
        assert_eq!((got[0].start, got[0].end), (3, 4));
    }
}
