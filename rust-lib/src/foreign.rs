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
    let markdown = if is_latex(&text) { Latex { rest: &text, out: String::new(), lists: Vec::new() }.all() } else { text };
    let mut kept = Vec::new();
    let markdown = keep(&markdown, &mut kept);
    // As a document of its own, which is then said in Typst.
    let mut sp = space::in_memory();
    let page = kb_edit::create_doc(&mut sp, None, None, &Actor { author: "", at_ms: 0 })?;
    let block = kb::source(&sp.web, &page)[0].obj;
    kb_edit::paste_markdown(&mut sp, &page, &block, 0, &md::parse(&markdown))?;
    let typst = to_typst::of(&kb::page_blocks(&sp.web, &page)?, |_| None);
    Ok(typst.blocks.into_iter().map(|b| put_back(&b, &kept)).collect())
}

/// A formula as its page is to show it, dollars and all: in Typst, if it is LaTeX.
pub(crate) fn shown(formula_: &str) -> Cow<'_, str> {
    let latex = ["_{", "^{"].iter().any(|s| formula_.contains(s))
        || formula_.split('\\').skip(1).any(|c| c.starts_with(|c: char| c.is_ascii_alphabetic()));
    let inside = formula_.strip_prefix('$').and_then(|f| f.strip_suffix('$')).filter(|_| latex);
    inside.and_then(formula).map_or(Cow::Borrowed(formula_), |f| Cow::Owned(format!("$ {f} $")))
}

/// A formula, between its dollars; what is Typst's already may be in it.
pub(crate) fn formula(text: &str) -> Option<String> {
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
    tex::to_typst(&latex)
}

/// Lines with as many tabs in each: what a sheet copies.
fn cells(text: &str) -> Option<Vec<Vec<String>>> {
    let lines: Vec<_> = text.trim_matches('\n').lines().collect();
    let tabs = lines.first()?.matches('\t').count();
    let is = lines.len() > 1 && tabs > 0 && !lines[0].starts_with('\t') && lines.iter().all(|l| l.matches('\t').count() == tabs);
    is.then(|| lines.iter().map(|l| l.split('\t').map(|c| c.trim().to_string()).collect()).collect())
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

/// Takes links, formulas and struck out words out of the text, but not out of code.
fn keep(text: &str, kept: &mut Vec<String>) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let line = out.rsplit('\n').next().unwrap_or_default();
        let taken = match c {
            '`' => {
                let ticks = &rest[..rest.len() - rest.trim_start_matches('`').len()];
                let to = rest[ticks.len()..].find(ticks).map_or(rest.len(), |n| n + 2 * ticks.len());
                out.push_str(&rest[..to]);
                rest = &rest[to..];
                continue;
            }
            '$' if rest.starts_with("$$") => {
                let to = rest[2..].find("$$").map_or(2, |n| n + 4);
                out.push_str(&rest[..to]);
                rest = &rest[to..];
                continue;
            }
            '$' => between(rest, "$").filter(|(it, n)| !it.starts_with(' ') && !it.ends_with(' ') && !rest[*n..].starts_with(|c: char| c.is_ascii_digit()))
                .and_then(|(it, n)| Some((format!("${}$", tex::to_typst(it)?), n))),
            '~' => between(rest, "~~").map(|(it, n)| (format!("#strike[{}]", to_typst::escaped(it)), n)),
            '*' if line.trim_start().starts_with('|') => between(rest, "**").map(|(it, n)| (format!("*{}*", to_typst::escaped(it)), n)),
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
                out.push_str(&format!("{OPEN}{}{SHUT}", kept.len()));
                kept.push(it);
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
    let n = it.find(mark).filter(|n| *n > 0)?;
    Some((&it[..n], n + 2 * mark.len()))
}

// ── LaTeX ──

/// Whether it has commands with something in braces, or the like, that are not in a formula.
fn is_latex(text: &str) -> bool {
    let mut formula = false;
    let prose: String = text.split('$').map(|part| { formula = !formula; if formula { part } else { "" } }).collect();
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
                    let to = at[mark.len()..].find(mark).map_or(mark.len(), |n| n + 2 * mark.len());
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
        let it = match it.split_once("\\label{") {
            Some((before, after)) => format!("{before}{}", after.split_once('}').map_or("", |a| a.1)),
            None => it.to_string(),
        };
        self.out.push_str(&format!("\n\n$${}$$\n\n", it.trim().trim_end_matches(['.', ',']).replace('\n', " ")));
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
            "ref" | "eqref" | "autoref" | "cref" | "Cref" => format!("({})", self.group()),
            "footnote" => format!(" ({})", self.said()),
            "label" | "includegraphics" | "bibliographystyle" | "bibliography" | "documentclass" | "usepackage" | "vspace" | "hspace" => { self.group(); String::new() }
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
            "#table(\n  columns: 2,\n  table.header([a], [$alpha$]),\n  [*1*], [2],\n)",
            "```py\n~~x~~ = 1\n```",
        ]);
    }

    #[test]
    fn latex_is_said_in_typst() {
        let all = said("\\section{Main \\emph{result}} % why\nWe show ``it'' in~5\\% of \\textbf{all $x_{i}$} cases \\cite{knuth}.\n\\begin{equation}\\label{eq:a}\n  a = \\frac{b}{c}.\n\\end{equation}\n\
                            Then \\(y^2\\) and\n\\begin{itemize}\n  \\item one\n  \\item two\n    \\begin{enumerate}\\item in it\\end{enumerate}\n\\end{itemize}\n\\begin{align}a &= b \\\\ &= c\\end{align}").unwrap();
        assert_eq!(all, [
            "= Main _result_",
            "We show \"it\" in\u{a0}5% of *all $x_i$* cases \\[knuth\\].",
            "$ a = frac(b, c) $",
            "Then $y^2$ and",
            "- one\n- two\n  + in it",
            "$ a & = b \\ & = c $",
        ]);
    }

    #[test]
    fn a_sheet_is_a_table() {
        assert_eq!(as_typst("a\tb\n1\t#2\n").unwrap(), ["#table(\n  columns: 2,\n  table.header([a], [b]),\n  [1], [\\#2],\n)"]);
    }

    #[test]
    fn a_formula_typed_as_in_latex() {
        assert_eq!(formula(" \\alpha + \\frac{a}{b} ").as_deref(), Some("alpha + frac(a, b)"));
        assert_eq!(formula("alpha + x_{ij}").as_deref(), Some("alpha + x_(i j)"));
        assert_eq!(formula("\\nothing{a}"), None);
        assert_eq!((shown("$ \\sqrt{x} $"), shown("$ sqrt(x_i) $")), ("$ sqrt(x) $".into(), "$ sqrt(x_i) $".into()));
    }
}
