//! What is written in Markdown or LaTeX, or comes from a sheet of cells, as Typst says it: for what
//! is pasted into a Typst document, and for formulas typed in LaTeX by habit.

use std::borrow::Cow;

use crate::error::HubResult;
use crate::kb_edit::{self, Actor};
use crate::{kb, md, space, tex, to_typst};

/// The blocks `text` is in Typst, none if it is best left as it is.
pub(crate) fn as_typst(text: &str) -> HubResult<Vec<String>> {
    let text = text.replace("\r\n", "\n").replace([md::ATOM, OPEN, SHUT], "");
    if let Some(rows) = cells(&text) {
        return Ok(vec![to_typst::table(&rows)]);
    }
    if let Some(lang) = code(&text) {
        return Ok(vec![format!("```{lang}\n{}\n```", text.trim_matches('\n'))]);
    }
    if is_typst(&text) {
        return Ok(Vec::new());
    }
    let markdown = if is_latex(&text) { Latex { rest: &text, out: String::new(), lists: Vec::new() }.all() } else { text };
    let mut kept = Vec::new();
    let markdown = apart(&markdown, &mut kept);
    let markdown = keep(&markdown, &mut kept);
    // As a document of its own, which is then said in Typst.
    let mut sp = space::in_memory();
    let page = kb_edit::create_doc(&mut sp, None, None, &Actor { author: "", at_ms: 0 })?;
    let block = kb::source(&sp.web, &page)[0].obj;
    kb_edit::paste_markdown(&mut sp, &page, &block, 0, &md::parse(&markdown))?;
    let typst = to_typst::of(&kb::page_blocks(&sp.web, &page)?, |_| None);
    Ok(labelled(typst.blocks.into_iter().map(|b| put_back(&b, &kept)).collect()))
}

/// A label of LaTeX, or a mention of one, on its way through Markdown.
const LABEL: char = '\u{e014}';
const MENTION: char = '\u{e015}';
const NAMED: char = '\u{e016}';

fn named(sign: char, name: &str) -> String {
    let name: String = name.trim().chars().map(|c| if c.is_alphanumeric() || "-_:.".contains(c) { c } else { '-' }).collect();
    format!("{sign}{}{NAMED}", name.bytes().map(|b| format!("{b:02x}")).collect::<String>())
}

fn name_of(hex: &str) -> String {
    let bytes: Option<Vec<u8>> = (0..hex.len() / 2).map(|i| u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()).collect();
    bytes.and_then(|b| String::from_utf8(b).ok()).unwrap_or_default()
}

/// A label stands behind the equation before it, and what mentions it refers to it; anything else is
/// mentioned by its name (a heading without a number cannot be referred to).
fn labelled(blocks: Vec<String>) -> Vec<String> {
    let (mut out, mut names): (Vec<String>, Vec<String>) = Default::default();
    for block in blocks {
        match block.strip_prefix(LABEL).and_then(|b| b.strip_suffix(NAMED)).map(name_of) {
            Some(name) => {
                if let Some(last) = out.last_mut().filter(|b| !name.is_empty() && b.starts_with("$ ") && !b.ends_with('>')) {
                    last.push_str(&format!(" <{name}>"));
                    names.push(name);
                }
            }
            None => out.push(block),
        }
    }
    for block in &mut out {
        while let Some((before, (hex, after))) = block.split_once(MENTION).and_then(|(b, a)| Some((b, a.split_once(NAMED)?))) {
            let name = name_of(hex);
            // Typst says itself what it is.
            let plain = before.strip_suffix('(').filter(|_| after.starts_with(')')).unwrap_or(before);
            let kind = ["Equation", "equation", "Eq.", "eq.", "Eqs."].iter().find_map(|k| plain.trim_end_matches([' ', '\u{a0}', '~']).strip_suffix(k));
            *block = if !names.contains(&name) { format!("{before}({name}){after}") }
                else if plain.len() < before.len() { format!("{}@{name}{}", kind.unwrap_or(plain), &after[1..]) }
                else { format!("{}@{name}{after}", kind.unwrap_or(before)) };
        }
    }
    out
}

/// A formula as its page is to show it, dollars and all: in Typst, if it is LaTeX.
pub(crate) fn shown(formula_: &str) -> Cow<'_, str> {
    let latex = ["_{", "^{"].iter().any(|s| formula_.contains(s))
        || formula_.split('\\').skip(1).any(|c| c.starts_with(|c: char| c.is_ascii_alphabetic()));
    let inside = formula_.strip_prefix('$').and_then(|f| f.strip_suffix('$')).filter(|_| latex);
    inside.and_then(|f| said(f, true)).map_or(Cow::Borrowed(formula_), |f| Cow::Owned(format!("$ {f} $")))
}

