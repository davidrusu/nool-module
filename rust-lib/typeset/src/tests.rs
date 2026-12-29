use super::*;

fn screen() -> Screen {
    Screen { width: 480.0, ink: "#222222".into(), scale: 2.0 }
}

const LONG: Duration = Duration::from_secs(20);

fn whole<'a>(texts: &[&'a str]) -> Vec<Block<'a>> {
    texts.iter().map(|text| Block { text, limit: LONG, written: None, width: None }).collect()
}

fn set(formatting: &str, blocks: &[&str]) -> Set {
    Setter::default().set(&screen(), formatting, &whole(blocks), &HashMap::new(), LONG)
}

fn heights(d: &[Drawn]) -> Vec<i64> {
    d.iter().map(|d| d.height.round() as i64).collect()
}

fn same(a: &Drawn, b: &Drawn) -> bool {
    a.picture.as_ref().map(|p| &p.png) == b.picture.as_ref().map(|p| &p.png)
}

#[test]
fn what_a_block_defines_sets_and_counts_is_there_after_it() {
    let (d, f, ..) = set("#let k = 3\n#set heading(numbering: \"1.\")", &[
        "#let xs = range(4).map(i => i * k)", "= One", "#xs.sum()", "18", "= Two", "= Two #counter(heading).update(1)", "#set text(red)", "18",
    ]);
    assert!(f.is_empty() && d.iter().all(|d| d.mistakes.is_empty()), "{d:?}");
    assert!(d[0].picture.is_none() && d[0].height == 0.0, "a definition shows nothing");
    assert!(same(&d[2], &d[3]), "the sum is 18");
    assert!(!same(&d[1], &d[4]) && !same(&d[4], &d[5]), "numbered 1, 2 and 3");
    assert!(!same(&d[3], &d[7]), "red");
}

#[test]
fn a_mistake_is_its_blocks_own() {
    let (d, ..) = set("", &["before", "#nothing", "#(1 + \"a\")", "#[ open", "#let half(x) = x / 2", "#half(\"a\")", "#half(4)", "2", "after"]);
    let wrong: Vec<usize> = (0..d.len()).filter(|i| !d[*i].mistakes.is_empty()).collect();
    assert_eq!(wrong, [1, 2, 3, 5]);
    assert_eq!(d[1].mistakes[0].what, "unknown variable: nothing");
    assert_eq!(d[1].mistakes[0].at, 1..8);
    assert!(d[0].picture.is_some() && d[8].picture.is_some() && same(&d[6], &d[7]));
    let (d, f, ..) = set("#set nothing()", &["a"]);
    assert!(!f.is_empty() && d[0].picture.is_some());
}

#[test]
fn a_whole_rule_and_columns() {
    let (d, ..) = set("", &["a", "#show: it => columns(2, it)", "b", "#colbreak()", "c", "#pagebreak()", "d"]);
    let shown: Vec<bool> = d.iter().map(|d| d.picture.is_some()).collect();
    // A page cannot end in a column: that is said, in red.
    assert_eq!(shown, [true, false, true, false, true, true, true], "{:?}", heights(&d));
    assert!(!d[5].mistakes.is_empty());
}

#[test]
fn nothing_outside_the_page_is_read() {
    let (d, ..) = set("", &["#read(\"/etc/passwd\")", "#import \"@preview/cetz:0.3.0\"", "#include \"page.typ\""]);
    assert!(d.iter().all(|d| !d.mistakes.is_empty() && d.defs.is_empty()), "{d:?}");
}

/// The marks do not change the page: `cargo test marks -- --nocapture`.
#[test]
fn the_marks_take_no_room() {
    let blocks = ["= A", "One para that is here.", "- one", "- two", "+ first", "+ second", "$ x^2 $", "#table(columns: 2)[a][b]", "end"];
    let (d, ..) = set("", &blocks);
    let (one, ..) = set("", &[&blocks.join("\n\n")]);
    println!("{:?} = {} / {}", heights(&d), d.iter().map(|d| d.height).sum::<f64>(), one[0].height);
    assert!((d.iter().map(|d| d.height).sum::<f64>() - one[0].height).abs() < 12.0);
}

/// `cargo test --release speed -- --ignored --nocapture`
#[test]
#[ignore = "a measurement"]
fn speed() {
    let mut s = Setter::default();
    for n in [20, 100, 300] {
        let mut blocks: Vec<String> = vec!["#let total = state(\"t\", 0)".into()];
        for i in 1..n {
            blocks.push(match i % 5 {
                0 => format!("== Part {i}"),
                1 => format!("Some text of block {i} that goes on for a line or two, with $x_{i}^2 + y$ in it and more words after that to wrap it. #total.update(t => t + {i})"),
                2 => format!("$ sum_(k=0)^{i} k = {} $", i * (i + 1) / 2),
                3 => "#context total.get()".into(),
                _ => format!("#table(columns: 4, ..range(16).map(i => [#(i * {i})]))"),
            });
        }
        let run = |s: &mut Setter, b: &[String]| {
            let b: Vec<&str> = b.iter().map(String::as_str).collect();
            let t = std::time::Instant::now();
            let (d, ..) = s.set(&screen(), "#set text(font: \"New Computer Modern\")", &whole(&b), &HashMap::new(), LONG);
            assert!(d.iter().all(|d| d.mistakes.is_empty()));
            t.elapsed().as_secs_f64() * 1e3
        };
        let first = run(&mut s, &blocks);
        let mut keys: Vec<f64> = (0..15).map(|k| { blocks[n / 2 / 5 * 5 + 1].push(char::from(b'a' + k)); run(&mut s, &blocks) }).collect();
        keys.sort_by(f64::total_cmp);
        println!("{n} blocks: first {first:.0} ms, a key {:.1} ms, at worst {:.1}", keys[7], keys[14]);
    }
}

/// A page that computes, draws and carries state from block to block. With `OUT`, a folder, its
/// pictures are put there.
#[test]
fn a_whole_page() {
    let blocks: Vec<&str> = include_str!("sample.typ").split("// ---\n").map(str::trim_end).collect();
    let screen = Screen { width: 520.0, ink: "#2b2622".into(), scale: 2.0 };
    let formatting = "#set text(font: \"Libertinus Serif\", size: 11pt)\n#set par(justify: true)\n#set heading(numbering: \"1.1\")\n#set math.equation(numbering: \"(1)\")";
    let started = std::time::Instant::now();
    let (drawn, wrong, ..) = Setter::default().set(&screen, formatting, &whole(&blocks), &HashMap::new(), LONG);
    println!("{:?}", started.elapsed());
    assert!(wrong.is_empty(), "{wrong:?}");
    for (i, d) in drawn.iter().enumerate() {
        assert!(d.mistakes.is_empty(), "block {i}: {:?}", d.mistakes);
        if let (Ok(out), Some(p)) = (std::env::var("OUT"), &d.picture) {
            std::fs::write(format!("{out}/{i}.png"), &*p.png).unwrap();
        }
    }
    let shown: Vec<bool> = drawn.iter().map(|d| d.picture.is_some()).collect();
    assert_eq!(shown, [true, false, false, true, true, false, true, true, true]);
}

