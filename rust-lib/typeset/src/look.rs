//! What can be written at a place in a block, what is wanted there, and what something in it is.
//!
//! typst-ide knows this of a whole document, and runs it to know what is in a name. Here it is
//! given the few lines the place is in, and all that is defined on the page as if it were Typst's.

use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use typst::comemo::Track;
use typst::diag::{FileError, FileResult};
use typst::engine::Sink;
use typst::foundations::{Binding, Bytes, Context, Datetime, Func, NativeElement, ParamInfo, Repr, Scope, Value};
use typst::introspection::{EmptyIntrospector, Introspector};
use typst::routines::SpanMode;
use typst::syntax::{FileId, LinkedNode, RootedPath, Side, Source, Span, SyntaxKind, SyntaxMode, VirtualPath, VirtualRoot, ast::{self, AstNode}};
use typst::text::{Font, FontBook, TextElem};
use typst::utils::LazyHash;
use typst::{Library, World};
use typst_ide::{Completion, CompletionKind, IdeWorld, NamedItem, Tooltip};
use typst_layout::PagedDocument;

use crate::bench::{Bench, Wait};
use crate::files::{Files, Here};
use crate::run::Ran;
use crate::{BLOCKS, FONTS, LIBRARY, defs};

/// How long it may take to find out: longer is no help to who writes.
const LIMIT: Duration = Duration::from_millis(400);
const TO_RUN: Duration = Duration::from_secs(10);
/// A block that ran no longer may be run in part to know what is in it.
const QUICK: Duration = Duration::from_millis(250);
/// So many offers are read.
const MOST: usize = 60;
/// How much of a value is told, and of a list of parameters.
const LINE: usize = 80;

