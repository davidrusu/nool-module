//! A page as one Typst document: the space's formatting, then the page's blocks in order, so that
//! what one block defines, sets or counts is there for the ones after it.
//!
//! The blocks are run one by one in one session (`run`), then laid out together. Each is drawn as
//! its own picture: a mark before it tells, in the document, what came of which. A block with a
//! mistake in it is left out and says what is wrong; the rest of the page goes on.
//!
//! A block is a program, and others write it: each has so long to run (`bench`), and the page is
//! set in a process of its own (`process`).

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use tiny_skia::{FilterQuality, Pixmap, PixmapPaint, Transform};
use typst::foundations::{Label, Smart, Value};
use typst::introspection::{MetadataElem, Tag};
use typst::model::Destination;
use typst::layout::{Abs, Frame, FrameItem, Point, Size};
use typst::text::{Font, FontBook};
use typst::utils::{LazyHash, PicoStr, hash128};
use typst::{Library, LibraryExt};
use typst_layout::{Page, PagedDocument};
use typst_render::RenderOptions;

mod bench;
mod defs;
mod files;
mod look;
mod map;
mod mend;
mod night;
pub mod process;
mod run;
mod says;
mod writing;
pub use defs::Row;
pub use typst::foundations::Bytes;
pub use files::{Files, Key};
pub use look::{About, Call, Look, Looker, Offer, What};
pub use says::{Says, says};
pub use writing::{Formula, Written, formula, prose};
pub use map::{Line, Link, Map, Thing};
use bench::{Bench, Wait, Work};
use files::Here;
use run::Ran;

/// How a page is to look on the screen.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Screen {
    /// The width of the text, in points.
    pub width: f64,
    /// The colour of text and lines until the page says otherwise, `#rrggbb`.
    pub ink: String,
    /// Pixels to a point.
    pub scale: f32,
}

/// A block's text, and how long it may run.
#[derive(Clone, Copy, Debug)]
pub struct Block<'a> {
    pub text: &'a str,
    pub limit: Duration,
    /// Set instead of `text`: it defines the same, so what comes after stays as it is.
    pub written: Option<&'a str>,
    /// How wide it is, in points, if not as wide as the page: it is beside another.
    pub width: Option<f64>,
}

/// What came of one block.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Drawn {
    /// How far down the page it reaches from where it starts, in points; the next starts there.
    pub height: f64,
    /// Nothing, for a block that only defines or sets.
    pub picture: Option<Picture>,
    /// What it defines, and what it changes of the blocks before it.
    pub defs: Vec<Row>,
    pub mistakes: Vec<Mistake>,
    /// How long it ran, or has been running.
    pub took: Duration,
    /// It is not known yet what comes of it.
    pub waits: bool,
    /// It is running: the names it is at, or the words.
    pub doing: Option<String>,
}