#[test]
fn a_block_tells_what_it_defines_and_changes() {
    let screen = Screen { width: 400.0, ink: "#000000".into(), scale: 1.0 };
    let blocks = [
        "#let n = 3\n#let half = n / 7\n#let f(a, b: 1) = a + b\nText",
        "Only #n text.",
        "#let long = range(100)\n#let who = (name: \"ann\", at: (1, 2))",
        "#let n = 3\n#(n += 1)\n#{ long.push(7) }",
        "#let n = 4 // as it was",
        "#let title = [A *bold* one]\n#let broken = nope",
    ];
    let rows = |open: &[(usize, &str)]| {
        let mut by = HashMap::<usize, HashSet<String>>::new();
        open.iter().for_each(|(i, p)| { by.entry(*i).or_default().insert(p.to_string()); });
        let drawn = Setter::default().set(&screen, "#let gap = 2pt", &whole(&blocks), &by, LONG).0;
        drawn.into_iter().map(|d| d.defs).collect::<Vec<_>>()
    };
    let said = |rows: &[Row]| rows.iter().map(|r| format!("{} {} {} {}", r.depth, r.name, r.value, r.count)).collect::<Vec<_>>();
    let all = rows(&[]);
    assert_eq!(said(&all[0]), ["0 n 3 0", "0 half 0.428571 0", "0 f(a, b)  0"]);
    assert_eq!(said(&all[1]), [""; 0]);
    assert_eq!(said(&all[2])[1], "0 who (name: \"ann\", at: (1, 2)) 0", "all of it fits");
    assert_eq!((all[2][0].name.as_str(), all[2][0].count, all[2][0].open), ("long", 100, false));
    assert_eq!(all[3].iter().map(|r| (r.name.as_str(), r.count)).collect::<Vec<_>>(), [("n", 0), ("long", 101)]);
    assert_eq!((said(&all[4]).len(), said(&all[5]).len()), (0, 1), "the same again, and all but what is wrong");
    // A hundred are opened by the stretch.
    let some = rows(&[(2, "long"), (2, "long/40-40")]);
    assert_eq!(said(&some[2])[..4], ["0 long  100", "1 0 \u{2013} 39  40", "1 40 \u{2013} 79  40", "2 40 40 0"]);
    assert_eq!(some[2].len(), 1 + 3 + 40 + 1);
    let more = rows(&[(3, "long")]);
    assert_eq!(said(&more[3])[2..], ["1 0 \u{2013} 39  40", "1 40 \u{2013} 79  40", "1 80 \u{2013} 100  21"]);
    let one = Setter::default().set(&screen, "", &whole(&["#let a = range(41)"]), &HashMap::from([(0, HashSet::from(["a".to_string()]))]), LONG).0;
    assert_eq!(said(&one[0].defs)[1..], ["1 0 \u{2013} 39  40", "1 40 40 0"]);
    assert_eq!(some[3][1].count, 101, "only where it was opened");
}

#[test]
fn the_blocks_are_one_session() {
    let blocks = [
        "#let n = 1\n#let xs = (1, 2)", "#(n += 1) #xs.push(3)", "#n, #xs.len()", "2, 3",
        "#show \"cat\": [dog]", "cat", "dog", "#import calc: *", "#{ n = 7; 1 + \"a\" }", "#n, #xs.len()", "#return 1", "@fig", "<fig>",
    ];
    let mut s = Setter::default();
    let (d, ..) = s.set(&screen(), "", &whole(&blocks), &HashMap::new(), LONG);
    assert!(same(&d[2], &d[3]) && same(&d[5], &d[6]));
    assert!(d[1].defs.iter().map(|r| r.name.as_str()).eq(["n", "xs"]));
    assert!(d[7].defs.is_empty(), "what comes with Typst is not the page's: {:?}", d[7].defs);
    assert!(same(&d[2], &d[9]), "a block with a mistake changes nothing");
    let wrong: Vec<usize> = (0..d.len()).filter(|i| !d[*i].mistakes.is_empty()).collect();
    assert_eq!(wrong, [8, 10, 11]);
    // A change runs what is after it again, and nothing more; what comes of it is as from the start.
    let mut blocks = blocks;
    blocks[1] = "#(n += 2)";
    let (again, ..) = s.set(&screen(), "", &whole(&blocks), &HashMap::new(), LONG);
    let (new, ..) = Setter::default().set(&screen(), "", &whole(&blocks), &HashMap::new(), LONG);
    assert!(again.iter().zip(&new).all(|(a, b)| same(a, b) && a.defs == b.defs && a.mistakes == b.mistakes));
    assert!(!same(&again[2], &d[2]));
}

#[test]
fn a_block_that_cannot_be_shown_still_defines() {
    let (d, ..) = set("", &["#let n = 3\n#context nope", "#n", "3", "#let f() = context 1 + \"a\"", "#f()", "Noted.#footnote[Below]"]);
    let wrong: Vec<usize> = (0..d.len()).filter(|i| !d[*i].mistakes.is_empty()).collect();
    assert_eq!(wrong, [0, 4], "where it is shown: {d:?}");
    assert!(same(&d[1], &d[2]) && d[0].picture.is_some());
    assert!(d[5].height > 25.0, "with its note: {}", d[5].height);
}

/// As good as for ever.
const ENDLESS: &str = "#for i in range(4000) { for j in range(4000) { for k in range(4000) { let x = i + j + k } } }";

#[test]
fn what_runs_is_named() {
    let at = |text: &str| {
        let block = [Block { text, limit: LONG, written: None, width: None }];
        let mut s = Setter::default();
        (0..50).find_map(|_| s.set(&screen(), "", &block, &HashMap::new(), Duration::from_millis(20)).0[0].doing.clone().filter(|w| !w.is_empty()))
    };
    let slow = "for i in range(1500) { for j in range(1500) { let x = i + j } }";
    assert_eq!(at(&format!("#let a = 1\n#let (b, c) = {{ {slow}; (1, 2) }}")).as_deref(), Some("b, c"));
    assert_eq!(at(&format!("Some words #{{ {slow} }} and more")).as_deref(), Some("{ for i in range(1500) { for j in r\u{2026}"));
}

