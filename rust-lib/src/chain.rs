//! A space's editor list on the chain, by the crate `../chain`.
//!
//! The hub decides nothing by what the chain says at the moment: it keeps the list as the chain
//! last had it, and the changes made here the chain has not shown yet (`access::Anchor`), and
//! what is in force is the one with the other on top. A thread compares them every second and
//! asks the crate for what is still missing. Each change says how the list should be, so one
//! asked for twice, or by two admins, does no harm.
//!
//! The channel is read by hubs that do not have the space's key too, but for the rows (roster.rs):
//! that is how they know that a key they are given is the right one.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use nool_chain::{Config, Service};
use serde_json::{Value as Json, json};

use crate::access::{Anchor, Change, Key, Member, Members, Role};
use crate::cipher::{self, Secret};
use crate::error::{HubError, HubResult};
use crate::hub::Shared;
use crate::roster;

type Call = Box<dyn Fn(&Json) -> HubResult<Json> + Send>;

/// A connection to the chain.
pub(crate) struct Link {
    call: Call,
    /// What this hub writes to channels with.
    pub me: Key,
}

pub(crate) enum Cmd {
    Use(Link),
    /// Something changed: no need to wait for the second to pass.
    Look,
    Stop,
}

/// How far the chain has come, for `Anchor::saw`.
#[derive(Debug, PartialEq)]
pub(crate) struct Seen {
    pub claimed: bool,
    /// Keys that are new here, and `Anchor::top` and `next` as they are from now on.
    pub keys: BTreeMap<u32, Secret>,
    pub top: Option<(u32, Key)>,
    pub next: Option<(u32, Secret)>,
    pub on_list: bool,
    pub listed: Option<Members>,
    pub settled: bool,
    /// How many of the pending changes are done with, from the oldest.
    pub done: usize,
    pub problem: Option<String>,
    pub refused: Option<String>,
}

/// How often one change is asked for before it is given up: the chain takes it and something
/// undoes it, each time.
const TRIES: u8 = 5;

impl Link {
    pub(crate) fn new(call: Call) -> HubResult<Self> {
        let me = call(&json!({ "op": "me" }))?;
        let me = key(&me["chain"]).ok_or_else(|| HubError::failed("no key for the chain"))?;
        Ok(Link { call, me })
    }

    pub(crate) fn start(config: Config) -> HubResult<Self> {
        let service = Service::new(config).map_err(|e| HubError::failed(format!("the chain: {e}")))?;
        Self::new(Box::new(move |q| service.call(q).map_err(HubError::failed)))
    }

    fn leave(&self, space: &str) {
        let _ = (self.call)(&json!({ "op": "leave", "space": space }));
    }