/// What comes of a page's blocks, what is wrong with the formatting, how long it is being laid out,
/// if that is all there is to wait for, and the font its text begins in, once that is known.
pub type Set = (Vec<Drawn>, Vec<Mistake>, Option<Duration>, String);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Picture {
    /// The same picture of the same text has the same name.
    pub name: u128,
    /// Where its top is from the block's, in points: letters reach out of their lines.
    pub top: f64,
    pub width: f64,
    pub height: f64,
    pub png: Arc<Vec<u8>>,
    /// Where the block's text is in it, from the block's top.
    pub map: Arc<Map>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Mistake {
    /// Where in the block's text, in bytes.
    pub at: Range<usize>,
    pub what: String,
    pub hints: Vec<String>,
    /// It is known what is meant, but for a word: all but that is shown.
    pub mended: bool,
}

/// How much is drawn around a block.
const ROOM: f64 = 12.0;

/// What the marks between blocks are labelled.
fn mark() -> Label {
    Label::new(PicoStr::intern("nool-block")).expect("not empty")
}

static LIBRARY: LazyLock<LazyHash<Library>> = LazyLock::new(|| LazyHash::new(Library::default()));
static FONTS: LazyLock<(LazyHash<FontBook>, Vec<Font>)> = LazyLock::new(|| {
    let fonts: Vec<Font> = typst_assets::fonts().flat_map(|data| Font::iter(Bytes::new(data))).collect();
    (LazyHash::new(FontBook::from_fonts(&fonts)), fonts)
});

/// What is known to fail, by what was at it and how long that may take: what is wrong, and how
/// long it ran.
pub type Failed = HashMap<u128, (String, Duration)>;

/// Sets a page, and keeps what it can use again.
pub struct Setter {
    /// Not tried again.
    failed: Failed,
    /// The files there are to read.
    files: Arc<Files>,
    /// Told what is started, by its name in `failed`.
    at: fn(u128),
    /// The parts of the page that have run: the ink, the formatting, the paper, then the blocks.
    parts: Vec<Arc<Ran>>,
    /// The last formatting that could be read: a page keeps it while the next is being written.
    formatting: String,
    /// And those that are on it no more, or not yet again.
    spare: Vec<Arc<Ran>>,
    /// The part after them, by its name.
    running: Option<(u128, usize, Work<Ran>)>,
    doing: Arc<Mutex<String>>,
    laying: Option<(Of, Work<Laid>)>,
    laid: Option<(Of, Laid)>,
    run_bench: Bench,
    lay_bench: Bench,
    seen: Arc<Mutex<look::Seen>>,
}

impl Default for Setter {
    fn default() -> Self {
        let (run_bench, lay_bench, seen) = Default::default();
        Setter { failed: Failed::new(), files: Default::default(), at: |_| {}, parts: Vec::new(), formatting: String::new(), spare: Vec::new(), running: None, doing: Default::default(), laying: None, laid: None, run_bench, lay_bench, seen }
    }
}

/// What a page was laid out of, with how wide each block is that is not as wide as the page.
type Of = (Screen, Vec<Arc<Ran>>, Arc<Files>, Vec<Option<f64>>);

fn same(a: &Of, b: &Of) -> bool {
    a.0 == b.0 && a.3 == b.3 && Arc::ptr_eq(&a.2, &b.2) && a.1.len() == b.1.len() && a.1.iter().zip(&b.1).all(|(a, b)| Arc::ptr_eq(a, b))
}

/// A page laid out and drawn: its blocks, with what is only wrong when they are shown, by part.
struct Laid {
    blocks: Vec<Drawn>,
    wrong: Vec<Vec<Mistake>>,
    /// The pictures, by what they were drawn from, which knows where in the text it is from: the
    /// same picture can be under two.
    pictures: Pictures,
    document: Option<Arc<PagedDocument>>,
}

type Pictures = HashMap<u128, Picture>;

/// The number of the first block among the parts.
const BLOCKS: usize = 3;
/// How long the formatting may run, and how long it may take to lay the page out.
const LIMIT: Duration = Duration::from_secs(10);

/// For less than this a page is not shown in part.
const SLOW: Duration = Duration::from_millis(300);

impl Setter {
    /// To be asked about the page, from anywhere.
    pub fn looker(&self) -> Looker {
        Looker { seen: self.seen.clone(), ..Looker::default() }
    }

    /// As far as is known `soon`: to be asked again while a block `waits`. `open`: the paths of the rows to open, by block.
    pub fn set(&mut self, screen: &Screen, formatting: &str, blocks: &[Block], open: &HashMap<usize, HashSet<String>>, soon: Duration) -> Set {
        let asked = Instant::now();
        let Screen { width, ink, .. } = screen;
        let ink = format!("#set text(fill: rgb(\"{ink}\"))\n#set line(stroke: rgb(\"{ink}\"))\n#set table(stroke: 0.5pt + rgb(\"{ink}\"))\n#show link: it => if type(it.dest) in (str, label) {{ underline(it) }} else {{ it }}\n\
             #set scale(reflow: true)\n#set rotate(reflow: true)\n\
             #show table.cell.where(body: []): it => box(width: 1em + 10pt, height: 0.65em + 10pt)\n\
             #show outline.entry: it => link(it.element.location(), it.indented(it.prefix(), it.body()))\n\
             #show list: it => {{\n\
               let boxed(c) = if c.has(\"text\") {{ c.text.starts-with(regex(\"[☐☑]\")) }} else if c.has(\"children\") {{ c.children.len() > 0 and boxed(c.children.first()) }} else {{ c.has(\"child\") and boxed(c.child) }}\n\
               if it.body-indent == 0pt or not it.children.all(c => boxed(c.body)) {{ it }} else {{\n\
                 list(marker: [], body-indent: 0pt, tight: it.tight, ..it.children.map(c => list.item({{ set list(indent: 1.25em); set enum(indent: 1.25em); c.body }})))\n\
               }}\n\
             }}");
        // One long page as wide as the screen has room for, whatever paper it is for.
        let paper = format!(
            "#set page(width: {width}pt, height: auto, margin: 0pt, columns: 1, fill: none, numbering: none, header: none, \
             footer: none, background: none, foreground: none)"
        );
        let unread = Ran::unread_in(formatting);
        if unread.is_empty() || self.formatting.is_empty() {
            self.formatting = formatting.into();
        }
        let kept = self.formatting != formatting;
        let formatting = if self.formatting.trim().is_empty() { "//".into() } else { self.formatting.clone() };
        let own = [&*ink, &*formatting, &*paper].map(|text| Block { text, limit: LIMIT, written: None, width: None });
        let texts: Vec<Block> = own.into_iter().chain(blocks.iter().copied()).collect();
        self.run(&texts, asked + soon);
        let all = self.parts.len() == texts.len();
        let mut drawn = vec![Drawn { waits: true, ..Drawn::default() }; blocks.len()];
        let mut wrong = vec![Vec::new(); BLOCKS];
        // The blocks that have run are shown while the next one does, if that takes its time.
        let slow = self.running.as_ref().is_some_and(|r| r.2.took() >= SLOW);
        if self.parts.len() >= BLOCKS && (all || slow) && let Some(laid) = self.lay(screen, blocks[..self.parts.len() - BLOCKS].iter().map(|b| b.width).collect(), (asked + soon).max(Instant::now() + soon / 2)) {
            for (i, block) in laid.blocks.iter().enumerate() {
                let mistakes = &laid.wrong[BLOCKS + i];
                // It may be of a block that is not there yet.
                if all || mistakes.is_empty() {
                    drawn[i] = Drawn { mistakes: mistakes.clone(), ..block.clone() };
                }
            }
            if all {
                wrong = laid.wrong[..BLOCKS].to_vec();
            }
        }
        let document = self.laid.as_ref().and_then(|l| l.1.document.as_ref());
        self.seen.lock().unwrap_or_else(|p| p.into_inner()).see(texts.len(), &self.parts, &self.files, document);
        let none = HashSet::new();
        for (i, part) in self.parts.iter().enumerate() {
            let Some(b) = i.checked_sub(BLOCKS) else {
                wrong[i].extend(part.mistakes.iter().cloned());
                continue;
            };
            if !Arc::ptr_eq(&part.scope, &self.parts[i - 1].scope) {
                drawn[b].defs = defs::rows(&part.scope, &self.parts[i - 1].scope, open.get(&b).unwrap_or(&none));
            }
            drawn[b].mistakes.extend(part.mistakes.iter().cloned());
            drawn[b].took = part.took;
        }
        if let Some(next) = drawn.get_mut(self.parts.len().saturating_sub(BLOCKS)) {
            next.took = self.running.as_ref().map_or(Duration::ZERO, |r| r.2.took());
            next.doing = Some(self.doing.lock().unwrap_or_else(|p| p.into_inner()).clone());
        }
        if kept {
            wrong[1] = unread;
        }
        let laying = self.laying.as_ref().filter(|_| all).map(|l| l.1.took());
        let font = if self.parts.len() >= BLOCKS { run::font(&self.parts) } else { String::new() };
        (drawn, wrong.concat(), laying, font)
    }

    /// Runs what has not run, until it is time. What has is used wherever it is now, as long as what
    /// is defined before it is the same.
    fn run(&mut self, texts: &[Block], until: Instant) {
        self.spare.append(&mut self.parts);
        let mut had: HashMap<u128, Vec<Arc<Ran>>> = HashMap::new();
        for part in std::mem::take(&mut self.spare).into_iter().rev() {
            had.entry(part.key).or_default().push(part);
        }
        let mut taken: HashSet<usize> = had.values().flatten().map(|part| part.slot).chain(self.running.as_ref().map(|r| r.1)).collect();
        let mut slots = 0..;
        let mut before = run::Before::default();
        for &Block { text, limit, written, .. } in texts {
            let text = written.unwrap_or(text);
            let key = hash128(&(before.1, text));
            let same = had.get_mut(&key).and_then(|had| Some(had.remove(had.iter().rposition(|part| part.is(limit, &self.files))?)));
            let part = match same {
                Some(part) => part,
                None => {
                    let slot = slots.find(|n| taken.insert(*n)).expect("there is always another");
                    match self.run_one(slot, text, key, limit, &before, until) {
                        Some(part) => Arc::new(part),
                        None => {
                            self.spare = had.into_values().flatten().collect();
                            return;
                        }
                    }
                }
            };
            before = (part.scope.clone(), part.after);
            self.parts.push(part);
        }
        if self.running.take().is_some() {
            self.run_bench.leave();
        }
    }

    /// Nothing, if it is not done in time.
    fn run_one(&mut self, slot: usize, text: &str, key: u128, limit: Duration, before: &run::Before, until: Instant) -> Option<Ran> {
        let tried = hash128(&(key, limit));
        if self.running.take_if(|r| r.0 != key).is_some() {
            self.run_bench.leave();
        }
        if !self.failed.contains_key(&tried) {
            let (_, slot, work) = self.running.take().unwrap_or_else(|| {
                (self.at)(tried);
                let (own, before) = (text.to_string(), before.clone());
                // Its own, as one that is given up on may go on.
                self.doing = Default::default();
                let (doing, here) = (self.doing.clone(), Here::new(&self.files));
                (key, slot, self.run_bench.start(move || Ran::new(slot, &own, key, &before, &doing, &here)))
            });
            let what = match work.wait(until.min(work.since + limit)) {
                Wait::Done(ran) => return Some(ran),
                Wait::Never => "Typst broke down on this".into(),
                Wait::NotYet if work.took() >= limit => format!("takes longer than {} s", limit.as_secs()),
                Wait::NotYet => {
                    self.running = Some((key, slot, work));
                    return None;
                }
            };
            self.run_bench.leave();
            self.failed.insert(tried, (what, work.took().min(limit)));
        }
        Some(Ran::failed(slot, text, key, before, limit, self.failed[&tried].clone()))
    }

    /// The parts there are, laid out, if they are in time.
    fn lay(&mut self, screen: &Screen, widths: Vec<Option<f64>>, until: Instant) -> Option<&Laid> {
        let of = (screen.clone(), self.parts.clone(), self.files.clone(), widths);
        while self.laid.as_ref().is_none_or(|(l, _)| !same(l, &of)) {
            let (was, work) = match self.laying.take() {
                Some(laying) => laying,
                None => {
                    let tried = tried(&of);
                    if let Some((what, _)) = self.failed.get(&tried) {
                        self.laid = Some((of.clone(), Laid::failed(&of, what)));
                        break;
                    }
                    // (With a block that still runs beside it, it is that one to blame if it breaks down.)
                    if self.running.is_none() {
                        (self.at)(tried);
                    }
                    let ((screen, parts, files, widths), (pictures, was)) = (of.clone(), self.laid.as_ref().map(|l| (l.1.pictures.clone(), l.1.document.clone())).unwrap_or_default());
                    (of.clone(), self.lay_bench.start(move || Laid::new(&screen, &parts, &widths, &files, pictures, was)))
                }
            };
            let what = match work.wait(until.min(work.since + LIMIT)) {
                Wait::Done(laid) => {
                    self.laid = Some((was, laid));
                    continue;
                }
                Wait::Never => "Typst broke down on this page",
                Wait::NotYet if work.took() >= LIMIT => "the page takes too long to lay out",
                Wait::NotYet => {
                    self.laying = Some((was, work));
                    return None;
                }
            };
            self.lay_bench.leave();
            self.failed.insert(tried(&was), (what.into(), LIMIT));
        }
        self.laid.as_ref().map(|l| &l.1)
    }
}

/// Names the laying out of a page in `failed`.
fn tried((screen, parts, _, widths): &Of) -> u128 {
    let widths: Vec<_> = widths.iter().map(|w| w.map(f64::to_bits)).collect();
    hash128(&(widths, screen.width.to_bits(), &screen.ink, screen.scale.to_bits(), parts.iter().map(|p| (p.key, p.mistakes.is_empty())).collect::<Vec<_>>()))
}

impl Laid {
    fn failed((_, parts, ..): &Of, what: &str) -> Self {
        let mut wrong = vec![Vec::new(); parts.len()];
        wrong[0].push(Mistake { at: 0..0, what: what.into(), hints: Vec::new(), mended: false });
        Laid { blocks: vec![Drawn::default(); parts.len() - BLOCKS], wrong, pictures: HashMap::new(), document: None }
    }

    fn new(screen: &Screen, parts: &[Arc<Ran>], widths: &[Option<f64>], files: &Arc<Files>, pictures: Pictures, was: Option<Arc<PagedDocument>>) -> Self {
        let n = parts.len() - BLOCKS;
        let mut parts = parts.to_vec();
        let (page, wrong) = run::lay(&mut parts, widths, &Here::new(files), was.as_deref());
        let mut laid = Laid { blocks: vec![Drawn::default(); n], wrong, pictures, document: page.map(Arc::new) };
        if let Some(page) = laid.document.clone() {
            laid.draw(&page, &parts, widths, screen);
        }
        // What took long is still known after some sentences elsewhere on the page.
        static SETS: AtomicUsize = AtomicUsize::new(0);
        if SETS.fetch_add(1, Ordering::Relaxed) % 10 == 9 {
            typst::comemo::evict(20);
        }
        laid
    }

    fn draw(&mut self, page: &PagedDocument, parts: &[Arc<Ran>], widths: &[Option<f64>], screen: &Screen) {
        let n = self.blocks.len();
        let slots = parts[BLOCKS..].iter().enumerate().map(|(i, part)| (part.slot as i64, i)).collect();
        let mut cut = Cut { slots, parts: vec![Vec::new(); n], ends: vec![(None, Abs::zero()); n], at: None };
        let mut down = Abs::zero();
        let mut tops = Vec::new();
        for p in page.pages() {
            tops.push(down);
            cut.walk(&p.frame, Point::with_y(down));
            down += p.frame.height();
        }
        let place = |to: &Destination| {
            let at = match to {
                Destination::Position(at) => *at,
                Destination::Location(it) => page.introspector().position(*it)?,
                Destination::Url(_) => return None,
            };
            Some(*tops.get(at.page.get() - 1)? + at.point.y)
        };
        let mut next = down;
        let mut frames = Vec::new();
        for i in (0..n).rev() {
            let (top, bottom) = (cut.ends[i].0.unwrap_or(next).min(next), cut.ends[i].1);
            self.blocks[i].height = (next - top).to_pt();
            next = top;
            if cut.parts[i].is_empty() {
                continue;
            }
            let room = Abs::pt(ROOM);
            let mut frame = Frame::hard(Size::new(Abs::pt(widths[i].unwrap_or(screen.width)), even((bottom - top).max(Abs::zero()))) + Size::splat(room * 2.0));
            for (at, item) in cut.parts[i].drain(..) {
                frame.push(Point::new(at.x, even(at.y - top)) + Point::splat(room), item);
            }
            frames.push((i, frame));
        }
        let dark = night::dark(&screen.ink);
        let pictures: Vec<_> = frames.into_par_iter().map(|(i, frame)| {
            let part = &parts[BLOCKS + i];
            let from = hash128(&(&frame, screen.scale.to_bits(), dark, part.text()));
            let mut picture = self.pictures.get(&from).cloned().unwrap_or_else(|| picture(&frame, from, screen.scale, dark, part, &place));
            // Where a link in the page goes depends on the rest of it.
            if picture.map.links.iter().any(|l| l.to.starts_with("y:")) {
                picture.map = Arc::new(read(&frame, part, &place));
                picture.name = hash128(&(from, format!("{:?}", picture.map.links)));
            }
            (i, from, picture)
        }).collect();
        self.pictures = pictures.iter().map(|(_, from, picture)| (*from, picture.clone())).collect();
        for (i, _, picture) in pictures {
            self.blocks[i].picture = Some(picture);
        }
    }
}

/// Without what adding up lengths on the way down a page makes of the last digits: a block looks
/// the same wherever it is.
fn even(length: Abs) -> Abs {
    Abs::pt((length.to_pt() * 1024.0).round() / 1024.0)
}

fn picture(frame: &Frame, name: u128, scale: f32, dark: bool, part: &Ran, down: &dyn Fn(&Destination) -> Option<Abs>) -> Picture {
    let png = drawn(if dark { night::turned(frame.clone()) } else { frame.clone() }, scale);
    Picture { name, top: -ROOM, width: frame.width().to_pt(), height: frame.height().to_pt(), png: Arc::new(png), map: Arc::new(read(frame, part, down)) }
}

/// Basecamp shows no picture with more pixels to a side.
const SIDE: f64 = 4095.0;

fn drawn(frame: Frame, scale: f32) -> Vec<u8> {
    // Of a very long block it is better to see less finely than nothing.
    let scale = f64::from(scale).min(SIDE / frame.width().max(frame.height()).to_pt().max(1.0));
    let page = Page { frame, bleed: Default::default(), fill: Smart::Custom(None), numbering: None, supplement: Default::default(), number: 1 };
    let opts = RenderOptions { pixel_per_pt: scale.into(), ..Default::default() };
    encoded(typst_render::render(&page, &opts)).unwrap_or_default()
}

/// Where the text of `part` is in its picture.
fn read(frame: &Frame, part: &Ran, down: &dyn Fn(&Destination) -> Option<Abs>) -> Map {
    let items: Vec<_> = frame.items().map(|(at, item)| (*at - Point::splat(Abs::pt(ROOM)), item.clone())).collect();
    part.back(map::read(&part.source, &items, down))
}

/// A page's pictures on paper, `width` points wide, as sheets no higher than `high` pixels. A
/// block is cut only when it is higher than that by itself. With each, the first block on it.
pub fn sheets(blocks: &[Drawn], width: f64, scale: f32, high: u32) -> Vec<(usize, Vec<u8>)> {
    let pixels = |points: f64| (points * f64::from(scale)).round() as i32;
    let wide = pixels(width + 2.0 * ROOM).max(1) as u32;
    let high = high.max(1);
    let mut sheets: Vec<(usize, Pixmap, i32)> = Vec::new();
    for (i, b) in blocks.iter().enumerate() {
        let Some((p, drawn)) = b.picture.as_ref().and_then(|p| Some((p, Pixmap::decode_png(&p.png).ok()?))) else { continue };
        let tall = pixels(b.height.max(p.top + p.height));
        if sheets.last().is_none_or(|(_, s, y)| *y + tall > s.height() as i32) {
            let Some(mut paper) = Pixmap::new(wide, high.max((tall + 2 * pixels(ROOM)) as u32).min(high * 4)) else { continue };
            paper.fill(tiny_skia::Color::WHITE);
            sheets.push((i, paper, pixels(ROOM)));
        }
        let Some((_, paper, y)) = sheets.last_mut() else { continue };
        let left = (paper.width() as i32 - pixels(p.width)).max(0) / 2;
        lay(paper, p, &drawn, (left, *y + pixels(p.top)), scale);
        *y += pixels(b.height);
    }
    let cut = |(first, paper, y): (usize, Pixmap, i32)| {
        let end = ((y + pixels(ROOM)).max(1) as u32).min(paper.height());
        paper.clone_rect(tiny_skia::IntRect::from_xywh(0, 0, paper.width(), end)?).and_then(|p| Some((first, encoded(p).ok()?)))
    };
    sheets.into_iter().filter_map(cut).collect()
}

/// Puts a block's picture on paper, `top` pixels down and in the middle.
fn lay(paper: &mut Pixmap, p: &Picture, drawn: &Pixmap, (left, top): (i32, i32), scale: f32) {
    let by = (p.width * f64::from(scale) / f64::from(drawn.width())) as f32;
    // Whole pixels, that letters stay sharp.
    let (by, how) = if (by - 1.0).abs() < 0.01 { (1.0, FilterQuality::Nearest) } else { (by, FilterQuality::Bilinear) };
    let at = Transform::from_row(by, 0.0, 0.0, by, left as f32, top as f32);
    paper.draw_pixmap(0, 0, drawn.as_ref(), &PixmapPaint { quality: how, ..Default::default() }, at, None);
}

/// Where the blocks of a page are on it, across and down. `within`: the place of each on the page,
/// in the row that is there, in the column of that and so on; `between` two columns is so much.
pub fn places(blocks: &[Drawn], within: &[&[usize]], width: f64, between: f64) -> Vec<(f64, f64)> {
    fn go(of: &[(&Drawn, &[usize])], depth: usize, (x, y): (f64, f64), width: f64, between: f64, out: &mut Vec<(f64, f64)>) -> f64 {
        let groups: Vec<_> = of.chunk_by(|a, b| a.1.get(depth) == b.1.get(depth)).collect();
        let row = depth % 2 == 1;
        let each = if row { (width - between * (groups.len() as f64 - 1.0)) / groups.len() as f64 } else { width };
        let mut end = y;
        for (i, g) in groups.into_iter().enumerate() {
            let at = if row { (x + i as f64 * (each + between), y) } else { (x, end) };
            let to = if g[0].1.len() > depth + 1 {
                go(g, depth + 1, at, each, between, out)
            } else {
                out.push(at);
                at.1 + g[0].0.height
            };
            end = end.max(to);
        }
        end
    }
    let mut out = Vec::new();
    go(&blocks.iter().zip(within.iter().copied()).collect::<Vec<_>>(), 0, (0.0, 0.0), width, between, &mut out);
    out
}

/// The top of a page as one picture, `high` points of it, with its blocks at these `places`.
pub fn face(blocks: &[Drawn], places: &[(f64, f64)], scale: f32, high: f64) -> Option<Picture> {
    let seen: Vec<_> = blocks.iter().zip(places).filter(|(_, at)| at.1 < high).filter_map(|(b, (x, y))| b.picture.as_ref().map(|p| (x + p.top, y + p.top, p))).collect();
    // There is as much around a block on its left as above it.
    let left = seen.iter().map(|s| s.0).fold(f64::INFINITY, f64::min);
    let top = seen.iter().map(|s| s.1).fold(f64::INFINITY, f64::min).min(0.0);
    let end = seen.iter().map(|(_, y, p)| y + p.height).fold(0.0, f64::max).min(high);
    let width = seen.iter().map(|(x, _, p)| x - left + p.width).fold(0.0, f64::max);
    let pixels = |points: f64| (points * f64::from(scale)).round() as i32;
    let mut paper = Pixmap::new(pixels(width).max(1) as u32, pixels(end - top).max(1) as u32)?;
    for (x, y, p) in &seen {
        if let Ok(drawn) = Pixmap::decode_png(&p.png) {
            lay(&mut paper, p, &drawn, (pixels(x - left), pixels(y - top)), scale);
        }
    }
    Some(Picture { name: seen.first()?.2.name, top, width, height: end - top, png: Arc::new(encoded(paper).ok()?), map: Arc::default() })
}

/// Quickly, rather than small: it is made anew for every letter written.
fn encoded(drawn: Pixmap) -> Result<Vec<u8>, png::EncodingError> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, drawn.width(), drawn.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    encoder.write_header()?.write_image_data(&drawn.take_demultiplied())?;
    Ok(out)
}

