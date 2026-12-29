//! Runs the parts of a page one after another in one session, as Typst runs a file, and keeps what
//! each came to: its content, and all the definitions there are after it.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use typst::World;
use typst::comemo::{Constraint, Track, Tracked};
use typst::diag::{SourceDiagnostic, SourceResult};
use typst::ecow::EcoVec;
use typst::engine::{Engine, Route, Sink, Traced};
use typst::foundations::{Binding, Content, Context, Label, NativeElement, Output, Recipe, Scope, Scopes, Smart, StyleChain, StyledElem, Styles, Target, TargetElem, Transformation, Unlabellable, Value};
use typst::layout::{Abs, BlockBody, BlockElem};
use typst::introspection::{EmptyIntrospector, Introspector, MAX_ITERS, MetadataElem};
use typst::model::{EnumElem, EnumItem, ListElem, ParbreakElem};
use typst::syntax::{DiagSpan, DiagSpanKind, LinkedNode, RootedPath, Side, Source, SyntaxKind, SyntaxNode, VirtualPath, VirtualRoot, ast};
use typst::text::{SpaceElem, TextElem, families};
use typst::utils::{Protected, hash128};
use typst_eval::{Eval, Vm};
use typst_layout::PagedDocument;

use crate::files::{Files, Here, Read, key};
use crate::map::Map;
use crate::{FONTS, LIBRARY, Mistake, Written, defs, mark, mend};

/// The font the text of these parts begins in, of those there are.
pub(crate) fn font(parts: &[Arc<Ran>]) -> String {
    let mut styles = Styles::new();
    let _ = parts.iter().all(|part| part.sets(&mut styles));
    let base = StyleChain::new(&LIBRARY.styles);
    let chain = base.chain(&styles);
    let index = families(chain).find_map(|f| FONTS.0.select_family(f.as_str()).next());
    index.and_then(|i| FONTS.0.info(i)).map(|f| f.family.clone()).unwrap_or_default()
}

/// A part's content, in order. A rule holds for all that comes after it, in later parts too.
#[derive(Clone)]
enum Piece {
    Content(Content),
    Set(Styles),
    Show(Recipe),
    /// What is beside something else, so wide.
    Narrow(f64, Vec<Piece>),
}

/// What is defined before a part, and its name.
pub(crate) type Before = (Arc<Scope>, u128);

/// How often a text is mended while it is run.
const TURNS: usize = 4;

pub(crate) struct Ran {
    /// Its text, mended.
    pub source: Source,
    /// What was `added` for that.
    written: Written,
    /// Each with where in the source it is from, if it is code or text of its own.
    pieces: Vec<(Option<Range<usize>>, Piece)>,
    /// All that is defined after it.
    pub scope: Arc<Scope>,
    /// Names what it comes to: by its text, and what is defined before it.
    pub key: u128,
    /// Names what is defined after it.
    pub after: u128,
    /// Tells it from the other parts there are, wherever on the page it is.
    pub slot: usize,
    /// What has one is as it is written, in red, and does nothing.
    pub mistakes: Vec<Mistake>,
    pub took: Duration,
    read: Read,
    /// It was given up on after so long.
    gave_up: Option<Duration>,
}

impl Ran {
    /// A part of a page, after what `before` defines and names. `doing` is told what it is at.
    pub fn new(slot: usize, text: &str, key: u128, before: &Before, doing: &Mutex<String>, here: &Here) -> Self {
        let since = Instant::now();
        let mut ran = Self::not(slot, text, key, before);
        let begun = mend::begun(text);
        if !begun.added.is_empty() {
            ran.write(begun);
        }
        let errors = ran.unread();
        let unread = !errors.is_empty();
        if unread {
            ran.write(mend::closed(text));
            let mended = !mend::wrong(ran.source.root());
            ran.mistakes = errors.into_iter().map(|m| Mistake { mended, ..m }).collect();
        }
        ran.run(&before.0, doing, here, !unread);
        (ran.took, ran.read) = (since.elapsed(), here.read());
        if defines(ran.source.root()) {
            ran.after = hash128(&(key, &ran.read));
        } else {
            ran.scope = before.0.clone();
        }
        ran
    }

    /// One that came to nothing, with so long to do it.
    pub fn failed(slot: usize, text: &str, key: u128, before: &Before, limit: Duration, (what, took): (String, Duration)) -> Self {
        let mistake = Mistake { at: 0..0, what, hints: Vec::new(), mended: false };
        Ran { mistakes: vec![mistake], took, gave_up: Some(limit), after: hash128(&(key, limit)), ..Self::not(slot, text, key, before) }
    }

