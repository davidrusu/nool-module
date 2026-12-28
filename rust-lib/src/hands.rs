//! Who wrote what. An op does not say who made it, so whoever writes in a block says so in a log
//! of the space, once in a while: `<lead> U+001F <who> U+001F <unix ms> U+001F {"b":[…],"of":…}`,
//! the blocks by the first letters of their ids, and for an agent whose it is. As every name here
//! it is what its bearer says, and proves nothing.

use std::collections::{HashMap, HashSet};

use hashseq::value::{KIND_SEQ, object_id};
use hashseq::{HashWeb, Id};
use serde_json::json;

use crate::error::HubResult;
use crate::kb;
use crate::kb_edit::{self, Actor};
use crate::space::SpaceState;

/// Who goes on writing in a block says so again after this long, in ms,
const AGAIN: u64 = 30 * 60 * 1000;
/// or this, when somebody else has written there since.
const AFTER_OTHERS: u64 = 60 * 1000;
/// The letters of a block's id that are written down.
const SHORT: usize = 16;

fn origin() -> Id {
    let mut b = [0u8; 32];
    let label = b"nool.hands.v1";
    b[..label.len()].copy_from_slice(label);
    Id(b)
}

pub(crate) fn log() -> Id {
    object_id(KIND_SEQ, &origin())
}

/// What was said from this hub: by whom, of which block, and when.
#[derive(Default)]
pub(crate) struct Hands(HashMap<(String, Id), u64>);

impl Hands {
    /// Others wrote in these.
    pub(crate) fn heard(&mut self, changed: &HashSet<Id>, now: u64) {
        self.0.retain(|(_, b), at| now < *at + AGAIN && (now < *at + AFTER_OTHERS || !changed.contains(b)));
    }
}

fn is_block(web: &HashWeb, obj: &Id) -> bool {
    web.seq(obj).is_some_and(|s| !s.placement().chain().is_empty())
}

/// `who` has written in `changed`, for the user `of` if it is an agent. Answers whether that had
/// to be said.
pub(crate) fn wrote(sp: &mut SpaceState, changed: &HashSet<Id>, who: &str, of: Option<&str>, now: u64) -> HubResult<bool> {
    let mut blocks: Vec<Id> = changed.iter().filter(|b| is_block(&sp.web, b)).copied().collect();
    blocks.retain(|b| sp.hands.0.get(&(who.into(), *b)).is_none_or(|at| now >= *at + AGAIN));
    if blocks.is_empty() {
        return Ok(false);
    }
    blocks.sort();
    let said: HashSet<Id> = blocks.iter().copied().collect();
    sp.hands.heard(&said, now);
    sp.hands.0.extend(blocks.iter().map(|b| ((who.to_string(), *b), now)));
    let mut entry = json!({ "b": blocks.iter().map(|b| hex::encode(b.0)[..SHORT].to_string()).collect::<Vec<_>>() });
    if let Some(of) = of {
        entry["of"] = of.into();
    }
    kb_edit::append_line(sp, origin(), &Actor { author: who, at_ms: now }, &entry)?;
    Ok(true)
}

/// That somebody wrote in some blocks.
pub(crate) struct Wrote {
    /// The last letter of the line.
    pub id: Id,
    pub who: String,
    pub of: Option<String>,
    pub at_ms: u64,
    blocks: Vec<String>,
}

impl Wrote {
    pub(crate) fn in_block(&self, block: &Id) -> bool {
        let block = hex::encode(block.0);
        self.blocks.iter().any(|b| block.starts_with(b.as_str()))
    }
}

/// The log, the oldest first.
pub(crate) fn read(web: &HashWeb) -> Vec<Wrote> {
    let Some(seq) = web.seq(&log()) else { return Vec::new() };
    let (mut out, mut line) = (Vec::new(), String::new());
    for (id, c) in seq.iter_ids().zip(seq.iter()) {
        if c != '\n' {
            line.push(c);
            continue;
        }
        let line = kb::wire_text(std::mem::take(&mut line));
        let Some((who, at_ms, said)) = kb::log_line(&line) else { continue };
        let blocks = said["b"].as_array().into_iter().flatten().filter_map(|b| b.as_str());
        out.push(Wrote {
            id: *id,
            who: who.into(),
            of: said["of"].as_str().map(Into::into),
            at_ms,
            blocks: blocks.filter(|b| b.len() == SHORT).map(Into::into).collect(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space;

    #[test]
    fn who_writes_says_so_once_in_a_while() {
        let mut sp = space::in_memory();
        let ann = Actor { author: "ann", at_ms: 1 };
        let page = kb_edit::create_typst(&mut sp, None, None, &ann).unwrap();
        let block = kb::source(&sp.web, &page)[0].obj;
        // The page and its list are no blocks.
        let changed = HashSet::from([page, block, object_id(KIND_SEQ, &kb::body_origin_of(&sp.web, &page).unwrap())]);
        let mut wrote = |who, of, at| wrote(&mut sp, &changed, who, of, at).unwrap();
        assert!(wrote("ann", None, 1));
        assert!(!wrote("ann", None, AGAIN), "it is known");
        assert!(wrote("Claude", Some("ann"), AGAIN));
        assert!(wrote("ann", None, AGAIN + 1), "after the other");
        assert!(!wrote("Claude", Some("ann"), AGAIN + 2), "not at every letter, when two write at once");
        let all = read(&sp.web);
        assert_eq!(all.iter().map(|w| (w.who.as_str(), w.of.as_deref())).collect::<Vec<_>>(), [("ann", None), ("Claude", Some("ann")), ("ann", None)]);
        assert!(all.iter().all(|w| w.in_block(&block) && !w.in_block(&page)));
        sp.hands.heard(&HashSet::from([block]), 3 * AGAIN);
        assert!(super::wrote(&mut sp, &changed, "ann", None, 3 * AGAIN).unwrap());
    }
}