/// A formula, between its dollars; what is Typst's already may be in it.
pub(crate) fn formula(text: &str) -> Option<String> {
    said(text, false)
}

fn said(text: &str, lenient: bool) -> Option<String> {
    let mut latex = String::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let n = rest.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(rest.len());
        if n > 1 && !latex.ends_with(['\\', '{']) && tex::is_name(&rest[..n]) {
            latex.push('\\');
        }
        let n = n.max(c.len_utf8());
        latex.push_str(&rest[..n]);
        rest = &rest[n..];
    }
    tex::to_typst(&latex, lenient)
}

/// Lines with as many tabs in each: what a sheet copies.
fn cells(text: &str) -> Option<Vec<Vec<String>>> {
    let lines: Vec<_> = text.trim_matches('\n').lines().collect();
    let tabs = lines.first()?.matches('\t').count();
    // A list has its signs and tabs too.
    let list = lines.iter().all(|l| l.split('\t').next().is_some_and(|c| matches!(c.trim(), "\u{2022}" | "\u{25cf}" | "\u{25e6}" | "\u{25aa}" | "\u{b7}" | "o" | "-")));
    let is = !list && lines.len() > 1 && tabs > 0 && !lines[0].starts_with('\t') && lines.iter().all(|l| l.matches('\t').count() == tabs);
    is.then(|| lines.iter().map(|l| l.split('\t').map(|c| c.trim().to_string()).collect()).collect())
        .or_else(|| commas(text.trim_matches('\n')))
}

/// Lines with as many cells in each, and commas between them with no space behind, as in a file of them.
fn commas(text: &str) -> Option<Vec<Vec<String>>> {
    let (mut rows, mut cell, mut quoted) = (vec![Vec::new()], String::new(), false);
    let mut cs = text.chars().peekable();
    while let Some(c) = cs.next() {
        match c {
            '"' if quoted && cs.peek() == Some(&'"') => { cs.next(); cell.push('"') }
            '"' if quoted || cell.is_empty() => quoted = !quoted,
            ',' if !quoted => {
                if cs.peek() == Some(&' ') { return None }
                rows.last_mut()?.push(std::mem::take(&mut cell));
            }
            '\n' if !quoted => {
                rows.last_mut()?.push(std::mem::take(&mut cell));
                rows.push(Vec::new());
            }
            c => cell.push(c),
        }
    }
    rows.last_mut()?.push(cell);
    let wide = rows[0].len();
    (!quoted && rows.len() > 1 && wide > 1 && rows.len() + wide > 4 && rows.iter().all(|r| r.len() == wide) && !text.contains(['{', ';'])).then_some(rows)
}

/// An amount and then words, as in "$100 says that $".
fn is_price(it: &str) -> bool {
    let after = it.trim_start_matches(|c: char| c.is_ascii_digit() || ".,kKmMbB%".contains(c));
    let word = after.strip_prefix(' ').map(|w| w.split(|c: char| !c.is_alphabetic()).next().unwrap_or_default());
    it.starts_with(|c: char| c.is_ascii_digit()) && word.is_some_and(|w| w.len() > 1 && !crate::tex::is_name(w))
}

/// Whether it says what only Typst does.
fn is_typst(text: &str) -> bool {
    let name = |s: &str| s.len() - s.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || "-_.".contains(c)).len();
    let code = text.split('#').skip(1).any(|c| {
        let n = name(c);
        ["let ", "set ", "show ", "show:", "import \""].iter().any(|k| c.starts_with(k)) || c.starts_with(|c: char| c.is_ascii_alphabetic()) && c[n..].starts_with(['(', '['])
    });
    let heading = |l: &str| l.starts_with('=') && l.trim_start_matches('=').starts_with(' ');
    let formula = |l: &str| l.len() > 4 && l.starts_with("$ ") && l.ends_with(" $");
    code || text.contains(" \\\n") || text.lines().any(|l| heading(l) || formula(l))
}