    fn not(slot: usize, text: &str, key: u128, (scope, after): &Before) -> Self {
        let path = VirtualPath::new(format!("{slot}.typ")).expect("a plain name");
        let source = Source::new(RootedPath::new(VirtualRoot::Project, path).intern(), text.into());
        Ran { written: Written { text: text.into(), added: Vec::new() }, source, key, after: *after, slot, pieces: Vec::new(), scope: scope.clone(), mistakes: Vec::new(), took: Duration::ZERO, read: Read::new(), gave_up: None }
    }

    /// What cannot be read in it.
    fn unread(&self) -> Vec<Mistake> {
        self.source.root().errors_and_warnings().0.into_iter().map(SourceDiagnostic::from).map(|d| self.mistake(&d, false)).collect()
    }

    /// The same, of a text that is not run.
    pub fn unread_in(text: &str) -> Vec<Mistake> {
        Self::not(0, text, 0, &Before::default()).unread()
    }

    /// `tell` what is wrong: once all is closed it may only be so because of that.
    fn run(&mut self, before: &Arc<Scope>, doing: &Mutex<String>, here: &Here, tell: bool) {
        for turn in 0.. {
            let done = run(&self.source, Scope::clone(before), doing, here);
            for (d, mended) in done.wrong.iter().filter(|_| tell) {
                let mistake = self.mistake(d, *mended);
                if !self.mistakes.contains(&mistake) {
                    self.mistakes.push(mistake);
                }
            }
            let Some(within) = done.within else {
                (self.pieces, self.scope) = (done.pieces, Arc::new(done.scope));
                return;
            };
            let at = within.map(|d| self.blame(&d).unwrap_or_default());
            if turn == TURNS || !self.show_written(at) {
                return;
            }
        }
    }

    /// What is wrong at `at`, or cannot be read, as it is written, where that is in a list or the
    /// like: the rest of it is to be there.
    fn show_written(&mut self, at: Option<Range<usize>>) -> bool {
        let mut written = self.written.clone();
        let done = mend::culprit(&LinkedNode::new(self.source.root()), at).is_some_and(|at| mend::as_written(&mut written, at));
        if done {
            self.write(written);
        }
        done
    }

    /// As it is without what is wrong at `at` when it is shown, if it can be.
    fn without(&self, at: Range<usize>, before: &Arc<Scope>, here: &Here) -> Option<Self> {
        let mut ran = Ran { source: self.source.clone(), written: self.written.clone(), pieces: Vec::new(), scope: before.clone(), mistakes: self.mistakes.clone(), read: self.read.clone(), ..*self };
        if !ran.show_written(Some(at)) {
            return None;
        }
        ran.run(before, &Mutex::default(), here, false);
        (!ran.pieces.is_empty()).then_some(ran)
    }

    fn write(&mut self, written: Written) {
        self.source = Source::new(self.source.id(), written.text.clone());
        self.written = written;
    }

    /// What it is read from, and what of that is not in the text.
    pub fn text(&self) -> (&str, &[Range<usize>]) {
        (self.source.text(), &self.written.added)
    }

    /// Places in the source as they are in the text.
    pub fn back(&self, mut map: Map) -> Map {
        if !self.written.added.is_empty() {
            map.lines.iter_mut().flat_map(|l| &mut l.stops).for_each(|s| s.1 = self.written.back(s.1));
            map.things.iter_mut().for_each(|t| t.at = self.range(&t.at));
        }
        map
    }

    fn range(&self, at: &Range<usize>) -> Range<usize> {
        self.written.back(at.start)..self.written.back(at.end)
    }

    fn mistake(&self, d: &SourceDiagnostic, mended: bool) -> Mistake {
        let at = self.range(&self.blame(d).unwrap_or_default());
        Mistake { at, what: d.message.to_string(), hints: d.hints.iter().map(|h| h.v.to_string()).collect(), mended }
    }

    /// Whether that is what it comes to with so long to do it and these files.
    pub fn is(&self, limit: Duration, files: &Files) -> bool {
        self.gave_up.is_none_or(|l| l == limit) && self.read.iter().all(|(n, k)| key(files, n) == *k)
    }

