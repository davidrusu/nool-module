//! Where a block's source is in its picture: the letters that can be written between, line by line,
//! and what else is drawn, which is written as code.

use std::ops::Range;

use serde::{Deserialize, Serialize};
use typst::layout::{Abs, Frame, FrameItem, Point, Rect, Size, Transform};
use typst::model::Destination;
use typst::syntax::{ast, LinkedNode, Source, Span, SyntaxKind};
use typst::text::TextItem;

/// Of a block, in points from its top left and in bytes of its text.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Map {
    pub lines: Vec<Line>,
    pub things: Vec<Thing>,
    pub says: Vec<Say>,
    pub links: Vec<Link>,
}

/// Letters on one baseline.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Line {
    pub top: f64,
    pub height: f64,
    /// Where the caret can be: how far in, and before what of the text. In the order they are drawn;
    /// two at one place have something between them that is not drawn, like the star of bold text.
    pub stops: Vec<(f64, usize)>,
}

/// Something that code makes, or a formula: what of the text that is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Thing {
    pub at: Range<usize>,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// What code or a reference comes to in words, to be copied: a line for each on the page, with tabs
/// between what stands apart.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Say {
    pub at: Range<usize>,
    pub text: String,
}

/// What goes to an address when it is clicked.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Link {
    /// An address, `y:` and how far down the page, in points, or `file:` and the name of the
    /// picture that is there.
    pub to: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Between the parts of a formula there is less room than this, and more between two lines, in points.
const NEAR: f64 = 2.0;
/// The most a thing says, in bytes.
const SAYS: usize = 50_000;

/// What of a source a span is.
enum Of {
    /// A stretch of letters.
    Letters(Range<usize>),
    Code(Range<usize>),
}

struct Reader<'a> {
    source: &'a Source,
    down: &'a dyn Fn(&Destination) -> Option<Abs>,
    map: Map,
    /// The last span, what it is, and how far its letters were read: a rule may cut a text up, and
    /// each piece then counts from its own start.
    last: Option<(Span, Of, usize)>,
    /// Where something ends that is written nowhere, as the bullet of an item is.
    bare: Vec<(Point, Abs)>,
    /// Not all of what is drawn now is seen.
    cut: bool,
    /// What code of other blocks draws, as a plot by the function for it.
    others: Option<Rect>,
    /// Code that has lines to itself and is all that shows something: what it draws is one thing,
    /// also a table of which only the rules between its rows are drawn.
    alone: Option<Range<usize>>,
    /// Where references are drawn, a piece for each line that one goes over.
    refs: Vec<(Destination, Point, Size)>,
    /// What is drawn, piece by piece.
    said: Vec<Said>,
    /// And what is written nowhere, as "Figure 1" is.
    loose: Vec<Said>,
}

/// Letters: where they begin and end, and how large they are.
struct Said {
    /// Nothing, if it is of other blocks.
    of: Option<Range<usize>>,
    at: Point,
    to: Abs,
    size: Abs,
    text: String,
}

fn put(said: &mut Vec<Said>, of: Option<Range<usize>>, at: Point, to: Abs, size: Abs, letters: &str) {
    match said.last_mut() {
        Some(s) if s.of == of && s.at.y == at.y && (at.x - s.to).to_pt().abs() < 0.01 => {
            s.text.push_str(letters);
            s.to = to;
        }
        _ => said.push(Said { of, at, to, size, text: letters.into() }),
    }
}

/// All of it together, as one reads it.
fn says<'a>(said: impl Iterator<Item = &'a Said>) -> String {
    let mut said: Vec<_> = said.collect();
    said.sort_by(|a, b| a.at.y.to_pt().total_cmp(&b.at.y.to_pt()));
    let (mut lines, mut out) = (Vec::<Vec<&Said>>::new(), String::new());
    for s in said {
        match lines.last_mut() {
            Some(line) if (s.at.y - line[0].at.y).to_pt() < NEAR => line.push(s),
            _ => lines.push(vec![s]),
        }
    }
    for line in &mut lines {
        line.sort_by(|a, b| a.at.x.to_pt().total_cmp(&b.at.x.to_pt()));
        let mut end = None;
        for s in line {
            let gap = end.map_or(0.0, |to: Abs| (s.at.x - to) / s.size);
            out.push_str(if gap > 0.6 { "\t" } else if gap > 0.12 { " " } else { "" });
            out.push_str(&s.text);
            end = Some(s.to);
        }
        out.truncate(out.trim_end().len());
        out.push('\n');
        if out.len() > SAYS {
            break;
        }
    }
    out.truncate(out.trim_end().len());
    out
}