/// What is asked about a place in a block.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum What {
    /// What can be written there; `asked` for, and not just because something was typed.
    Next { asked: bool },
    /// What is there.
    Is,
    /// What the text comes to as code after the block, written out: in `about`, without a name if
    /// that is a mistake.
    Comes,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Look {
    /// What is offered takes the place of the text from here to the caret, in bytes.
    pub from: usize,
    pub offers: Vec<Offer>,
    /// The function whose arguments the place is among.
    pub call: Option<Call>,
    pub about: Option<About>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Offer {
    pub label: String,
    /// What is written, with `${…}` where something is to be filled in.
    pub put: String,
    /// "func", "param", "value" …; what a symbol looks like, for one.
    pub kind: String,
    pub says: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub name: String,
    pub params: Vec<String>,
    /// The one that is written, among them.
    pub at: Option<usize>,
    pub says: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct About {
    /// What of the text it is about, in bytes.
    pub at: Range<usize>,
    pub name: String,
    pub says: String,
}

/// A page as it was last set, to be asked about while it is set again.
#[derive(Default)]
pub(crate) struct Seen {
    /// Its parts; what has not run yet this time is as it was.
    parts: Vec<Arc<Ran>>,
    files: Arc<Files>,
    document: Option<Arc<PagedDocument>>,
}

impl Seen {
    pub fn see(&mut self, all: usize, parts: &[Arc<Ran>], files: &Arc<Files>, document: Option<&Arc<PagedDocument>>) {
        self.parts.truncate(all);
        let had = self.parts.len().min(parts.len());
        self.parts.splice(..had, parts.iter().cloned());
        (self.files, self.document) = (files.clone(), document.cloned());
    }
}

/// Answers what is asked about a page.
#[derive(Default)]
pub struct Looker {
    pub(crate) seen: Arc<Mutex<Seen>>,
    pub(crate) bench: Bench,
    /// Typst's library with what is defined on the page in it.
    pub(crate) known: Option<(Arc<Scope>, Arc<LazyHash<Library>>)>,
}

impl Looker {
    /// `at` is a byte of `text`, which is block `i` as it is written now.
    pub fn look(&mut self, i: usize, text: &str, at: usize, what: What) -> Look {
        let (part, sources, files, document) = {
            let seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
            let part = seen.parts.get(i.saturating_add(BLOCKS)).or(seen.parts.last()).cloned();
            (part, seen.parts.iter().map(|p| p.source.clone()).collect(), seen.files.clone(), seen.document.clone())
        };
        let scope = part.as_ref().map(|p| p.scope.clone()).unwrap_or_default();
        let quick = part.is_none_or(|p| p.took < QUICK);
        let library = match &self.known {
            Some((of, library)) if Arc::ptr_eq(of, &scope) => library.clone(),
            _ => self.known.insert((scope.clone(), Arc::new(library(&scope, |v| small(v, 3))))).1.clone(),
        };
        let place = Place {
            text: text.into(),
            at: (0..=at.min(text.len())).rev().find(|n| text.is_char_boundary(*n)).unwrap_or(0),
            scope,
            library,
            sources,
            names: files.keys().cloned().collect(),
            document,
            here: Here::new(&files),
            quick,
        };
        let work = self.bench.start(move || place.look(what));
        match work.wait(Instant::now() + if what == What::Comes { TO_RUN } else { LIMIT }) {
            Wait::Done(look) => look,
            _ => {
                self.bench.leave();
                Look::default()
            }
        }
    }
}

/// All there is to know a place by.
struct Place {
    text: String,
    at: usize,
    scope: Arc<Scope>,
    library: Arc<LazyHash<Library>>,
    sources: Vec<Source>,
    names: Vec<String>,
    document: Option<Arc<PagedDocument>>,
    here: Here,
    quick: bool,
}

impl Place {
    fn look(&self, what: What) -> Look {
        let lines = around(&self.text, self.at);
        let at = self.at - lines.start;
        if what == What::Comes {
            return Look { about: Some(self.comes()), ..Look::default() };
        }
        // What is still open is closed after it.
        let closed = crate::mend::closed(&self.text[lines.clone()]);
        let source = if closed.added.iter().all(|a| a.start >= at) { written(&closed.text) } else { written(&self.text[lines.clone()]) };
        let mut look = match what {
            What::Next { asked } => self.next(&source, at, asked),
            What::Comes => unreachable!("as above"),
            What::Is => Look { about: self.is(&source, at), ..Look::default() },
        };
        look.from += lines.start;
        if let Some(about) = &mut look.about {
            about.at = about.at.start + lines.start..about.at.end + lines.start;
        }
        look
    }

    fn comes(&self) -> About {
        let nothing = written("");
        let library = library(&self.scope, Value::clone);
        let world = Asked { library: &library, ..self.world(&nothing, false) };
        let mut sink = Sink::new();
        let done = typst_eval::eval_string(
            (&world as &dyn World).track(),
            &library,
            sink.track_mut(),
            (&EmptyIntrospector as &dyn Introspector).track(),
            Context::none().track(),
            &self.text,
            SpanMode::Uniform(Span::detached()),
            SyntaxMode::Code,
            Scope::new(),
        );
        let (name, says) = match done {
            Ok(value) => (value.ty().long_name().into(), value.repr().into()),
            Err(all) => (String::new(), all.iter().map(|m| m.message.as_str()).collect::<Vec<_>>().join("; ")),
        };
        About { at: 0..self.text.len(), name, says }
    }

    fn next(&self, source: &Source, at: usize, asked: bool) -> Look {
        let root = LinkedNode::new(source.root());
        let Some(leaf) = root.leaf_at(at, Side::Before) else { return Look::default() };
        let call = self.call(&leaf, at);
        // A name that is given is a new one.
        let new = leaf.kind() == SyntaxKind::Ident && match leaf.parent_kind() {
            Some(SyntaxKind::LetBinding | SyntaxKind::Closure) => leaf.prev_sibling_kind().is_none_or(|k| k == SyntaxKind::Let),
            Some(SyntaxKind::Params | SyntaxKind::Destructuring) => true,
            Some(SyntaxKind::ForLoop) => leaf.prev_sibling_kind() == Some(SyntaxKind::For),
            _ => false,
        };
        if new && !asked {
            return Look { from: at, call, ..Look::default() };
        }
        // In something's fields: that alone is run, or the lines it is in.
        let dot = match leaf.kind() {
            SyntaxKind::Dot => Some(leaf.offset()),
            _ if leaf.leaf_text() == "." => Some(leaf.offset()),
            SyntaxKind::Ident | SyntaxKind::MathIdent => leaf.prev_sibling().filter(|p| p.kind() == SyntaxKind::Dot).map(|p| p.offset()),
            _ => None,
        };
        let math = leaf.mode_after() == Some(SyntaxMode::Math);
        let chain = dot.and_then(|dot| Some((dot, chain(&source.text()[..dot])?)))
            .filter(|(_, start)| !self.own(&root, *start));
        let document = self.document.as_deref();
        let done = if let Some((_, start)) = chain {
            let lead = if math { "$" } else { "#" };
            let short = written(&format!("{lead}{}", &source.text()[start..at]));
            let world = self.world(&short, true);
            typst_ide::autocomplete(&world, document, &short, at - start + 1, asked).map(|(from, all)| (from + start - 1, all))
        } else {
            let world = self.world(source, dot.is_some() && self.quick);
            typst_ide::autocomplete(&world, document, source, at, asked)
        };
        let (from, all) = done.unwrap_or((at, Vec::new()));
        let word = source.text().get(from..at).unwrap_or_default();
        // One letter of a formula is most often all of it.
        let offers = if math && dot.is_none() && !asked && word.chars().count() < 2 { Vec::new() } else { self.pick(all, word) };
        Look { from, offers, call, about: None }
    }

    /// Those that fit the `word`, the best first: as it begins, and what the page itself defines.
    fn pick(&self, all: Vec<Completion>, word: &str) -> Vec<Offer> {
        let low = word.trim_start_matches('"').to_lowercase();
        // What the page is put together with is not for its writer.
        let mut fit: Vec<_> = all.into_iter().filter(|c| c.kind != CompletionKind::Label || !c.label.starts_with("nool-")).filter_map(|c| {
            let label = c.label.trim_start_matches('"').to_lowercase();
            let rank = match label.find(&low)? { 0 => 0, _ => 1 };
            Some(((rank, !c.label.starts_with(word), self.scope.get(&c.label).is_none(), if low.is_empty() { 0 } else { label.len() }), c))
        }).collect();
        fit.sort_by_key(|f| f.0);
        fit.dedup_by(|a, b| a.1.label == b.1.label && a.1.apply == b.1.apply);
        fit.truncate(MOST);
        fit.into_iter().map(|(_, c)| {
            let own = self.scope.get(&c.label).filter(|_| c.kind == CompletionKind::Constant);
            Offer {
                put: c.apply.unwrap_or_else(|| c.label.replace("${", "$ {")).into(),
                says: own.map_or_else(|| c.detail.unwrap_or_default().into(), |b| defs::line(b.read(), LINE).0),
                label: c.label.into(),
                kind: match c.kind {
                    CompletionKind::Symbol(s) => s.into(),
                    CompletionKind::Syntax => "syntax".into(),
                    CompletionKind::Func => "func".into(),
                    CompletionKind::Type => "type".into(),
                    CompletionKind::Param => "param".into(),
                    CompletionKind::Constant => "value".into(),
                    CompletionKind::Path => "file".into(),
                    CompletionKind::Package => "package".into(),
                    CompletionKind::Label => "label".into(),
                    CompletionKind::Font => "font".into(),
                },
            }
        }).collect()
    }

    /// The call `leaf` is among the arguments of, but not in text or code of its own there.
    fn call(&self, leaf: &LinkedNode, at: usize) -> Option<Call> {
        let mut node = leaf.clone();
        let args = loop {
            let ended = node.children().next_back().is_some_and(|c| matches!(c.kind(), SyntaxKind::RightParen | SyntaxKind::RightBracket | SyntaxKind::RightBrace));
            let within = node.offset() < at && (at < node.range().end || !ended);
            match node.kind() {
                SyntaxKind::Args | SyntaxKind::MathArgs if within && node.children().next().is_some_and(|c| c.kind() == SyntaxKind::LeftParen) => break node,
                SyntaxKind::ContentBlock | SyntaxKind::CodeBlock if within => return None,
                _ => node = node.parent()?.clone(),
            }
        };
        let whole = args.parent()?;
        let callee = match whole.cast::<ast::Expr>()? {
            ast::Expr::FuncCall(call) => call.callee().span(),
            ast::Expr::MathCall(call) => call.callee().span(),
            ast::Expr::SetRule(set) => set.target().span(),
            _ => return None,
        };
        let callee = whole.find(callee)?;
        let Value::Func(func) = self.value(&callee)? else { return None };
        let params: Vec<_> = func.params().filter(|p| p.name() != Some("self")).collect();
        // Where it is among them: by its name, or by how many without one are before it.
        let (mut named, mut before, mut own) = (None, 0, false);
        for arg in args.children() {
            if arg.offset() >= at { break }
            match arg.kind() {
                SyntaxKind::Comma => { before += usize::from(!own); (named, own) = (None, false) }
                SyntaxKind::Named => { named = arg.children().next().map(|n| n.leaf_text().to_string()); own = true }
                _ => {}
            }
        }
        let i = match &named {
            Some(name) => params.iter().position(|p| p.name() == Some(name)),
            None => {
                let mut at: Vec<_> = params.iter().enumerate().filter(|(_, p)| p.positional()).collect();
                if let Some(n) = at.iter().position(|(_, p)| p.variadic()) { at.truncate(n + 1) }
                let last = at.last().filter(|(_, p)| p.variadic());
                at.get(before).or(last).map(|(i, _)| *i)
            }
        };
        let says = i.and_then(|i| params[i].to_native()).map_or_else(|| func.docs().map(summary).unwrap_or_default(), |p| summary(p.docs));
        Some(Call { name: callee.get().full_text().into(), params: params.iter().map(param).collect(), at: i, says })
    }

    fn is(&self, source: &Source, at: usize) -> Option<About> {
        let root = LinkedNode::new(source.root());
        let leaf = root.leaf_at(at, Side::After)?;
        let told = typst_ide::tooltip(&self.world(source, false), self.document.as_deref(), source, at, Side::After);
        if let Some(Tooltip::Text(says)) = told {
            return Some(About { at: leaf.range(), name: leaf.leaf_text().to_string(), says: says.into() });
        }
        if !matches!(leaf.kind(), SyntaxKind::Ident | SyntaxKind::MathIdent) || ancestors(&leaf).any(|n| n.kind() == SyntaxKind::Params) {
            return None;
        }
        // The last of `a.b.c` is all of it.
        let node = leaf.parent().filter(|p| matches!(p.kind(), SyntaxKind::FieldAccess | SyntaxKind::MathFieldAccess) && p.range().end == leaf.range().end).unwrap_or(&leaf);
        let (name, about) = (leaf.leaf_text().to_string(), |name, says| Some(About { at: leaf.range(), name, says }));
        if !self.own(&root, node.offset())
            && let Some(value) = self.value(node)
        {
            return match &value {
                Value::Func(f) => {
                    let short = written(&format!("#{}", node.get().full_text()));
                    let says = f.docs().map(summary).or_else(|| match typst_ide::tooltip(&self.world(&short, true), None::<&PagedDocument>, &short, 1, Side::After)? {
                        Tooltip::Text(says) => Some(says.into()),
                        Tooltip::Code(_) => None,
                    });
                    about(format!("{name}({})", list(f)), says.unwrap_or_default())
                }
                Value::Type(t) => about(name, summary(t.docs())),
                Value::Symbol(s) => about(name, s.get().into()),
                Value::Module(m) => about(name, format!("a module: {}", defs::cut(&m.scope().iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", "), LINE).0)),
                v => about(format!("{name}: {}", v.ty().long_name()), defs::line(v, LINE).0),
            };
        }
        // What it was, each time.
        if !self.quick {
            return None;
        }
        let library = library(&self.scope, Value::clone);
        let world = Asked { library: &library, ..self.world(source, true) };
        let was = typst::trace::<PagedDocument>(&world, node.span());
        let first = &was.first()?.0;
        let mut each: Vec<String> = was.iter().map(|(v, _)| defs::line(v, LINE / 2).0).collect();
        each.dedup();
        about(format!("{name}: {}", first.ty().long_name()), defs::cut(&each.join(", then "), LINE * 2).0)
    }

    /// What a name, or `a.b`, stands for on the page, without running anything.
    fn value(&self, node: &LinkedNode) -> Option<Value> {
        match node.kind() {
            SyntaxKind::Ident | SyntaxKind::MathIdent => {
                let name = node.leaf_text();
                let builtin = if node.kind() == SyntaxKind::MathIdent { LIBRARY.math.scope() } else { LIBRARY.global.scope() };
                self.scope.get(name).or_else(|| builtin.get(name)).map(|b| b.read().clone())
            }
            SyntaxKind::FieldAccess | SyntaxKind::MathFieldAccess => {
                let (of, field) = (node.children().next()?, node.children().next_back()?);
                let (of, field) = (self.value(&of)?, field.leaf_text().to_string());
                of.field(&field, ()).ok().or_else(|| Some(of.ty().scope().get(&field)?.read().clone()))
            }
            _ => None,
        }
    }

    /// Whether what is named at `at` is so only within these lines: a parameter, in a loop or a block.
    fn own(&self, root: &LinkedNode, at: usize) -> bool {
        let Some(leaf) = root.leaf_at(at, Side::After) else { return false };
        let name = leaf.leaf_text().clone();
        let nothing = written("");
        typst_ide::named_items(&self.world(&nothing, false), leaf, |item| {
            let (ident, function) = match item {
                NamedItem::Var(ident) => (ident, false),
                NamedItem::Fn(ident) => (ident, true),
                _ => return None,
            };
            (*ident.get() == name).then(|| {
                let mut node = root.find(ident.span())?;
                loop {
                    let kind = node.kind();
                    let parent = node.parent()?.clone();
                    if kind == SyntaxKind::LetBinding {
                        return Some(parent.parent().is_some());
                    }
                    if kind == SyntaxKind::Closure && !function || matches!(kind, SyntaxKind::ForLoop | SyntaxKind::CodeBlock) {
                        return Some(true);
                    }
                    node = parent;
                }
            })?
        }).unwrap_or(false)
    }

    /// `run`: what is asked may be found out by running the source.
    fn world<'a>(&'a self, source: &Source, run: bool) -> Asked<'a> {
        Asked { place: self, library: &self.library, main: if run { source.clone() } else { written("") }, source: source.clone() }
    }
}