#[test]
fn each_block_has_its_time() {
    let mut s = Setter::default();
    let ms = Duration::from_millis;
    let blocks = |limit: Duration, last: &'static str| {
        ["#let k = 1\nabove", "#for i in range(100000) { let x = i }", "#let slow = { let n = 0; for i in range(3000) { for j in range(3000) { n += 1 } }; n }", last]
            .map(|text| Block { text, limit, written: None, width: None })
    };
    let mut ask = |blocks: &[Block], soon| s.set(&screen(), "", blocks, &HashMap::new(), soon).0;
    let waits = |d: &[Drawn]| d.iter().map(|d| d.waits).collect::<Vec<_>>();
    // What is above the one that takes long is there before it is done.
    let d = ask(&blocks(ms(60_000), "@later"), ms(400));
    assert!(waits(&d)[2..] == [true, true] && d[0].picture.is_some(), "{:?}", waits(&d));
    // What it is at is told, by its name.
    assert_eq!(d.iter().map(|d| d.doing.as_deref()).collect::<Vec<_>>(), [None, None, Some("slow"), None]);
    // More time makes it: it is still the same run.
    let mut turns = 0;
    let d = loop {
        let d = ask(&blocks(ms(60_000), "#slow"), ms(60));
        if !d.iter().any(|d| d.waits) { break d }
        turns += 1;
    };
    assert!(turns > 0 && d.iter().all(|d| d.mistakes.is_empty()) && d[3].picture.is_some());
    assert!(d[2].took > ms(150), "{:?}", d[2].took);
    // One that never ends is given up on; what does not need it goes on.
    let end = [Block { text: "#let k = 1\nabove", limit: LONG, written: None, width: None }, Block { text: ENDLESS, limit: ms(400), written: None, width: None }, Block { text: "#k below", limit: LONG, written: None, width: None }];
    let t = Instant::now();
    let d = ask(&end, LONG);
    assert!(t.elapsed() < ms(5000) && d[1].mistakes[0].what.starts_with("takes longer than") && d[2].picture.is_some(), "{d:?}");
    // It is known by now, until it has another limit.
    let t = Instant::now();
    ask(&end, LONG);
    assert!(t.elapsed() < ms(200));
}

#[test]
fn the_picture_knows_its_letters() {
    // What is written from each place for the caret to the next; `|` between lines.
    let read = |text: &str| {
        let drawn = set("", &[text]).0;
        let map = drawn[0].picture.as_ref().expect("a picture").map.clone();
        let lines: Vec<String> = map.lines.iter().map(|l| {
            l.stops.windows(2).filter(|w| w[1].0 - w[0].0 > 0.5).map(|w| text.get(w[0].1..w[1].1).unwrap_or("?")).collect()
        }).collect();
        let things: Vec<String> = map.things.iter().map(|t| text[t.at.clone()].to_string()).collect();
        (lines.join("|"), things)
    };
    let words = |text: &str| read(text).0;
    assert_eq!(words("Plain and *bold* words"), "Plain and bold words");
    assert_eq!(words("= A heading"), "A heading");
    assert_eq!(words("one \\\ntwo"), "one|two");
    assert_eq!(words("caf\u{e9} \"so\" -- efficient"), "caf\u{e9} \"so\" -- efficient");
    assert_eq!(words("- one\n- two"), "one|two");
    assert_eq!(words("#show \"Nool\": strong\nNool is Nool here"), "Nool is Nool here");
    assert_eq!(words("#block[in a call]"), "in a call");
    assert_eq!(read("so $x^2$ and #(1 + 2)."), ("so $x^2$ and #(1 + 2).".into(), vec!["$x^2$".into(), "#(1 + 2)".into()]));
}

#[test]
fn an_empty_item_has_a_place() {
    let drawn = set("", &["- one\n- \n- three"]).0;
    let map = drawn[0].picture.as_ref().expect("a picture").map.clone();
    assert_eq!(map.lines.len(), 3);
    assert_eq!(map.lines[1].stops.iter().map(|s| s.1).collect::<Vec<_>>(), [8]);
}

#[test]
fn a_page_reads_its_files() {
    let png = Bytes::new(drawn(Frame::soft(Size::splat(Abs::pt(8.0))), 1.0));
    let mut s = Setter::default();
    let mut look = |files: Files| {
        s.files = Arc::new(files);
        let blocks = ["#let show-it(name) = image(name, width: 40pt)", "#show-it(\"a.png\")", "#csv(\"b.csv\").len()"];
        s.set(&screen(), "", &whole(&blocks), &HashMap::new(), LONG).0
    };
    let what = |d: &Drawn| d.mistakes.first().map(|m| m.what.clone()).unwrap_or_default();
    let none = look(Files::new());
    assert!(what(&none[1]).contains("not found"), "{}", what(&none[1]));
    let on_its_way = look(Files::from([("a.png".into(), None)]));
    assert!(what(&on_its_way[1]).contains("on its way"), "{}", what(&on_its_way[1]));
    let csv = |text: &str| Some(([text.len() as u8; 32], Bytes::from_string(text.to_string())));
    let there = look(Files::from([("a.png".into(), Some(([1; 32], png.clone()))), ("b.csv".into(), csv("1,2\n3,4"))]));
    assert!(there[1].mistakes.is_empty() && there[1].height > 39.0 && there[2].mistakes.is_empty(), "{there:?}");
    // Where a picture is, for whoever has a better one.
    let shown = look(Files::from([("a.png".into(), Some(([1; 32], png.clone())))]));
    assert!(shown[1].picture.as_ref().unwrap().map.links.is_empty(), "it is made in another block");
    // Another file under the same name is another file.
    let other = look(Files::from([("a.png".into(), Some(([1; 32], png))), ("b.csv".into(), csv("1,2"))]));
    assert_ne!(other[2].picture.as_ref().unwrap().name, there[2].picture.as_ref().unwrap().name);
}

#[test]
fn a_formula_is_one_thing_in_a_line() {
    let things = |text: &str| set("", &[text]).0[0].picture.as_ref().unwrap().map.things.len();
    assert_eq!(things("$ frac(a, b) + sum_(i=0)^n x \\ y $"), 1);
    assert_eq!(things("so $frac(a, b) + sum_(i=0)^n x$ is"), 1);
    // A table is one, whatever of it is drawn.
    let table = "#table(columns: 2, stroke: (x, y) => (bottom: 1pt), [a], [b], [c], [d], [e], [f])";
    assert_eq!([things(table), things(&format!("#let x = 1\n{table}"))], [1, 1]);
    // One that goes on in the next line is there too.
    assert_eq!(things(&format!("${}$", "a + ".repeat(60) + "b")), 3);
}

#[test]
fn a_headings_number_is_none_of_its_text() {
    let map = |text: &str| set("#set heading(numbering: \"1.1\")\n#show heading: underline", &[text]).0[0].picture.as_ref().unwrap().map.clone();
    let has = map("= ab");
    assert!(has.things.is_empty());
    assert_eq!(has.lines[0].stops.iter().map(|s| s.1).collect::<Vec<_>>(), [2, 3, 4]);
    // The caret has a place before there is any.
    assert_eq!(map("= ").lines[0].stops[0].1, 2);
    let two = map("== \n\n= ");
    assert_eq!(two.lines.iter().map(|l| l.stops[0].1).collect::<Vec<_>>(), [3, 7]);
}

