//! A page set by a process that may end at any time.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use nool_typeset::process::Page;
use nool_typeset::{Block, Drawn, Screen, What};

struct Asked(Page);

impl Asked {
    fn new() -> Self {
        Asked(Page::new(env!("CARGO_BIN_EXE_nool-typeset").into()))
    }

    /// What comes of it in the end.
    fn set(&mut self, texts: &[&str], limit: Duration) -> Vec<Drawn> {
        let screen = Screen { width: 480.0, ink: "#222222".into(), scale: 2.0 };
        let blocks: Vec<Block> = texts.iter().map(|text| Block { text, limit, written: None, width: None }).collect();
        for _ in 0..200 {
            let (drawn, wrong, ..) = self.0.set(&screen, "", &blocks, &HashMap::new(), Duration::from_millis(300));
            assert!(wrong.is_empty(), "{wrong:?}");
            if !drawn.iter().any(|d| d.waits) {
                return drawn;
            }
        }
        panic!("it never settles");
    }
}

const LONG: Duration = Duration::from_secs(20);

fn wrong(d: &Drawn) -> &str {
    d.mistakes.first().map_or("", |m| &m.what)
}

#[test]
fn what_never_ends_is_ended() {
    let mut page = Asked::new();
    let endless = "#for i in range(4000) { for j in range(4000) { for k in range(4000) { let x = i + j + k } } }";
    let (texts, limit) = (["#let n = 3", endless, "#n"], Duration::from_secs(1));
    let d = page.set(&texts, limit);
    assert!(wrong(&d[1]) == "takes longer than 1 s" && d[2].picture.is_some(), "{d:?}");
    let first = page.0.id().unwrap();
    // Left alone it ends, and with it what went on in it.
    std::thread::sleep(Duration::from_secs(4));
    let t = Instant::now();
    let d = page.set(&["#let n = 4", endless, "#n"][..1], limit);
    assert!(d[0].mistakes.is_empty() && page.0.id() != Some(first));
    // What is known to fail is not tried again by the next.
    let d = page.set(&texts, limit);
    assert!(wrong(&d[1]) == "takes longer than 1 s", "{d:?}");
    drop(page);
    println!("{:?}", t.elapsed());
}

/// After one that had to be ended all is worked out again before anybody asks.
#[test]
fn the_next_process_knows_what_the_last_did() {
    let mut page = Asked::new();
    let (tell, told) = std::sync::mpsc::channel();
    page.0.when_ended(move || tell.send(()).unwrap_or_default());
    let slow = "#let k = { let k = 0; for i in range(1500) { for j in range(1500) { k += 1 } }; k }";
    let endless = "#for i in range(4000) { for j in range(4000) { for k in range(4000) { let x = i + j + k } } }";
    let limit = Duration::from_secs(2);
    let took = page.set(&[slow, endless, "#k"], limit)[0].took;
    told.recv_timeout(Duration::from_secs(10)).expect("it ends");
    std::thread::sleep(Duration::from_millis(100));
    let mut at = page.0.freshen(None);
    assert!(at.is_some(), "it is not done at once");
    while at.is_some() {
        at = page.0.freshen(at);
    }
    let first = page.0.id();
    let t = Instant::now();
    let d = page.set(&[slow, endless, "#k and on"], limit);
    assert!(t.elapsed() < took / 2 && page.0.id() == first && d[2].picture.is_some(), "{:?} of {took:?}", t.elapsed());
    assert!(page.0.freshen(None).is_none(), "it is there");
}

#[test]
fn too_much_memory_is_not_had() {
    let mut page = Asked::new();
    // It would be 32 GB; it ends before it has any of that.
    let d = page.set(&["#let n = 3\nabove", "#let all = \"0123456789abcdef\" * 2147483648", "#n below"], LONG);
    assert_eq!(wrong(&d[1]), "takes too much memory", "{d:?}");
    assert!(d[0].picture.is_some() && d[2].picture.is_some());
    // Known, until it is another.
    let first = page.0.id();
    page.set(&["#let n = 3\nabove", "#let all = \"0123456789abcdef\" * 2147483648", "#n at the end"], LONG);
    assert_eq!(page.0.id(), first);
    let d = page.set(&["#let n = 3\nabove", "#let all = \"0\" * 3", "#n below"], LONG);
    assert!(d.iter().all(|d| d.mistakes.is_empty()));
}

/// It is tried once by one that is new, and what else is on the page stays there meanwhile.
#[test]
fn too_much_memory_is_told_of_soon() {
    let mut page = Asked::new();
    let slow = "#let slow = { let all = (); for i in range(400000) { all.push(range(1000)) }; all.len() }";
    let screen = Screen { width: 480.0, ink: "#222222".into(), scale: 2.0 };
    let (mut ids, mut last) = (std::collections::HashSet::new(), Vec::new());
    for _ in 0..400 {
        let blocks: Vec<Block> = ["above", slow, "below"].iter().map(|text| Block { text, limit: LONG, written: None, width: None }).collect();
        last = page.0.set(&screen, "", &blocks, &HashMap::new(), Duration::from_millis(100)).0;
        ids.insert(page.0.id());
        assert!(last[0].waits || last[0].picture.is_some());
        if !last.iter().any(|d| d.waits) {
            break;
        }
    }
    assert!(wrong(&last[1]) == "takes too much memory" && ids.len() == 2, "{ids:?} {last:?}");
}

#[test]
fn one_that_was_killed_is_followed_by_another() {
    let mut page = Asked::new();
    let a = page.set(&["#let n = 3", "#n"], LONG);
    let first = page.0.id().unwrap();
    assert!(std::process::Command::new("kill").args(["-9", &first.to_string()]).status().unwrap().success());
    let b = page.set(&["#let n = 3", "#n"], LONG);
    assert!(page.0.id() != Some(first) && a[1].picture.as_ref().unwrap().name == b[1].picture.as_ref().unwrap().name);
    let mut none = Page::new("/nowhere/nool-typeset".into());
    let screen = Screen { width: 480.0, ink: "#222222".into(), scale: 2.0 };
    let (_, wrong, ..) = none.set(&screen, "", &[Block { text: "a", limit: LONG, written: None, width: None }], &HashMap::new(), LONG);
    assert!(wrong[0].what.starts_with("Typst cannot be run"));
}

#[test]
fn a_page_is_asked_about_while_it_is_set() {
    let mut page = Asked::new();
    let line = page.0.line();
    let look = |text: &str| line.look(1, text, text.len(), What::Next { asked: false }).offers.first().map(|o| o.label.clone());
    assert_eq!(look("#rec"), None, "there is none yet");
    page.set(&["#let many = 3", "a"], LONG);
    let busy = std::thread::spawn(move || {
        page.set(&["#let many = 3", "#for i in range(2000000) { let x = calc.sin(i) }"], Duration::from_secs(2));
        page
    });
    std::thread::sleep(Duration::from_millis(100));
    for text in ["#man", "#(many + ma", "#rec", "#circ"] {
        let t = Instant::now();
        assert!(look(text).is_some());
        assert!(t.elapsed() < Duration::from_millis(150) && !busy.is_finished(), "{:?}", t.elapsed());
    }
    drop(busy.join().unwrap());
    assert_eq!(look("#rec"), None, "it is gone");
}