/// The document cut at the marks.
struct Cut {
    /// Which block has the mark.
    slots: HashMap<i64, usize>,
    parts: Vec<Vec<(Point, FrameItem)>>,
    /// Where each block starts and ends.
    ends: Vec<(Option<Abs>, Abs)>,
    at: Option<usize>,
}

impl Cut {
    fn walk(&mut self, frame: &Frame, by: Point) {
        for (at, item) in frame.items() {
            let at = *at + by;
            match item {
                FrameItem::Tag(Tag::Start(c, _)) => {
                    if c.label() == Some(mark())
                        && let Some(Value::Int(i)) = c.to_packed::<MetadataElem>().map(|m| m.value.clone())
                    {
                        self.at = self.slots.get(&i).copied();
                    }
                }
                FrameItem::Tag(_) => {}
                FrameItem::Group(g) if marked(&g.frame) && g.clip.is_none() && g.transform.is_only_translate() => {
                    self.walk(&g.frame, at + Point::new(g.transform.tx, g.transform.ty));
                }
                _ => {
                    let Some(i) = self.at else { continue };
                    let (up, down) = match item {
                        FrameItem::Text(t) => (t.size * 0.7, Abs::zero()),
                        // As it is once it is scaled, or turned.
                        FrameItem::Group(g) => {
                            let (w, h) = (g.frame.width(), g.frame.height());
                            let ys = [Point::zero(), Point::with_x(w), Point::with_y(h), Point::new(w, h)].map(|p| p.transform(g.transform).y);
                            (-ys.into_iter().fold(ys[0], Abs::min), ys.into_iter().fold(ys[0], Abs::max))
                        }
                        FrameItem::Shape(s, _) => (Abs::zero(), s.bbox(true).size().y),
                        FrameItem::Image(_, size, _) | FrameItem::Link(_, size) => (Abs::zero(), size.y),
                        FrameItem::Tag(_) => (Abs::zero(), Abs::zero()),
                    };
                    let (top, bottom) = &mut self.ends[i];
                    *top = Some(top.map_or(at.y - up, |t| t.min(at.y - up)));
                    *bottom = (*bottom).max(at.y + down);
                    self.parts[i].push((at, item.clone()));
                }
            }
        }
    }
}

/// Whether a mark is somewhere in it.
fn marked(frame: &Frame) -> bool {
    frame.items().any(|(_, item)| match item {
        FrameItem::Tag(Tag::Start(c, _)) => c.label() == Some(mark()),
        FrameItem::Group(g) => marked(&g.frame),
        _ => false,
    })
}

#[cfg(test)]
mod tests;