/// The language of lines that are code, "" if that is not clear; None if they are none.
fn code(text: &str) -> Option<&'static str> {
    let lines: Vec<&str> = text.lines().map(str::trim_end).filter(|l| !l.trim().is_empty()).collect();
    let first = lines.first()?;
    if first.starts_with("#!") {
        return Some(if first.contains("python") { "py" } else { "sh" });
    }
    if lines.len() < 2 || text.contains("```") {
        return None;
    }
    if first.starts_with("$ ") && !first.ends_with(" $") {
        return Some("");
    }
    let begins = |l: &str, words: &[&str]| words.iter().any(|w| l.strip_prefix(w).is_some_and(|r| !r.starts_with(|c: char| c.is_alphanumeric())));
    let item = |l: &str| ["- ", "* ", "+ ", "> ", "| "].iter().any(|m| l.starts_with(m)) || l.split_once(['.', ')']).is_some_and(|(n, _)| n.bytes().all(|b| b.is_ascii_digit()));
    let assigns = |l: &str| l.split_once(" = ").is_some_and(|(a, _)| !a.is_empty() && !a.trim_start_matches("let ").trim_start_matches("const ").trim_start_matches("var ").contains(' '));
    let calls = |l: &str| l.ends_with(')') && l.find('(').is_some_and(|n| n > 0 && l[..n].chars().all(|c| c.is_alphanumeric() || "_.".contains(c)));
    let python = |l: &str| l.ends_with(':') && begins(l, &["def", "class", "for", "if", "elif", "else", "while", "with", "try", "except"]) || l.starts_with("from ") && l.contains(" import ") || l.starts_with("import ") && !l.contains([';', '"']);
    let shell = |l: &str| ["; do", "; then"].iter().any(|e| l.ends_with(e)) || matches!(l, "done" | "fi" | "esac");
    let c = |l: &str| ["#include <", "#include \"", "#define ", "#ifdef ", "#ifndef ", "#endif"].iter().any(|d| l.starts_with(d));
    let is = |full: &&str| {
        let l = full.trim_start();
        python(l) || shell(l) || c(l) || l.ends_with(['{', '}', ';']) || matches!(l, ")" | "]" | ");" | "}," | "],") || assigns(l) || calls(l)
            || begins(l, &["return", "const", "let", "fn", "pub", "#[", "//"])
            || !item(l) && (full.starts_with("  ") || full.starts_with('\t'))
    };
    if 2 * lines.iter().filter(|l| is(l)).count() < lines.len() || lines.iter().all(|l| l.starts_with([' ', '\t'])) || text.contains("\\begin{") {
        return None;
    }
    let any = |f: &dyn Fn(&str) -> bool| lines.iter().any(|l| f(l.trim_start()));
    Some(match () {
        () if any(&c) => "c",
        () if any(&python) => "py",
        () if any(&shell) => "sh",
        () if first.starts_with(['{', '[']) && serde_json::from_str::<serde_json::Value>(text).is_ok() => "json",
        () if any(&|l| l.starts_with("fn ") || l.starts_with("let mut ")) => "rust",
        () if any(&|l| l.starts_with("const ") || l.starts_with("function ") || l.starts_with("let ")) => "js",
        () => "",
    })
}

// ── what Markdown's reader has no place for ──

/// Around the number of something that is kept as it is to be in Typst.
const OPEN: char = '\u{e010}';
const SHUT: char = '\u{e011}';

fn put_back(block: &str, kept: &[String]) -> String {
    let mut parts = block.split(OPEN);
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let Some((it, after)) = part.split_once(SHUT).and_then(|(n, after)| Some((kept.get(n.parse::<usize>().ok()?)?, after))) else { continue };
        out.push_str(it);
        // Text does not run on from a call.
        if it.starts_with('#') && after.starts_with(['(', '[', ';', '.']) { out.push(';') }
        out.push_str(after);
    }
    out
}

fn hold(it: String, kept: &mut Vec<String>) -> String {
    kept.push(it);
    format!("{OPEN}{}{SHUT}", kept.len() - 1)
}

/// Takes out what is on lines of its own, the lines across the page, and puts footnotes where they are referred to.
fn apart(text: &str, kept: &mut Vec<String>) -> String {
    let note = |l: &str| l.strip_prefix("[^").and_then(|l| l.split_once("]:")).map(|(n, said)| (format!("[^{n}]"), said.trim().to_string()));
    let (mut out, mut notes, mut fenced, mut blank) = (String::new(), Vec::new(), false, true);
    for line in text.lines() {
        let l = line.trim();
        fenced ^= l.starts_with("```");
        let across = l.len() > 2 && ['-', '*', '_'].iter().any(|c| l.chars().all(|k| k == *c));
        if fenced {
            out.push_str(line);
        } else if across && blank {
            out.push_str(&format!("{}\n", hold("#line(length: 100%)".into(), kept)));
        } else if let Some(n) = note(l) {
            notes.push(n);
        } else {
            out.push_str(line);
        }
        out.push('\n');
        blank = l.is_empty();
    }
    for (mark, said) in notes {
        if out.contains(&mark) {
            let it = hold(format!("#footnote[{}]", to_typst::escaped(&said)), kept);
            out = out.replace(&mark, &it);
        } else {
            out.push_str(&format!("\n{mark}: {said}\n"));
        }
    }
    out
}