    /// Compares and asks for the next thing. `tries` counts for the oldest pending change.
    pub(crate) fn step(&self, space: &str, a: &Anchor, me: &Key, tries: &mut u8) -> HubResult<Seen> {
        let ask = |mut q: Json| {
            q["space"] = space.into();
            (self.call)(&q)
        };
        let s = ask(json!({ "op": "state" }))?;
        let mut seen = Seen {
            claimed: a.claimed,
            keys: BTreeMap::new(),
            top: a.top,
            next: a.next,
            on_list: a.on_list,
            listed: None,
            settled: a.settled,
            done: 0,
            problem: None,
            refused: None,
        };
        let id = cipher::parts(space).map(|(_, id, _)| hex::encode(id));
        let claim = || {
            let first = a.pending.iter().find_map(|c| match c {
                Change::Put(k, m) if k == me => Some((k, m)),
                _ => None,
            });
            let (Some((k, m)), Some(key)) = (first, a.keys.get(&0)) else {
                return Err(HubError::failed("a list without a beginning"));
            };
            let first = json!({ "epoch": 0, "hash": hex::encode(roster::hash(&a.channel, 0, key)), "before": "" });
            ask(json!({ "op": "claim", "channel": hex::encode(a.channel), "of": id, "key": first, "row": row(a, (0, *key), k, m)? }))
        };
        if key(&s["channel"]) != Some(a.channel) {
            if a.claimed {
                ask(json!({ "op": "follow", "channel": hex::encode(a.channel) }))?;
            } else {
                claim()?;
            }
            return Ok(seen);
        }
        seen.problem = s["problem"].as_str().map(String::from);
        let refused = s["refused"].as_str().map(String::from);
        let waiting = s["waiting"].as_u64() != Some(0);
        if !a.claimed {
            if waiting {
                return Ok(seen);
            }
            if refused.is_some() {
                // Someone else's now, which nobody does by chance: not to be asked for again.
                if s["taken"] != true {
                    claim()?;
                }
                seen.problem = refused;
                return Ok(seen);
            }
            seen.claimed = true;
        }
        let Some(v) = view(&s["view"]) else { return Ok(seen) };
        if Some(&v.of) != id.as_ref() {
            seen.problem = Some("this list of editors was made for another space".into());
            return Ok(seen);
        }
        seen.settled = s["view"]["settled"] == true;
        seen.on_list = v.rows.iter().any(|(id, ..)| *id == roster::row_id(&a.channel, me));
        seen.top = v.keys.last().map(|(epoch, hash, _)| (*epoch, *hash));
        // From the newest one there is a key for back to the first.
        let mut keys: BTreeMap<u32, Secret> = BTreeMap::new();
        for (epoch, hash, before) in v.keys.iter().rev() {
            let made = a.next.filter(|(e, _)| e == epoch).map(|(_, k)| k);
            let known = [keys.get(epoch), a.keys.get(epoch), made.as_ref()];
            let Some(k) = known.into_iter().flatten().find(|k| roster::hash(&a.channel, *epoch, k) == *hash).copied() else {
                continue;
            };
            keys.insert(*epoch, k);
            if let Some(b) = epoch.checked_sub(1).and_then(|b| Some((b, roster::open_before(&a.channel, &k, before)?))) {
                keys.insert(b.0, b.1);
            }
        }
        seen.next = a.next.filter(|(e, _)| seen.top.is_none_or(|(top, _)| *e > top));
        let top = seen.top.and_then(|(e, _)| Some((e, *keys.get(&e)?)));
        let listed: Members = v
            .rows
            .iter()
            .filter_map(|(id, epoch, sealed)| roster::open_row(&a.channel, keys.get(epoch)?, id, sealed, &v.admins))
            .collect();
        seen.keys = keys;
        // Without the key in force there is nothing to say about the list, but that this hub is off it.
        let Some(top) = top else {
            seen.listed = (!seen.on_list).then(Members::new);
            return Ok(seen);
        };
        while let Some(change) = a.pending.get(seen.done) {
            let there = match change {
                Change::Put(k, m) => listed.get(k) == Some(m),
                Change::Remove(k) => !listed.contains_key(k),
            };
            if !there {
                break;
            }
            seen.done += 1;
            *tries = 0;
        }
        let admin = v.admins.contains(&self.me);
        // The key after this one, kept before anybody hears of it.
        let after = |seen: &mut Seen| -> HubResult<Option<Json>> {
            let Some((epoch, k)) = seen.next else {
                seen.next = Some((top.0 + 1, cipher::fresh()?));
                return Ok(None);
            };
            let before = roster::seal_before(&a.channel, &k, &top.1)?;
            let hash = roster::hash(&a.channel, epoch, &k);
            Ok(Some(json!({ "epoch": epoch, "hash": hex::encode(hash), "before": hex::encode(before) })))
        };
        if let Some(change) = a.pending.get(seen.done).filter(|_| !waiting) {
            if *tries > 0 && refused.is_some() || *tries >= TRIES {
                seen.done += 1;
                *tries = 0;
                seen.refused = refused.or_else(|| Some("another admin keeps changing it back".into()));
            } else {
                let q = match change {
                    Change::Put(k, m) => put(a, top, k, m, &listed, v.admins).map(Some)?,
                    Change::Remove(k) => {
                        let theirs = listed.get(k).and_then(|m| m.chain).unwrap_or_default();
                        if v.admins.contains(&theirs) {
                            Some(admins(v.admins.into_iter().filter(|a| *a != theirs)))
                        } else {
                            after(&mut seen)?.map(|key| json!({ "op": "remove", "id": hex::encode(roster::row_id(&a.channel, k)), "key": key }))
                        }
                    }
                };
                if let Some(q) = q {
                    *tries += 1;
                    ask(q)?;
                }
            }
        } else if admin && v.owed && !waiting
            && let Some(key) = after(&mut seen)?
        {
            ask(json!({ "op": "renew", "key": key }))?;
        }
        seen.listed = Some(listed);
        Ok(seen)
    }
}

