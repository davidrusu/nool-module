//! What a block defines or changes, to be read beside it: a line for each name, and under one that
//! is opened a line for each thing in it.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use typst::foundations::{Repr, Scope, Value};
use typst::utils::hash128;

/// How much of a value is told in one line.
const LINE: usize = 36;
/// More things than this are opened a stretch at a time.
const STRETCH: usize = 40;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Row {
    /// Names it among the rows of its block, for `Setter::set` to open.
    pub path: String,
    pub depth: usize,
    pub name: String,
    /// The value in a line, cut short if it does not fit. Nothing for what is open.
    pub value: String,
    /// How many things are in it, if they do not fit in the line: it can be opened.
    pub count: usize,
    pub open: bool,
}

/// The rows of what is in `now` and was not so in `before`.
pub(crate) fn rows(now: &Scope, before: &Scope, open: &HashSet<String>) -> Vec<Row> {
    let mut out = Vec::new();
    for (name, binding) in now.iter() {
        // What is imported from Typst itself is from nowhere on the page.
        let known = binding.span().is_detached() || before.get(name).is_some_and(|b| same(b.read(), binding.read()));
        if !known {
            row(name.to_string(), name.to_string(), binding.read(), 0, open, &mut out);
        }
    }
    out
}

fn same(a: &Value, b: &Value) -> bool {
    if let (Value::Array(a), Value::Array(b)) = (a, b)
        && std::ptr::eq(a.as_slice(), b.as_slice())
    {
        return true;
    }
    // Not a number is not even itself.
    a == b || hash128(a) == hash128(b)
}

fn row(path: String, name: String, value: &Value, depth: usize, open: &HashSet<String>, out: &mut Vec<Row>) {
    if let Value::Func(f) = value {
        let params: Vec<_> = f.params().map(|p| p.name().unwrap_or("_").to_string()).collect();
        let name = format!("{name}({})", params.join(", "));
        out.push(Row { path, depth, name, value: String::new(), count: 0, open: false });
        return;
    }
    let (line, whole) = line(value, LINE);
    let things: Vec<(String, &Value)> = match value {
        _ if whole => Vec::new(),
        Value::Array(a) => a.iter().enumerate().map(|(i, v)| (i.to_string(), v)).collect(),
        Value::Dict(d) => d.iter().map(|(k, v)| (k.to_string(), v)).collect(),
        _ => Vec::new(),
    };
    let is_open = !things.is_empty() && open.contains(&path);
    out.push(Row {
        path: path.clone(),
        depth,
        name,
        value: if is_open { String::new() } else { line },
        count: things.len(),
        open: is_open,
    });
    if is_open {
        stretch(&path, &things, 0, depth + 1, open, out);
    }
}

/// Rows for `things`, the first of which is number `from`; for very many, stretches of them.
fn stretch(path: &str, things: &[(String, &Value)], from: usize, depth: usize, open: &HashSet<String>, out: &mut Vec<Row>) {
    if things.len() <= STRETCH {
        for (i, (name, value)) in things.iter().enumerate() {
            row(format!("{path}/{}", from + i), name.clone(), value, depth, open, out);
        }
        return;
    }
    let mut size = STRETCH;
    while things.len().div_ceil(size) > STRETCH {
        size *= STRETCH;
    }
    for (i, part) in things.chunks(size).enumerate() {
        let from = from + i * size;
        if let [(name, value)] = part {
            row(format!("{path}/{from}"), name.clone(), value, depth, open, out);
            continue;
        }
        let name = format!("{from} \u{2013} {}", from + part.len() - 1);
        let path = format!("{path}/{from}-{}", part.len());
        let is_open = open.contains(&path);
        out.push(Row { path: path.clone(), depth, name, value: String::new(), count: part.len(), open: is_open });
        if is_open {
            stretch(&path, part, from, depth + 1, open, out);
        }
    }
}

/// `value` in at most about `room` letters, and whether that is all of it.
pub(crate) fn line(value: &Value, room: usize) -> (String, bool) {
    let list = |items: &mut dyn Iterator<Item = (String, &Value)>, single: bool| {
        let (mut out, mut whole, mut n) = (String::from("("), true, 0);
        for (key, v) in items {
            let left = room.saturating_sub(out.chars().count() + key.chars().count() + 2);
            let (text, all) = if left < 2 { (String::new(), false) } else { line(v, left) };
            if n > 0 {
                out.push_str(", ");
            }
            if text.is_empty() {
                out.push('\u{2026}');
                whole = false;
                break;
            }
            out.push_str(&key);
            out.push_str(&text);
            whole &= all;
            n += 1;
        }
        out.push_str(if single && n == 1 { ",)" } else { ")" });
        (out, whole)
    };
    match value {
        Value::Array(a) => list(&mut a.iter().map(|v| (String::new(), v)), true),
        Value::Dict(d) if d.is_empty() => ("(:)".into(), true),
        Value::Dict(d) => list(&mut d.iter().map(|(k, v)| (format!("{k}: "), v)), false),
        Value::Float(f) if f.is_finite() && *f != 0.0 && (1e-4..1e9).contains(&f.abs()) => {
            let digits = (5 - f.abs().log10().floor() as i32).clamp(0, 9) as usize;
            let text = format!("{f:.digits$}");
            (if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.').to_string() } else { text }, true)
        }
        Value::Content(c) => {
            let text = c.plain_text();
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if text.is_empty() { (c.elem().name().to_string(), true) } else { cut(&format!("[{text}]"), room) }
        }
        Value::Func(f) => (f.name().unwrap_or("function").to_string(), true),
        v => cut(&v.repr(), room),
    }
}

pub(crate) fn cut(text: &str, room: usize) -> (String, bool) {
    let text = text.replace('\n', " ");
    if text.chars().count() <= room.max(8) {
        return (text, true);
    }
    (text.chars().take(room.max(8) - 1).chain(['\u{2026}']).collect(), false)
}
