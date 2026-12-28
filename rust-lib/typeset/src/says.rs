//! What a text in Typst says to someone who only glances at it, read off without running it: a card
//! on a board shows this.

use typst::syntax::{LinkedNode, SyntaxKind as S, ast, parse};

#[derive(Clone, Debug, PartialEq)]
pub enum Says {
    Heading(usize, String),
    Item(String),
    Text(String),
    Code(String),
    /// A picture, by its file.
    Picture(String),
}

/// Line by line. What only defines or sets says nothing.
pub fn says(text: &str) -> Vec<Says> {
    let root = parse(text);
    let mut out = Out { text, lines: Vec::new(), line: String::new() };
    out.all(&LinkedNode::new(&root));
    out.end();
    out.lines
}

struct Out<'a> {
    text: &'a str,
    lines: Vec<Says>,
    line: String,
}

impl Out<'_> {
    fn end(&mut self) {
        self.end_as(Says::Text);
    }

    fn end_as(&mut self, kind: impl FnOnce(String) -> Says) {
        let line = std::mem::take(&mut self.line).split_whitespace().collect::<Vec<_>>().join(" ");
        if !line.is_empty() {
            self.lines.push(kind(line));
        }
    }

    fn all(&mut self, node: &LinkedNode) {
        node.children().for_each(|c| self.node(&c));
    }

    fn node(&mut self, node: &LinkedNode) {
        match node.kind() {
            S::Shorthand => self.line.extend(node.cast::<ast::Shorthand>().map(|s| s.get())),
            S::Text | S::SmartQuote | S::Link => self.line.push_str(node.leaf_text()),
            S::Escape => self.line.extend(node.cast::<ast::Escape>().map(|e| e.get())),
            S::Space | S::Linebreak => self.line.push(' '),
            S::Parbreak => self.end(),
            S::Heading => {
                self.end();
                self.all(node);
                self.end_as(|line| Says::Heading(node.cast::<ast::Heading>().map_or(1, |h| h.depth().get()), line));
            }
            S::ListItem | S::EnumItem | S::TermItem => {
                self.end();
                self.all(node);
                self.end_as(Says::Item);
            }
            S::Raw => {
                let Some(raw) = node.cast::<ast::Raw>() else { return };
                let lines = raw.lines().map(|l| l.get().to_string()).collect::<Vec<_>>().join("\n");
                if raw.block() {
                    self.end();
                    self.lines.push(Says::Code(lines));
                } else {
                    self.line.push_str(&lines);
                }
            }
            S::Equation => {
                let block = node.cast::<ast::Equation>().is_some_and(|e| e.block());
                if block { self.end() }
                self.line.push_str(self.text[node.range()].trim_matches('$').trim());
                if block { self.end() }
            }
            S::FuncCall => self.call(node),
            S::Markup | S::Strong | S::Emph | S::ContentBlock => self.all(node),
            // Content that code gives, like the cells of a table, or a caption.
            S::Args | S::Named | S::Array | S::Parenthesized | S::CodeBlock | S::Code => {
                for c in node.children().filter(|c| matches!(c.kind(), S::ContentBlock | S::FuncCall | S::Named | S::Array | S::Args | S::Parenthesized | S::Code)) {
                    self.node(&c);
                    self.line.push(' ');
                }
            }
            _ => {}
        }
    }

    fn call(&mut self, node: &LinkedNode) {
        let Some(call) = node.cast::<ast::FuncCall>() else { return };
        let name = match call.callee() {
            ast::Expr::Ident(name) => name.as_str().to_string(),
            _ => String::new(),
        };
        let file = call.args().items().find_map(|a| match a {
            ast::Arg::Pos(ast::Expr::Str(s)) => Some(s.get().to_string()),
            _ => None,
        });
        match (&*name, file) {
            ("image", Some(file)) => {
                self.end();
                self.lines.push(Says::Picture(file));
            }
            _ => node.children().filter(|c| c.kind() == S::Args).for_each(|c| self.node(&c)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_says_what_is_in_it() {
        let text = "#let n = 3\n= The *big* boat\nIt is $x^2$ long, #link(\"nool:1\")[see here] \\#1.\n\n- one\n- _two_\n\
                    #figure(image(\"boat.png\", width: 50%), caption: [A boat])\n$ a + b $\n```rust\nlet x = 1;\n```\n#table(columns: 2, [a], [b], [~], [c])";
        let line = |s: &str| s.to_string();
        assert_eq!(says(text), [
            Says::Heading(1, line("The big boat")),
            Says::Text(line("It is x^2 long, see here #1.")),
            Says::Item(line("one")),
            Says::Item(line("two")),
            Says::Picture(line("boat.png")),
            Says::Text(line("A boat")),
            Says::Text(line("a + b")),
            Says::Code(line("let x = 1;")),
            Says::Text(line("a b c")),
        ]);
        assert_eq!(says("#set text(red)\n#show heading: it => it\n// a note\n#import \"x.typ\""), []);
    }
}