/// The world as it is asked about.
struct Asked<'a> {
    place: &'a Place,
    library: &'a LazyHash<Library>,
    main: Source,
    source: Source,
}

impl World for Asked<'_> {
    fn library(&self) -> &LazyHash<Library> {
        self.library
    }
    fn book(&self) -> &LazyHash<FontBook> {
        &FONTS.0
    }
    fn main(&self) -> FileId {
        self.main.id()
    }
    fn source(&self, id: FileId) -> FileResult<Source> {
        let all = [&self.main, &self.source].into_iter().chain(&self.place.sources);
        all.into_iter().find(|s| s.id() == id).cloned().ok_or(FileError::AccessDenied)
    }
    fn file(&self, id: FileId) -> FileResult<Bytes> {
        self.place.here.file(id)
    }
    fn font(&self, index: usize) -> Option<Font> {
        FONTS.1.get(index).cloned()
    }
    fn today(&self, _: Option<typst::foundations::Duration>) -> Option<Datetime> {
        None
    }
}

impl IdeWorld for Asked<'_> {
    fn upcast(&self) -> &dyn World {
        self
    }
    fn files(&self) -> Vec<FileId> {
        self.place.names.iter().filter_map(|n| Some(RootedPath::new(VirtualRoot::Project, VirtualPath::new(n).ok()?).intern())).collect()
    }
}