/// What to ask for so that `m` is on the list. A row and who is admin are separate on the chain:
/// someone's row comes before they are made admin, and goes after they are not.
fn put(a: &Anchor, top: (u32, Secret), k: &Key, m: &Member, listed: &Members, now: Vec<Key>) -> HubResult<Json> {
    let as_editor = |r: Role| if r == Role::Admin { Role::Editor } else { r };
    let there = listed.get(k).is_some_and(|l| (&l.name, l.chain, as_editor(l.role)) == (&m.name, m.chain, as_editor(m.role)));
    if !there {
        return Ok(json!({ "op": "put", "row": row(a, top, k, m)? }));
    }
    let theirs = m.chain.unwrap_or_default();
    let others = now.into_iter().filter(|a| *a != theirs);
    Ok(admins(others.chain((m.role == Role::Admin).then_some(theirs))))
}

fn admins(who: impl Iterator<Item = Key>) -> Json {
    json!({ "op": "admins", "admins": who.map(hex::encode).collect::<Vec<_>>() })
}

fn row(a: &Anchor, (epoch, secret): (u32, Secret), k: &Key, m: &Member) -> HubResult<Json> {
    let sealed = roster::seal_row(&a.channel, &secret, k, m)?;
    Ok(json!({ "id": hex::encode(roster::row_id(&a.channel, k)), "epoch": epoch, "sealed": hex::encode(sealed) }))
}

/// A channel as it is read, sealed.
struct View {
    admins: Vec<Key>,
    of: String,
    rows: Vec<(Key, u32, Vec<u8>)>,
    keys: Vec<(u32, Key, Vec<u8>)>,
    owed: bool,
}

/// None when nothing of it is read yet.
fn view(v: &Json) -> Option<View> {
    let bytes = |v: &Json| hex::decode(v.as_str()?).ok();
    let epoch = |v: &Json| u32::try_from(v["epoch"].as_u64()?).ok();
    let keys: Vec<_> = v["keys"].as_array()?.iter().map(|k| Some((epoch(k)?, key(&k["hash"])?, bytes(&k["before"])?))).collect::<Option<_>>()?;
    if keys.is_empty() {
        return None;
    }
    Some(View {
        admins: v["admins"].as_array()?.iter().map(key).collect::<Option<_>>()?,
        of: v["of"].as_str()?.into(),
        rows: v["rows"].as_array()?.iter().map(|r| Some((key(&r["id"])?, epoch(r)?, bytes(&r["sealed"])?))).collect::<Option<_>>()?,
        keys,
        owed: v["owed"] == true,
    })
}

fn key(v: &Json) -> Option<Key> {
    let mut k = [0; 32];
    hex::decode_to_slice(v.as_str()?, &mut k).ok()?;
    Some(k)
}

pub(crate) fn queue() -> (Sender<Cmd>, Receiver<Cmd>) {
    channel()
}

pub(crate) fn spawn(shared: Arc<Shared>, todo: Receiver<Cmd>) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name("nool-chain".into()).spawn(move || run(&shared, &todo))
}

fn run(shared: &Shared, todo: &Receiver<Cmd>) {
    let mut link: Option<Link> = None;
    let mut tries: HashMap<String, u8> = HashMap::new();
    let mut followed: HashSet<String> = HashSet::new();
    loop {
        // Asleep until there is a chain to look at.
        let cmd = match &link {
            Some(_) => todo.recv_timeout(Duration::from_secs(1)),
            None => todo.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match cmd {
            Ok(Cmd::Use(l)) => {
                link = Some(l);
                followed.clear();
            }
            Ok(Cmd::Look) | Err(RecvTimeoutError::Timeout) => (),
            Ok(Cmd::Stop) | Err(RecvTimeoutError::Disconnected) => return,
        }
        let Some(link) = &link else { continue };
        let anchored = shared.anchored();
        followed.retain(|space| {
            let stays = anchored.iter().any(|(s, _)| s == space);
            if !stays {
                link.leave(space);
                tries.remove(space);
            }
            stays
        });
        for (space, anchor) in anchored {
            match link.step(&space, &anchor, shared.my_key(), tries.entry(space.clone()).or_default()) {
                Ok(seen) => shared.saw(&space, &anchor.channel, seen),
                Err(e) => eprintln!("nool_module: the chain, for {space:?}: {e:?}"),
            }
            followed.insert(space);
        }
    }
}

#[cfg(test)]
#[path = "chain_tests.rs"]
mod tests;