/// Of a block's items, placed from its top left. `down`: how far down the page a place in it is.
pub(crate) fn read(source: &Source, items: &[(Point, FrameItem)], down: &dyn Fn(&Destination) -> Option<Abs>) -> Map {
    let alone = only_code(source).filter(|r| {
        let (before, after) = (&source.text()[..r.start], &source.text()[r.end..]);
        before.trim_end_matches(' ').chars().next_back().is_none_or(|c| c == '\n') && without_label(after).chars().next().is_none_or(|c| c == '\n')
    });
    let mut reader = Reader { alone, source, down, map: Map::default(), last: None, bare: Vec::new(), cut: false, others: None, refs: Vec::new(), said: Vec::new(), loose: Vec::new() };
    items.iter().for_each(|(at, item)| reader.item(*at, item));
    reader.references();
    // An item with nothing in it yet is but its bullet: the caret goes after that.
    let on = |lines: &[Line], y: Abs| lines.iter().any(|l| (l.top + l.height * 0.8 - y.to_pt()).abs() < 1.0);
    let bare: Vec<_> = reader.bare.iter().filter(|b| !on(&reader.map.lines, b.0.y)).collect();
    let mut ends = source.text().split_inclusive('\n').scan(0, |at, line| {
        *at += line.len();
        let text = line.trim_end_matches('\n');
        Some((text.trim(), *at - line.len() + text.len()))
    });
    for (at, size) in bare {
        let empty = |t: &str| !t.is_empty() && t.bytes().all(|b| b == b'=') || t == "-" || t == "+" || t.strip_suffix('.').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        let Some((_, end)) = ends.find(|(text, _)| empty(text)) else { break };
        reader.map.lines.push(Line { top: (at.y - *size * 0.8).to_pt(), height: size.to_pt(), stops: vec![((at.x + *size * 0.5).to_pt(), end)] });
    }
    let (mut map, said) = (reader.map, reader.said);
    // That is the one piece of code here that can have asked for it. Behind what is told apart in it.
    if let (Some(r), Some(at)) = (reader.others, only_code(source)) {
        let size = r.size();
        map.things.push(Thing { at, x: r.min.x.to_pt(), y: r.min.y.to_pt(), width: size.x.to_pt(), height: size.y.to_pt()});
    }
    let only = only_code(source);
    for t in &map.things {
        if map.says.iter().all(|s| s.at != t.at) {
            let text = says(said.iter().filter(|s| s.of.as_ref().or(only.as_ref()).is_some_and(|of| t.at.start <= of.start && of.end <= t.at.end)));
            map.says.push(Say { at: t.at.clone(), text });
        }
    }
    map.says.retain(|s| !s.text.is_empty());
    map.lines.sort_by(|a, b| a.top.total_cmp(&b.top));
    map
}

/// What is behind a label that `text` begins with.
fn without_label(text: &str) -> &str {
    let text = text.trim_start_matches(' ');
    text.strip_prefix('<').and_then(|t| t.split_once('>')).filter(|(name, _)| !name.contains(char::is_whitespace)).map_or(text, |(_, rest)| rest.trim_start_matches(' '))
}

/// The code in the text that shows something, if it is one piece.
fn only_code(source: &Source) -> Option<Range<usize>> {
    let text = LinkedNode::new(source.root());
    let mut all = text.children().filter(|n| {
        n.cast::<ast::Expr>().is_some_and(|e| e.hash())
            && !matches!(n.kind(), SyntaxKind::LetBinding | SyntaxKind::SetRule | SyntaxKind::ShowRule | SyntaxKind::ModuleImport)
    });
    let one = all.next().filter(|_| all.next().is_none())?.range();
    Some(one.start - 1..one.end)
}