/// The lines a place is in, with all of what is at the top of them.
fn around(text: &str, at: usize) -> Range<usize> {
    let root = typst::syntax::parse(text);
    let (mut start, mut end, mut n) = (0, text.len(), 0);
    for child in root.children() {
        let from = n;
        n += child.len();
        let apart = child.kind() == SyntaxKind::Parbreak || child.kind() == SyntaxKind::Space && text[from..n].contains('\n');
        if apart && n <= at {
            start = n;
        } else if apart {
            end = from.max(at);
            break;
        }
    }
    start..end
}

fn written(text: &str) -> Source {
    let path = VirtualPath::new(if text.is_empty() { "nothing" } else { "here" }).expect("a plain name");
    Source::new(RootedPath::new(VirtualRoot::Project, path).intern(), text.into())
}

/// Where `a.b.c` begins that ends `text`.
fn chain(text: &str) -> Option<usize> {
    let start = text.rfind(|c: char| !c.is_alphanumeric() && !"_-.".contains(c)).map_or(0, |i| i + text[i..].chars().next().map_or(1, char::len_utf8));
    let start = start + text[start..].len() - text[start..].trim_start_matches(['-', '.']).len();
    (!text[start..].is_empty() && text[start..].split('.').all(typst::syntax::is_ident) && !text[..start].ends_with([')', ']', '"', '}'])).then_some(start)
}

