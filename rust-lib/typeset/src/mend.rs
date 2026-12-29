//! What is wrong in a text, made to come to something: what is not closed is closed, and what
//! cannot be is shown as it is written, in red. A name that nobody knows is dealt with where the
//! text is run (`run`).

use std::ops::Range;

use typst::foundations::{Content, NativeElement};
use typst::syntax::{LinkedNode, Span, SyntaxKind, SyntaxNode, parse};
use typst::text::{RawContent, RawElem, TextElem};
use typst::visualize::{Color, Paint};

use crate::Written;

/// What is wrong, on light and on dark.
const RED: [u8; 4] = [0xc8, 0x4b, 0x3f, 0xff];

pub(crate) fn red(content: Content) -> Content {
    let [r, g, b, a] = RED;
    content.set(TextElem::fill, Paint::from(Color::from_u8(r, g, b, a)))
}

/// Source that comes to nothing: its first line.
pub(crate) fn shown(text: &str, span: Span) -> Content {
    let line = text.lines().next().unwrap_or_default();
    let more = if line.len() < text.len() { "\u{2026}" } else { "" };
    red(RawElem::new(RawContent::Text(format!("{line}{more}").into())).pack().spanned(span))
}

/// Whether some of it cannot be read.
pub(crate) fn wrong(node: &SyntaxNode) -> bool {
    node.diagnosis().errors
}

/// What may have more in it that can be written on.
pub(crate) fn holds(kind: SyntaxKind) -> bool {
    use SyntaxKind::*;
    matches!(kind, Markup | Strong | Emph | Heading | ListItem | EnumItem | TermItem)
}

/// `text` as it is, but for marks with nothing after them, not even a space: they are not a heading
/// or an item yet, as the letter that comes next would make text of them. Without any text there is
/// a line all the same, with nothing on it, where that letter will be.
pub(crate) fn begun(text: &str) -> Written {
    fn walk(node: &LinkedNode, text: &str, out: &mut Vec<usize>) {
        use SyntaxKind::*;
        let at = node.range();
        match node.kind() {
            HeadingMarker | ListMarker | TermMarker if text[at.end..].chars().next().is_none_or(|c| c == '\n') => out.push(at.start),
            EnumMarker if text[at.end..].chars().next().is_none_or(|c| c == '\n') => out.push(at.end - 1),
            _ => node.children().for_each(|n| walk(&n, text, out)),
        }
    }
    let mut marks = Vec::new();
    walk(&LinkedNode::new(&parse(text)), text, &mut marks);
    let mut out = Written { text: text.into(), added: Vec::new() };
    marks.into_iter().rev().for_each(|at| out.insert(at, "\\"));
    if text.trim().is_empty() {
        out.insert(0, "~");
    }
    out
}

/// As `begun`, with what is open in it closed, as far as it helps.
pub(crate) fn closed(text: &str) -> Written {
    let mut out = begun(text);
    let (mut many, mut wrong) = errors(&out.text);
    while many > 0 {
        // What is opened last is closed first.
        let better = wrong.iter().rev().take(16).find_map(|(at, what)| {
            let mut out = out.clone();
            out.insert(*at, what);
            let left = errors(&out.text);
            (left.0 < many).then_some((out, left))
        });
        let Some(better) = better else { break };
        (out, (many, wrong)) = better;
    }
    out
}

/// Where to put what.
type Fix = (usize, String);

/// How many there are, and what may help, the best last.
fn errors(text: &str) -> (usize, Vec<Fix>) {
    fn walk(node: &LinkedNode, text: &str, out: &mut (usize, Vec<Fix>)) {
        if node.kind() == SyntaxKind::Error {
            out.0 += 1;
            if let Some((at, what)) = fix(node, text) {
                // What is open takes in the lines after it.
                let line = text.get(node.offset()..at).and_then(|t| t.find('\n')).map(|n| (node.offset() + n, what.clone()));
                out.1.extend(line.into_iter().chain([(at, what)]));
            }
        } else if wrong(node.get()) {
            node.children().for_each(|n| walk(&n, text, out));
        }
    }
    let mut out = (0, Vec::new());
    walk(&LinkedNode::new(&parse(text)), text, &mut out);
    out
}

fn fix(node: &LinkedNode, text: &str) -> Option<Fix> {
    let (at, own) = (node.offset(), &text[node.range()]);
    // A letter, and no mark.
    let letter = |at: usize| Some((at, "\\".to_string()));
    let opens = node.parent().filter(|_| node.index() == 0);
    let end = |node: &LinkedNode| node.offset() + text[node.range()].trim_end().len();
    let written = |node: &LinkedNode| node.parent_kind() == Some(SyntaxKind::Markup);
    match own.chars().next() {
        None if text[..at].ends_with('#') => letter(at - 1),
        Some('"') => {
            let line = own.lines().next().unwrap_or_default();
            Some((at + line.trim_end_matches([')', ']', '}', ',', ' ']).len().max(1), "\"".into()))
        }
        Some('`') if own.bytes().take_while(|b| *b == b'`').count() < 3 => letter(at),
        Some('`') => Some((node.range().end, "\n```".into())),
        Some('$') if opens.is_some_and(written) => letter(at),
        Some(c) if opens.is_some() && own.len() == 1 => {
            let shut = match c {
                '(' => ')',
                '[' => ']',
                '{' => '}',
                '*' | '_' | '$' => c,
                _ => return None,
            };
            Some((end(opens?), shut.into()))
        }
        Some(']' | '<') if written(node) => letter(at),
        _ => None,
    }
}

/// The innermost code within the text that has `at` in it, or what cannot be read, if the text has it in something.
pub(crate) fn culprit(root: &LinkedNode, at: Option<Range<usize>>) -> Option<Range<usize>> {
    let has = |n: &LinkedNode| match &at {
        Some(at) => n.range().start <= at.start && at.end <= n.range().end,
        None => wrong(n.get()),
    };
    let next = root.children().find(has)?;
    culprit(&next, at.clone()).or_else(|| (root.kind() == SyntaxKind::Markup && !holds(next.kind()) && !next.range().is_empty()).then(|| next.range()))
}

/// `at` as it is written, in red.
pub(crate) fn as_written(out: &mut Written, at: Range<usize>) -> bool {
    let start = at.start - usize::from(out.text[..at.start].ends_with('#'));
    if out.text[start..at.end].contains('`') {
        return false;
    }
    let [r, g, b, _] = RED;
    out.insert(at.end, "`];");
    out.insert(start, &format!("#std.text(fill: std.rgb({r}, {g}, {b}))[`"));
    true
}
