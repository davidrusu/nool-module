//! What a space says of the lists that were made for it: a line for each in a log of the space,
//! `{"channel": …}`, by whoever parted that line from it (`Hub::space_attach`). Anybody in an open
//! space can write there what they like; whether the channel is this space's it says itself.

use hashseq::value::{KIND_SEQ, object_id};
use hashseq::{HashWeb, Id};
use serde_json::json;

use crate::access::Key;
use crate::error::HubResult;
use crate::kb;
use crate::kb_edit::{self, Actor};
use crate::space::SpaceState;

fn origin() -> Id {
    let mut b = [0u8; 32];
    let label = b"nool.offers.v1";
    b[..label.len()].copy_from_slice(label);
    Id(b)
}

pub(crate) struct Offer {
    pub channel: Key,
    pub by: String,
    pub at_ms: u64,
}

pub(crate) fn say(sp: &mut SpaceState, channel: &Key, by: &str, now: u64) -> HubResult<()> {
    kb_edit::append_line(sp, origin(), &Actor { author: by, at_ms: now }, &json!({ "channel": hex::encode(channel) }))
}

/// Each channel once, as it was first told of.
pub(crate) fn read(web: &HashWeb) -> Vec<Offer> {
    let mut out: Vec<Offer> = Vec::new();
    for line in kb::text_of(web, &object_id(KIND_SEQ, &origin())).lines() {
        let line = kb::wire_text(line.to_string());
        let Some((by, at_ms, said)) = kb::log_line(&line) else { continue };
        let mut channel: Key = [0; 32];
        if hex::decode_to_slice(said["channel"].as_str().unwrap_or(""), &mut channel).is_ok() && out.iter().all(|o| o.channel != channel) {
            out.push(Offer { channel, by: by.into(), at_ms });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_channel_is_told_of_once() {
        let mut sp = crate::space::in_memory();
        assert!(read(&sp.web).is_empty());
        for (c, by, at) in [(1, "ann", 5), (2, "bob", 6), (1, "eve", 7)] {
            say(&mut sp, &[c; 32], by, at).unwrap();
        }
        let all: Vec<_> = read(&sp.web).into_iter().map(|o| (o.channel[0], o.by, o.at_ms)).collect();
        assert_eq!(all, [(1, "ann".into(), 5), (2, "bob".into(), 6)]);
    }
}