/// Takes links, formulas and struck out words out of the text, but not out of code.
fn keep(text: &str, kept: &mut Vec<String>) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let line = out.rsplit('\n').next().unwrap_or_default();
        let cell = line.trim_start().starts_with('|');
        let taken = match c {
            '`' if cell => between(rest, "`").map(|(it, n)| (to_typst::raw(it), n)),
            '<' if cell => ["<br>", "<br/>", "<br />"].iter().find(|b| rest.starts_with(**b)).map(|b| (" \\ ".into(), b.len())),
            'h' if rest.starts_with("https://") || rest.starts_with("http://") => {
                let n = rest.find(|c: char| c.is_whitespace() || "|<>\"[]".contains(c)).unwrap_or(rest.len());
                Some((rest[..n].to_string(), n))
            }
            '!' if rest.starts_with("![") => md::link(&rest[1..]).filter(|l| l.1.starts_with("http")).map(|(name, url, n)| {
                (format!("#link(\"{}\")[{}]", url.replace(['"', '\\'], ""), if name.is_empty() { "picture".into() } else { to_typst::escaped(name) }), n + 1)
            }).or_else(|| md::link(&rest[1..]).map(|(name, _, n)| (to_typst::escaped(name), n + 1))),
            '`' => {
                let ticks = &rest[..rest.len() - rest.trim_start_matches('`').len()];
                let to = rest[ticks.len()..].find(ticks).map_or(rest.len(), |n| n + 2 * ticks.len());
                out.push_str(&rest[..to]);
                rest = &rest[to..];
                continue;
            }
            '$' if rest.starts_with("$$") => {
                let to = rest[2..].find("$$").map_or(2, |n| n + 4);
                // In the middle of a line it is displayed there too.
                let among = !line.trim().is_empty() || !rest[to..].split('\n').next().unwrap_or_default().trim().is_empty();
                if let Some(it) = rest[2..to].strip_suffix("$$").filter(|_| among).and_then(formula) {
                    out.push_str(&hold(format!("$ {it} $"), kept));
                } else {
                    out.push_str(&rest[..to]);
                }
                rest = &rest[to..];
                continue;
            }
            '$' if between(rest, "$").is_some_and(|(it, _)| is_price(it)) => Some(("\\$".into(), 1)),
            '$' => between(rest, "$").filter(|(it, n)| !it.starts_with(' ') && !it.ends_with(' ') && !rest[*n..].starts_with(|c: char| c.is_ascii_digit() || c == '$'))
                .and_then(|(it, n)| Some((format!("${}$", if it.contains("_(") || it.contains("^(") { it.to_string() } else { formula(it)? }), n))),
            '~' => between(rest, "~~").map(|(it, n)| (format!("#strike[{}]", to_typst::escaped(it)), n)),
            // The first row is bold as it is.
            '*' if cell && rest.starts_with("**") => between(rest, "**").map(|(it, n)| {
                let first = !out.rsplit('\n').nth(1).unwrap_or_default().trim_start().starts_with('|');
                (if first { to_typst::escaped(it) } else { format!("*{}*", to_typst::escaped(it)) }, n)
            }),
            '*' if cell => between(rest, "*").filter(|(it, _)| !it.starts_with(' ') && !it.ends_with(' ')).map(|(it, n)| (format!("_{}_", to_typst::escaped(it)), n)),
            '[' => {
                let item = line.trim().strip_prefix(['-', '*', '+']).is_some_and(str::is_empty);
                let done = [("[ ] ", "\u{2610}"), ("[x] ", "\u{2611}"), ("[X] ", "\u{2611}")].iter().find(|b| item && rest.starts_with(b.0));
                match done {
                    Some((mark, sign)) => Some((format!("{sign} "), mark.len())),
                    None => md::link(rest).filter(|l| ["https://", "http://", "mailto:", "nool:"].iter().any(|s| l.1.starts_with(s)))
                        .map(|(name, url, n)| (format!("#link(\"{}\")[{}]", url.replace(['"', '\\'], ""), to_typst::escaped(name)), n)),
                }
            }
            _ => None,
        };
        match taken {
            Some((it, n)) => {
                out.push_str(&hold(it, kept));
                rest = &rest[n..];
            }
            None => {
                out.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    out
}

/// What is on this line between two of `mark`, the first of which `text` begins with; and its length with them.
fn between<'a>(text: &'a str, mark: &str) -> Option<(&'a str, usize)> {
    let it = text.strip_prefix(mark)?.split('\n').next()?;
    let n = it.match_indices(mark).map(|m| m.0).find(|n| mark != "$" || !it[..*n].ends_with('\\')).filter(|n| *n > 0)?;
    Some((&it[..n], n + 2 * mark.len()))
}