    /// The styles it sets for what comes after, up to its first content; whether there is none.
    fn sets(&self, styles: &mut Styles) -> bool {
        for (_, piece) in &self.pieces {
            let set = match piece {
                Piece::Set(set) => set,
                Piece::Show(show) => match (show.selector(), show.transform()) {
                    (None, Transformation::Style(set)) => set,
                    _ => continue,
                },
                Piece::Content(c) if c.is_empty() || c.is::<ParbreakElem>() || c.is::<SpaceElem>() => continue,
                Piece::Content(_) | Piece::Narrow(..) => return false,
            };
            let outer = std::mem::replace(styles, set.clone());
            styles.apply(outer);
        }
        true
    }

    /// What its piece `n` is.
    fn kind(&self, n: usize) -> Option<SyntaxKind> {
        self.pieces[n].0.as_ref().and_then(|at| self.top(at)).map(SyntaxNode::kind)
    }

    /// What is at `at` in the text, and in nothing else.
    fn top(&self, at: &Range<usize>) -> Option<&SyntaxNode> {
        self.source.root().children().find(|n| range(&self.source, n.span().into()).as_ref() == Some(at))
    }

    /// Where in it a mistake is made, if it is: the last call on the way there from the page, so
    /// that a function used wrongly is not to blame.
    fn blame(&self, d: &SourceDiagnostic) -> Option<Range<usize>> {
        d.trace.iter().rev().map(|t| DiagSpan::from(t.span)).chain([d.span]).find_map(|s| range(&self.source, s))
    }
}

fn range(source: &Source, span: DiagSpan) -> Option<Range<usize>> {
    if span.id() != Some(source.id()) {
        return None;
    }
    match span.get() {
        DiagSpanKind::Detached => None,
        DiagSpanKind::Number { num, sub_range, .. } => source.range(num, sub_range),
        DiagSpanKind::Range { range, .. } => Some(range),
    }
}

/// What came of a source.
struct Done {
    pieces: Vec<(Option<Range<usize>>, Piece)>,
    scope: Scope,
    /// With whether it could be mended.
    wrong: Vec<(SourceDiagnostic, bool)>,
    /// The first that is wrong within a list or the like; without one, what is there cannot be read.
    within: Option<Option<SourceDiagnostic>>,
}

/// As typst-eval's `eval` and `eval_markup`, but for the rules, which wait for what comes after, and
/// for what is wrong, which only does nothing itself.
fn run(source: &Source, before: Scope, doing: &Mutex<String>, here: &Here) -> Done {
    let mut scopes = Scopes::new(Some(&LIBRARY));
    scopes.top = before;
    let (mut sink, traced, context) = (Sink::new(), Traced::default(), Context::none());
    let engine = Engine {
        library: &LIBRARY,
        world: (here as &dyn World).track(),
        introspector: Protected::new((&EmptyIntrospector as &dyn Introspector).track()),
        traced: traced.track(),
        sink: sink.track_mut(),
        route: Route::default(),
    };
    let mut vm = Vm::new(engine, context.track(), scopes, source.root().span());
    let (mut pieces, mut wrong, mut within) = (Vec::new(), Vec::new(), None);
    let mut exprs = source.root().cast::<ast::Markup>().expect("a source is markup").exprs().peekable();
    for node in source.root().children() {
        let expr = exprs.next_if(|e| std::ptr::eq(ast::AstNode::to_untyped(*e), node));
        let at = range(source, node.span().into());
        if mend::wrong(node) {
            if mend::holds(node.kind()) {
                within.get_or_insert(None);
            } else {
                pieces.extend(at.and_then(|at| as_written(source, node, at)));
            }
            continue;
        }
        let Some(expr) = expr else { continue };
        let code = named(source, expr);
        // It is as if what is wrong had not been run.
        let was = code.is_some().then(|| vm.scopes.top.clone());
        if let Some(what) = code {
            *doing.lock().unwrap_or_else(|p| p.into_inner()) = what;
        }
        // The names nobody knows, for what is shown: in red.
        let mut unknown = Scope::new();
        let errors = loop {
            vm.scopes.scopes = vec![unknown.clone()];
            let errors = match one(expr, &mut vm) {
                Ok(piece) => {
                    match piece {
                        Ok(piece) => pieces.push((at.clone(), piece)),
                        Err(label) => label_last(&mut pieces, label),
                    }
                    break EcoVec::new();
                }
                Err(errors) => errors,
            };
            while vm.scopes.scopes.len() > 1 {
                vm.scopes.exit();
            }
            if let Some(was) = &was {
                vm.scopes.top = was.clone();
            }
            let name = errors.first().filter(|_| !states(node.kind())).and_then(|d| {
                let at = range(source, d.span)?.start;
                let root = LinkedNode::new(source.root());
                let leaf = root.leaf_at(at, Side::After)?;
                // A word is no number to reckon with: ten times one is ten of them.
                if matches!(leaf.parent_kind(), Some(SyntaxKind::Binary | SyntaxKind::Unary)) {
                    return None;
                }
                let span = leaf.span();
                Some((d.message.strip_prefix("unknown variable: ")?, span))
            });
            match name {
                Some((name, span)) if unknown.get(name).is_none() => {
                    unknown.bind(name.into(), Binding::detached(mend::red(TextElem::packed(name).spanned(span))));
                    wrong.extend(errors.iter().map(|d| (d.clone(), true)));
                }
                _ => break errors,
            }
        };
        vm.scopes.scopes.clear();
        if let Some(first) = errors.first() {
            if mend::holds(node.kind()) {
                within.get_or_insert(Some(first.clone()));
            } else {
                pieces.extend(at.and_then(|at| as_written(source, node, at)));
            }
            wrong.extend(errors.into_iter().map(|d| (d, false)));
        }
    }
    let scope = vm.scopes.top;
    // The letters stay as they were, which nobody would see the reason of.
    let there = || FONTS.0.families().map(|f| f.0).collect::<Vec<_>>().join(", ");
    wrong.extend(sink.warnings().into_iter().filter(|d| d.message.starts_with("unknown font family")).map(|d| (d.with_hint(format!("there are: {}", there())), true)));
    Done { pieces, scope, wrong, within }
}