impl Reader<'_> {
    /// True if `span` is of another source, and what is there is taken as such.
    fn other(&mut self, span: Span, min: Point, max: Point) -> bool {
        let other = span.id().is_some_and(|id| id != self.source.id());
        if other {
            self.around(min, max);
        }
        other
    }

    fn around(&mut self, min: Point, max: Point) {
        let r = self.others.get_or_insert(Rect::new(min, max));
        (r.min, r.max) = (r.min.min(min), r.max.max(max));
    }

    /// What is turned or scaled has no letters to write between: it is all taken as one.
    fn turned(&mut self, by: Transform, frame: &Frame) {
        for (at, item) in frame.items() {
            let by = by.pre_concat(Transform::translate(at.x, at.y));
            let (min, max) = match item {
                FrameItem::Group(g) => {
                    self.turned(by.pre_concat(g.transform), &g.frame);
                    continue;
                }
                FrameItem::Shape(s, _) => { let b = s.bbox(true); (b.min, b.max) }
                FrameItem::Text(t) => (Point::with_y(-t.size * 0.8), Point::new(t.width(), t.size * 0.2)),
                FrameItem::Image(_, size, _) => (Point::zero(), size.to_point()),
                _ => continue,
            };
            for corner in [min, max, Point::new(min.x, max.y), Point::new(max.x, min.y)] {
                let to = corner.transform(by);
                self.around(to, to);
            }
        }
    }

    fn frame(&mut self, by: Point, frame: &Frame) {
        frame.items().for_each(|(at, item)| self.item(by + *at, item));
    }

    fn item(&mut self, at: Point, item: &FrameItem) {
        match item {
            FrameItem::Text(text) => self.text(at, text),
            FrameItem::Group(g) if g.transform.is_only_translate() => {
                let was = self.cut;
                self.cut |= g.clip.is_some();
                self.frame(at + Point::new(g.transform.tx, g.transform.ty), &g.frame);
                self.cut = was;
            }
            FrameItem::Group(g) => self.turned(Transform::translate(at.x, at.y).pre_concat(g.transform), &g.frame),
            FrameItem::Shape(s, span) => {
                let b = s.bbox(true);
                if !self.other(*span, at + b.min, at + b.max) {
                    self.thing(*span, at + b.min, b.size().x, b.size().y);
                }
            }
            FrameItem::Link(to, size) => {
                if !matches!(to, Destination::Url(_)) {
                    self.refs.push((to.clone(), at, *size));
                }
                let to = match to {
                    Destination::Url(url) if !url.starts_with("file:") && !url.starts_with("picture:") => Some(url.as_str().into()),
                    Destination::Url(_) => None,
                    to => (self.down)(to).map(|y| format!("y:{}", y.to_pt().round())),
                };
                self.link(to, at, size);
            }
            FrameItem::Image(_, size, span) => {
                if !self.other(*span, at, at + size.to_point()) {
                    self.thing(*span, at, size.x, size.y);
                }
                if !self.cut {
                    self.link(self.file(*span).map(|f| format!("file:{f}")), at, size);
                }
            }
            _ => {}
        }
    }

    fn link(&mut self, to: Option<String>, at: Point, size: &Size) {
        let Some(to) = to else { return };
        let (x, y, width, height) = (at.x.to_pt(), at.y.to_pt(), size.x.to_pt(), size.y.to_pt());
        self.map.links.push(Link { to, x, y, width, height });
    }

    /// The file that `image("..")` shows.
    fn file(&self, span: Span) -> Option<String> {
        if span.id() != Some(self.source.id()) {
            return None;
        }
        let node = self.source.find(span)?;
        let call = std::iter::successors(Some(&node), |n| n.parent()).find_map(|n| n.cast::<ast::FuncCall>())?;
        call.args().items().find_map(|a| match a {
            ast::Arg::Pos(ast::Expr::Str(s)) => Some(s.get().to_string()),
            _ => None,
        })
    }

    fn text(&mut self, at: Point, text: &TextItem) {
        let (mut x, top) = (at.x, at.y - text.size * 0.8);
        for g in &text.glyphs {
            let (from, wide) = (x, g.x_advance.at(text.size));
            x += wide;
            if self.other(g.span.0, Point::new(from, top), Point::new(x, top + text.size)) {
                self.say(None, Point::new(from, at.y), x, text.size, &text.text[g.range()]);
                continue;
            }
            if g.span.0.is_detached() {
                if self.alone.is_some() {
                    self.say(self.alone.clone(), Point::new(from, at.y), x, text.size, &text.text[g.range()]);
                } else {
                    put(&mut self.loose, None, Point::new(from, at.y), x, text.size, &text.text[g.range()]);
                }
                self.bare(Point::new(x, at.y), text.size);
                continue;
            }
            if self.last.as_ref().is_none_or(|l| l.0 != g.span.0) {
                let Some(of) = self.of(g.span.0) else {
                    // The number of a heading.
                    if g.span.0.id() == Some(self.source.id()) {
                        self.bare(Point::new(x, at.y), text.size);
                    }
                    continue;
                };
                let start = match &of { Of::Letters(r) | Of::Code(r) => r.start };
                self.last = Some((g.span.0, of, start));
            }
            let Some((_, Of::Letters(of) | Of::Code(of), _)) = &self.last else { continue };
            self.say(Some(of.clone()), Point::new(from, at.y), x, text.size, &text.text[g.range()]);
            let Some((_, of, read)) = &mut self.last else { continue };
            let letters = match of {
                Of::Letters(letters) => letters.clone(),
                Of::Code(_) => {
                    self.thing(g.span.0, Point::new(from, top), wide, text.size);
                    continue;
                }
            };
            let drawn = &text.text[g.range()];
            let all = self.source.text();
            let there = letters.start + usize::from(g.span.1);
            let is = |i: usize| i < letters.end && all[i.min(all.len())..].starts_with(drawn);
            // A quote or a dash is drawn as another letter than is written, but where it is written.
            // An escape is one letter with its backslash.
            let escape = all[letters.clone()].starts_with('\\');
            let start = if escape {
                letters.start
            } else if all.is_char_boundary(there) && is(there) && there >= *read {
                there
            } else if let Some(on) = all.get(*read..letters.end).and_then(|rest| rest.find(drawn)) {
                *read + on
            } else if letters.contains(&there) && all.is_char_boundary(there) {
                there
            } else {
                continue;
            };
            let written = if is(start) && !escape { drawn.len() } else { letters.end - start };
            *read = start + written;
            let step = wide / drawn.chars().count().max(1) as f64;
            let mut stops = vec![(from, start)];
            if is(start) {
                // More than one letter can be drawn as one.
                stops.extend(drawn.char_indices().skip(1).enumerate().map(|(n, (i, _))| (from + step * (n + 1) as f64, start + i)));
            }
            stops.push((x, start + written));
            self.stops(top, text.size, at.y, &stops);
        }
    }

    fn say(&mut self, of: Option<Range<usize>>, at: Point, to: Abs, size: Abs, letters: &str) {
        put(&mut self.said, of, at, to, size, letters);
    }

    /// The letters of a reference do not say where they were written. The caret goes before it and
    /// behind it, also when there is nothing else there.
    fn references(&mut self) {
        let mut drawn: Vec<Vec<(Destination, Point, Size)>> = Vec::new();
        let mut written = Vec::new();
        let mut look = vec![LinkedNode::new(self.source.root())];
        while let Some(node) = look.pop() {
            if node.kind() == SyntaxKind::Ref {
                written.push(node.range());
            } else {
                look.extend(node.children().rev());
            }
        }
        let mut over = self.refs.len().saturating_sub(written.len());
        for piece in std::mem::take(&mut self.refs) {
            match drawn.last_mut() {
                Some(one) if over > 0 && one.last().is_some_and(|l| l.0 == piece.0 && piece.1.y > l.1.y + l.2.y * 0.5) => {
                    one.push(piece);
                    over -= 1;
                }
                _ => drawn.push(vec![piece]),
            }
        }
        // Code links to places of the page too: then it is not known which is which.
        if drawn.len() != written.len() {
            return;
        }
        for (pieces, at) in drawn.iter().zip(written) {
            let (first, last) = (&pieces[0], &pieces[pieces.len() - 1]);
            self.edge(first.1, first.2.y, first.1.x, at.start);
            self.edge(last.1, last.2.y, last.1.x + last.2.x, at.end);
            let within = |s: &&Said| pieces.iter().any(|(_, p, size)| s.at.y > p.y && s.at.y < p.y + size.y && s.at.x.to_pt() > p.x.to_pt() - 0.01 && s.to.to_pt() < (p.x + size.x).to_pt() + 0.01);
            let text = says(self.loose.iter().filter(within)).replace('\n', " ");
            self.map.says.push(Say { at, text });
        }
    }

    /// A place for the caret at `x`, in the line that `corner` and `height` are of.
    fn edge(&mut self, corner: Point, height: Abs, x: Abs, at: usize) {
        let Some(&(base, size)) = self.bare.iter().find(|b| b.0.y > corner.y && b.0.y < corner.y + height) else { return };
        let (top, x) = ((base.y - size * 0.8).to_pt(), x.to_pt());
        let near = |l: &&mut Line| (l.top + l.height * 0.8 - base.y.to_pt()).abs() < 1.0;
        let Some(line) = self.map.lines.iter_mut().find(near) else {
            self.map.lines.push(Line { top, height: size.to_pt(), stops: vec![(x, at)] });
            return;
        };
        if line.stops.iter().all(|s| s.1 != at) {
            let i = line.stops.iter().position(|s| s.0 > x + 0.01).unwrap_or(line.stops.len());
            line.stops.insert(i, (x, at));
        }
    }

    /// `at` is where it ends so far.
    fn bare(&mut self, at: Point, size: Abs) {
        self.bare.pop_if(|b| b.0.y == at.y);
        self.bare.push((at, size));
    }

    fn stops(&mut self, top: Abs, size: Abs, base: Abs, stops: &[(Abs, usize)]) {
        let (top, height, base) = (top.to_pt(), size.to_pt(), base.to_pt());
        let near = |l: &Line| (l.top + l.height * 0.8 - base).abs() < 1.0;
        let line = match self.map.lines.iter().rposition(near) {
            Some(i) => &mut self.map.lines[i],
            None => {
                self.map.lines.push(Line { top, height, stops: Vec::new() });
                self.map.lines.last_mut().expect("just pushed")
            }
        };
        if height > line.height {
            (line.top, line.height) = (top, height);
        }
        for &(x, at) in stops {
            let x = x.to_pt();
            if line.stops.last().is_none_or(|l| l.1 != at || (l.0 - x).abs() > 0.5) {
                line.stops.push((x, at));
            }
        }
    }

    fn thing(&mut self, span: Span, at: Point, width: Abs, height: Abs) {
        let Some(Of::Code(of) | Of::Letters(of)) = self.of(span) else { return };
        let (x, y, width, height) = (at.x.to_pt(), at.y.to_pt(), width.to_pt(), height.to_pt());
        // One formula or value in one line is one thing, and so is all of one that stands on its own.
        let near = if self.alone.as_ref() == Some(&of) || self.source.text().get(of.clone()).is_some_and(|t| t.starts_with("$") && t[1..].starts_with(char::is_whitespace)) { f64::INFINITY } else { NEAR };
        if let Some(t) = self.map.things.last_mut()
            && t.at == of
            && y < t.y + t.height + near
            && y + height + near > t.y
        {
            let (right, down) = ((t.x + t.width).max(x + width), (t.y + t.height).max(y + height));
            (t.x, t.y) = (t.x.min(x), t.y.min(y));
            (t.width, t.height) = (right - t.x, down - t.y);
        } else {
            self.map.things.push(Thing { at: of, x, y, width, height });
        }
    }

    /// Nothing, for what is written in another block, or nowhere, or is there because the text is in
    /// something, as the number of a heading is.
    fn of(&self, span: Span) -> Option<Of> {
        if span.id() != Some(self.source.id()) {
            return None;
        }
        let node = self.source.find(span)?;
        let code = |node: &LinkedNode| {
            // All of the formula, or of the code in the text.
            let mut whole = node.clone();
            while let Some(up) = whole.parent().filter(|up| up.kind() != SyntaxKind::Markup) {
                whole = up.clone();
            }
            let Range { start, end } = whole.range();
            Of::Code(start - usize::from(self.source.text()[..start].ends_with('#'))..end)
        };
        let formula = std::iter::successors(Some(&node), |n| n.parent()).any(|n| matches!(n.kind(), SyntaxKind::Equation | SyntaxKind::Math));
        Some(match node.kind() {
            _ if formula => code(&node),
            SyntaxKind::Markup | SyntaxKind::Heading | SyntaxKind::ListItem | SyntaxKind::EnumItem | SyntaxKind::TermItem
            | SyntaxKind::Strong | SyntaxKind::Emph => return None,
            SyntaxKind::Text | SyntaxKind::Space | SyntaxKind::SmartQuote | SyntaxKind::Shorthand | SyntaxKind::Escape | SyntaxKind::Link => {
                Of::Letters(node.range())
            }
            _ => code(&node),
        })
    }
}