#[test]
fn an_escaped_letter_is_one() {
    let drawn = set("", &["a\\_b"]).0;
    let at: Vec<_> = drawn[0].picture.as_ref().unwrap().map.lines[0].stops.iter().map(|s| s.1).collect();
    assert_eq!(at, [0, 1, 3, 4]);
}

#[test]
fn an_outline_goes_to_its_headings() {
    let drawn = set("", &["#outline()", "#v(50pt)\nwords", "= Here"]).0;
    let to = drawn[0].picture.as_ref().unwrap().map.links[0].to.clone();
    let y: f64 = to.strip_prefix("y:").unwrap().parse().unwrap();
    let above = drawn[0].height + drawn[1].height;
    assert!((y - above).abs() < 25.0, "{y} is not at {above}");
}

#[test]
fn a_link_goes_somewhere() {
    let drawn = set("", &["See #link(\"nool:ab12\")[the boats] and *more*."]).0;
    let map = &drawn[0].picture.as_ref().unwrap().map;
    assert_eq!(map.links.iter().map(|l| &*l.to).collect::<Vec<_>>(), ["nool:ab12"]);
    // Written by hand, it does not pass for a picture.
    assert_eq!(set("", &["#link(\"file:a.png\")[a]"]).0[0].picture.as_ref().unwrap().map.links.len(), 0);
    // It is text like any other, and its line under it is nothing of its own.
    assert!(map.things.is_empty() && map.lines.len() == 1, "{map:?}");
    assert!(map.lines[0].stops.iter().any(|s| s.1 == "See #link(\"nool:ab12\")[the".len()));
}

#[test]
fn a_formula_that_is_written_is_text() {
    let text = "a $x^2$ b\n\n$ y $ <eq>";
    assert_eq!(formula(text, 2).unwrap(), Formula { at: 2..7, shown: false });
    let own = formula(text, 11).unwrap();
    assert_eq!(own, Formula { at: 11..16, shown: true });
    assert_eq!(own.written(text, "$ z $").text, "a $x^2$ b\n\n`$ y $`$ z $ <eq>");
    assert_eq!(formula(text, 3), None);
    assert_eq!(formula("a $x", 2), None);
    assert!(!formula("#align(center, $ x $)", 15).unwrap().shown);
}

#[test]
fn what_comes_after_a_formula_is_not_run_again() {
    let (screen, open) = (Screen { width: 400.0, ink: "#000000".into(), scale: 1.0 }, HashMap::new());
    let block = |text, written| Block { text, limit: LONG, written, width: None };
    let mut setter = Setter::default();
    setter.set(&screen, "", &[block("a $x$", None), block("#let k = 1", None)], &open, LONG);
    let was = setter.parts.clone();
    let (set, ..) = setter.set(&screen, "", &[block("a $x$", Some("a `$x$`")), block("#let k = 1", None)], &open, LONG);
    assert!(!Arc::ptr_eq(&was[BLOCKS], &setter.parts[BLOCKS]) && Arc::ptr_eq(&was[BLOCKS + 1], &setter.parts[BLOCKS + 1]));
    let map = &set[0].picture.as_ref().unwrap().map;
    assert!(map.things.is_empty() && map.lines[0].stops.iter().any(|s| s.1 == "a `$x".len()));
}

#[test]
fn what_is_open_is_closed() {
    let closed = |text: &str| { let w = mend::closed(text); assert_eq!(w.back(w.text.len()), text.len()); w.text };
    assert_eq!(closed("a *bold"), "a *bold*");
    assert_eq!(closed("- *a\n- b"), "- *a*\n- b");
    assert_eq!(closed("#f(1, (2"), "#f(1, (2))");
    assert_eq!(closed("#table([a], [b"), "#table([a], [b])");
    assert_eq!(closed("#f(\"ab)\nc"), "#f(\"ab\")\nc");
    assert_eq!(closed("$ frac(a, b $"), "$ frac(a, b) $");
    // These are letters on the page.
    assert_eq!(closed("it is $5 now"), "it is \\$5 now");
    assert_eq!(closed("a `b"), "a \\`b");
    assert_eq!(closed("a] # b"), "a\\] \\# b");
    assert_eq!(closed("all is well"), "all is well");
}

#[test]
fn what_is_wrong_does_not_take_the_rest_along() {
    let one = |text: &str| set("#set heading(numbering: \"1.1\")", &[text]).0.remove(0);
    let read = |text: &str| {
        let map = one(text).picture.unwrap_or_else(|| panic!("{text}: no picture")).map;
        let lines: Vec<String> = map.lines.iter().map(|l| l.stops.windows(2).filter(|w| w[1].0 - w[0].0 > 0.5).map(|w| &text[w[0].1..w[1].1]).collect()).collect();
        (lines.join("|"), map.things.iter().map(|t| &text[t.at.clone()]).collect::<Vec<_>>().join("|"))
    };
    let two = |a: &str, b: &str| (a.to_string(), b.to_string());
    let mended = |text: &str| one(text).mistakes.iter().map(|m| (m.at.clone(), m.mended)).collect::<Vec<_>>();
    // A name nobody knows, wherever it is.
    assert_eq!(read("so #nope it is"), two("so #nope it is", "#nope"));
    assert_eq!(mended("so #nope it is"), [(4..8, true)]);
    assert_eq!(read("= A #nope\n- b $x + alp$"), two("A |b ", "#nope|$x + alp$"));
    assert_eq!(mended("- $alp + bet$"), [(3..6, true), (9..12, true)]);
    // What is left open.
    assert_eq!(read("a *bold"), two("a bold", ""));
    assert_eq!(mended("a *bold"), [(2..3, true)]);
    // And what else there is.
    assert_eq!(read("one #(1 + \"a\") two").0, "one #(1 + \"a\") two");
    assert_eq!(mended("one #(1 + \"a\") two"), [(6..13, false)]);
    assert_eq!(read("- one #(1 + \"a\")\n- two").0, "one #(1 + \"a\")|two");
    assert_eq!(read("see @fig there"), two("see @fig there", "@fig"));
    assert_eq!(read("- see @fig and *@tab*\n- two").0, "see @fig and @tab|two");
    assert_eq!(read("a #f(,,) b").0, "a #f(,,) b");
    // What does nothing is not seen, and what is wrong has done nothing.
    let (d, ..) = set("", &["#let k = 1\n#let j = nope\nHere", "#{ k = 2; nope() }", "#k, #j"]);
    assert!(d[0].picture.is_some() && d[0].defs.iter().map(|r| r.name.as_str()).eq(["k"]) && d[1].defs.is_empty());
    assert_eq!(d[2].mistakes.iter().map(|m| m.what.as_str()).collect::<Vec<_>>(), ["unknown variable: j"]);
}

#[test]
fn a_function_used_wrongly_is_not_to_blame() {
    let help = "#set heading(numbering: \"1.\")\n#let half(x) = layout(size => size.width / x)";
    let (d, wrong, ..) = set(help, &["= One <one>", "At @one, #half[a] and #half(2pt).", "@one"]);
    assert!(wrong.is_empty(), "{wrong:?}");
    assert!(d.iter().all(|d| d.picture.is_some()));
    assert_eq!(d.iter().map(|d| d.mistakes.len()).collect::<Vec<_>>(), [0, 1, 0], "{d:?}");
    assert_eq!(d[1].mistakes[0].at, 10..17);
}