/// What it comes to, or a label for what is before it.
fn one(expr: ast::Expr, vm: &mut Vm) -> SourceResult<Result<Piece, Label>> {
    let piece = match expr {
        ast::Expr::SetRule(set) => Piece::Set(set.eval(vm)?),
        ast::Expr::ShowRule(show) => Piece::Show(show.eval(vm)?),
        expr => match expr.eval(vm)? {
            Value::Label(label) => return Ok(Err(label)),
            value => Piece::Content(value.display().spanned(ast::AstNode::span(expr))),
        },
    };
    match vm.flow.take() {
        Some(flow) => Err(EcoVec::from([flow.forbidden()])),
        None => Ok(Ok(piece)),
    }
}

/// Whether something may be another thing after it.
fn defines(node: &SyntaxNode) -> bool {
    use SyntaxKind::*;
    match node.kind() {
        LetBinding | DestructAssignment | ModuleImport | Eq | PlusEq | HyphEq | StarEq | SlashEq => true,
        Ident => matches!(node.leaf_text().as_str(), "push" | "pop" | "insert" | "remove"),
        _ => node.children().any(defines),
    }
}

/// It is there for what comes after it, and not to be seen.
fn states(kind: SyntaxKind) -> bool {
    use SyntaxKind::*;
    matches!(kind, LetBinding | DestructAssignment | SetRule | ShowRule | ModuleImport)
}

/// A piece that comes to nothing, as it is to be shown, if it is.
fn as_written(source: &Source, node: &SyntaxNode, at: Range<usize>) -> Option<(Option<Range<usize>>, Piece)> {
    let start = at.start - usize::from(source.text()[..at.start].ends_with('#'));
    let shown = mend::shown(&source.text()[start..at.end], node.span());
    (!states(node.kind())).then_some((Some(at), Piece::Content(shown)))
}

/// What evaluating `expr` is, in a few words: the names it defines, or how it begins. Nothing for
/// plain text.
fn named(source: &Source, expr: ast::Expr) -> Option<String> {
    if let ast::Expr::LetBinding(l) = expr {
        let names: Vec<_> = l.kind().bindings().into_iter().map(|n| n.as_str().to_string()).collect();
        return Some(names.join(", "));
    }
    let plain = matches!(expr, ast::Expr::Text(_) | ast::Expr::Space(_) | ast::Expr::Linebreak(_) | ast::Expr::Parbreak(_)
                              | ast::Expr::Escape(_) | ast::Expr::Shorthand(_) | ast::Expr::SmartQuote(_));
    let at = range(source, ast::AstNode::span(expr).into()).filter(|_| !plain)?;
    Some(defs::cut(source.text()[at].lines().next().unwrap_or_default(), 36).0)
}

