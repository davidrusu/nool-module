//! A formula while it is written: its source stands in the line, as raw text, which has a place
//! for the caret between any two letters. Under an equation's, the equation goes on being shown.

use std::ops::Range;

use typst::syntax::{LinkedNode, SyntaxKind, ast, parse};

/// A formula in a block's text.
#[derive(Clone, Debug, PartialEq)]
pub struct Formula {
    pub at: Range<usize>,
    /// It stands on its own, in the text: there is room for what it comes to.
    pub shown: bool,
}

/// The text to set in the place of a block's, and what of it is not in the block's.
#[derive(Clone, Debug, PartialEq)]
pub struct Written {
    pub text: String,
    pub added: Vec<Range<usize>>,
}

impl Written {
    pub(crate) fn insert(&mut self, at: usize, what: &str) {
        self.text.insert_str(at, what);
        for a in &mut self.added {
            if a.start >= at {
                *a = a.start + what.len()..a.end + what.len();
            }
        }
        self.added.push(at..at + what.len());
    }

    /// Where in the block's text a place in this one is.
    pub(crate) fn back(&self, at: usize) -> usize {
        at - self.added.iter().map(|a| at.clamp(a.start, a.end) - a.start).sum::<usize>()
    }
}

/// Where in `text` there is prose, and no code, formula, link or label.
pub fn prose(text: &str) -> Vec<Range<usize>> {
    fn walk(node: &LinkedNode, out: &mut Vec<Range<usize>>) {
        use SyntaxKind::*;
        match node.kind() {
            // An apostrophe is within a word.
            Text | SmartQuote => match out.last_mut() {
                Some(last) if last.end == node.offset() => last.end = node.range().end,
                _ => out.push(node.range()),
            },
            Raw | Equation => {}
            _ => node.children().for_each(|n| walk(&n, out)),
        }
    }
    let mut out = Vec::new();
    walk(&LinkedNode::new(&parse(text)), &mut out);
    out
}

/// The formula that begins at `at`, if it can be shown as raw text.
pub fn formula(text: &str, at: usize) -> Option<Formula> {
    fn find(node: &LinkedNode, at: usize) -> Option<Formula> {
        if node.kind() == SyntaxKind::Equation && node.offset() == at {
            let shown = node.cast::<ast::Equation>()?.block() && node.parent_kind() == Some(SyntaxKind::Markup);
            return Some(Formula { at: node.range(), shown });
        }
        node.children().filter(|n| n.range().contains(&at)).find_map(|n| find(&n, at))
    }
    let found = find(&LinkedNode::new(&parse(text)), at)?;
    let own = &text[found.at.clone()];
    (own.len() > 1 && own.ends_with('$') && !own.contains('`')).then_some(found)
}

impl Formula {
    /// `text` with its source shown, and `under` it, if anything, what that comes to.
    pub fn written(&self, text: &str, under: &str) -> Written {
        let Range { start, end } = self.at;
        let shut = end + 1;
        Written {
            text: format!("{}`{}`{under}{}", &text[..start], &text[start..end], &text[end..]),
            added: vec![start..start + 1, shut..shut + 1 + under.len()],
        }
    }
}