/// With `OUT`, a folder: what some of it looks like.
#[test]
#[ignore = "to look at"]
fn mended_pictures() {
    let texts = ["= The rate #nope of things", "Some *bold and $x^2 + alp$ and #f(1) and #(1 + \"a\"), see @fig.", "$ sum_(i=0)^n al_i + frac(a, b $", "- one #total\n- two #table(columns: 2, [a], [b", "#table(columns: 2, [a], [#nope]"];
    for (i, d) in set("#set text(font: \"Libertinus Serif\", size: 12pt)", &texts).0.iter().enumerate() {
        std::fs::write(format!("{}/{i}.png", std::env::var("OUT").unwrap()), &*d.picture.as_ref().unwrap().png).unwrap();
        println!("{:?}", d.mistakes);
    }
}

/// How many parts are still those that ran before, and how many pictures are.
fn kept(setter: &mut Setter, was: &[&str], now: &[&str]) -> (usize, usize) {
    let names = |s: &Set| -> HashSet<u128> { s.0.iter().filter_map(|d| Some(d.picture.as_ref()?.name)).collect() };
    let before = names(&setter.set(&screen(), "", &whole(was), &HashMap::new(), LONG));
    let parts = setter.parts.clone();
    let after = names(&setter.set(&screen(), "", &whole(now), &HashMap::new(), LONG));
    let ran = setter.parts[BLOCKS..].iter().filter(|p| parts.iter().any(|q| Arc::ptr_eq(p, q))).count();
    (ran, before.intersection(&after).count())
}

#[test]
fn a_change_is_only_to_what_minds_it() {
    let mut s = Setter::default();
    let words = "Some words that go on for more than a line of this page, with *bold* and $x^2$ and so on. ".repeat(3);
    let texts: Vec<String> = (0..40).map(|i| format!("{i} {}", &words[..words.len() - i])).collect();
    let was: Vec<&str> = texts.iter().map(|t| t.as_str()).collect();
    let mut now = was.clone();
    now[3] = "other";
    assert_eq!(kept(&mut s, &was, &now), (39, 39), "written in");
    now.insert(1, "= New");
    assert_eq!(kept(&mut s, &was, &now), (39, 39), "a new one above");
    now.remove(7);
    assert_eq!(kept(&mut s, &was, &now), (38, 38), "one gone");
    now.swap(10, 20);
    assert_eq!(kept(&mut s, &was, &now), (38, 38), "moved");
}

#[test]
fn what_is_defined_reaches_all_after_it() {
    let mut s = Setter::default();
    let mut last = |blocks: &[&str]| s.set(&screen(), "", &whole(blocks), &HashMap::new(), LONG).0.pop().unwrap();
    let show = "#xs.len()";
    let two = last(&["#let xs = (1, 2)", "words", show]);
    assert!(same(&two, &last(&["#let xs = (1, 2)", "other words", "more", show])));
    assert!(!same(&two, &last(&["#let xs = (1, 2)", "words", "- in a list #xs.push(3)", show])), "changed on the way");
    assert!(!same(&two, &last(&["#let xs = (1, 2, 3)", "words", show])));
    assert!(same(&two, &last(&["#let xs = (1, 2)", "words", show, show])), "the same text twice");
    assert!(!last(&["words", show]).mistakes.is_empty());
}

#[test]
fn a_file_that_comes_reaches_all_after_it() {
    let mut s = Setter::default();
    let blocks = whole(&["#let t = read(\"a.txt\")", "words", "#t"]);
    s.files = Arc::new([("a.txt".to_string(), None)].into());
    assert!(!s.set(&screen(), "", &blocks, &HashMap::new(), LONG).0[2].mistakes.is_empty());
    s.files = Arc::new([("a.txt".to_string(), Some(([1; 32], Bytes::new(b"here".to_vec()))))].into());
    let d = s.set(&screen(), "", &blocks, &HashMap::new(), LONG).0;
    assert!(d.iter().all(|d| d.mistakes.is_empty()) && d[2].picture.is_some());
}

#[test]
fn a_picture_is_the_same_wherever_it_is() {
    let words = "Some plain text that goes on for a line or two, with *bold* and _slanted_ words and a formula $x^2$ in it. ";
    let texts: Vec<String> = (0..60).map(|i| if i % 10 == 0 { format!("= Part {i}") } else { format!("{i} {}", words.repeat(1 + i % 4)) }).collect();
    let was: Vec<&str> = texts.iter().map(|t| t.as_str()).collect();
    for width in [480.0, 540.0, 555.5] {
        for (at, new) in [(1, "new"), (1, "= New"), (2, "$ x^2 / 3 $")] {
            let mut now = was.clone();
            now.insert(at, new);
            let mut s = Setter::default();
            let screen = Screen { width, ..screen() };
            let mut names = |t: &[&str]| -> Vec<u128> { s.set(&screen, "", &whole(t), &HashMap::new(), LONG).0.iter().filter_map(|d| Some(d.picture.as_ref()?.name)).collect() };
            let (a, mut b) = (names(&was), names(&now));
            b.remove(at);
            assert_eq!(a.iter().zip(&b).filter(|(a, b)| a != b).count(), 0, "{width} {new}");
        }
    }
}

#[test]
fn what_a_function_of_another_block_draws_is_the_call_to_it() {
    let draw = "#let draw(name) = box(width: 60pt, height: 40pt, stroke: 1pt)[a b #name]";
    let things = |text: &str| {
        let map = set("", &[draw, text]).0[1].picture.as_ref().unwrap().map.clone();
        let of = map.things.iter().map(|t| (text[t.at.clone()].to_string(), t.width.round())).collect::<Vec<_>>();
        (of, map.lines.len())
    };
    assert_eq!(things("#draw[c]"), (vec![("#draw[c]".into(), 61.0)], 1));
    let figure = "#figure(draw[], caption: [So])";
    let (of, lines) = things(&format!("{figure} <it>"));
    assert_eq!((of[0].0.as_str(), of.len(), lines), (figure, 1, 1));
    assert_eq!(things("so #draw[] is").0, [("#draw[]".to_string(), 61.0)]);
    assert_eq!(things("#rotate(90deg, draw[])").0, [("#rotate(90deg, draw[])".to_string(), 42.0)]);
    // Which of two it is, is not known.
    assert!(things("#draw[] #draw[]").0.is_empty());
}

/// What is asked where "|" is in the last block.
fn look(setter: &mut Setter, blocks: &[&str], text: &str, what: What) -> Look {
    setter.set(&screen(), "", &whole(blocks), &HashMap::new(), LONG);
    let at = text.find('|').unwrap();
    setter.looker().look(blocks.len(), &text.replacen('|', "", 1), at, what)
}