fn label_last(pieces: &mut [(Option<Range<usize>>, Piece)], label: Label) {
    for (_, piece) in pieces.iter_mut().rev() {
        let Piece::Content(c) = piece else { return };
        if !c.can::<dyn Unlabellable>() {
            *c = std::mem::take(c).labelled(label);
            return;
        }
    }
}

/// The parts laid out as one document, with a mark before each from `first` on, and by part what
/// only shows to be wrong when they are: that is as it is written then, or all of the part is left
/// out. It defines what it does. The parts are as they are shown then. What counts and refers starts from
/// what it was in `was`, the document of before, which is mostly right already.
/// `widths`: of the last parts, the blocks, those that are not as wide as the page.
pub(crate) fn lay(parts: &mut [Arc<Ran>], widths: &[Option<f64>], here: &Here, was: Option<&PagedDocument>) -> (Option<PagedDocument>, Vec<Vec<Mistake>>) {
    let first = parts.len() - widths.len();
    let mut out = vec![Vec::new(); parts.len()];
    // The pieces that are wrong, by part; nothing for a part that is left out.
    let mut bad = vec![Some(HashSet::new()); parts.len()];
    // Up to a piece of one of them.
    let set = |parts: &[Arc<Ran>], (last, end): (usize, usize), bad: &[Option<HashSet<usize>>]| {
        let mut pieces = Vec::new();
        let mut number = None;
        for (i, part) in parts[..=last].iter().enumerate() {
            let mut own = Vec::new();
            if i >= first {
                let mark = Content::new(MetadataElem::new(Value::Int(part.slot as i64))).labelled(mark());
                // A list ends with its block, for what is in each to be found there.
                let ends = Content::empty().set(ListElem::tight, true).set(EnumElem::tight, true);
                own.extend([ParbreakElem::shared().clone(), ends, mark, ParbreakElem::shared().clone()].map(Piece::Content));
            }
            for (n, (at, piece)) in part.pieces.iter().enumerate().take_while(|_| bad[i].is_some()).take(if i == last { end } else { usize::MAX }) {
                if bad[i].as_ref().is_some_and(|bad| !bad.contains(&n)) {
                    own.push(piece.clone());
                } else if let Some((at, node)) = at.clone().and_then(|at| Some((at.clone(), part.top(&at)?))) {
                    own.extend(as_written(&part.source, node, at).map(|p| p.1));
                }
            }
            number = count(&mut own, number);
            match i.checked_sub(first).and_then(|b| widths[b]) {
                Some(width) => {
                    // What it sets holds for what comes after it as well.
                    let rules: Vec<_> = own.iter().filter(|p| !matches!(p, Piece::Content(_))).cloned().collect();
                    pieces.push(Piece::Narrow(width, own));
                    pieces.extend(rules);
                }
                None => pieces.append(&mut own),
            }
        }
        document(pieces, here, was)
    };
    loop {
        let errors = match set(parts, (parts.len() - 1, usize::MAX), &bad) {
            Ok(document) => return (Some(document), out),
            Err(errors) => errors,
        };
        let mut new = false;
        for d in &errors {
            let Some((i, at)) = parts.iter().enumerate().find_map(|(i, p)| Some((i, p.blame(d)?))) else { continue };
            let piece = parts[i].pieces.iter().position(|(p, _)| p.as_ref().is_some_and(|p| p.start <= at.start && at.end <= p.end));
            // In a function: what is wrong may only be how it is used.
            if piece.is_some_and(|n| parts[i].kind(n) == Some(SyntaxKind::LetBinding)) {
                continue;
            }
            let mistake = parts[i].mistake(d, false);
            if !out[i].contains(&mistake) {
                out[i].push(mistake);
            }
            let Some(pieces) = &mut bad[i] else { continue };
            let alone = piece.filter(|n| parts[i].kind(*n).is_some_and(|k| !mend::holds(k)));
            match alone {
                Some(n) if pieces.insert(n) => {}
                None if i > 0 && let Some(part) = parts[i].without(at, &parts[i - 1].scope, here) => {
                    parts[i] = Arc::new(part);
                    pieces.clear();
                    // Where the others are is another place now.
                    new = true;
                    break;
                }
                _ => bad[i] = None,
            }
            new = true;
        }
        if new {
            continue;
        }
        // It is written in what is out already, or nowhere: out goes what shows it, the first piece
        // without which there is no such mistake.
        let Some(d) = errors.first() else { return (None, out) };
        let ends: Vec<_> = parts.iter().enumerate().flat_map(|(i, p)| (1..=p.pieces.len()).map(move |n| (i, n))).collect();
        let Some(n) = ends.len().checked_sub(1) else { return (None, out) };
        let wrong = |n: usize| set(parts, ends[n], &bad).is_err_and(|e| e.iter().any(|e| e.message == d.message));
        let (mut from, mut to) = (0, n);
        while from < to {
            let mid = (from + to) / 2;
            if wrong(mid) { to = mid } else { from = mid + 1 }
        }
        let (i, n) = (ends[to].0, ends[to].1 - 1);
        let at = parts[i].pieces[n].0.clone().unwrap_or(0..parts[i].source.text().len());
        out[i].push(Mistake { at: parts[i].range(&at), ..parts[i].mistake(d, false) });
        let new = bad[i].as_mut().map(|b| b.insert(n) && parts[i].kind(n).is_some_and(|k| !mend::holds(k)));
        match new {
            Some(true) => {}
            Some(false) => bad[i] = None,
            None => return (None, out),
        }
    }
}

