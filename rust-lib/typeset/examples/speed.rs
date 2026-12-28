//! How long a page takes to follow what is written in it:
//! cargo run --release --example speed -- <program> <folder of .typ files>
use std::collections::HashMap;
use std::time::{Duration, Instant};
use nool_typeset::process::Page;
use nool_typeset::{Block, Bytes, Screen};

/// As a paste cuts it: at empty lines, outside of brackets.
fn blocks(text: &str) -> Vec<String> {
    let (mut out, mut now, mut deep) = (vec![], String::new(), 0i32);
    for line in text.lines() {
        if line.trim().is_empty() && deep <= 0 {
            if !now.is_empty() { out.push(std::mem::take(&mut now)); }
            continue;
        }
        deep += line.chars().map(|c| match c { '(' | '[' | '{' => 1, ')' | ']' | '}' => -1, _ => 0 }).sum::<i32>();
        if !now.is_empty() { now.push('\n'); }
        now += line;
    }
    if !now.is_empty() { out.push(now); }
    out
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let read = |n: &str| std::fs::read_to_string(format!("{}/{n}", args[2])).unwrap();
    let formatting = read("formatting.typ");
    let csv = std::fs::read(format!("{}/boats.csv", args[2])).unwrap();
    let screen = Screen { width: 480.0, ink: "#222222".into(), scale: 2.6666 };
    let mut names: Vec<_> = std::fs::read_dir(&args[2]).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap()).filter(|n| n.ends_with(".typ") && n != "formatting.typ").collect();
    names.sort();
    let mut docs: Vec<(String, Vec<String>)> = names.into_iter().map(|n| (n.clone(), blocks(&read(&n)))).collect();
    let words = "Some plain text that goes on for a line or two, with *bold* and _slanted_ words and a formula $x^2$ in it. ";
    docs.push(("200 paragraphs".into(), (0..200).map(|i| if i % 10 == 0 { format!("= Part {i}") } else { words.repeat(1 + i % 4) }).collect()));
    println!("{:34} {:>6} {:>7} {:>7} {:>7} {:>7} {:>7}", "", "blocks", "first", "key", "worst", "enter", "last");
    for (name, mut texts) in docs {
        if args.get(3).is_some_and(|only| !name.contains(only.as_str())) { continue }
        let mut page = Page::new(args[1].clone().into());
        page.files = [("boats.csv".to_string(), Some(([1; 32], Bytes::new(csv.clone()))))].into();
        let mut set = |texts: &[String]| {
            let t = Instant::now();
            loop {
                let b: Vec<Block> = texts.iter().map(|text| Block { text, limit: Duration::from_secs(10), written: None, width: None }).collect();
                let (drawn, wrong, ..) = page.set(&screen, &formatting, &b, &HashMap::new(), Duration::from_millis(300));
                assert!(wrong.is_empty(), "{wrong:?}");
                if !drawn.iter().any(|d| d.waits) { return t.elapsed().as_secs_f64() * 1e3 }
            }
        };
        let first = set(&texts);
        // The first paragraph, as what is after it must move or not; then the last.
        let plain = |t: &String| t.len() > 60 && t.starts_with(|c: char| c.is_alphabetic() || c == '*');
        let at = texts.iter().position(plain).unwrap();
        let mut keys = |texts: &mut Vec<String>, at: usize| {
            let mut took: Vec<f64> = (0..30).map(|i| { texts[at].push((b'a' + i % 10) as char); set(texts) }).collect();
            took.sort_by(f64::total_cmp);
            (took[15], took[29])
        };
        let (key, worst) = keys(&mut texts, at);
        let last = texts.iter().rposition(plain).unwrap();
        let (end, _) = keys(&mut texts, last);
        texts.insert(at + 1, String::new());
        let enter = set(&texts);
        println!("{:34} {:>6} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:>7.1}", name, texts.len(), first, key, worst, enter, end);
    }
}
