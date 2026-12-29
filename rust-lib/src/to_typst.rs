//! A document as Typst writes it: the blocks of one that says the same.

use std::collections::BTreeMap;

use hashseq::Id;

use crate::error::core_id;
use crate::generated::nool_module_types::nool as t;
use crate::{kb, tex};

/// The blocks, and the files they call by name.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Typst {
    pub blocks: Vec<String>,
    pub files: BTreeMap<String, Id>,
}

/// `file` names a picture.
pub(crate) fn of(page: &t::KbPageRender, file: impl Fn(&Id) -> Option<String>) -> Typst {
    let mut writer = Writer { file, leaves: &page.leaves, files: BTreeMap::new() };
    let blocks = writer.blocks(&page.tree);
    Typst { blocks, files: writer.files }
}

struct Writer<'a, F> {
    file: F,
    leaves: &'a [t::KbLeaf],
    files: BTreeMap<String, Id>,
}

impl<F: Fn(&Id) -> Option<String>> Writer<'_, F> {
    /// Items that follow each other are one list.
    fn blocks(&mut self, nodes: &[t::KbNode]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let (mut list, mut quote) = (false, false);
        for node in nodes {
            let said = matches!(node, t::KbNode::MapLeaf(l) if self.leaves[l.leaf as usize].kind == "quote");
            let (text, item) = match node {
                t::KbNode::MapLeaf(l) => {
                    let leaf = &self.leaves[l.leaf as usize];
                    (self.leaf(leaf), kb::list_kind(&leaf.kind).is_some())
                }
                t::KbNode::MapChildrenContainer(c) => (self.columns(&c.children), false),
            };
            if text.trim().is_empty() {
                continue;
            }
            match out.last_mut() {
                Some(last) if item && list => *last += &format!("\n{text}"),
                Some(last) if said && quote => {
                    last.pop();
                    *last += &format!("\n\n{}", text.trim_start_matches("#quote(block: true)["));
                }
                _ => out.push(text),
            }
            (list, quote) = (item, said);
        }
        out
    }

    /// What is side by side.
    fn columns(&mut self, nodes: &[t::KbNode]) -> String {
        let columns: Vec<String> = nodes.iter().map(|n| {
            let inside = if let t::KbNode::MapChildrenContainer(c) = n { self.blocks(&c.children) } else { self.blocks(std::slice::from_ref(n)) };
            format!("  [\n{}\n  ],\n", inside.join("\n\n"))
        }).collect();
        format!("#grid(\n  columns: ({}),\n  gutter: 1.5em,\n{})", "1fr, ".repeat(columns.len()).trim_end(), columns.concat())
    }

    fn leaf(&mut self, leaf: &t::KbLeaf) -> String {
        let text = leaf.text.replace('\u{FFFC}', "");
        if let Some(lang) = leaf.kind.strip_prefix(kb::CODE) {
            let fence = "`".repeat(3.max(longest(&text) + 1));
            return format!("{fence}{}\n{text}\n{fence}", lang.trim_start_matches(':'));
        }
        if leaf.kind == kb::EQUATION {
            return match tex::to_typst(&text, false) {
                Some(math) => format!("$ {math} $"),
                None => format!("```latex\n{text}\n```"),
            };
        }
        let mut out = self.words(leaf);
        let hashes = kb::heading_level(&leaf.text);
        if hashes > 0 {
            out = format!("{} {}", "=".repeat(hashes), out.trim_start().trim_start_matches("\\#").trim_start());
        } else if let Some(item) = kb::list_kind(&leaf.kind) {
            let mark = if item.numbered { item.start.map_or("+".into(), |n| format!("{n}.")) } else { "-".to_string() };
            out = format!("{}{mark} {}", "  ".repeat(item.level), out.replace('\n', " "));
        } else if leaf.kind == "quote" {
            out = format!("#quote(block: true)[{out}]");
        }
        let mut parts = vec![out];
        for e in &leaf.embeds {
            match e {
                t::KbEmbed::MapIndexKindPayload(e) if e.kind == t::KbEmbed_MapIndexKindPayload_Kind::Image => {
                    let artifact = core_id(&e.payload);
                    if let Some(name) = (self.file)(&artifact) {
                        parts.push(format!("#image(\"{name}\")"));
                        self.files.insert(name, artifact);
                    }
                }
                t::KbEmbed::Table(table) => parts.push(rows(&table.rows)),
                _ => {}
            }
        }
        parts.retain(|p| !p.trim().is_empty());
        parts.join("\n\n")
    }

    /// The text with what is marked in it, and the pages it links to.
    fn words(&mut self, leaf: &t::KbLeaf) -> String {
        let mut links = leaf.embeds.iter().filter_map(|e| match e {
            t::KbEmbed::Page(p) => Some((p.index, format!("#link(\"nool:{}\")[{}]", hex::encode(core_id(&p.payload).0), escaped(&p.title)))),
            _ => None,
        }).collect::<BTreeMap<_, _>>();
        let (mut out, mut at) = (String::new(), 0);
        for (n, span) in leaf.spans.iter().enumerate() {
            let has = |kind: &str| span.marks.iter().any(|m| m.kind.as_str() == kind);
            let mut text = String::new();
            for c in span.text.chars() {
                match c {
                    '\u{FFFC}' => text.extend(links.remove(&at).or(Some(String::new()))),
                    c if has("math") || has("code") => text.push(c),
                    c => escape(c, &mut text),
                }
                at += c.len_utf16() as u32;
            }
            let before = out.chars().last();
            out += &if has("math") {
                tex::to_typst(&text, false).map_or_else(|| raw(&text), |m| format!("${m}$"))
            } else if has("code") {
                raw(&text)
            } else {
                // The spaces around it are outside.
                let words = text.trim();
                let mut marked = words.to_string();
                if !words.is_empty() && has("italic") { marked = format!("#emph[{marked}]") }
                if !words.is_empty() && has("bold") { marked = format!("#strong[{marked}]") }
                // The short way, where no word begins or ends inside another.
                let after = leaf.spans.get(n + 1).and_then(|s| s.text.chars().next());
                let apart = |c: Option<char>| c.is_none_or(|c| c.is_whitespace() || ".,:;!?".contains(c));
                let alone = (text.starts_with(char::is_whitespace) || apart(before)) && (text.ends_with(char::is_whitespace) || apart(after));
                // The end of an address would take the mark with it.
                if !words.is_empty() && alone && !words.contains("://") {
                    marked = match (has("bold"), has("italic")) {
                        (true, true) => format!("*_{words}_*"),
                        (true, false) => format!("*{words}*"),
                        (false, true) => format!("_{words}_"),
                        (false, false) => marked,
                    };
                }
                if words.is_empty() { text.clone() } else { text.replacen(words, &marked, 1) }
            };
        }
        // A line that starts as one with a mark does.
        let line = |l: &str| {
            let first = l.trim_start();
            let is = first.starts_with(['=', '-', '+', '/']) || first.split_once('.').is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            if is && !first.starts_with("//") { format!("\\{first}") } else { l.to_string() }
        };
        out.split('\n').map(line).collect::<Vec<_>>().join(" \\\n")
    }
}