#[test]
fn what_can_be_written_is_offered() {
    let mut setter = Setter::default();
    let page = ["#let walks = range(100000)\n#let boat = (name: \"Ada\", metres: 9)\n/// So many steps.\n#let step(n, wide: 2) = n * wide"];
    let mut next = |text: &str| look(&mut setter, &page, text, What::Next { asked: false });
    let names = |l: &Look| l.offers.iter().map(|o| o.label.clone()).collect::<Vec<_>>();
    let l = next("words #wal|");
    assert_eq!((l.from, &*names(&l)[0]), (7, "walks"));
    assert!(l.offers[0].says.starts_with("(0, 1, 2"), "{:?}", l.offers[0]);
    let l = next("#rec|");
    assert_eq!((&*l.offers[0].label, &*l.offers[0].put, &*l.offers[0].kind), ("rect", "rect(${})", "func"));
    assert!(l.offers[0].says.starts_with("A rectangle"), "{:?}", l.offers[0]);
    // What is in something, without running the lines it is in.
    assert_eq!(names(&next("a\n\nb #boat.|"))[..2].iter().filter(|n| ["name", "metres"].contains(&n.as_str())).count(), 0, "methods are there too");
    assert_eq!(names(&next("a\n\nb #boat.met|")), ["metres"]);
    assert_eq!(names(&next("#let long = walks.slic|")), ["slice"]);
    assert_eq!(names(&next("#for b in (boat,) { b.met| }")), ["metres"]);
    // Arguments: by name, with what is there already left out.
    let l = next("#rect(fill: red, wid|)");
    assert_eq!((&*l.offers[0].label, &*l.offers[0].put), ("width", "width: ${}"));
    let l = next("#step(|");
    let call = l.call.clone().unwrap();
    assert_eq!((&*call.name, &*call.params, call.at), ("step", &["n".to_string(), "wide: 2".into()][..], Some(0)));
    assert!(names(&l).contains(&"wide".into()));
    assert_eq!(next("#step(3, wide: |)").call.unwrap().at, Some(1));
    let call = next("#rect(fill: r|)").call.unwrap();
    assert!(call.params[call.at.unwrap()].starts_with("fill") && call.says.starts_with("How to fill"), "{call:?}");
    assert_eq!(next("#rect([ some |])").call, None);
    // Text is left alone, and a formula of one letter.
    for text in ["just wor|ds", "$ a| $", "// #rec|", "\"rec|", "#let wal|", "#let wal| = 3", "#let wal|(x) = 3", "#let f(wal|) = 3", "#for wal| in (1,) []"] {
        let l = next(text);
        assert!(l.offers.is_empty(), "{text}: {:?}", names(&l));
    }
    let l = next("$ alph| $");
    assert_eq!((&*l.offers[0].label, &*l.offers[0].kind), ("alpha", "\u{3b1}"));
}

#[test]
fn what_is_there_is_told() {
    let mut setter = Setter::default();
    let page = ["#let n = 3\n/// So many steps.\n#let step(n, wide: 2) = n * wide"];
    let mut is = |text: &str| look(&mut setter, &page, text, What::Is).about.map(|a| (a.name, a.says));
    let some = |a: &str, b: &str| Some((a.to_string(), b.to_string()));
    assert_eq!(is("a #|n"), some("n: integer", "3"));
    assert_eq!(is("#st|ep(1)"), some("step(n, wide: 2)", "So many steps."));
    let (name, says) = is("#im|age(\"a.png\")").unwrap();
    assert!(name.starts_with("image(source") && says.starts_with("A raster or vector"), "{name}: {says}");
    assert!(is("#rect(fi|ll: red)").unwrap().1.starts_with("How to fill"));
    assert_eq!(is("$ al|pha $"), some("alpha", "\u{3b1}"));
    assert_eq!(is("some wo|rds"), None);
    // A name of its own is not the page's.
    assert_eq!(is("#for n in range(5) [#|n]"), some("n: integer", "0, then 1, then 2, then 3, then 4"));
    assert_eq!(is("#let f(n) = |n + 1"), None);
}

#[test]
fn looking_is_quick_beside_much() {
    let mut setter = Setter::default();
    let page = ["#let many = range(1000000).map(i => (i, i * 2.5))"];
    look(&mut setter, &page, "#ma|", What::Next { asked: false });
    let since = Instant::now();
    let l = look(&mut setter, &page, "#man|", What::Next { asked: false });
    assert_eq!(l.offers[0].label, "many");
    assert!(since.elapsed() < Duration::from_millis(100), "{:?}", since.elapsed());
}

/// Asked what some code comes to after a block, with all that is defined till there.
#[test]
fn code_comes_to_something() {
    let mut setter = Setter::default();
    let page = ["#let xs = range(100)", "#let n = 2", "#let n = 3"];
    look(&mut setter, &page, "|", What::Is);
    let comes = |i: usize, code: &str| setter.looker().look(i, code, 0, What::Comes).about.map(|a| (a.name, a.says)).unwrap();
    assert_eq!(comes(2, "xs.sum() + n"), ("integer".into(), "4953".into()));
    assert_eq!(comes(1, "n").1, "2");
    // Typst writes out 40 of a list and says how many more there are.
    let all = comes(2, "xs").1;
    assert!(all.contains("39,") && all.contains("60 items omitted"), "{all}");
    assert!(comes(2, "xs.map(str).join(\" \")").1.ends_with("98 99\""));
    assert_eq!(comes(2, "let a = 1; a + 1").1, "2");
    let (name, says) = comes(2, "nothing-here + 1");
    assert!(name.is_empty() && says.contains("unknown variable"), "{says}");
}

fn sides(png: &[u8]) -> (u32, u32) {
    let p = Pixmap::decode_png(png).unwrap();
    (p.width(), p.height())
}

#[test]
fn a_card_is_one_picture() {
    let (d, ..) = set("", &["#let a = 1", "One", "#rect(height: 100pt)", "Two", "#rect(height: 900pt)", "Three"]);
    let within: Vec<_> = (0..d.len()).map(|i| [i]).collect();
    let at = places(&d, &within.iter().map(|w| &w[..]).collect::<Vec<_>>(), 400.0, 24.0);
    let it = face(&d, &at, 2.0, 300.0).unwrap();
    assert!((it.top + it.height - 300.0).abs() < 0.01, "it ends where it was told to: {} {}", it.top, it.height);
    let (w, h) = sides(&it.png);
    assert_eq!((f64::from(w), f64::from(h)), ((it.width * 2.0).round(), (it.height * 2.0).round()));
    // It begins as the first block does, letter for letter.
    let first = Pixmap::decode_png(&d[1].picture.as_ref().unwrap().png).unwrap();
    let paper = Pixmap::decode_png(&it.png).unwrap();
    let top = d.iter().filter_map(|b| Some(b.picture.as_ref()?.top)).fold(0.0, f64::min);
    let left = ((d[1].picture.as_ref().unwrap().top - top) * 2.0).round() as u32;
    assert!((0..first.width().min(w - left)).all(|x| (0..20).all(|y| paper.pixel(x + left, y) == first.pixel(x, y))));
    assert!(face(&d[..1], &at, 2.0, 300.0).is_none());
}