fn library(scope: &Scope, as_: impl Fn(&Value) -> Value) -> LazyHash<Library> {
    let mut library = Library::clone(&LIBRARY);
    for (name, binding) in scope.iter() {
        let value = as_(binding.read());
        for module in [&mut library.global, &mut library.math] {
            module.scope_mut().bind(name.clone(), Binding::new(value.clone(), binding.span()));
        }
    }
    LazyHash::new(library)
}

/// Something of the same kind as `value`, with little in it: typst-ide writes all of them out.
fn small(value: &Value, deep: usize) -> Value {
    const FEW: usize = 8;
    match value {
        Value::Array(a) => Value::Array(a.iter().take(if deep == 0 { 0 } else { FEW }).map(|v| small(v, deep - 1)).collect()),
        // Its keys are offered.
        Value::Dict(d) => Value::Dict(d.iter().take(if deep == 0 { 0 } else { MOST }).map(|(k, v)| (k.clone(), small(v, deep - 1))).collect()),
        Value::Str(s) if s.len() > LINE => Value::Str(defs::cut(s, LINE).0.into()),
        Value::Content(c) if c.elem() != TextElem::ELEM => Value::Content(TextElem::packed("\u{2026}")),
        Value::Bytes(_) => Value::Bytes(Bytes::new([])),
        v => v.clone(),
    }
}