/// As `typst::compile`, for content there already is. What a page says of itself is first taken to
/// be what it `was`: mostly it still is.
fn document(pieces: Vec<Piece>, here: &Here, was: Option<&PagedDocument>) -> SourceResult<PagedDocument> {
    let traced = Traced::default();
    let target = TargetElem::target.set(Target::Paged).wrap();
    let base = StyleChain::new(&LIBRARY.styles);
    let styles = base.chain(&target);
    let mut content = None;
    let mut last: Option<PagedDocument> = None;
    let mut turn = 1;
    loop {
        let (mut sink, constraint, context) = (Sink::new(), Constraint::new(), Context::none());
        let introspector = last.as_ref().or(was).map_or(&EmptyIntrospector as &dyn Introspector, Output::introspector);
        let mut engine = Engine {
            library: &LIBRARY,
            world: (here as &dyn World).track(),
            introspector: Protected::new(introspector.track_with(&constraint)),
            traced: traced.track(),
            sink: sink.track_mut(),
            route: Route::default(),
        };
        let content = match &content {
            Some(content) => content,
            None => content.insert(join(&mut engine, context.track(), pieces.clone())?),
        };
        let document = PagedDocument::create(&mut engine, content, styles)?;
        // What a page says of itself (a number, a total) may take some turns to settle.
        if turn == MAX_ITERS || constraint.validate(Output::introspector(&document)) {
            let wrong = sink.delayed();
            return if wrong.is_empty() { Ok(document) } else { Err(wrong) };
        }
        last = Some(document);
        turn += 1;
    }
}

/// A numbered list a block begins with goes on from the `last` number of the one before.
/// Answers the number this one ends with, if it does with such a list.
fn count(own: &mut [Piece], last: Option<u64>) -> Option<u64> {
    let mut last = last;
    for piece in own {
        let Piece::Content(c) = piece else { continue };
        if c.is::<ParbreakElem>() || c.is::<SpaceElem>() || c.is::<MetadataElem>() || c.is_empty() || c.to_packed::<StyledElem>().is_some_and(|s| s.child.is_empty()) {
            continue;
        }
        last = c.to_packed_mut::<EnumItem>().map(|item| {
            let given = item.number.get_cloned(StyleChain::default());
            let n = given.custom().unwrap_or(last.map_or(1, |n| n + 1));
            if last.is_some() && given.is_auto() {
                item.number.set(Smart::Custom(n));
            }
            n
        });
    }
    last
}

/// Each rule put around all that comes after it.
fn join(engine: &mut Engine, context: Tracked<Context>, pieces: Vec<Piece>) -> SourceResult<Content> {
    let mut after = Vec::new(); // last first
    for piece in pieces.into_iter().rev() {
        let mut rest = || Content::sequence(std::mem::take(&mut after).into_iter().rev());
        let content = match piece {
            Piece::Content(c) => c,
            Piece::Set(styles) => rest().styled_with_map(styles),
            Piece::Show(recipe) => rest().styled_with_recipe(engine, context, recipe)?,
            Piece::Narrow(width, pieces) => {
                let body = join(engine, context, pieces)?;
                BlockElem::new().with_width(Smart::Custom(Abs::pt(width).into())).with_body(Some(BlockBody::Content(body))).pack()
            }
        };
        after.push(content);
    }
    Ok(Content::sequence(after.into_iter().rev()))
}