#[test]
fn blocks_in_a_row_are_beside_each_other() {
    let d: Vec<_> = [10.0, 20.0, 5.0, 7.0, 30.0].map(|height| Drawn { height, ..Drawn::default() }).into();
    // One; two columns, the second of two blocks; one more.
    let within: [&[usize]; 5] = [&[0], &[1, 0], &[1, 1, 0], &[1, 1, 1], &[2]];
    assert_eq!(places(&d, &within, 124.0, 24.0), [(0.0, 0.0), (0.0, 10.0), (74.0, 10.0), (74.0, 15.0), (0.0, 30.0)]);
}

#[test]
fn a_very_long_block_is_shown_too() {
    let (d, ..) = set("", &["#rect(height: 5000pt)", "after"]);
    let p = d[0].picture.as_ref().unwrap();
    let (w, h) = sides(&p.png);
    assert!(p.height > 5000.0 && w <= 4096 && h <= 4096 && h > 4000, "{w} {h}");
    assert!(sheets(&d, 480.0, 2.0, 1000).iter().all(|(_, s)| sides(s).0 == 480 * 2 + (4.0 * ROOM) as u32));
}

#[test]
fn a_mark_is_text_until_the_space_after_it() {
    let marks = |text: &str| mend::begun(text).text;
    for (text, begun) in [("=", "\\="), ("==", "\\=="), ("a\n=\nb", "a\n\\=\nb"), ("-", "\\-"), ("+", "\\+"), ("/", "\\/"), ("1.", "1\\."), ("- a\n-", "- a\n\\-")] {
        assert_eq!(marks(text), begun);
    }
    for text in ["= ", "= Some", "=Some", "- \n- b", "$a =$", "```\n=\n```", "#let a = {\n1\n}", "a = b"] {
        assert_eq!(marks(text), text);
    }
    // As `=S` is, which it may become, and with the caret on either side of it.
    let one = |text: &str| set("#set heading(numbering: \"1.\")", &[text]).0.remove(0);
    let (mark, text) = (one("="), one("=S"));
    assert_eq!((mark.height, mark.mistakes.len()), (text.height, 0));
    assert!(one("= S").height > mark.height);
    let stops: Vec<usize> = mark.picture.unwrap().map.lines[0].stops.iter().map(|s| s.1).collect();
    assert_eq!(stops, [0, 1]);
    // What is open is closed as well.
    assert_eq!(one("*a\n=").mistakes.len(), 1);
}

#[test]
fn the_font_a_page_begins_in() {
    let font = |formatting: &str, blocks: &[&str]| set(formatting, blocks).3;
    assert_eq!(font("", &["a"]), "Libertinus Serif");
    assert_eq!(font("#set text(font: \"New Computer Modern\")\n\n#set heading(numbering: \"1.\")", &["a"]), "New Computer Modern");
    assert_eq!(font("#show: set text(font: (\"Not Here\", \"DejaVu Sans Mono\"))", &["a"]), "DejaVu Sans Mono");
    assert_eq!(font("#set text(font: \"New Computer Modern\")", &["#set text(font: \"DejaVu Sans Mono\")", "a"]), "DejaVu Sans Mono");
    // What is defined shows nothing.
    assert_eq!(font("#let a = 1\n#let f(x) = x", &["#let b = 2\n#set text(font: \"New Computer Modern\")\na"]), "New Computer Modern");
    assert_eq!(font("", &["a", "#set text(font: \"DejaVu Sans Mono\")"]), "Libertinus Serif");
    // One there is none of is said, with those there are.
    let wrong = set("", &["#set text(font: \"Arial\")\na"]).0[0].mistakes.clone();
    assert_eq!(wrong[0].what, "unknown font family: arial");
    assert!(wrong[0].hints[0].contains("DejaVu Sans Mono"));
}

#[test]
fn an_empty_block_is_where_its_first_letter_will_be() {
    let page = |text: &str| set("#set heading(numbering: \"1.\")", &["= Here", text, "after"]).0;
    let line = |d: &Drawn| { let m = &d.picture.as_ref().unwrap().map.lines[0]; (m.top, m.height, m.stops[0]) };
    for blank in ["", " ", "\n"] {
        let (empty, one) = (page(blank), page("A"));
        assert_eq!(line(&empty[1]), line(&one[1]));
        assert_eq!(empty.iter().map(|d| d.height).collect::<Vec<_>>(), one.iter().map(|d| d.height).collect::<Vec<_>>());
        assert!(empty[1].picture.as_ref().unwrap().map.lines[0].stops.iter().all(|s| s.1 == 0));
    }
    // No formatting is no line.
    assert_eq!(set("", &["a"]).0[0].height, set("#let a = 1", &["a"]).0[0].height);
    eprintln!("{:?} of {}", line(&page("")[1]), page("")[1].height);
}

#[test]
fn beside_another_a_block_has_its_own_width() {
    let long = "word ".repeat(60);
    let texts = ["= Before", "#set text(size: 14pt)\n#rect(width: 100%)", &long, "#nothing", "after"];
    let mut blocks = whole(&texts);
    let (all, ..) = Setter::default().set(&screen(), "", &blocks, &HashMap::new(), LONG);
    blocks[1..4].iter_mut().for_each(|b| b.width = Some(228.0));
    let mut setter = Setter::default();
    let (d, ..) = setter.set(&screen(), "", &blocks, &HashMap::new(), LONG);
    let wide = |d: &Drawn| d.picture.as_ref().unwrap().width - 2.0 * ROOM;
    assert_eq!(d.iter().map(wide).collect::<Vec<_>>(), [480.0, 228.0, 228.0, 228.0, 480.0]);
    let lines = |d: &Drawn| d.picture.as_ref().unwrap().map.lines.len();
    assert!(lines(&d[2]) >= 2 * lines(&all[2]) - 1, "{} {}", lines(&d[2]), lines(&all[2]));
    assert!(d[2].picture.as_ref().unwrap().map.lines.iter().all(|l| l.stops.iter().all(|s| s.0 < 229.0)), "all in it");
    // It says what is wrong as it does elsewhere, and sets for what comes after.
    assert_eq!(d[3].mistakes, all[3].mistakes);
    assert!(same(&d[0], &all[0]) && same(&d[4], &all[4]), "the others are as they were");
    // Moved back it is as wide again.
    let (back, ..) = setter.set(&screen(), "", &whole(&texts), &HashMap::new(), LONG);
    assert!((0..5).all(|i| same(&back[i], &all[i])));
}