fn ancestors<'a>(node: &LinkedNode<'a>) -> impl Iterator<Item = LinkedNode<'a>> {
    std::iter::successors(Some(node.clone()), |n| n.parent().cloned())
}

fn param(p: &ParamInfo) -> String {
    let name = p.name().unwrap_or("_");
    if p.variadic() {
        format!("..{name}")
    } else if p.named() && !p.positional() {
        match p.default().map(|v| v.repr()).filter(|d| d.len() <= 12) {
            Some(d) => format!("{name}: {d}"),
            None => format!("{name}:"),
        }
    } else {
        name.into()
    }
}

/// The parameters of a function, as many as fit in a line.
fn list(f: &Func) -> String {
    let (mut out, mut all) = (String::new(), f.params().filter(|p| p.name() != Some("self")).map(|p| param(&p)));
    for p in all.by_ref() {
        if out.len() + p.len() > LINE {
            return out + ", \u{2026}";
        }
        out += if out.is_empty() { "" } else { ", " };
        out += &p;
    }
    out
}

/// The first sentence of what Typst says of something, without its marks.
fn summary(docs: &str) -> String {
    let (mut out, mut it) = (String::new(), docs.split("\n\n").next().unwrap_or_default().chars().peekable());
    while let Some(c) = it.next() {
        match c {
            // What a reference is called, or else the last of what it is to.
            '@' => {
                let mut to = String::new();
                while let Some(c) = it.next_if(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ':')) { to.push(c) }
                if it.peek() != Some(&'[') {
                    let name = to.trim_end_matches(['.', ':']);
                    out.push_str(name.rsplit(['.', ':']).next().unwrap_or_default());
                    if to.len() > name.len() { return out + "."; }
                }
            }
            '[' => {}
            ']' => if let Some(end) = it.peek().and_then(|c| match c { '(' => Some(')'), '[' => Some(']'), _ => None }) {
                it.by_ref().find(|c| *c == end);
            },
            // `#super[th]` is its "th".
            '#' => while it.next_if(|c| c.is_alphanumeric()).is_some() {},
            '*' | '_' | '`' | '$' => {}
            '.' if it.peek().is_none_or(|c| c.is_whitespace()) && !out.ends_with("e.g") && !out.ends_with("i.e") => return out + ".",
            '\n' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

#[test]
fn what_is_said_of_something_is_words() {
    assert_eq!(summary("Calculates the real $n$#super[th] root of a number.\n\nMore."), "Calculates the real nth root of a number.");
}