fn rows(rows: &[Vec<t::KbCell>]) -> String {
    table(&rows.iter().map(|r| r.iter().map(|c| c.text.to_string()).collect()).collect::<Vec<_>>())
}

/// The first row says what the columns are.
pub(crate) fn table(rows: &[Vec<String>]) -> String {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(1);
    // Listed, not counted: two who add a column at once both get theirs.
    let mut out = format!("#table(\n  columns: ({}{}),\n", vec!["auto"; columns].join(", "), if columns == 1 { "," } else { "" });
    for (i, row) in rows.iter().enumerate() {
        let cells: Vec<_> = (0..columns).map(|c| row.get(c).map_or(String::new(), |c| escaped(c))).map(|c| format!("[{c}]")).collect();
        let cells = if i == 0 { cells.iter().map(|c| if c == "[]" { c.clone() } else { format!("[*{}*]", &c[1..c.len() - 1]) }).collect() } else { cells };
        let cells = cells.join(", ");
        out += &if i == 0 { format!("  table.header({cells}),\n") } else { format!("  {cells},\n") };
    }
    out + ")"
}

/// How many backticks there are in a row.
fn longest(text: &str) -> usize {
    text.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

pub(crate) fn raw(text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else if text.contains('`') || text.contains('\n') {
        format!("#raw(\"{}\")", text.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n"))
    } else {
        format!("`{text}`")
    }
}

fn escape(c: char, out: &mut String) {
    // Two slashes would hide the rest of the line, but in an address.
    if "\\#$*_`<@~[]".contains(c) || c == '/' && out.ends_with('/') && !out.ends_with(":/") {
        out.push('\\');
    }
    out.push(c);
}

pub(crate) fn escaped(text: &str) -> String {
    let mut out = String::new();
    text.chars().for_each(|c| escape(c, &mut out));
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::kb_edit::{self, Actor};
    use crate::space;
    use hashseq::value::Value;
    use nool_typeset::{Block, Drawn, Screen, Setter};
    use std::collections::HashMap;
    use std::time::Duration;

    /// The mistakes Typst finds.
    pub(crate) fn wrong(blocks: &[String]) -> Vec<String> {
        let screen = Screen { width: 400.0, ink: "#000000".into(), scale: 1.0 };
        let limit = Duration::from_secs(20);
        let all: Vec<_> = blocks.iter().map(|b| Block { text: b, limit, written: None, width: None }).collect();
        let (drawn, ..) = Setter::default().set(&screen, "", &all, &HashMap::new(), limit);
        let told = |(b, d): (&String, &Drawn)| d.mistakes.iter().map(|m| format!("{b}: {}", m.what)).collect::<Vec<_>>();
        blocks.iter().zip(&drawn).flat_map(told).collect()
    }

    #[test]
    fn formulas_are_read_by_typst() {
        for (tex, typst) in [
            ("a^2 + b^2 = c^2", Some("a^2 + b^2 = c^2")),
            (r"\frac{\partial f}{\partial x}", Some("frac(partial f, partial x)")),
            (r"\sum_{i=0}^{n} f(x_i, y)", Some("sum_(i = 0)^n f (x_i, y)")),
            (r"\mathbb{E}[X] \leq \sqrt[3]{x}", Some("bb(E) [ X ] <= root(3, x)")),
            (r"\left( \hat{\theta}, \bar x \right)", None),
            (r"\begin{pmatrix} 1 & 0 \\ 0 & f(1, 2) \end{pmatrix}", None),
            (r"f(x) = \begin{cases} 1 & \text{if } x > 0 \\ 0 & \text{else} \end{cases}", None),
            (r"\begin{aligned} a &= b \\ &= c/d \end{aligned}", None),
            (r"P(x \mid y) \propto \exp\left(-\frac{(x-\mu)^2}{2\sigma^2}\right)", None),
            (r"\lim_{n \to \infty} \int_0^1 x\, dx \approx 3.14", None),
            (r"\operatorname{argmin}_{\theta \in \Theta} \|\theta\|_2 \cdot \epsilon'", None),
            (r"_{p} + {r-1 \choose k-1} \boxed{\underset{0}{\sim} \stackrel{?}{=} \lbrace x, y \rbrace}", None),
            (r"\begin{array}{lc} a & b \newline {I \over B} & \xrightarrow{\text{P}} \end{array}", None),
            (r"\binom{n}{k} \not= x", Some("binom(n, k) != x")),
            (r"T' \coloneqq \textbf{prune\_forks}(T) \space \texttt{a\_b} \rarr 0", Some("T' := bold(\"prune_forks\") (T) space mono(\"a_b\") -> 0")),
            (r"r \overset{\$}{\leftarrow} \mathbb F_p", None),
            (r"\weird x", Some("")),
        ] {
            let got = tex::to_typst(tex, false);
            if typst == Some("") {
                assert_eq!(got, None, "{tex}");
                continue;
            }
            let got = got.unwrap_or_else(|| panic!("{tex} is not known"));
            if let Some(typst) = typst {
                assert_eq!(got, typst);
            }
            assert_eq!(wrong(&[format!("$ {got} $")]), Vec::<String>::new(), "{tex}");
        }
        // Every name there is.
        assert_eq!(wrong(&tex::names().map(|n| format!("$ {n} $")).collect::<Vec<_>>()), Vec::<String>::new());
    }

    #[test]
    fn a_document_becomes_a_typst_one() {
        let mut sp = space::in_memory();
        let ana = Actor { author: "Ana", at_ms: 0 };
        let page = kb_edit::create_doc(&mut sp, None, None, &ana).unwrap();
        let block = kb::source(&sp.web, &page)[0].obj;
        let text = "# The *big* boat\n\nIt costs #5 and [a_b] is **very old**, `x*y`, $x^2$.\n\n- one\n  - two\n- three\n\n1. first\n2. second\n\n> said\n\n\
                    ```rust\nlet a = 1;\n```\n\n$$\n\\frac{1}{2}\n$$\n\n| a | b |\n|---|---|\n| 1 | #2 |\n\n= not a heading";
        kb_edit::paste_markdown(&mut sp, &page, &block, 0, &crate::md::parse(text)).unwrap();
        let last = kb::source(&sp.web, &page).last().unwrap().obj;
        let png = Value::Bytes([&[0x89, b'P', b'N', b'G'][..], &[0; 32]].concat());
        kb_edit::insert_image(&mut sp, &page, &last, &png, "").unwrap();
        let render = kb::page_blocks(&sp.web, &page).unwrap();
        let typst = of(&render, |_| Some("a.png".into()));
        assert_eq!(typst.files.len(), 1);
        let (picture, blocks) = typst.blocks.split_last().unwrap();
        assert_eq!(picture, "#image(\"a.png\")");
        assert_eq!(wrong(blocks), Vec::<String>::new());
        let all = blocks.join("\n\n");
        for has in ["= The _big_ boat", "costs \\#5 and \\[a\\_b\\] is *very old*", "`x*y`, $x^2$", "- one\n  - two\n- three", "+ first\n+ second",
                    "```rust\nlet a = 1;\n```", "$ frac(1, 2) $", "table.header([*a*], [*b*])", "[1], [\\#2]", "\\= not a heading"] {
            assert!(all.contains(has), "{has} is not in {all}");
        }
        // As a page of its own, with the picture.
        let copy = kb_edit::typst_like(&mut sp, &page, None, None, &ana).unwrap();
        let source = kb::source(&sp.web, &copy);
        assert_eq!(source.len(), typst.blocks.len());
        assert_eq!(kb::files(&sp.web, &copy, &source).len(), 1);
    }

    /// What Typst makes of every document of a real space: `SPACE=<file> cargo test whole_space -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a space file in SPACE"]
    fn whole_space() {
        let web = hashseq::encoding::decode_hashweb(&std::fs::read(std::env::var("SPACE").expect("SPACE")).unwrap()).unwrap();
        let (mut pages, mut blocks, mut kept, mut mistakes) = (0, 0, 0, Vec::new());
        for n in kb::tree_walk(&web) {
            let Ok(render) = kb::page_blocks(&web, &n.obj) else { continue };
            if render.kind.is_some() || render.leaves.is_empty() { continue }
            let formulas = render.leaves.iter().filter(|l| l.kind == kb::EQUATION && tex::to_typst(&l.text, false).is_none());
            formulas.for_each(|l| { kept += 1; println!("kept as code: {}", l.text.replace('\n', " ")) });
            // There are no pictures here.
            let typst = of(&render, |_| None);
            pages += 1;
            blocks += typst.blocks.len();
            mistakes.extend(wrong(&typst.blocks).into_iter().map(|m| format!("{}: {m}", render.title)));
        }
        mistakes.iter().for_each(|m| println!("-- {m}"));
        println!("{pages} documents, {blocks} blocks, {} mistakes, {kept} formulas kept as code", mistakes.len());
    }
}