#[test]
fn a_page_keeps_its_look_while_the_formatting_is_written() {
    let mut setter = Setter::default();
    let mut look = |formatting: &str| {
        let (drawn, wrong, ..) = setter.set(&screen(), formatting, &whole(&["Some words."]), &HashMap::new(), LONG);
        (drawn[0].picture.as_ref().unwrap().name, wrong.len())
    };
    let plain = look("");
    let large = look("#set text(size: 20pt)\n");
    assert!(plain.0 != large.0 && large.1 == 0);
    let begun = look("#set par(\n#set text(size: 20pt)\n");
    assert!(begun.0 == large.0 && begun.1 > 0);
    assert_eq!(look("#set text(size: 20pt)\n#set par(leading: 1em)\n").1, 0);
}

#[test]
fn lists_beside_each_other_stay_apart() {
    let (d, ..) = set("", &["- one\n- two", "- three\n- four", "+ a\n+ b", "+ c\n+ d", "3. c\n4. d", "Words", "+ a\n+ b"]);
    let tall = heights(&d);
    assert!(tall[..5].iter().all(|h| (h - tall[0]).abs() < 3), "{tall:?}");
    assert!(same(&d[3], &d[4]) && same(&d[2], &d[6]), "numbered on from the block before, and from one after others");
}

/// A pale ground and dark words of a writer's choosing can be read on a dark page too.
#[test]
fn chosen_colors_turn_with_the_page() {
    let block = "#rect(width: 100pt, height: 40pt, fill: rgb(\"#f3e5df\"), stroke: none)\n#rect(width: 100pt, height: 40pt, fill: rgb(\"#7a2f22\"), stroke: none)";
    let seen = |ink: &str| {
        let screen = Screen { width: 200.0, ink: ink.into(), scale: 1.0 };
        let drawn = Setter::default().set(&screen, "", &whole(&[block]), &HashMap::new(), LONG).0;
        let png = Pixmap::decode_png(&drawn[0].picture.as_ref().unwrap().png).unwrap();
        let grey = |y: u32| { let p = png.pixel(50, y).unwrap(); (u32::from(p.red()) + u32::from(p.green()) + u32::from(p.blue())) / 3 };
        (grey(30), grey(80))
    };
    let (day, night) = (seen("#222222"), seen("#eeeeee"));
    assert!(day.0 > 200 && night.0 < 90, "{day:?} {night:?}");
    assert_eq!(day.1, night.1, "a dark ground is one on either");
}

/// Before and behind a reference there is a place for the caret, also when there is nothing else.
#[test]
fn what_code_makes_can_be_copied_as_it_reads() {
    let says = |text: &str| {
        let drawn = set("#set heading(numbering: \"1.\")\n#let t(..a) = table(columns: 2, ..a)", &["#let x = 4", "= One <one>", text]).0;
        drawn[2].picture.as_ref().unwrap().map.says.iter().map(|s| (text[s.at.clone()].to_string(), s.text.replace('\u{a0}', " "))).collect::<Vec<_>>()
    };
    let is = |text: &str, all: &[(&str, &str)]| assert_eq!(says(text), all.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>());
    is("So #(x * 2) of #x.", &[("#(x * 2)", "8"), ("#x", "4")]);
    let table = "#table(columns: 2, [Name], [Sum], [Ada Bell], [#(x + 1)])";
    is(table, &[(table, "Name\tSum\nAda Bell\t5"), ("#(x + 1)", "5")]);
    let table = "#t([a], [b], ..range(4).map(str))";
    is(table, &[(table, "a\tb\n0\t1\n2\t3")]);
    let figure = "#figure(rect[in it], caption: [A box])";
    is(&format!("{figure} <box>"), &[(figure, "in it\nFigure 1: A box")]);
    is("See @one and @one.", &[("@one", "Section 1"), ("@one", "Section 1")]);
}

#[test]
fn a_reference_can_be_written_behind() {
    let setup = "#set heading(numbering: \"1.\")\n#set math.equation(numbering: \"(1)\")";
    let long = format!("{}@one", "word ".repeat(14));
    let texts = ["= One <one>", "$ e = m $ <eq-1>", "See @one and @eq-1", "@one", "@one, then", "- @one\n- and @eq-1", &long, "@one @one"];
    let drawn = set(setup, &texts).0;
    for (text, d) in texts.iter().zip(&drawn).skip(2) {
        let map = &d.picture.as_ref().unwrap().map;
        assert!(map.lines.iter().all(|l| l.stops.is_sorted_by(|a, b| a.0 <= b.0 && a.1 <= b.1)), "{text}: {map:?}");
        for (at, _) in text.match_indices('@') {
            let end = at + 1 + text[at + 1..].find(|c: char| !c.is_alphanumeric() && c != '-').unwrap_or(text.len() - at - 1);
            for edge in [at, end] {
                assert!(map.lines.iter().any(|l| l.stops.iter().any(|s| s.1 == edge)), "{text}: {edge} in {map:?}");
            }
        }
    }
}

/// A row with nothing in it yet is as high as one that is written in.
#[test]
fn an_empty_row_is_as_high_as_any() {
    let tall = |cells: &str| set("", &[&format!("#table(columns: 2, [a], [b], {cells})")]).0[0].picture.as_ref().unwrap().height;
    assert!((tall("[], []") as i64 - tall("[a], [a]") as i64).abs() < 3, "{} {}", tall("[], []"), tall("[a], [a]"));
    // And a column of them is there to be seen.
    let wide = |cells: &str| set("", &[&format!("#table(columns: 2, {cells})")]).0[0].picture.as_ref().unwrap().width as i64;
    assert!((wide("[a], []") - wide("[a], [m]")).abs() < 12, "{} {}", wide("[a], []"), wide("[a], [m]"));
}

/// A drawing that is scaled or turned takes the room it is seen in, and none that it had before.
#[test]
fn a_scaled_drawing_has_no_room_around_it() {
    let tall = |code: &str| set("", &[code]).0[0].picture.as_ref().unwrap().height as i64;
    let plain = tall("#rect(width: 40pt, height: 50pt)");
    let near = |code: &str| assert!((tall(code) - plain).abs() < 3, "{code}: {} and not {plain}", tall(code));
    near("#scale(50%, rect(width: 80pt, height: 100pt))");
    near("#scale(50%, origin: top + left, rect(width: 80pt, height: 100pt))");
    near("#align(center, scale(50%, rect(width: 80pt, height: 100pt)))");
    near("#rotate(90deg, rect(width: 50pt, height: 40pt))");
    // Nor has the text around it.
    let page = |code: &str| set("", &["Above.", code, "Below."]).0.iter().map(|d| d.height as i64).sum::<i64>();
    let plain = page("#rect(width: 40pt, height: 50pt)");
    for code in ["#scale(50%, rect(width: 80pt, height: 100pt))", "#scale(50%, origin: top + left, rect(width: 80pt, height: 100pt))", "#rotate(90deg, rect(width: 50pt, height: 40pt))"] {
        assert!((page(code) - plain).abs() < 3, "{code}: {} and not {plain}", page(code));
    }
}
