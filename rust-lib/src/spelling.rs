//! Words that are in no dictionary: neither the English one that comes with the hub (dictionaries/)
//! nor the user's own, a file with a word on each line. Nothing is asked of anyone else.

use std::collections::BTreeSet;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use spellbook::Dictionary;

use crate::access::write_whole;

/// Read when it is first asked, which takes a moment.
static ENGLISH: LazyLock<Dictionary> = LazyLock::new(|| {
    Dictionary::new(include_str!("../dictionaries/en_US.aff"), include_str!("../dictionaries/en_US.dic")).expect("the dictionary that comes with it")
});
const OFFERS: usize = 6;

fn lock(own: &Mutex<BTreeSet<String>>) -> MutexGuard<'_, BTreeSet<String>> {
    own.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) struct Spelling {
    file: Option<PathBuf>,
    /// The user's own words.
    own: Mutex<BTreeSet<String>>,
}

impl Spelling {
    pub(crate) fn new(file: Option<PathBuf>) -> Self {
        let own = file.as_ref().and_then(|f| std::fs::read_to_string(f).ok()).unwrap_or_default();
        Spelling { file, own: Mutex::new(own.lines().map(str::to_owned).collect()) }
    }

    pub(crate) fn is_own(&self, word: &str) -> bool {
        let own = lock(&self.own);
        // At the start of a sentence too.
        own.contains(word) || own.contains(&word.to_lowercase())
    }

    pub(crate) fn knows(&self, word: &str) -> bool {
        ENGLISH.check(word) || self.is_own(word) || is_craft(word) || is_british(word) || word.strip_suffix("'s").is_some_and(|w| self.knows(w))
    }

    pub(crate) fn offers(&self, word: &str) -> Vec<String> {
        let mut out = Vec::new();
        ENGLISH.suggest(word, &mut out);
        // A word is seldom two, and seldom begun wrong.
        let first = |w: &str| w.chars().next().map(|c| c.to_ascii_lowercase());
        out.sort_by_key(|w| (w.contains([' ', '-']), first(w) != first(word)));
        out.truncate(OFFERS);
        out
    }

    /// Puts `word` in the user's own dictionary, or takes it out.
    pub(crate) fn keep(&self, word: &str, own: bool) -> std::io::Result<()> {
        let mut words = lock(&self.own);
        if own {
            words.insert(word.into());
        } else {
            words.remove(word);
            words.remove(&word.to_lowercase());
        }
        let Some(file) = &self.file else { return Ok(()) };
        let all: String = words.iter().flat_map(|w| [w, "\n"]).collect();
        write_whole(file, all.as_bytes(), true)
    }

    /// The words of `text` that are in neither, as UTF-16 offsets.
    pub(crate) fn wrong(&self, text: &str, typst: bool) -> Vec<Range<usize>> {
        let prose = if typst { nool_typeset::prose(text) } else { std::iter::once(0..text.len()).collect() };
        let (mut at, mut at16) = (0, 0);
        let mut to16 = |to: usize| {
            at16 += text[at..to].encode_utf16().count();
            at = to;
            at16
        };
        let words = prose.into_iter().flat_map(|part| words(&text[part.clone()]).map(move |w| part.start + w.start..part.start + w.end));
        words.filter(|w| !is_unit(text, w) && !self.knows(&text[w.clone()].replace('\u{2019}', "'"))).map(|w| to16(w.start)..to16(w.end)).collect()
    }
}

/// What people who measure and program write, and the dictionary, which is small, does not have.
const CRAFT: &str = "ok api apis app apps async autocomplete backend backends benchmark benchmarks blockchain boolean cli codebase codec config \
    configs coroutine cpu crypto csv dataset datasets dev devnet diff diffs embeddings endpoint endpoints enum enums env frontend gossipsub gpu hashmap \
    heatmap hostname hotfix html http https inline json kernel lifecycle localhost lookup lookups loopback mainnet mempool metadata middleware \
    multicast mutex namespace offline online params peerstore plugin plugins pre preprint prod readme refactor refactored refactoring regex repo \
    repos roadmap rollout rollup rollups runtime schema schemas screenshot screenshots scrollbar sdk serializer shader spec specs sql ssh \
    stderr stdin stdout struct structs subnet subset subsets testbed testnet testnets thread throughput timestamp timestamps todo tooltip \
    traceroute tuple tuples udp ui url urls validator validators vs wasm webhook webinar whitepaper widget wifi workflow workflows \
    workspace workspaces yaml \
    al cf eq eqs etc et fig figs ibid ref refs supp viz \
    bp cm hz kb kg km mb mg min ml mm mol ms nm ns ppb ppm psi rpm sd sem wt";

fn is_craft(word: &str) -> bool {
    let word = word.to_lowercase();
    CRAFT.split_whitespace().any(|w| w == word)
}