// ── LaTeX ──

/// Whether it has commands with something in braces, or the like, that are not in a formula.
fn is_latex(text: &str) -> bool {
    let mut formula = false;
    let prose: String = text.replace("\\$", "").split('$').map(|part| { formula = !formula; if formula { part } else { "" } }).collect();
    prose.contains("\\begin{") || prose.contains("\\item ") || prose.contains("\\[") || prose.contains("\\(")
        || prose.split('\\').skip(1).any(|c| c.trim_start_matches(|c: char| c.is_ascii_alphabetic()).starts_with(['{', '*', '[']) && c.starts_with(|c: char| c.is_ascii_alphabetic()))
}

/// Prose, as Markdown.
struct Latex<'a> {
    rest: &'a str,
    out: String,
    /// The marks of the lists it is in.
    lists: Vec<&'static str>,
}

impl<'a> Latex<'a> {
    fn all(mut self) -> String {
        while let Some(c) = self.rest.chars().next() {
            let at = self.rest;
            self.rest = &at[c.len_utf8()..];
            match c {
                '\\' => self.command(),
                '%' => self.rest = at.find('\n').map_or("", |n| &at[n..]),
                '$' => {
                    let mark = if at.starts_with("$$") { "$$" } else { "$" };
                    let to = at[mark.len()..].match_indices(mark).map(|m| m.0).find(|n| !at[..mark.len() + n].ends_with('\\')).map_or(mark.len(), |n| n + 2 * mark.len());
                    self.out.push_str(&at[..to]);
                    self.rest = &at[to..];
                }
                '~' => self.out.push('\u{a0}'),
                '{' | '}' => {}
                '`' if at.starts_with("``") => { self.out.push('"'); self.rest = &at[2..] }
                '\'' if at.starts_with("''") => { self.out.push('"'); self.rest = &at[2..] }
                // How it is indented says nothing.
                ' ' | '\t' if self.out.ends_with('\n') => {}
                c => self.out.push(c),
            }
        }
        self.out
    }