/// Whether it is one of the dictionary's, which are American, as it is written in Britain.
fn is_british(word: &str) -> bool {
    const WAYS: &[(&str, &str)] = &[
        ("our", "or"), ("ise", "ize"), ("isa", "iza"), ("isi", "izi"), ("yse", "yze"), ("ysi", "yzi"), ("tre", "ter"), ("lled", "led"), ("lling", "ling"),
        ("ller", "ler"), ("ence", "ense"), ("ogue", "og"), ("ae", "e"), ("oe", "e"), ("mme", "m"), ("maths", "math"), ("grey", "gray"), ("ageing", "aging"), ("lment", "llment"),
    ];
    let low = word.to_lowercase();
    WAYS.iter().any(|(ours, theirs)| low.match_indices(ours).any(|(i, _)| ENGLISH.check(&format!("{}{theirs}{}", &low[..i], &low[i + ours.len()..]))))
}

/// "150 ms": a short word after a number is what it counts.
fn is_unit(text: &str, word: &Range<usize>) -> bool {
    word.len() <= 4 && text[..word.start].trim_end_matches([' ', '\u{a0}', '~']).ends_with(|c: char| c.is_ascii_digit())
}

/// Those that a dictionary could have.
fn words(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let joins = |c: char| c.is_alphanumeric() || matches!(c, '_' | '\'' | '\u{2019}' | '/' | '.' | ':' | '@' | '\\' | '-' | '+');
    let mut at = 0;
    std::iter::from_fn(move || {
        let start = at + text[at..].find(joins)?;
        at = start + text[start..].find(|c| !joins(c)).unwrap_or(text.len() - start);
        Some(start..at)
    })
    .flat_map(move |run| {
        // Marks around it are not of it; those within make it a path, an address or a name.
        let one = &text[run.clone()];
        let word = one.trim_matches(|c: char| !c.is_alphanumeric());
        let start = run.start + one.find(word).unwrap_or(0);
        let split = !word.contains(['.', ':', '@', '\\', '_']) || word.contains("...");
        let parts = if split { word.split(['/', '.', ':', '@', '\\', '_', '-', '+']).collect::<Vec<_>>() } else { Vec::new() };
        parts.into_iter().map(move |w| {
            let start = start + (w.as_ptr() as usize - word.as_ptr() as usize);
            start..start + w.len()
        }).collect::<Vec<_>>()
    })
    .filter(|w| is_plain(&text[w.clone()]))
}

/// Letters without accents, which the dictionary has none of, and small ones after the first.
fn is_plain(word: &str) -> bool {
    word.chars().count() > 1
        && word.chars().all(|c| matches!(c, 'a'..='z' | 'A'..='Z' | '\'' | '\u{2019}'))
        && !word.chars().skip(1).any(char::is_uppercase)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrong(text: &str, typst: bool) -> Vec<String> {
        let all: Vec<u16> = text.encode_utf16().collect();
        Spelling::new(None).wrong(text, typst).into_iter().map(|w| String::from_utf16(&all[w]).unwrap()).collect()
    }

    #[test]
    fn words_that_are_not_there() {
        assert_eq!(wrong("Teh cat sat, and it dosn't recieve \u{1f408} mispelt post.", false), ["Teh", "dosn't", "recieve", "mispelt"]);
        assert_eq!(wrong("I don't, it\u{2019}s fine; peer-to-peer and/or naïve, e.g. this... or that.", false), [""; 0]);
        // Names, addresses and other alphabets.
        assert_eq!(wrong("LIP-42 zkVM SNARKs x86 logos.co src/main.rs snake_case привет a@bcd.efg brok-smth@bcd.efg Smith et al. (ms)", false), [""; 0]);
        assert_eq!(wrong("wrnog/rihgt, wrnog-rihgt. a wrnog-", false), ["wrnog", "rihgt", "wrnog", "rihgt", "wrnog"]);
    }

    #[test]
    fn words_of_the_trade_and_of_britain() {
        let fine = "Ok, 150 ms and 3 kPa at the centre: the coloured metres were analysed, organised and labelled by the maths programme. A testnet config, a repo and its metadata.";
        assert_eq!(wrong(fine, false), [""; 0]);
        assert_eq!(wrong("mss colur recieve thier wierd seperate occured untill", false), ["mss", "colur", "recieve", "thier", "wierd", "seperate", "occured", "untill"]);
    }

    #[test]
    fn of_typst_only_the_prose() {
        assert_eq!(wrong("= A hedaing <lbael>\nSee @lbael, `rwa`, $xzy + 1$ and *blod* it's http://exmaple.org/abd", true), ["hedaing", "blod"]);
        assert_eq!(wrong("#let wlak = 1 // cmoment\n#figure(table[celll], caption: [Hieght])", true), ["celll", "Hieght"]);
    }

    #[test]
    fn the_users_own() {
        let dir = std::env::temp_dir().join(format!("nool-words-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = Some(dir.join("words"));
        let spelling = Spelling::new(file.clone());
        assert!(!spelling.knows("nool"));
        assert_eq!(spelling.offers("recieve")[0], "receive");
        assert!(["weather", "whether"].contains(&spelling.offers("wheather")[0].as_str()));
        spelling.keep("nool", true).unwrap();
        let again = Spelling::new(file);
        assert!(again.knows("nool") && again.knows("Nool") && again.knows("Nool's"));
        again.keep("Nool", false).unwrap();
        assert!(!again.knows("nool"));
        std::fs::remove_file(dir.join("words")).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }
}