    /// What is in the braces that come next.
    fn group(&mut self) -> &'a str {
        let at = self.rest.trim_start();
        if !at.starts_with('{') {
            return "";
        }
        let mut deep = 0;
        let end = at.char_indices().find(|(_, c)| {
            deep += i32::from(*c == '{') - i32::from(*c == '}');
            deep == 0
        });
        let end = end.map_or(at.len(), |e| e.0);
        self.rest = at.get(end + 1..).unwrap_or_default();
        &at[1..end]
    }

    /// The same, said in Markdown, on one line.
    fn said(&mut self) -> String {
        let it = Latex { rest: self.group(), out: String::new(), lists: Vec::new() }.all();
        it.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// Up to `end`, as a formula of its own.
    fn display(&mut self, end: &str) {
        let (it, rest) = self.rest.split_once(end).unwrap_or((self.rest, ""));
        self.rest = rest;
        let (it, label) = match it.split_once("\\label{").and_then(|(before, after)| Some((before, after.split_once('}')?))) {
            Some((before, (name, after))) => (format!("{before}{after}"), named(LABEL, name)),
            None => (it.to_string(), String::new()),
        };
        self.out.push_str(&format!("\n\n$${}$$\n\n{label}\n\n", it.trim().trim_end_matches(['.', ',']).replace('\n', " ")));
    }

    fn command(&mut self) {
        let n = self.rest.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(self.rest.len());
        let (name, rest) = if n > 0 { self.rest.split_at(n) } else { self.rest.split_at(self.rest.chars().next().map_or(0, char::len_utf8)) };
        self.rest = rest.strip_prefix('*').filter(|_| n > 0).unwrap_or(rest);
        // `[..]`, what it may be given, is of no use here.
        if n > 0 && self.rest.starts_with('[') && let Some(to) = self.rest.find(']') {
            self.rest = &self.rest[to + 1..];
        }
        let around = |mark: &str, it: String| if it.is_empty() { it } else { format!("{mark}{it}{mark}") };
        let put = match name {
            "part" | "chapter" | "section" | "title" => format!("\n\n# {}\n\n", self.said()),
            "subsection" => format!("\n\n## {}\n\n", self.said()),
            "subsubsection" => format!("\n\n### {}\n\n", self.said()),
            "paragraph" | "subparagraph" => format!("\n\n**{}** ", self.said()),
            "textbf" => around("**", self.said()),
            "emph" | "textit" | "textsl" => around("*", self.said()),
            "texttt" | "verb" => around("`", self.group().to_string()),
            "href" => { let to = self.group(); format!("[{}]({to})", self.said()) }
            "cite" | "citep" | "citet" | "citealp" | "autocite" | "textcite" | "parencite" => format!("[{}]", self.group()),
            "ref" | "eqref" | "autoref" | "cref" | "Cref" => named(MENTION, self.group()),
            "label" => format!("\n\n{}\n\n", named(LABEL, self.group())),
            "footnote" => format!(" ({})", self.said()),
            "includegraphics" | "bibliographystyle" | "bibliography" | "documentclass" | "usepackage" | "vspace" | "hspace" => { self.group(); String::new() }
            "ldots" | "dots" => "\u{2026}".into(),
            "[" => return self.display("\\]"),
            "(" => {
                let (it, rest) = self.rest.split_once("\\)").unwrap_or((self.rest, ""));
                self.rest = rest;
                format!("${}$", it.trim())
            }
            "\\" | "newline" | "par" => "\n\n".into(),
            "item" => format!("\n{}{} ", "  ".repeat(self.lists.len().saturating_sub(1)), self.lists.last().unwrap_or(&"-")),
            "begin" => return self.begin(),
            "end" => {
                if matches!(self.group(), "itemize" | "enumerate" | "description") { self.lists.pop(); }
                "\n\n".into()
            }
            // Of what it does not know, what is in its braces: that is text still to come.
            _ if n > 0 => { self.rest = self.rest.trim_start_matches(' '); String::new() }
            " " | "," | ";" => " ".into(),
            sign => sign.into(),
        };
        self.out.push_str(&put);
    }

    fn begin(&mut self) {
        let kind = self.group();
        match kind.trim_end_matches('*') {
            "equation" | "align" | "gather" | "multline" | "displaymath" | "eqnarray" => self.display(&format!("\\end{{{kind}}}")),
            "verbatim" | "lstlisting" => {
                let (it, rest) = self.rest.split_once(&format!("\\end{{{kind}}}")).unwrap_or((self.rest, ""));
                self.rest = rest;
                self.out.push_str(&format!("\n\n```\n{}\n```\n\n", it.trim_matches('\n')));
            }
            "tabular" | "tabularx" | "longtable" => {
                let (it, rest) = self.rest.split_once(&format!("\\end{{{kind}}}")).unwrap_or((self.rest, ""));
                self.rest = it;
                if kind == "tabularx" { self.group(); }
                self.group();
                let mut all = std::mem::replace(&mut self.rest, rest).to_string();
                for rule in ["\\hline", "\\toprule", "\\midrule", "\\bottomrule"] { all = all.replace(rule, ""); }
                let all = all.replace("\\&", "\u{e013}");
                let said = |cell: &str| Latex { rest: cell.trim(), out: String::new(), lists: Vec::new() }.all().split_whitespace().collect::<Vec<_>>().join(" ").replace('|', "\\|").replace('\u{e013}', "&");
                let rows: Vec<Vec<String>> = all.split("\\\\").filter(|r| !r.trim().is_empty()).map(|r| r.split('&').map(said).collect()).collect();
                self.out.push_str("\n\n");
                for (i, row) in rows.iter().enumerate() {
                    self.out.push_str(&format!("| {} |\n", row.join(" | ")));
                    if i == 0 { self.out.push_str(&format!("{}|\n", "|---".repeat(row.len()))); }
                }
                self.out.push('\n');
            }
            "itemize" | "description" => self.lists.push("-"),
            "enumerate" => self.lists.push("1."),
            _ => self.out.push_str("\n\n"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::to_typst::tests::wrong;

    fn said(text: &str) -> HubResult<Vec<String>> {
        let blocks = as_typst(text)?;
        assert_eq!(wrong(&blocks), Vec::<String>::new());
        Ok(blocks)
    }

    #[test]
    fn markdown_is_said_in_typst() {
        let all = said("# A *title*\n\nSome **bold**, ~~no~~, $\\frac{1}{2}$ and [a link](https://x.org/a_b), `[x](https://y)`.\n\n- [ ] do\n- [x] done\n\n\
                            > said\n\n| a | $\\alpha$ |\n|---|---|\n| **1** | 2 |\n\n```py\n~~x~~ = 1\n```").unwrap();
        assert_eq!(all, [
            "= A _title_",
            "Some *bold*, #strike[no], $frac(1, 2)$ and #link(\"https://x.org/a_b\")[a link], `[x](https://y)`.",
            "- \u{2610} do\n- \u{2611} done",
            "#quote(block: true)[said]",
            "#table(\n  columns: (auto, auto),\n  table.header([*a*], [*$alpha$*]),\n  [*1*], [2],\n)",
            "```py\n~~x~~ = 1\n```",
        ]);
    }

    #[test]
    fn what_mail_and_editors_copy() {
        let as_is = |t: &str| said(t).unwrap();
        assert_eq!(as_is("From: Jo <jo@x.org>\nSubject: C# and #tags, $5 to $6"), ["From: Jo \\<jo\\@x.org> \\\nSubject: C\\# and \\#tags, \\$5 to \\$6"]);
        assert_eq!(as_is("Send the <draft> to Priya."), ["Send the \\<draft> to Priya."]);
        assert_eq!(as_is("***both***\n\n---\n\nSo[^1] it is.\n\n[^1]: A note."), ["*_both_*", "#line(length: 100%)", "So#footnote[A note.] it is."]);
        assert_eq!(as_is("> l1\n> l2\n>\n> l3"), ["#quote(block: true)[l1 \\\nl2\n\nl3]"]);
        assert_eq!(as_is("![A bird](https://x.org/a.png)"), ["#link(\"https://x.org/a.png\")[A bird]"]);
        assert_eq!(as_is("| a |\n|---|\n| x \\| `y_1`<br>*it* https://x.org/a_b |"), ["#table(\n  columns: (auto,),\n  table.header([*a*]),\n  [x | `y_1` \\ _it_ https://x.org/a_b],\n)"]);
        for (lang, text) in [
            ("sh", "#!/bin/bash\n# back up\ncp \"$f\" \"/backup/$(date +%F)_$f\""),
            ("sh", "# back up\nfor f in *.csv; do\n  cp \"$f\" /backup\ndone"),
            ("", "$ ls -la\ntotal 48\n$ echo $HOME"),
            ("c", "#include <stdio.h>\n#define N 10\n\nint main(void) {\n\treturn 0;\n}"),
            ("py", "import os\n\nclass Tube:\n    label = \"a_b\"  # not\n\n    def __init__(self, n):\n        self.n = n * 2"),
            ("json", "{\n  \"a\": [1, 2]\n}"),
        ] {
            assert_eq!(as_typst(text).unwrap(), [format!("```{lang}\n{text}\n```")]);
        }
        for typst in ["#let x = 2 ** 3", "= A\n#lorem(5)", "so \\\nit is", "$ x = 1 $", "#link(\"https://b\")[a]"] {
            assert!(as_typst(typst).unwrap().is_empty(), "{typst}");
        }
        assert_eq!(as_is("- a\n- b\n  - c"), ["- a\n- b\n  - c"]);
        assert_eq!(as_is("Dear all,\nwe meet at 5 (room 4)\nBring notes; please"), ["Dear all, \\\nwe meet at 5 (room 4) \\\nBring notes; please"]);
        assert_eq!(as_is("With $alpha$, $E = mc^2$ and $sum_(i=0)^n i$."), ["With $alpha$, $E = m c^2$ and $sum_(i=0)^n i$."]);
    }

    #[test]
    fn latex_is_said_in_typst() {
        let all = said("\\section{Main \\emph{result}} % why\nWe show ``it'' in~5\\% of \\textbf{all $x_{i}$} cases \\cite{knuth}.\n\\begin{equation}\\label{eq:a}\n  a = \\frac{b}{c}.\n\\end{equation}\n\
                            Then \\(y^2\\) and\n\\begin{itemize}\n  \\item one\n  \\item two\n    \\begin{enumerate}\\item in it\\end{enumerate}\n\\end{itemize}\n\\begin{align}a &= b \\\\ &= c\\end{align}").unwrap();
        assert_eq!(all, [
            "= Main _result_",
            "We show \"it\" in\u{a0}5% of *all $x_i$* cases \\[knuth\\].",
            "$ a = frac(b, c) $ <eq:a>",
            "Then $y^2$ and",
            "- one\n- two\n  + in it",
            "$ a & = b \\ & = c $",
        ]);
    }

    #[test]
    fn labels_of_latex_are_referred_to() {
        let all = as_typst("\\section{Model}\\label{sec:m}\nBy Equation~\\eqref{eq:l_q} and (\\ref{eq:l_q}), not \\ref{fig:x}, in \\ref{sec:m}.\n\\begin{align}\n  L &= 1 \\label{eq:l_q}\n\\end{align}").unwrap();
        assert_eq!(all, ["= Model", "By @eq:l_q and @eq:l_q, not (fig:x), in (sec:m).", "$ L & = 1 $ <eq:l_q>"]);
    }

    #[test]
    fn prices_and_slashes_stay() {
        assert_eq!(said("Meeting 14:00 // room 2.11").unwrap(), ["Meeting 14:00 /\\/ room 2.11"]);
        assert_eq!(said("Vera // away\nsee https://x.org/a // b").unwrap(), ["Vera /\\/ away \\\nsee https://x.org/a /\\/ b"]);
        assert_eq!(said("ok. $100 says it's the sensor ;) $$$").unwrap(), ["ok. \\$100 says it's the sensor ;) \\$\\$\\$"]);
        assert_eq!(said("energy $2 pi$ or $2 x$").unwrap(), ["energy $2 pi$ or $2 x$"]);
        assert_eq!(said("![the hall](hall.png)").unwrap(), ["the hall"]);
    }

    #[test]
    fn a_sheet_is_a_table() {
        assert_eq!(as_typst("a\tb\n1\t#2\n").unwrap(), ["#table(\n  columns: (auto, auto),\n  table.header([*a*], [*b*]),\n  [1], [\\#2],\n)"]);
    }

    #[test]
    fn files_of_cells_and_latex_tables() {
        assert_eq!(as_typst("a,b,c\n1,\"say \"\"hi\"\", 2\",3").unwrap(), ["#table(\n  columns: (auto, auto, auto),\n  table.header([*a*], [*b*], [*c*]),\n  [1], [say \"hi\", 2], [3],\n)"]);
        assert_eq!(said("Dear Jo,\nyes, and no").unwrap(), ["Dear Jo, \\\nyes, and no"]);
        assert_eq!(said("\\begin{table}\n\\begin{tabular}{l|r}\n\\hline\nMedium & Rate \\\\ \\hline\n\\textbf{LB} & $x_1$ \\\\\n\\end{tabular}\n\\end{table}").unwrap(),
            ["#table(\n  columns: (auto, auto),\n  table.header([*Medium*], [*Rate*]),\n  [*LB*], [$x_1$],\n)"]);
        assert_eq!(said("see https://x.org/a_b#c and <https://x.org/~d>.").unwrap(), ["see https://x.org/a_b#c and \\<https://x.org/~d>."]);
    }

    #[test]
    fn a_formula_typed_as_in_latex() {
        assert_eq!(formula(" \\alpha + \\frac{a}{b} ").as_deref(), Some("alpha + frac(a, b)"));
        assert_eq!(formula("alpha + x_{ij}").as_deref(), Some("alpha + x_(i j)"));
        assert_eq!(formula("\\nothing{a}"), None);
        assert_eq!((shown("$ \\sqrt{x} $"), shown("$ sqrt(x_i) $")), ("$ sqrt(x) $".into(), "$ sqrt(x_i) $".into()));
    }

    #[test]
    fn latex_of_our_field() {
        let one = |t: &str| as_typst(t).unwrap().join("|");
        assert_eq!(one("Thus $$ x = y $$ holds."), "Thus $ x = y $ holds.");
        assert_eq!(one("Sample $r \\xleftarrow{\\$} q$ and $R = g^r$."), "Sample $r limits(<--)^(\\$) q$ and $R = g^r$.");
        assert_eq!(one("| **a** | b |\n|---|---|\n| **1** | 2 |"), "#table(\n  columns: (auto, auto),\n  table.header([*a*], [*b*]),\n  [*1*], [2],\n)");
        assert_eq!(shown("$a \\equiv b \\pmod q$"), "$ a equiv b quad \"(\"mod q\")\" $");
        assert_eq!(shown("$a \\foo b$"), "$ a upright(\"\\\\foo\") b $");
        assert!(formula("a \\foo b").is_none());
    }
}
