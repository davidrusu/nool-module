//! The provider: module state, the publish path, and one handler per contract method.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hashseq::encoding::DELTA_TAG;
use hashseq::hash_node::Anchor;
use hashseq::value::{KIND_KV, KIND_SEQ, TOMBSTONE, Value, object_id};
use hashseq::{HashSeq, HashWeb};
use logos_sdk::consumer::RouteSet;
use logos_sdk::failure::{ErrorCode, Failure};
use logos_sdk::provider::{Event, ModuleInit, Services};

use crate::cipher::{self, Cipher, Secret, Stream};
use crate::cursor::HubCursor;
use crate::md;
use logos_sdk::typed::BoundedText;

use crate::agents::{Agents, May};
use crate::access::{self, Access, Change, Identity, Key, Member, Role};
use crate::chain::{self, Link, Seen};
use crate::handover::{self, Opener};
use crate::error::{
    HubError, HubResult, answer, bounded_detail, core_id, idx, space_name, wire_id, wire_idx,
    wire_space,
};
use crate::generated::delivery_module_types::delivery as dt;
use crate::generated::nool_module_provider::Provider;
use crate::generated::nool_module_types::nool as t;
use crate::exchange::{Out, Why};
use crate::net::{self, NetCmd, NetView};
use crate::presence::{self, Room};
use crate::requests::{self, Request, Requests};
use crate::space::{self, Heard, Merged, SpaceState};
use crate::spelling::Spelling;
use crate::sync;
use crate::typesetter::hundredths;
use crate::undo::{self, Kind, Scope, Went};
use crate::kb_edit::{self, Actor, Focus};
use crate::{dag, doc, foreign, hands, kb, moved, offers, seen, trash, version};

/// How this hub reaches the chain. Told at every start, and not kept.
#[derive(Default)]
struct ChainSetup {
    /// The plugin that calls other modules for us; there is none in tests.
    plugin: Option<String>,
    /// An HTTP address, or "": the node in Basecamp.
    node: String,
    /// The address in the node's wallet that pays; Basecamp's node picks one itself.
    funds: Option<Key>,
    /// This hub's key there, once it is connected.
    me: Option<Key>,
}

pub(crate) struct State {
    /// `<state_dir>/spaces`, or none for an instance without a state directory (in memory).
    dir: Option<PathBuf>,
    pub(crate) spaces: HashMap<String, SpaceState>,
    net: NetView,
    pub(crate) presence: HashMap<String, Room>,
    /// The spaces of a hub that keeps nothing.
    pub(crate) secrets: HashMap<String, Secret>,
}

impl State {
    /// How many are in a space, as far as presence tells: the sync's random waits scale by it.
    fn group(&self, space: &str) -> usize {
        self.presence.get(space).map_or(1, Room::group)
    }
}

/// What the handlers, delivery's event handlers and the network worker share.
pub(crate) struct Shared {
    state: Mutex<State>,
    services: Services,
    net_tx: Sender<NetCmd>,
    me: Identity,
    opener: Opener,
    chain_tx: Sender<chain::Cmd>,
    chain: Mutex<ChainSetup>,
    /// `<state_dir>/chain`: λSQL's databases.
    chain_dir: Option<PathBuf>,
    /// `<state_dir>/offline`: there while the user is, by choice.
    offline: Option<PathBuf>,
    /// Held while state files are encoded and written (`space::write_state`); before `state`.
    writer: Mutex<()>,
    pub(crate) agents: Agents,
    spelling: Spelling,
}

impl Shared {
    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        // A panic while holding the lock fails the whole instance (MODULE-KIT §6): every later
        // call is answered MODULE_ERROR, so a poisoned state is never read.
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Publishes an event. Never under the state lock: a direct subscriber may re-enter.
    fn emit<E: Event>(&self, event: &E) {
        if let Err(e) = self.services.publish(event) {
            eprintln!("nool_module: publish {:?}: {e:?}", E::EVENT_ID);
        }
    }

    fn emit_frame(&self, space: &str, frame: &[u8]) {
        if let Some(space) = wire_space(space) {
            self.emit(&t::FrameEvent { space, frame: frame.to_vec() });
        }
    }

    pub(crate) fn want_picture(&self, id: u64, path: &str) {
        self.emit(&t::AgentsPictureEvent { id, path: path.into() });
    }

    fn queue(&self, cmd: NetCmd) {
        // Fails only once the worker is gone (destroy): nothing is left to send.
        let _ = self.net_tx.send(cmd);
    }

    pub(crate) fn net_sender(&self) -> Sender<NetCmd> {
        self.net_tx.clone()
    }

    pub(crate) fn with_space<R>(&self, name: &str, f: impl FnOnce(&mut SpaceState) -> HubResult<R>) -> HubResult<R> {
        let mut st = self.lock();
        let sp = st.spaces.get_mut(name).ok_or_else(|| HubError::not_joined(name))?;
        f(sp)
    }

    /// Runs an authoring closure on a joined space, then publishes what it wrote: the one seam
    /// every mutator goes through, so none can forget to broadcast its edit. Values minted
    /// through `SpaceState::provide_value` ride out in the delta, large ones ahead of it.
    pub(crate) fn author<R>(&self, name: &str, f: impl FnOnce(&mut SpaceState) -> HubResult<R>) -> HubResult<R> {
        self.author_as(name, None, f)
    }

    /// `agent`: the one that writes, when it is not the user.
    pub(crate) fn author_as<R>(&self, name: &str, agent: Option<&str>, f: impl FnOnce(&mut SpaceState) -> HubResult<R>) -> HubResult<R> {
        let (r, frames) = {
            let mut st = self.lock();
            // As the views here call their user.
            let user = st.presence.get(name).and_then(Room::user);
            let max = st.net.max_frame;
            let sp = st.spaces.get_mut(name).ok_or_else(|| HubError::not_joined(name))?;
            if !sp.access.may_edit() {
                return Err(HubError::read_only(name));
            }
            let r = f(sp);
            let changed = sp.index.authored_in(&mut sp.web);
            let mut frames = sp.drain_new_artifacts(max);
            frames.extend(sp.drain_deltas(max));
            // After that, for it is no part of what is undone.
            if let Some(who) = agent.or(user.as_deref())
                && hands::wrote(sp, &changed, who, agent.and(user.as_deref()), unix_ms()).unwrap_or(false)
            {
                frames.extend(sp.drain_deltas(max));
            }
            (r, frames)
        };
        // Publish even on failure: whatever the closure authored before failing is applied
        // here, and peers must hear it.
        self.publish(name, frames);
        r
    }

    /// What was written here goes where peers have moved the text around it (moved.rs).
    fn catch_up(&self, space: &str) {
        let pages = self.lock().spaces.get_mut(space).map(|sp| std::mem::take(&mut sp.strays)).unwrap_or_default();
        if !pages.is_empty()
            && let Err(e) = self.author(space, |sp| pages.iter().try_for_each(|p| moved::catch_up(sp, p)))
        {
            eprintln!("nool_module: what was written in {space:?} stays where it is: {e:?}");
        }
    }

    /// Puts a frame on the space's topic, if frames flow and it fits. Every frame the hub builds
    /// is sized to the cap (sync.rs); what still overflows it (one artifact or node too large to
    /// carry) stays local and is counted (space_status). A lost frame heals at the next hello.
    fn network_send(&self, space: &str, frame: Vec<u8>) {
        self.network_send_as(space, frame, None);
    }

    /// `answer`: the range this is part of an answer for (`SpaceState::answer_queued`).
    fn network_send_as(&self, space: &str, frame: Vec<u8>, answer: Option<sync::Range>) {
        {
            let mut st = self.lock();
            let max = st.net.max_frame;
            let active = st.net.active();
            let Some(sp) = st.spaces.get_mut(space) else { return };
            if frame.len() > max {
                eprintln!(
                    "nool_module: a {}-byte frame for {space:?} is past the {max}-byte cap; \
                     kept local",
                    frame.len()
                );
                sp.dropped_frames += 1;
                sp.last_dropped_bytes = frame.len() as u64;
                return;
            }
            if !active {
                return;
            }
            if frame.first() == Some(&DELTA_TAG) {
                sp.note_sent(&frame);
            }
            if let Some(range) = answer {
                sp.answer_queued(range);
            }
        }
        self.queue(NetCmd::Send {
            space: space.to_string(),
            frame,
            answer,
        });
    }

    /// Puts another list in force for `space`, saved first.
    fn change_access(
        &self,
        space: &t::Space,
        change: impl FnOnce(&Access) -> HubResult<Access>,
    ) -> HubResult<t::AccessMode> {
        let name = space_name(space)?;
        let (mode, changed) = {
            let mut st = self.lock();
            let dir = st.dir.clone();
            let sp = st.spaces.get_mut(name).ok_or_else(|| HubError::not_joined(name))?;
            let access = change(&sp.access)?;
            let changed = sp.access.members() != access.members();
            if let Some(dir) = dir.filter(|_| *sp.access != access) {
                access.save(&dir, name).map_err(|e| HubError::failed(format!("saving the editor list: {e}")))?;
            }
            let mode = access_mode(&access);
            let made_here = |a: &Access| a.anchor().and_then(|a| Some(a.next?.0)).filter(|_| !a.locked());
            let new_key = access.anchor().and_then(|a| a.top).map(|(e, _)| e).filter(|e| made_here(&sp.access) == Some(*e) && !access.locked());
            sp.access = Arc::new(access);
            let left = sp.rekey();
            let settled = (changed || left.is_some()) && sp.requests.settle(&sp.access, &self.me.key, Instant::now());
            if new_key.is_some() {
                sp.requests.hand_out(Instant::now());
            }
            if settled {
                self.keep_requests(&st, name);
            }
            if let Some(topics) = left {
                st.presence.remove(name);
                self.queue(NetCmd::Leave { space: name.into(), topics, byes: None });
                self.queue(NetCmd::Join(name.into()));
            }
            (mode, changed)
        };
        // What a new editor sent before it was one was dropped here: ask for it.
        if changed {
            self.want_hello(name, Why::Gap);
        }
        Ok(mode)
    }

    /// The same for one the user asked for: the chain is told without delay.
    fn edit_access(
        &self,
        space: &t::Space,
        change: impl FnOnce(&Access) -> HubResult<Access>,
    ) -> HubResult<t::AccessMode> {
        let mode = self.change_access(space, change);
        let _ = self.chain_tx.send(chain::Cmd::Look);
        mode
    }

    pub(crate) fn my_key(&self) -> &Key {
        &self.me.key
    }

    fn chain(&self) -> MutexGuard<'_, ChainSetup> {
        self.chain.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The joined spaces whose list is on the chain.
    pub(crate) fn anchored(&self) -> Vec<(String, access::Anchor)> {
        let st = self.lock();
        st.spaces.iter().filter_map(|(name, sp)| Some((name.clone(), sp.access.anchor()?.clone()))).collect()
    }

    pub(crate) fn saw(&self, space: &str, channel: &[u8; 32], seen: Seen) {
        let Some(space) = wire_space(space) else { return };
        if let Err(e) = self.change_access(&space, |a| Ok(a.saw(channel, seen, &self.me.key))) {
            return eprintln!("nool_module: the list from the chain: {e:?}");
        }
        let name = space.0.as_str();
        let early = {
            let mut st = self.lock();
            let Some(sp) = st.spaces.get_mut(name) else { return };
            let Some(a) = sp.access.anchor().filter(|a| a.top.is_some() && a.key().is_none()) else { return self.tell_offer(st, name) };
            // Changed while it was away, or never had: whoever hears it hands the key over.
            if a.on_list && sp.requests.asked_ms().is_none() {
                sp.requests.ask(self.request("", true));
            }
            sp.requests.early().to_vec()
        };
        early.into_iter().for_each(|(epoch, secret)| self.given(name, epoch, secret));
    }

    /// Says in the space it was parted from that there is a list, once that is so for good.
    fn tell_offer(&self, st: MutexGuard<'_, State>, line: &str) {
        let offer = || {
            let a = st.spaces.get(line)?.access.anchor().filter(|a| a.settled)?;
            let (name, id, _) = cipher::parts(line)?;
            let open = format!("{name}{}{}", cipher::MARK, hex::encode(id));
            st.spaces.contains_key(&open).then_some((open, a.channel, a.offer.clone()?))
        };
        let Some((open, channel, by)) = offer() else { return };
        drop(st);
        let told = self.author(&open, |sp| offers::say(sp, &channel, &by, unix_ms()));
        if let (Ok(()), Some(space)) = (told, wire_space(line)) {
            let _ = self.change_access(&space, |a| Ok(a.with(&self.me.key, |a| a.offer = None)));
        }
    }

    fn request(&self, name: &str, key: bool) -> Request {
        let chain = nool_chain::chain_key(&self.me.chain_seed());
        Request { name: name.into(), chain, asked_ms: unix_ms(), key, card: self.opener.card().to_vec() }
    }

    /// Someone handed this hub a key. It is kept until the chain says whether it is right.
    fn given(&self, name: &str, epoch: u32, secret: Secret) {
        let Some(space) = wire_space(name) else { return };
        let right = self.change_access(&space, |a| a.given(epoch, &secret, &self.me.key).ok_or_else(|| HubError::failed("not known")));
        if right.is_err()
            && let Some(sp) = self.lock().spaces.get_mut(name)
            && sp.access.locked()
            && !sp.requests.early().contains(&(epoch, secret))
        {
            sp.requests.keep_early(epoch, secret);
        }
        let _ = self.chain_tx.send(chain::Cmd::Look);
    }

    /// At the door of a space: a key for somebody, or somebody who asks.
    fn at_door(&self, space: &str, frame: &[u8]) {
        if self.lock().net.offline {
            return;
        }
        let Some((epoch, to, parcel)) = requests::parcel_in(frame) else {
            return if requests::is_one(frame) { self.inbound_request(space, frame) };
        };
        if to != self.me.key {
            let mut st = self.lock();
            if let Some(sp) = st.spaces.get_mut(space)
                && sp.access.anchor().and_then(|a| a.top).is_some_and(|(top, _)| top == epoch)
            {
                sp.requests.given(&to);
            }
        } else if let Some(secret) = self.opener.open(parcel, &requests::purpose(space, epoch)) {
            self.given(space, epoch, secret);
        }
    }

    /// Saves a space's requests. Lost ones are said again, so a failure stops nothing.
    fn keep_requests(&self, st: &State, space: &str) {
        let (Some(dir), Some(sp)) = (&st.dir, st.spaces.get(space)) else { return };
        if let Err(e) = sp.requests.save(dir, space) {
            eprintln!("nool_module: saving who asks to edit {space:?}: {e}");
        }
    }

    /// Someone asks for something in `space`.
    fn inbound_request(&self, space: &str, payload: &[u8]) {
        // Without a door there is but editing to ask for, of an admin.
        if self.access(space).is_none_or(|a| a.locked() || a.anchor().is_none() && a.role(&self.me.key) != Some(Role::Admin)) {
            return;
        }
        // Off the lock, as for any seal.
        let Some((frame, from)) = access::opened(space, payload) else { return };
        let mut st = self.lock();
        if st.net.offline {
            return;
        }
        let Some(sp) = st.spaces.get_mut(space) else { return };
        if sp.requests.hear(&sp.access, &self.me.key, from, frame, Instant::now(), unix_ms()) {
            self.keep_requests(&st, space);
        }
    }

    fn access(&self, space: &str) -> Option<Arc<Access>> {
        self.lock().spaces.get(space).map(|sp| Arc::clone(&sp.access))
    }

    pub(crate) fn cipher(&self, space: &str) -> Option<Arc<Cipher>> {
        self.lock().spaces.get(space)?.cipher.clone()
    }

    pub(crate) fn door(&self, space: &str) -> Option<Arc<Cipher>> {
        self.lock().spaces.get(space)?.door.clone()
    }

    pub(crate) fn topics(&self, space: &str) -> Vec<String> {
        self.lock().spaces.get(space).map_or(Vec::new(), SpaceState::topics)
    }

    pub(crate) fn guarded(&self, space: &str) -> bool {
        self.access(space).is_some_and(|a| a.guarded())
    }

    /// A frame as it goes on the network: sealed when the space has an editor list with this
    /// hub on it. None: it cannot go.
    pub(crate) fn sealed(&self, space: &str, frame: Vec<u8>) -> Option<Vec<u8>> {
        match self.access(space) {
            Some(a) if a.guarded() && a.may_edit() => match self.me.seal(space, &frame) {
                Ok(sealed) => Some(sealed),
                Err(e) => {
                    eprintln!("nool_module: a frame for {space:?} is not sent: {e:?}");
                    self.count_send_failure(space);
                    None
                }
            },
            _ => Some(frame),
        }
    }

    /// One answer frame left the queue (sent or refused).
    pub(crate) fn answer_sent(&self, space: &str, range: sync::Range) {
        if let Some(sp) = self.lock().spaces.get_mut(space) {
            sp.answer_sent(range);
        }
    }

    /// Frames authored or merged here: local peers hear each (replays are no-ops), then the
    /// network. Artifacts come before the delta that names them.
    /// Deltas go to the network by flush (`SpaceState::take_net_frames`): one queued flush
    /// per space carries everything authored before the worker gets to it.
    fn publish(&self, space: &str, frames: Vec<Vec<u8>>) {
        let mut deltas = false;
        for frame in frames {
            self.emit_frame(space, &frame);
            if frame.first() == Some(&DELTA_TAG) {
                deltas = true;
            } else {
                self.network_send(space, frame);
            }
        }
        if deltas {
            let queue = {
                let mut st = self.lock();
                let Some(sp) = st.spaces.get_mut(space) else { return };
                !std::mem::replace(&mut sp.flush_queued, true)
            };
            if queue {
                self.queue(NetCmd::Flush(space.to_string()));
            }
        }
    }

    /// The space's pending authored deltas as frames to send now, when frames flow; taken
    /// (and dropped) either way — a lost delta heals at the next hello, as any lost frame.
    pub(crate) fn take_net_frames(&self, space: &str) -> Vec<Vec<u8>> {
        let mut st = self.lock();
        let max = st.net.max_frame;
        let active = st.net.active();
        let Some(sp) = st.spaces.get_mut(space) else { return Vec::new() };
        let frames = sp.take_net_frames(max);
        if active { frames } else { Vec::new() }
    }

    /// Wants a hello said in a space (`Exchange::want_hello`); the worker's tick says it.
    pub(crate) fn want_hello(&self, space: &str, why: Why) {
        let mut st = self.lock();
        let group = st.group(space);
        if let Some(sp) = st.spaces.get_mut(space) {
            sp.exchange.want_hello(why, Instant::now(), group);
        }
    }

    /// Puts the sync's frames on the network, in order.
    fn exchange(&self, space: &str, out: Vec<Out>) {
        for o in out {
            self.network_send_as(space, o.frame, o.answer);
        }
    }

    /// What is due in every space: hellos and offers, and the presence packets, which come back
    /// to the worker to send at once (behind a long answer in the queue they would arrive stale).
    pub(crate) fn tick(&self) -> Vec<(String, Vec<u8>)> {
        let (due, asks, parcels, presence) = {
            let mut st = self.lock();
            if !st.net.active() {
                return Vec::new();
            }
            let (now, now_ms) = (Instant::now(), unix_ms());
            let State { spaces, presence, .. } = &mut *st;
            let (mut due, mut asks, mut parcels) = (Vec::new(), Vec::new(), Vec::new());
            let mut packets = Vec::new();
            for (name, sp) in spaces {
                let room = presence.entry(name.clone()).or_default();
                let out = sp.sync_tick(now, now_ms, room.group());
                if !out.is_empty() {
                    due.push((name.clone(), out));
                }
                asks.extend(sp.requests.due(now, now_ms).map(|f| (name.clone(), f, sp.door.is_some())));
                if let Some(key) = sp.access.anchor().and_then(|a| a.key()) {
                    parcels.extend(sp.requests.parcels(&sp.access, now).into_iter().map(|(to, card)| (name.clone(), key, to, card)));
                }
                packets.extend(room.due(now, now_ms).into_iter().map(|p| (name.clone(), p)));
            }
            (due, asks, parcels, packets)
        };
        for (space, frame, door) in asks {
            match self.me.seal(&space, &frame) {
                Ok(frame) if door => self.queue(NetCmd::Door { space, frame }),
                Ok(sealed) => self.network_send(&space, sealed),
                Err(e) => eprintln!("nool_module: asking in {space:?}: {e:?}"),
            }
        }
        for (space, (epoch, secret), to, card) in parcels {
            match handover::pack(&card, &secret, &requests::purpose(&space, epoch)) {
                Ok(p) => self.queue(NetCmd::Door { space, frame: requests::parcel_frame(epoch, &to, &p) }),
                Err(e) => eprintln!("nool_module: a key for someone in {space:?}: {e:?}"),
            }
        }
        for (space, out) in due {
            self.exchange(&space, out);
        }
        presence
    }

    /// Says every UI here is leaving: the packets to send.
    pub(crate) fn goodbyes(&self) -> Vec<(String, Vec<u8>)> {
        let mut st = self.lock();
        if !st.net.active() {
            return Vec::new();
        }
        let now_ms = unix_ms();
        st.presence.iter_mut().flat_map(|(s, r)| r.leave(now_ms).into_iter().map(|p| (s.clone(), p)).collect::<Vec<_>>()).collect()
    }

    /// Frames start to flow in a space: say hello, and where the UIs here are.
    pub(crate) fn arrived(&self, space: &str) {
        self.want_hello(space, Why::Join);
        if let Some(room) = self.lock().presence.get_mut(space) {
            room.resync(Instant::now());
        }
    }

    /// Every space there is here, joined or not.
    fn known(&self) -> BTreeSet<String> {
        let st = self.lock();
        let kept = st.dir.as_deref().map(space::persisted).unwrap_or_default();
        st.spaces.keys().cloned().chain(kept).collect()
    }

    /// Loads a space that was added here, and goes on the network with it.
    fn join(&self, name: &str) -> HubResult<()> {
        {
            let mut st = self.lock();
            if !st.spaces.contains_key(name) {
                let (_, id, listed) = cipher::parts(name).ok_or_else(cipher::by_link)?;
                let mut sp = match &st.dir {
                    Some(dir) => {
                        let access = Access::load(dir, name, &self.me.key)?;
                        let mut sp = space::load_or_create(dir, name)?;
                        sp.access = Arc::new(access);
                        sp.requests = Requests::load(dir, name);
                        sp
                    }
                    None => space::in_memory(),
                };
                if listed {
                    let a = sp.access.anchor().ok_or_else(cipher::by_link)?;
                    let door = Cipher::door(&id, &a.channel);
                    (sp.cipher, sp.door) = (a.cipher().map(Arc::new), Some(Arc::new(door)));
                } else {
                    let secret = || st.secrets.get(name).copied().ok_or_else(cipher::by_link);
                    sp.cipher = Some(Arc::new(match &st.dir {
                        Some(dir) => cipher::load(dir, name)?,
                        None => Cipher::new(secret()?),
                    }));
                }
                st.spaces.insert(name.to_string(), sp);
            }
        }
        self.queue(NetCmd::Join(name.to_string()));
        if let Some(space) = wire_space(name) {
            self.emit(&t::SpaceJoinedEvent { space });
        }
        Ok(())
    }

    pub(crate) fn joined(&self) -> Vec<String> {
        self.lock().spaces.keys().cloned().collect()
    }

    /// Whether delivery's node runs, muted here or not.
    pub(crate) fn node_running(&self) -> bool {
        matches!(&self.lock().net.node, Some(n) if matches!(n.status, dt::NodeStatus::Running))
    }

    pub(crate) fn net_active(&self) -> bool {
        self.lock().net.active()
    }

    /// Changes what the hub knows of the network, announcing the change, and resyncing every
    /// space when frames start to flow.
    pub(crate) fn set_net(&self, f: impl FnOnce(&mut NetView)) {
        let (changed, event, resync) = {
            let mut st = self.lock();
            let before = (st.net.state(), st.net.detail.clone(), st.net.active());
            f(&mut st.net);
            let after = (st.net.state(), st.net.detail.clone(), st.net.active());
            let event = t::NetworkStateChangedEvent {
                network: after.0.clone(),
                detail: after.1.as_deref().and_then(bounded_detail),
            };
            (before.0 != after.0 || before.1 != after.1, event, !before.2 && after.2)
        };
        if changed {
            self.emit(&event);
        }
        if resync {
            self.queue(NetCmd::Resync);
        }
    }

    pub(crate) fn count_send_failure(&self, space: &str) {
        if let Some(sp) = self.lock().spaces.get_mut(space) {
            sp.send_failures += 1;
        }
    }

    pub(crate) fn max_frame(&self) -> usize {
        self.lock().net.max_frame
    }

    /// Writes every dirty space's state file. Encodes under the lock, writes outside it.
    pub(crate) fn persist_dirty(&self) {
        let _writer = self.writer.lock().unwrap_or_else(|p| p.into_inner());
        let (dir, taken) = {
            let mut st = self.lock();
            let Some(dir) = st.dir.clone() else { return };
            let taken: Vec<(String, space::Save, Vec<u8>)> = st
                .spaces
                .iter_mut()
                .filter_map(|(name, sp)| space::take_for_persist(sp).map(|b| (name.clone(), b, moved::kept(sp))))
                .collect();
            (dir, taken)
        };
        for (name, save, own) in taken {
            let written = space::write_state(&dir, &name, &save);
            space::write_own(&dir, &name, &own);
            if let Err(e) = &written {
                eprintln!("nool_module: persisting {name:?} failed: {e}");
            }
            if let Some(sp) = self.lock().spaces.get_mut(&name) {
                match written {
                    Ok(()) => sp.saved(&save),
                    Err(_) => sp.not_saved(), // try again next tick
                }
            }
        }
    }

    /// Writes a space's state file and lets the space go: only once a write holds everything in
    /// it, so a failed one leaves the space joined. The goodbye packets, or None when it was
    /// not joined.
    fn save_and_drop(&self, name: &str) -> HubResult<Option<NetCmd>> {
        let _writer = self.writer.lock().unwrap_or_else(|p| p.into_inner());
        // Written once whatever its state: a space joined and never edited is listed too.
        let mut written = false;
        loop {
            let (dir, bytes, own) = {
                let mut st = self.lock();
                let dir = st.dir.clone();
                let Some(sp) = st.spaces.get_mut(name) else { return Ok(None) };
                match dir {
                    Some(dir) if sp.dirty || !written => {
                        (dir, space::take_all(sp), moved::kept(sp))
                    }
                    _ => {
                        let (topics, cipher) = st.spaces.remove(name).map_or_else(Default::default, |sp| (sp.topics(), sp.cipher));
                        let byes = st.presence.remove(name).map_or_else(Vec::new, |mut r| r.leave(unix_ms()));
                        return Ok(Some(NetCmd::Leave { space: name.to_string(), topics, byes: cipher.map(|c| (c, byes)) }));
                    }
                }
            };
            space::write_own(&dir, name, &own);
            if let Err(e) = space::write_state(&dir, name, &bytes) {
                if let Some(sp) = self.lock().spaces.get_mut(name) {
                    sp.not_saved();
                }
                return Err(HubError::failed(format!("persisting {name:?} on leave: {e}")));
            }
            if let Some(sp) = self.lock().spaces.get_mut(name) {
                sp.saved(&bytes);
            }
            written = true;
        }
    }

    /// A message from delivery: a frame for a space joined here, or a presence packet. Delivery
    /// hands every subscriber every message on the node's topics, so the rest is dropped.
    pub(crate) fn inbound(&self, ev: dt::MessageReceivedEvent) {
        let topic = ev.content_topic.0.as_str();
        let found = self.lock().spaces.iter().find_map(|(name, sp)| {
            let of = |c: &Option<Arc<Cipher>>| c.as_ref().and_then(|c| Some((Arc::clone(c), c.stream(topic)?)));
            let (cipher, stream, door) =
                of(&sp.cipher).map(|(c, s)| (c, s, false)).or_else(|| of(&sp.door).map(|(c, s)| (c, s, true)))?;
            Some((name.clone(), cipher, stream, door))
        });
        let Some((space, cipher, stream, door)) = found else { return };
        let Some(frame) = cipher.decrypt(stream, ev.payload.as_bytes()) else {
            if let Some(sp) = self.lock().spaces.get_mut(&space) {
                sp.refused_frames += 1;
            }
            return;
        };
        match stream {
            _ if door => self.at_door(&space, &frame),
            Stream::Frames => self.inbound_frame(&space, &frame),
            Stream::Presence => self.record_presence(&space, &frame),
        }
    }

    fn inbound_frame(&self, space: &str, payload: &[u8]) {
        if requests::is_one(payload) {
            return self.inbound_request(space, payload);
        }
        // Checked off the lock: a signature takes as long as a small merge.
        let Some(access) = self.access(space) else { return };
        let Some((frame, sender)) = access.unseal(space, payload) else {
            eprintln!("nool_module: an inbound frame for {space:?} has a bad seal");
            if let Some(sp) = self.lock().spaces.get_mut(space) {
                sp.refused_frames += 1;
            }
            return;
        };
        let heard = {
            let mut st = self.lock();
            if st.net.offline {
                return; // muted: the network does not exist
            }
            let max = st.net.max_frame;
            let group = st.group(space);
            let Some(sp) = st.spaces.get_mut(space) else { return };
            sp.hear(frame, sender.as_ref(), Instant::now(), unix_ms(), group, max)
        };
        match heard {
            Ok(Heard::Sync(out)) => self.exchange(space, out),
            Ok(Heard::Merged(Merged::Relay { gap })) => {
                self.emit_frame(space, frame);
                self.catch_up(space);
                if gap {
                    self.want_hello(space, Why::Gap);
                }
            }
            Ok(_) => {}
            Err(e) => eprintln!("nool_module: an inbound frame for {space:?} refused: {e:?}"),
        }
    }

    fn record_presence(&self, space: &str, payload: &[u8]) {
        let arrived = {
            let mut st = self.lock();
            if st.net.offline || !st.spaces.contains_key(space) {
                return;
            }
            let arrived = st.presence.entry(space.to_string()).or_default().heard(payload, Instant::now(), unix_ms());
            if let Some(sp) = st.spaces.get_mut(space).filter(|_| arrived) {
                sp.requests.someone_came();
            }
            arrived
        };
        // It may lack what we hold, or hold what we lack.
        if arrived {
            self.want_hello(space, Why::Arrival);
        }
    }
}

/// A board gesture's signature: the handle the view passes ("" without one), stamped now.
/// The committed documents, when a read asks for those.
fn committed(sp: &mut SpaceState, asked: Option<bool>) -> HashMap<hashseq::Id, Arc<version::Shown>> {
    if asked == Some(true) { version::committed_cards(sp) } else { HashMap::new() }
}

fn actor(author: &Option<BoundedText<0, 64>>) -> Actor<'_> {
    Actor { author: author.as_ref().map_or("", |a| a.as_str()), at_ms: unix_ms() }
}

/// A created card's position: both coordinates, or neither (the view lays it out).
fn at_of(x: Option<i32>, y: Option<i32>) -> Result<Option<(i32, i32)>, HubError> {
    match (x, y) {
        (Some(x), Some(y)) => Ok(Some((x, y))),
        (None, None) => Ok(None),
        _ => Err(HubError::invalid("give both x and y, or neither")),
    }
}

/// A name for the wire, cut at its bound (a list's file may hold any).
fn name_of(name: &str) -> BoundedText<0, 64> {
    let mut end = name.len().min(64);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    BoundedText::new(name[..end].to_string()).expect("at most 64 bytes")
}

fn member_of(m: t::Member) -> (Key, Member) {
    let role = match m.role {
        t::Role::Admin => Role::Admin,
        t::Role::Editor => Role::Editor,
        t::Role::Reader => Role::Reader,
    };
    (m.key.0, Member { name: m.name.as_str().to_string(), role, chain: m.chain.map(|c| c.0) })
}

fn access_mode(access: &Access) -> t::AccessMode {
    match (access.guarded(), access.may_edit()) {
        (false, _) => t::AccessMode::Open,
        (true, true) => t::AccessMode::Edit,
        (true, false) => t::AccessMode::Read,
    }
}

pub(crate) fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn wire_focus(f: Focus) -> t::KbFocus {
    t::KbFocus { block: wire_id(&f.block), caret: wire_idx(f.caret) }
}

/// The module instance.
pub struct Hub {
    shared: Arc<Shared>,
    set: Arc<RouteSet>,
    worker: Mutex<Option<JoinHandle<()>>>,
    chain: Mutex<Option<JoinHandle<()>>>,
    typesetter: crate::typesetter::Typesetter,
}

impl std::fmt::Debug for Hub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hub").finish_non_exhaustive()
    }
}

fn may_of(may: May) -> t::AgentsMay {
    match may {
        May::Nothing => t::AgentsMay::Nothing,
        May::Read => t::AgentsMay::Read,
        May::Comment => t::AgentsMay::Comment,
        May::Edit => t::AgentsMay::Edit,
    }
}

impl Hub {
    fn with_space<R>(&self, space: &t::Space, f: impl FnOnce(&mut SpaceState) -> HubResult<R>) -> HubResult<R> {
        self.shared.with_space(space_name(space)?, f)
    }

    fn read<R>(&self, space: &t::Space, f: impl FnOnce(&HashWeb) -> HubResult<R>) -> HubResult<R> {
        self.with_space(space, |sp| f(&sp.web))
    }

    fn author<R>(&self, space: &t::Space, f: impl FnOnce(&mut SpaceState) -> HubResult<R>) -> HubResult<R> {
        self.shared.author(space_name(space)?, f)
    }
}

fn seq<'a>(web: &'a HashWeb, obj: &t::Id) -> HubResult<&'a HashSeq> {
    web.seq(&core_id(obj)).ok_or_else(|| HubError::not_found("no such seq object"))
}

fn seq_mut<'a>(sp: &'a mut SpaceState, obj: &t::Id) -> HubResult<&'a mut HashSeq> {
    sp.web.seq_mut(&core_id(obj)).ok_or_else(|| HubError::not_found("no such seq object"))
}

fn kv_mut<'a>(sp: &'a mut SpaceState, obj: &t::Id) -> HubResult<&'a mut hashseq::HashKv> {
    sp.web.kv_mut(&core_id(obj)).ok_or_else(|| HubError::not_found("no such kv object"))
}

fn cursor<'a>(sp: &'a mut SpaceState, id: &t::Cursor) -> HubResult<&'a mut HubCursor> {
    sp.cursors.get_mut(&id.0).ok_or_else(|| HubError::not_found(format!("no cursor {}", id.0)))
}

fn object_kind_id(kind: &t::Kind) -> u8 {
    match kind {
        t::Kind::Seq => KIND_SEQ,
        t::Kind::Kv => KIND_KV,
    }
}

fn refused(e: impl std::fmt::Debug) -> HubError {
    HubError::invalid(format!("refused: {e:?}"))
}

/// A cursor operation's answer: the caret's position after it.
fn caret(sp: &mut SpaceState, id: &t::Cursor) -> HubResult<u32> {
    let cur = sp.cursors.get_mut(&id.0).ok_or_else(|| HubError::not_found("no such cursor"))?;
    let seq = sp
        .web
        .seq(&cur.obj)
        .ok_or_else(|| HubError::not_found("the cursor's object is gone"))?;
    Ok(wire_idx(cur.pos(seq)))
}

impl Provider for Hub {
    fn init(init: ModuleInit) -> Result<Self, Failure> {
        let state_dir = init.state_dir.map(PathBuf::from);
        let dir = state_dir.as_ref().map(|d| d.join("spaces"));
        if let Some(dir) = &dir {
            std::fs::create_dir_all(dir).map_err(|e| {
                Failure::new(ErrorCode::Module, format!("create {}: {e}", dir.display()))
            })?;
        }
        // Who went offline is until they say otherwise.
        let offline = state_dir.as_ref().map(|d| d.join("offline"));
        let net = NetView { offline: offline.as_ref().is_some_and(|f| f.exists()), ..NetView::new() };
        let me = match &state_dir {
            Some(d) => Identity::load_or_create(d),
            None => Identity::fresh(),
        }
        .map_err(|e| Failure::new(ErrorCode::Module, format!("this hub's key: {e}")))?;
        let services = init.services;
        let set = Arc::new(RouteSet::new(services.clone())?);
        let (net_tx, net_rx) = channel();
        let agents = Agents::new(state_dir.as_ref().map(|d| d.join("agents")));
        let spelling = Spelling::new(state_dir.as_ref().map(|d| d.join("words")));
        let chain_dir = state_dir.map(|d| d.join("chain"));
        let (chain_tx, chain_rx) = chain::queue();
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                dir,
                spaces: HashMap::new(),
                net,
                presence: HashMap::new(),
                secrets: HashMap::new(),
            }),
            services,
            net_tx,
            opener: Opener::new(&me.card_seed()),
            me,
            chain_tx,
            chain: Mutex::new(ChainSetup::default()),
            chain_dir,
            offline,
            writer: Mutex::new(()),
            agents,
            spelling,
        });
        let chain = match chain::spawn(Arc::clone(&shared), chain_rx) {
            Ok(c) => c,
            Err(e) => {
                set.close();
                return Err(Failure::new(ErrorCode::Module, format!("spawn the chain worker: {e}")));
            }
        };
        let worker = match net::spawn(Arc::clone(&shared), Arc::clone(&set), net_rx) {
            Ok(w) => w,
            Err(e) => {
                set.close();
                return Err(Failure::new(ErrorCode::Module, format!("spawn the network worker: {e}")));
            }
        };
        // Let in when Nool was last open, so they still are.
        if shared.agents.were_let_in()
            && let Err(e) = Agents::open(&shared)
        {
            eprintln!("nool_module: agents cannot be let in: {e}");
        }
        Ok(Hub { shared, set, worker: Mutex::new(Some(worker)), chain: Mutex::new(Some(chain)), typesetter: Default::default() })
    }

    fn destroy(self) {
        // First: the worker may be a while finishing its queue, and the host may not wait.
        self.shared.agents.close();
        self.shared.persist_dirty();
        self.shared.queue(NetCmd::Stop);
        let worker = self.worker.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(worker) = worker {
            let _ = worker.join();
        }
        let _ = self.shared.chain_tx.send(chain::Cmd::Stop);
        let chain = self.chain.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(chain) = chain {
            let _ = chain.join();
        }
        // After the worker (which holds the link) and before the final flush: closing waits for
        // delivery's handlers, which may still be merging.
        self.set.close();
        self.shared.persist_dirty();
    }

    // -- spaces --

    fn join_space(&self, request: t::JoinSpaceRequest) -> Result<t::JoinSpaceResponse, Failure> {
        answer((|| {
            self.shared.join(space_name(&request.space)?)?;
            Ok(t::JoinSpaceResponse::Map(t::JoinSpaceResponse_Map {}))
        })())
    }

    fn add_space(&self, request: t::AddSpaceRequest) -> Result<t::AddSpaceResponse, Failure> {
        answer((|| {
            let name = space_name(&request.name)?;
            if name.contains(cipher::MARK) {
                return Err(HubError::invalid("give the name alone"));
            }
            let mut st = self.shared.lock();
            let too_long = || HubError::invalid("the space's name is too long");
            let wire = if let Some(l) = &request.listed {
                let space = cipher::listed(name, &l.id.0, &l.channel.0);
                let wire = wire_space(&space).ok_or_else(too_long)?;
                let dir = st.dir.as_ref().ok_or_else(|| HubError::failed("this hub keeps nothing"))?;
                let me = &self.shared.me.key;
                if Access::load(dir, &space, me)?.anchor().is_none() {
                    let saving = |e| HubError::failed(format!("saving the space's list: {e}"));
                    Access::follow(l.channel.0, me).save(dir, &space).map_err(saving)?;
                    if let Some(name) = &request.r#as {
                        let mut asks = Requests::default();
                        asks.ask(self.shared.request(name.as_str(), true));
                        asks.save(dir, &space).map_err(saving)?;
                    }
                }
                wire
            } else {
                let secret = match request.secret {
                    Some(s) => s.0,
                    None => cipher::fresh()?,
                };
                let space = cipher::space_of(name, &secret);
                let wire = wire_space(&space).ok_or_else(too_long)?;
                match &st.dir {
                    Some(dir) => cipher::keep(dir, &space, &secret)?,
                    None => drop(st.secrets.insert(space, secret)),
                }
                wire
            };
            Ok(t::AddSpaceResponse::MapSpace(t::AddSpaceResponse_MapSpace { space: wire }))
        })())
    }

    fn space_link(&self, request: t::SpaceLinkRequest) -> Result<t::SpaceLinkResponse, Failure> {
        answer(self.with_space(&request.space, |sp| {
            let (_, id, _) = cipher::parts(request.space.0.as_str()).ok_or_else(cipher::by_link)?;
            let (secret, listed) = match sp.access.anchor() {
                Some(a) => (None, a.settled.then_some(t::Listed { id: t::SpaceOrigin(id), channel: t::Channel(a.channel) })),
                None => (sp.cipher.as_ref().map(|c| t::SpaceSecret(*c.secret())), None),
            };
            Ok(t::SpaceLinkResponse::Map(t::SpaceLinkResponse_Map { secret, listed }))
        }))
    }

    fn leave_space(&self, request: t::LeaveSpaceRequest) -> Result<t::LeaveSpaceResponse, Failure> {
        answer((|| {
            let name = space_name(&request.space)?;
            if let Some(leave) = self.shared.save_and_drop(name)? {
                self.shared.queue(leave);
            }
            Ok(t::LeaveSpaceResponse::Map(t::LeaveSpaceResponse_Map {}))
        })())
    }

    fn list_spaces(&self, _: t::ListSpacesRequest) -> Result<t::ListSpacesResponse, Failure> {
        let joined: BTreeSet<String> = self.shared.joined().into_iter().collect();
        let all = self.shared.known();
        Ok(t::ListSpacesResponse {
            spaces: all.iter().filter_map(|s| wire_space(s)).collect(),
            joined: joined.iter().filter_map(|s| wire_space(s)).collect(),
        })
    }

    fn space_status(&self, request: t::SpaceStatusRequest) -> Result<t::SpaceStatusResponse, Failure> {
        answer((|| {
            let name = space_name(&request.space)?;
            let st = self.shared.lock();
            let sp = st.spaces.get(name).ok_or_else(|| HubError::not_joined(name))?;
            let peers = st.group(name) - 1;
            Ok(t::SpaceStatusResponse::MapStatus(t::SpaceStatusResponse_MapStatus {
                status: t::SpaceHealth {
                    objects: sp.web.object_count() as u64,
                    dropped_frames: sp.dropped_frames,
                    last_dropped_bytes: sp.last_dropped_bytes,
                    send_failures: sp.send_failures,
                    cursors: sp.cursors.len() as u64,
                    peers: peers as u64,
                    access: access_mode(&sp.access),
                    locked: sp.access.locked(),
                    refused_frames: sp.refused_frames,
                    asking: sp.requests.count() as u64,
                    catching_up: sp.exchange.catching_up(Instant::now()),
                },
            }))
        })())
    }

    // -- who may edit --

    fn identity(&self, _: t::IdentityRequest) -> Result<t::IdentityResponse, Failure> {
        Ok(t::IdentityResponse { key: t::MemberKey(self.shared.me.key), chain: self.shared.chain().me.map(t::ChainKey) })
    }

    fn chain_start(&self, r: t::ChainStartRequest) -> Result<t::ChainStartResponse, Failure> {
        answer((|| {
            let sh = &self.shared;
            let dir = sh.chain_dir.as_ref().ok_or_else(|| HubError::failed("this hub keeps nothing"))?;
            let mut setup = sh.chain();
            if let Some(p) = r.plugin {
                setup.plugin = Some(p.as_str().into());
            }
            if let Some(n) = r.node {
                setup.node = n.as_str().into();
            }
            if let Some(f) = r.funds.as_ref().map(|f| f.as_str()) {
                let key = || hex::decode(f).ok()?.try_into().ok();
                setup.funds = match f {
                    "" => None,
                    _ => Some(key().ok_or_else(|| HubError::invalid("not a wallet key: it is 64 letters and digits"))?),
                };
            }
            let node = match setup.node.as_str() {
                "" => {
                    let plugin = setup.plugin.as_ref().ok_or_else(|| HubError::failed("nothing here to reach a node with"))?;
                    nool_chain::borrow(plugin).map_err(HubError::failed)?;
                    nool_chain::Link::Module
                }
                at => nool_chain::Link::Http(at.parse().map_err(|_| HubError::invalid("not a node's address"))?),
            };
            let link = Link::start(nool_chain::Config {
                node,
                dir: dir.clone(),
                seed: sh.me.chain_seed(),
                funds: setup.funds,
                turn: 120,
            })?;
            let me = link.me;
            setup.me = Some(me);
            drop(setup);
            let _ = sh.chain_tx.send(chain::Cmd::Use(link));
            Ok(t::ChainStartResponse::MapChain(t::ChainStartResponse_MapChain { chain: t::ChainKey(me) }))
        })())
    }

    fn space_access(&self, request: t::SpaceAccessRequest) -> Result<t::SpaceAccessResponse, Failure> {
        let known = self.shared.known();
        answer(self.with_space(&request.space, |sp| {
            let wire = |r| match r {
                Role::Admin => t::Role::Admin,
                Role::Editor => t::Role::Editor,
                Role::Reader => t::Role::Reader,
            };
            let members = sp.access.members().map(|members| {
                let mut members: Vec<_> = members.iter().collect();
                members.sort_by_key(|(_, m)| (m.role, m.name.to_lowercase()));
                members
                    .into_iter()
                    .map(|(k, m)| t::Member {
                        key: t::MemberKey(*k),
                        name: name_of(&m.name),
                        role: wire(m.role),
                        chain: m.chain.map(t::ChainKey),
                    })
                    .collect()
            });
            let requests = sp.requests.waiting().into_iter().map(|(k, r)| t::Asker {
                key: t::MemberKey(*k),
                chain: t::ChainKey(r.chain),
                name: name_of(&r.name),
                asked_ms: r.asked_ms,
                reads: !r.key,
            });
            let origin = |s: &str| cipher::parts(s).map(|(name, id, _)| (name.to_string(), id));
            let of = origin(request.space.0.as_str());
            let offers = offers::read(&sp.web).into_iter().map(|o| t::Offer {
                line: of.as_ref().and_then(|(name, id)| wire_space(&cipher::listed(name, id, &o.channel))).filter(|l| known.contains(l.0.as_str())),
                channel: t::Channel(o.channel),
                by: name_of(&o.by),
                at_ms: o.at_ms,
            });
            Ok(t::SpaceAccessResponse::MapLockedModeOffersOnListRequests(t::SpaceAccessResponse_MapLockedModeOffersOnListRequests {
                requests: requests.collect(),
                locked: sp.access.locked(),
                on_list: sp.access.anchor().is_some_and(|a| a.on_list),
                offers: offers.collect(),
                asked_ms: sp.requests.asked_ms(),
                mode: access_mode(&sp.access),
                role: sp.access.role(&self.shared.me.key).map(wire),
                members,
                chain: sp.access.anchor().map(|a| t::SpaceChain {
                    channel: t::Channel(a.channel),
                    waiting: a.pending.len() as u64 + u64::from(!a.claimed),
                    settled: a.settled,
                    problem: match self.shared.chain().me {
                        None => bounded_detail("Nool is not connected to the blockchain"),
                        Some(_) => a.problem.as_deref().and_then(bounded_detail),
                    },
                    refused: a.refused.as_deref().and_then(bounded_detail),
                }),
            }))
        }))
    }

    fn space_access_set(&self, request: t::SpaceAccessSetRequest) -> Result<t::SpaceAccessSetResponse, Failure> {
        answer(self.shared.change_access(&request.space, |a| {
            if a.anchor().is_some() {
                return Err(HubError::invalid("this space's editor list is on the chain"));
            }
            let members = request.members.map(|m| m.into_iter().map(member_of).collect());
            Ok(Access::new(members, &self.shared.me.key))
        }).map(|mode| t::SpaceAccessSetResponse::MapMode(t::SpaceAccessSetResponse_MapMode { mode })))
    }

    fn space_attach(&self, request: t::SpaceAttachRequest) -> Result<t::SpaceAttachResponse, Failure> {
        answer((|| {
            let sh = &self.shared;
            let from = space_name(&request.space)?;
            let (name, id, listed) = cipher::parts(from).ok_or_else(cipher::by_link)?;
            if listed {
                return Err(HubError::invalid("this space has a list of editors already"));
            }
            let mine = sh.chain().me.ok_or_else(|| HubError::failed("Nool is not connected to the blockchain"))?;
            let channel = cipher::fresh()?;
            let line = cipher::listed(name, &id, &channel);
            let wire = wire_space(&line).ok_or_else(|| HubError::invalid("a space with a list of editors has a name of at most 30 letters"))?;
            let all = sh.with_space(from, |sp| Ok(space::copy(sp)))?;
            let dir = sh.lock().dir.clone().ok_or_else(|| HubError::failed("this hub keeps nothing"))?;
            let saving = |e| HubError::failed(format!("saving the new space: {e}"));
            Access::found(channel, &sh.me.key, mine, request.name.as_str(), cipher::fresh()?).save(&dir, &line).map_err(saving)?;
            space::write_state(&dir, &line, &all).map_err(saving)?;
            sh.join(&line)?;
            let _ = sh.chain_tx.send(chain::Cmd::Look);
            Ok(t::SpaceAttachResponse::MapLine(t::SpaceAttachResponse_MapLine { line: wire }))
        })())
    }

    fn space_merge(&self, request: t::SpaceMergeRequest) -> Result<t::SpaceMergeResponse, Failure> {
        answer((|| {
            let sh = &self.shared;
            let (into, from) = (space_name(&request.into)?, space_name(&request.from)?);
            let id = |s| cipher::parts(s).map(|(_, id, _)| id).ok_or_else(cipher::by_link);
            if into == from || id(into)? != id(from)? {
                return Err(HubError::invalid("these two have nothing in common"));
            }
            let max = sh.max_frame();
            let (clock, want) = sh.with_space(into, |sp| match sp.access.may_edit() {
                true => Ok((sp.web.clock(), sync::want_body(&sp.index.lacking(&sp.web, |_| false, usize::MAX)))),
                false => Err(HubError::read_only(into)),
            })?;
            let mut news = sh.with_space(from, |sp| Ok(space::beyond(sp, &clock, &want)))?;
            sh.with_space(into, |sp| {
                let mut merge = |f: &Vec<u8>| Ok(!matches!(space::merge_frame(sp, f, max)?, Merged::Quiet));
                let new = news.iter().map(&mut merge).collect::<HubResult<Vec<bool>>>()?;
                let mut new = new.into_iter();
                news.retain(|_| new.next() == Some(true));
                Ok(())
            })?;
            if news.is_empty() {
                return Ok(t::SpaceMergeResponse::MapChanged(t::SpaceMergeResponse_MapChanged { changed: false }));
            }
            for frame in &news {
                sh.emit_frame(into, frame);
            }
            sh.catch_up(into);
            // Whoever is there sees that this hub has more, and asks for it.
            sh.want_hello(into, Why::Gap);
            Ok(t::SpaceMergeResponse::MapChanged(t::SpaceMergeResponse_MapChanged { changed: true }))
        })())
    }

    fn space_member_set(&self, request: t::SpaceMemberSetRequest) -> Result<t::SpaceMemberSetResponse, Failure> {
        let (key, member) = member_of(request.member);
        answer(self.shared.edit_access(&request.space, |a| {
            a.changed(&self.shared.me.key, Change::Put(key, member))
        }).map(|mode| t::SpaceMemberSetResponse::MapMode(t::SpaceMemberSetResponse_MapMode { mode })))
    }

    fn space_member_remove(
        &self,
        request: t::SpaceMemberRemoveRequest,
    ) -> Result<t::SpaceMemberRemoveResponse, Failure> {
        answer(self.shared.edit_access(&request.space, |a| {
            a.changed(&self.shared.me.key, Change::Remove(request.key.0))
        }).map(|mode| t::SpaceMemberRemoveResponse::MapMode(t::SpaceMemberRemoveResponse_MapMode { mode })))
    }

    fn space_ask(&self, request: t::SpaceAskRequest) -> Result<t::SpaceAskResponse, Failure> {
        answer((|| {
            let name = space_name(&request.space)?;
            let mut st = self.shared.lock();
            let sp = st.spaces.get_mut(name).ok_or_else(|| HubError::not_joined(name))?;
            if sp.access.may_edit() {
                return Err(HubError::invalid("you can edit this space already"));
            }
            sp.requests.ask(self.shared.request(request.name.as_str(), sp.access.locked()));
            self.shared.keep_requests(&st, name);
            Ok(t::SpaceAskResponse::Map(t::SpaceAskResponse_Map {}))
        })())
    }

    fn space_request_dismiss(
        &self,
        request: t::SpaceRequestDismissRequest,
    ) -> Result<t::SpaceRequestDismissResponse, Failure> {
        answer((|| {
            let name = space_name(&request.space)?;
            let mut st = self.shared.lock();
            let sp = st.spaces.get_mut(name).ok_or_else(|| HubError::not_joined(name))?;
            if sp.requests.dismiss(&request.key.0) {
                self.shared.keep_requests(&st, name);
            }
            Ok(t::SpaceRequestDismissResponse::Map(t::SpaceRequestDismissResponse_Map {}))
        })())
    }

    fn status(&self, _: t::StatusRequest) -> Result<t::StatusResponse, Failure> {
        let st = self.shared.lock();
        Ok(t::StatusResponse {
            network: st.net.state(),
            detail: st.net.detail.as_deref().and_then(bounded_detail),
            max_frame: st.net.max_frame as u64,
            joined: st.spaces.len() as u64,
            dropped_frames: st.spaces.values().map(|s| s.dropped_frames).sum(),
            send_failures: st.spaces.values().map(|s| s.send_failures).sum(),
        })
    }

    fn set_offline(&self, request: t::SetOfflineRequest) -> Result<t::SetOfflineResponse, Failure> {
        // Unmuting resyncs (set_net queues it when frames start to flow): offline edits go out
        // as hellos, and peers ahead of us answer with catch-ups.
        if request.offline {
            // First they hear that who is here leaves. And of them no more is known.
            for (space, byes) in self.shared.goodbyes() {
                let mut st = self.shared.lock();
                let cipher = st.spaces.get(&space).and_then(|sp| sp.cipher.clone());
                st.presence.remove(&space);
                drop(st);
                self.shared.queue(NetCmd::Leave { space, topics: Vec::new(), byes: cipher.map(|c| (c, vec![byes])) });
            }
        }
        self.shared.set_net(|n| n.offline = request.offline);
        if let Some(f) = &self.shared.offline {
            let kept = if request.offline { std::fs::write(f, "") } else { std::fs::remove_file(f) };
            if let Err(e) = kept.or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) }) {
                eprintln!("nool_module: whether this hub is offline is not kept: {e}");
            }
        }
        Ok(t::SetOfflineResponse { offline: request.offline })
    }

    // -- sync --

    fn apply_frame(&self, request: t::ApplyFrameRequest) -> Result<t::ApplyFrameResponse, Failure> {
        answer((|| {
            let name = space_name(&request.space)?;
            let frame = request.frame.as_bytes();
            let max = self.shared.max_frame();
            let merged = self.with_space(&request.space, |sp| {
                // A hello range or digest only asks.
                let asks = matches!(frame.first(), Some(&(sync::RANGED_FRONTIER_TAG | sync::DIGEST_TAG)));
                match asks || sp.access.may_edit() {
                    true => space::merge_frame(sp, frame, max),
                    false => Err(HubError::read_only(name)),
                }
            })?;
            match merged {
                // The submitting peer hears its own frame back; replays are no-ops.
                Merged::Relay { gap } => {
                    self.shared.emit_frame(name, frame);
                    self.shared.catch_up(name);
                    // A whole space is too much for one: peers ask for it in sized frames.
                    let fits = frame.len() <= max;
                    if fits {
                        self.shared.network_send(name, frame.to_vec());
                    }
                    if gap || !fits {
                        self.shared.want_hello(name, Why::Gap);
                    }
                }
                // A local peer's hello range: it hears the answer.
                Merged::Answer(frames) => {
                    for f in frames {
                        self.shared.emit_frame(name, &f);
                    }
                }
                Merged::Quiet => {}
            }
            Ok(t::ApplyFrameResponse::Map(t::ApplyFrameResponse_Map {}))
        })())
    }

    fn snapshot(&self, request: t::SnapshotRequest) -> Result<t::SnapshotResponse, Failure> {
        answer(self.with_space(&request.space, |sp| {
            Ok(t::SnapshotResponse::MapSnapshot(t::SnapshotResponse_MapSnapshot {
                snapshot: sp.snapshot(),
            }))
        }))
    }

    fn resolve_artifact(
        &self,
        request: t::ResolveArtifactRequest,
    ) -> Result<t::ResolveArtifactResponse, Failure> {
        answer(self.read(&request.space, |web| {
            Ok(t::ResolveArtifactResponse::Map(t::ResolveArtifactResponse_Map {
                artifact: web.artifact_bytes(&core_id(&request.artifact)).cloned(),
            }))
        }))
    }

    // -- derivations --

    fn derive_id(&self, request: t::DeriveIdRequest) -> Result<t::DeriveIdResponse, Failure> {
        let obj = object_id(object_kind_id(&request.kind), &core_id(&request.origin));
        Ok(t::DeriveIdResponse { obj: wire_id(&obj) })
    }

    fn constants(&self, _: t::ConstantsRequest) -> Result<t::ConstantsResponse, Failure> {
        Ok(t::ConstantsResponse {
            tombstone: wire_id(&TOMBSTONE),
            kb_container_mark: wire_id(&kb::container_mark_id()),
        })
    }

    // -- objects --

    fn open_object(&self, request: t::OpenObjectRequest) -> Result<t::OpenObjectResponse, Failure> {
        // Opening authors no ops, so there is nothing to publish.
        answer(self.with_space(&request.space, |sp| {
            let origin = core_id(&request.origin);
            let obj = match request.kind {
                t::Kind::Seq => sp.web.create_seq(origin),
                t::Kind::Kv => sp.web.create_kv(origin),
            };
            Ok(t::OpenObjectResponse::MapObj(t::OpenObjectResponse_MapObj { obj: wire_id(&obj) }))
        }))
    }

    fn object_kind(&self, request: t::ObjectKindRequest) -> Result<t::ObjectKindResponse, Failure> {
        answer(self.read(&request.space, |web| {
            let obj = core_id(&request.obj);
            let kind = if web.seq(&obj).is_some() {
                Some(t::Kind::Seq)
            } else if web.kv(&obj).is_some() {
                Some(t::Kind::Kv)
            } else {
                None
            };
            Ok(t::ObjectKindResponse::Map(t::ObjectKindResponse_Map { kind }))
        }))
    }

    fn kv_objects(&self, request: t::KvObjectsRequest) -> Result<t::KvObjectsResponse, Failure> {
        answer(self.read(&request.space, |web| {
            Ok(t::KvObjectsResponse::MapObjects(t::KvObjectsResponse_MapObjects {
                objects: doc::kv_objects(web),
            }))
        }))
    }

    // -- sequences --

    fn text(&self, request: t::TextRequest) -> Result<t::TextResponse, Failure> {
        answer(self.read(&request.space, |web| {
            let text = kb::wire_text(seq(web, &request.obj)?.iter().collect());
            Ok(t::TextResponse::MapText(t::TextResponse_MapText { text }))
        }))
    }

    fn text_insert(&self, request: t::TextInsertRequest) -> Result<t::TextInsertResponse, Failure> {
        answer(self.author(&request.space, |sp| {
            let seq = seq_mut(sp, &request.obj)?;
            let (at, len) = (idx(request.index), seq.len());
            if at > len {
                return Err(HubError::out_of_range(format!("index {at} past the end ({len})")));
            }
            let text = request.text.as_str();
            let count = text.chars().count();
            seq.insert_batch(at, text.chars());
            let last = seq
                .id_at(at + count - 1)
                .ok_or_else(|| HubError::failed("the inserted text is not where it was put"))?;
            Ok(t::TextInsertResponse::MapOp(t::TextInsertResponse_MapOp { op: wire_id(&last) }))
        }))
    }

    fn text_remove(&self, request: t::TextRemoveRequest) -> Result<t::TextRemoveResponse, Failure> {
        answer(self.author(&request.space, |sp| {
            let seq = seq_mut(sp, &request.obj)?;
            let (at, n, len) = (idx(request.index), idx(request.len), seq.len());
            if at.checked_add(n).is_none_or(|end| end > len) {
                return Err(HubError::out_of_range(format!(
                    "{at}+{n} is past the end ({len})"
                )));
            }
            let op = if n == 0 { None } else { seq.remove_batch(at, n) };
            Ok(t::TextRemoveResponse::Map(t::TextRemoveResponse_Map { op: op.map(|o| wire_id(&o)) }))
        }))
    }

    fn insert_ref(&self, request: t::InsertRefRequest) -> Result<t::InsertRefResponse, Failure> {
        answer(self.author(&request.space, |sp| {
            let seq = seq_mut(sp, &request.obj)?;
            let (at, len) = (idx(request.index), seq.len());
            if at > len {
                return Err(HubError::out_of_range(format!("index {at} past the end ({len})")));
            }
            let node = seq.insert_value(at, core_id(&request.r#ref));
            Ok(t::InsertRefResponse::MapAtom(t::InsertRefResponse_MapAtom {
                atom: wire_id(&node.id()),
            }))
        }))
    }

    fn element_at(&self, request: t::ElementAtRequest) -> Result<t::ElementAtResponse, Failure> {
        answer(self.read(&request.space, |web| {
            let seq = seq(web, &request.obj)?;
            let element = seq.id_at(idx(request.index));
            let payload = element.and_then(|id| seq.payload_of(&id));
            Ok(t::ElementAtResponse::Map(t::ElementAtResponse_Map {
                element: element.map(|e| wire_id(&e)),
                payload: payload.map(|p| wire_id(&p)),
            }))
        }))
    }

    fn position_of(&self, request: t::PositionOfRequest) -> Result<t::PositionOfResponse, Failure> {
        answer(self.read(&request.space, |web| {
            let index = seq(web, &request.obj)?.position_of(&core_id(&request.element));
            Ok(t::PositionOfResponse::Map(t::PositionOfResponse_Map {
                index: index.map(wire_idx),
            }))
        }))
    }

    fn move_element(&self, request: t::MoveElementRequest) -> Result<t::MoveElementResponse, Failure> {
        answer(self.author(&request.space, |sp| {
            let seq = seq_mut(sp, &request.obj)?;
            let (from, to_slot, len) = (idx(request.from), idx(request.to_slot), seq.len());
            if from >= len || to_slot > len {
                return Err(HubError::out_of_range(format!(
                    "move {from} -> {to_slot} is out of bounds (len {len})"
                )));
            }
            let target = seq.id_at(from).expect("from < len");
            let to = if to_slot == len {
                Anchor::After(seq.id_at(len - 1).expect("len > 0"))
            } else {
                Anchor::Before(seq.id_at(to_slot).expect("to_slot < len"))
            };
            // Anchoring an element beside itself moves nothing.
            let op = if *to.id() == target {
                None
            } else {
                Some(wire_id(&seq.move_element(target, to).map_err(refused)?.id()))
            };
            Ok(t::MoveElementResponse::Map(t::MoveElementResponse_Map { op }))
        }))
    }

    // -- marks --

    fn mark_range(&self, request: t::MarkRangeRequest) -> Result<t::MarkRangeResponse, Failure> {
        answer(self.author(&request.space, |sp| {
            let kind = sp.provide_value(&Value::String(request.kind.as_str().to_string()));
            let value = sp.provide_value(&Value::String(request.value.as_str().to_string()));
            let seq = seq_mut(sp, &request.obj)?;
            let (start, end) = (idx(request.start), idx(request.end));
            let (s, e) = if request.closed == Some(true) {
                doc::anchor_range_closed(seq, start, end)?
            } else {
                doc::anchor_range(seq, start, end)?
            };
            let node = seq.mark_range(s, e, kind, value).map_err(refused)?;
            Ok(t::MarkRangeResponse::MapOp(t::MarkRangeResponse_MapOp { op: wire_id(&node.id()) }))
        }))
    }

    fn unmark_range(&self, request: t::UnmarkRangeRequest) -> Result<t::UnmarkRangeResponse, Failure> {
        answer(self.author(&request.space, |sp| {
            let kind = sp.provide_value(&Value::String(request.kind.as_str().to_string()));
            let seq = seq_mut(sp, &request.obj)?;
            let (s, e) = doc::anchor_range(seq, idx(request.start), idx(request.end))?;
            let node = seq.unmark_range(s, e, kind).map_err(refused)?;
            Ok(t::UnmarkRangeResponse::MapOp(t::UnmarkRangeResponse_MapOp {
                op: wire_id(&node.id()),
            }))
        }))
    }

    fn marked_spans(&self, request: t::MarkedSpansRequest) -> Result<t::MarkedSpansResponse, Failure> {
        answer(self.read(&request.space, |web| {
            let spans = doc::marked_spans(web, seq(web, &request.obj)?);
            Ok(t::MarkedSpansResponse::MapSpans(t::MarkedSpansResponse_MapSpans { spans }))
        }))
    }

    // -- placement --

    fn place(&self, request: t::PlaceRequest) -> Result<t::PlaceResponse, Failure> {
        answer(self.author(&request.space, |sp| {
            let obj = core_id(&request.obj);
            let placed_at = core_id(&request.placed_at);
            let node = if let Some(seq) = sp.web.seq_mut(&obj) {
                seq.place(placed_at)
            } else if let Some(kv) = sp.web.kv_mut(&obj) {
                kv.place(placed_at)
            } else {
                return Err(HubError::not_found("no such object"));
            };
            Ok(t::PlaceResponse::MapOp(t::PlaceResponse_MapOp { op: wire_id(&node.id()) }))
        }))
    }

    fn placement(&self, request: t::PlacementRequest) -> Result<t::PlacementResponse, Failure> {
        answer(self.read(&request.space, |web| {
            Ok(t::PlacementResponse::MapPlacement(t::PlacementResponse_MapPlacement {
                placement: doc::placement(web, &core_id(&request.obj))?,
            }))
        }))
    }

    // -- kv registers --

    fn put(&self, request: t::PutRequest) -> Result<t::PutResponse, Failure> {
        answer(self.author(&request.space, |sp| {
            let key = Value::String(request.key.as_str().to_string());
            sp.provide_value(&key);
            let node = match &request.value {
                t::PutValue::MapString(s) => {
                    let value = Value::String(s.string.as_str().to_string());
                    sp.provide_value(&value);
                    kv_mut(sp, &request.obj)?.put(key, value)
                }
                t::PutValue::MapRef(r) => {
                    let kv = kv_mut(sp, &request.obj)?;
                    let key_id = kv.provide_value(&key);
                    kv.put_ids(key_id, core_id(&r.r#ref))
                }
            };
            Ok(t::PutResponse::MapOp(t::PutResponse_MapOp { op: wire_id(&node.id()) }))
        }))
    }

    fn delete_key(&self, request: t::DeleteKeyRequest) -> Result<t::DeleteKeyResponse, Failure> {
        answer(self.author(&request.space, |sp| {
            let node = kv_mut(sp, &request.obj)?.del(Value::String(request.key.as_str().to_string()));
            Ok(t::DeleteKeyResponse::MapOp(t::DeleteKeyResponse_MapOp { op: wire_id(&node.id()) }))
        }))
    }

    fn read_key(&self, request: t::ReadKeyRequest) -> Result<t::ReadKeyResponse, Failure> {
        answer(self.read(&request.space, |web| {
            let values = doc::read_key(web, &core_id(&request.obj), request.key.as_str())?;
            Ok(t::ReadKeyResponse::MapValues(t::ReadKeyResponse_MapValues { values }))
        }))
    }

    fn keys(&self, request: t::KeysRequest) -> Result<t::KeysResponse, Failure> {
        answer(self.read(&request.space, |web| {
            let keys = doc::keys(web, &core_id(&request.obj))?;
            Ok(t::KeysResponse::MapKeys(t::KeysResponse_MapKeys { keys }))
        }))
    }

    // -- artifacts --

    fn provide_bytes(&self, request: t::ProvideBytesRequest) -> Result<t::ProvideBytesResponse, Failure> {
        answer((|| {
            let name = space_name(&request.space)?;
            // Refuse what the network cannot carry BEFORE storing it: ops naming an artifact
            // whose bytes never leave this hub would leave peers rendering a pending embed
            // forever. The UI mirrors this cap; the failure is its signal to refuse the upload.
            let value = Value::Bytes(request.bytes.as_bytes().to_vec());
            let frame_len = 1 + value.encoded().len();
            let (id, frame) = {
                let mut st = self.shared.lock();
                let max = st.net.max_frame;
                if frame_len > max {
                    return Err(HubError::too_large(format!(
                        "a {frame_len}-byte artifact frame is past the {max}-byte cap"
                    )));
                }
                let sp = st.spaces.get_mut(name).ok_or_else(|| HubError::not_joined(name))?;
                if !sp.access.may_edit() {
                    return Err(HubError::read_only(name));
                }
                let id = sp.web.provide_value(&value);
                let canonical = sp
                    .web
                    .artifact_bytes(&id)
                    .ok_or_else(|| HubError::failed("the artifact is gone after storing it"))?;
                let frame = space::artifact_frame(canonical);
                sp.landed(&frame);
                (id, frame)
            };
            // Republished even when it deduped, so a late peer can hear it.
            self.shared.publish(name, vec![frame]);
            Ok(t::ProvideBytesResponse::MapArtifact(t::ProvideBytesResponse_MapArtifact {
                artifact: wire_id(&id),
            }))
        })())
    }

    fn resolve_bytes(&self, request: t::ResolveBytesRequest) -> Result<t::ResolveBytesResponse, Failure> {
        answer(self.read(&request.space, |web| {
            let bytes = match web.resolve(&core_id(&request.artifact)) {
                Some(Value::Bytes(b)) => Some(b),
                _ => None,
            };
            Ok(t::ResolveBytesResponse::Map(t::ResolveBytesResponse_Map { bytes }))
        }))
    }

    // -- kb composed reads --

    fn kb_page_tree(&self, request: t::KbPageTreeRequest) -> Result<t::KbPageTreeResponse, Failure> {
        answer(self.with_space(&request.space, |sp| {
            let committed = committed(sp, request.committed);
            Ok(t::KbPageTreeResponse::MapFormattingPages(t::KbPageTreeResponse_MapFormattingPages {
                pages: kb::page_tree_as_of(&sp.web, &committed),
                formatting: kb::formatting_name(&sp.web),
            }))
        }))
    }

    fn kb_page_dag(&self, request: t::KbPageDagRequest) -> Result<t::KbPageDagResponse, Failure> {
        let max = request.max_nodes.map_or(dag::DEFAULT_MAX_NODES, |m| (m as usize).min(dag::MAX_NODES));
        answer(self.read(&request.space, |web| {
            Ok(t::KbPageDagResponse::MapDag(t::KbPageDagResponse_MapDag {
                dag: dag::page_dag(web, &core_id(&request.page), max)?,
            }))
        }))
    }

    fn kb_space_dag(&self, request: t::KbSpaceDagRequest) -> Result<t::KbSpaceDagResponse, Failure> {
        answer(self.read(&request.space, |web| {
            Ok(t::KbSpaceDagResponse::MapPages(t::KbSpaceDagResponse_MapPages { pages: dag::space_dag(web) }))
        }))
    }

    fn kb_page_blocks(&self, request: t::KbPageBlocksRequest) -> Result<t::KbPageBlocksResponse, Failure> {
        answer(self.with_space(&request.space, |sp| {
            if let Some(v) = &request.version {
                let page = version::shown(sp, &core_id(&request.page), &core_id(v))?.render.clone();
                return Ok(t::KbPageBlocksResponse::MapPage(t::KbPageBlocksResponse_MapPage { page }));
            }
            let mut page = kb::page_blocks(&sp.web, &core_id(&request.page))?;
            kb_edit::number_versions(sp, &mut page);
            Ok(t::KbPageBlocksResponse::MapPage(t::KbPageBlocksResponse_MapPage { page }))
        }))
    }

    fn kb_typeset(&self, r: t::KbTypesetRequest) -> Result<t::KbTypesetResponse, Failure> {
        answer((|| {
            let page = core_id(&r.page);
            let (formatting, blocks, files) = self.with_space(&r.space, |sp| {
                let last = r.committed.unwrap_or(false).then(|| version::last_commit(&sp.web, &page)).flatten();
                let then = r.version.as_ref().map(core_id).or(last).map(|v| version::shown(sp, &page, &v)).transpose()?;
                let web = &sp.web;
                // The formatting itself is set as a document, so that it is told its own mistakes.
                let its_own = kb::page_kind(web, &page).as_deref() == Some(kb::FORMATTING);
                let blocks = then.map_or_else(|| kb::source(web, &page), |s| s.source.clone());
                let files = kb::files(web, &page, &blocks);
                let mine = sp.undo.lately(|p| kb::page_kind(&sp.web, p).as_deref() == Some(kb::FORMATTING));
                let formatting = sp.look.of(kb::formatting(&sp.web), mine, Instant::now());
                Ok((if its_own { String::new() } else { formatting }, blocks, files))
            })?;
            let side = usize::from(r.side.is_some_and(|s| s > 0));
            let ink = r.ink.as_str();
            if !ink.starts_with('#') || u32::from_str_radix(&ink[1..], 16).is_err() {
                return Err(HubError::invalid("ink is #rrggbb"));
            }
            let screen = nool_typeset::Screen {
                width: f64::from(r.width.clamp(5_000, 400_000)) / 100.0,
                ink: ink.into(),
                scale: r.scale.clamp(50, 600) as f32 / 100.0,
            };
            let mut open: HashMap<usize, HashSet<String>> = HashMap::new();
            for o in r.open {
                if let Some(i) = blocks.iter().position(|b| b.obj == core_id(&o.block)) {
                    open.entry(i).or_default().insert(o.path);
                }
            }
            // Off the space's lock: this can take a moment.
            let width = |(part, less): (f64, f64)| (part < 1.0).then(|| (screen.width * part - less).max(20.0));
            let programs: Vec<_> = blocks.iter().map(|b| nool_typeset::Block { text: &b.text, limit: Duration::from_secs(b.limit.into()), written: None, width: width(b.share) }).collect();
            let set = |programs: &[nool_typeset::Block]| self.typesetter.set(page, side, r.card == Some(true), &screen, &formatting, programs, &open, files.clone(), |file| {
                let bytes = self.read(&r.space, |web| Ok(web.resolve(file)));
                if let Ok(Some(Value::Bytes(b))) = bytes { Some(b) } else { None }
            });
            let writing = r.writing.and_then(|w| Some((blocks.iter().position(|b| b.obj == core_id(&w.block))?, w.at)));
            let ((mut drawn, wrong, laying, font), written) = match writing {
                Some((i, at)) => self.typesetter.write(page, i, crate::typesetter::byte(&blocks[i].text, at), &programs, set),
                None => (set(&programs), None),
            };
            if let Some(high) = r.face {
                let within: Vec<_> = blocks.iter().map(|b| b.within.as_slice()).collect();
                let face = nool_typeset::face(&drawn, &nool_typeset::places(&drawn, &within, screen.width, kb::BETWEEN), screen.scale, f64::from(high) / 100.0);
                drawn.iter_mut().for_each(|d| d.picture = None);
                drawn.iter_mut().take(1).for_each(|d| d.picture.clone_from(&face));
            }
            let source = |i: usize| crate::typesetter::source(&blocks[i].text, written.as_ref().filter(|_| writing.is_some_and(|w| w.0 == i)));
            let mut said = self.typesetter.said(side);
            let was = if r.since == Some(said.n) { std::mem::take(&mut said.blocks) } else { HashMap::new() };
            let pictures: HashSet<&str> = was.values().filter_map(|b| Some(b.picture.as_ref()?.name.as_str())).collect();
            let (mut now, mut new) = (HashMap::new(), Vec::new());
            for (i, (b, d)) in blocks.iter().zip(drawn).enumerate() {
                let block = t::KbSetBlock {
                    block: wire_id(&b.obj),
                    limit: b.limit,
                    took: d.took.as_millis() as u32,
                    waits: d.waits,
                    doing: d.doing,
                    height: hundredths(d.height),
                    picture: d.picture.as_ref().map(|p| t::KbPicture {
                        name: format!("{:032x}", p.name),
                        top: hundredths(p.top),
                        width: hundredths(p.width),
                        height: hundredths(p.height),
                        png: None,
                        text: None,
                        lines: Vec::new(),
                        things: Vec::new(),
                        links: Vec::new(),
                        says: Vec::new(),
                    }),
                    defs: d.defs.into_iter().map(|d| t::KbDef {
                        path: d.path,
                        depth: d.depth as u32,
                        name: d.name,
                        value: d.value,
                        count: d.count as u32,
                        open: d.open,
                    }).collect(),
                    mistakes: crate::typesetter::mistakes(source(i), d.mistakes),
                };
                if was.get(&b.obj) != Some(&block) {
                    let mut block = block.clone();
                    if let (Some(to), Some(p)) = (&mut block.picture, d.picture)
                        && !pictures.contains(to.name.as_str())
                    {
                        (to.lines, to.things, to.links, to.says) = crate::typesetter::map(source(i), &p.map, &files);
                        (to.png, to.text) = (Some(p.png.to_vec()), Some(b.text.clone()));
                    }
                    new.push(block);
                }
                now.insert(b.obj, block);
            }
            let gone = was.keys().filter(|b| !now.contains_key(b)).map(wire_id).collect();
            Ok(t::KbTypesetResponse::MapBlocksFontFormattingGoneSaid(t::KbTypesetResponse_MapBlocksFontFormattingGoneSaid {
                said: said.say(now, r.card == Some(true)),
                blocks: new,
                gone,
                formatting: crate::typesetter::mistakes((&formatting, &[]), wrong),
                laying: laying.map(|l| l.as_millis() as u32),
                font,
            }))
        })())
    }

    fn kb_comments(&self, request: t::KbCommentsRequest) -> Result<t::KbCommentsResponse, Failure> {
        answer(self.read(&request.space, |web| {
            Ok(t::KbCommentsResponse::MapThreads(t::KbCommentsResponse_MapThreads {
                threads: kb::comments(web, &core_id(&request.page))?,
            }))
        }))
    }

    fn kb_canvas(&self, request: t::KbCanvasRequest) -> Result<t::KbCanvasResponse, Failure> {
        answer(self.with_space(&request.space, |sp| {
            let committed = committed(sp, request.committed);
            Ok(t::KbCanvasResponse::MapNodesRoot(t::KbCanvasResponse_MapNodesRoot {
                root: wire_id(&kb::ws_obj()),
                nodes: kb::canvas_as_of(&sp.web, &committed),
            }))
        }))
    }

    fn kb_board_log(&self, request: t::KbBoardLogRequest) -> Result<t::KbBoardLogResponse, Failure> {
        let limit = request.limit.map_or(200, |l| l as usize);
        answer(self.read(&request.space, |web| {
            Ok(t::KbBoardLogResponse::MapEntries(t::KbBoardLogResponse_MapEntries {
                entries: kb::board_log(web, limit),
            }))
        }))
    }

    // -- committed versions (version.rs) --

    fn kb_page_review(&self, r: t::KbPageReviewRequest) -> Result<t::KbPageReviewResponse, Failure> {
        answer(self.with_space(&r.space, |sp| {
            Ok(t::KbPageReviewResponse::MapReview(t::KbPageReviewResponse_MapReview {
                review: version::review(sp, &core_id(&r.page))?,
            }))
        }))
    }

    fn kb_page_commits(&self, r: t::KbPageCommitsRequest) -> Result<t::KbPageCommitsResponse, Failure> {
        answer(self.read(&r.space, |web| {
            let review = version::review_of(web, &core_id(&r.page));
            Ok(t::KbPageCommitsResponse::MapCommits(t::KbPageCommitsResponse_MapCommits {
                commits: review.commits.iter().rev().map(version::wire).collect(),
            }))
        }))
    }

    fn kb_page_changes(&self, r: t::KbPageChangesRequest) -> Result<t::KbPageChangesResponse, Failure> {
        answer(self.with_space(&r.space, |sp| {
            let page = core_id(&r.page);
            let from = r.from.map(|v| version::shown(sp, &page, &core_id(&v))).transpose()?;
            let from = from.as_ref().map(|s| &s.render);
            let changes = match r.to {
                Some(v) => version::changes(from, &version::shown(sp, &page, &core_id(&v))?.render),
                None => version::changes(from, &kb::page_blocks(&sp.web, &page)?),
            };
            Ok(t::KbPageChangesResponse::MapChanges(t::KbPageChangesResponse_MapChanges { changes }))
        }))
    }

    fn kb_mark_ready(&self, r: t::KbMarkReadyRequest) -> Result<t::KbMarkReadyResponse, Failure> {
        let max = self.shared.lock().net.max_frame;
        answer(self.author(&r.space, |sp| {
            let note = r.note.as_ref().map_or("", |n| n.as_str());
            let version = version::mark_ready(sp, &core_id(&r.page), max, &actor(&r.author), note)?;
            Ok(t::KbMarkReadyResponse::MapVersion(t::KbMarkReadyResponse_MapVersion { version: wire_id(&version) }))
        }))
    }

    fn kb_withdraw_ready(&self, r: t::KbWithdrawReadyRequest) -> Result<t::KbWithdrawReadyResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            version::withdraw(sp, &core_id(&r.page), &actor(&r.author))?;
            Ok(t::KbWithdrawReadyResponse::Map(t::KbWithdrawReadyResponse_Map {}))
        }))
    }

    fn kb_commit_page(&self, r: t::KbCommitPageRequest) -> Result<t::KbCommitPageResponse, Failure> {
        let max = self.shared.lock().net.max_frame;
        answer(self.author(&r.space, |sp| {
            let note = r.note.as_ref().map_or("", |n| n.as_str());
            let version = r.version.as_ref().map(core_id);
            let version = version::commit(sp, &core_id(&r.page), version, max, &actor(&r.author), note)?;
            Ok(t::KbCommitPageResponse::MapVersion(t::KbCommitPageResponse_MapVersion { version: wire_id(&version) }))
        }))
    }

    // -- kb editing (one gesture per call; kb_edit.rs) --

    fn kb_create_page(&self, r: t::KbCreatePageRequest) -> Result<t::KbCreatePageResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Canvas, Kind::Other);
            let page = kb_edit::create_page(sp, r.parent.as_ref().map(core_id))?;
            Ok(t::KbCreatePageResponse::MapPage(t::KbCreatePageResponse_MapPage { page: wire_id(&page) }))
        }))
    }

    fn kb_open_page(&self, r: t::KbOpenPageRequest) -> Result<t::KbOpenPageResponse, Failure> {
        let open = |sp: &mut SpaceState| {
            kb_edit::open_page(sp, &core_id(&r.page))?;
            Ok(t::KbOpenPageResponse::Map(t::KbOpenPageResponse_Map {}))
        };
        let reads = self.with_space(&r.space, |sp| Ok(!sp.access.may_edit()));
        answer(match reads {
            Ok(true) => self.with_space(&r.space, open),
            _ => self.author(&r.space, open),
        })
    }

    fn kb_delete_page(&self, r: t::KbDeletePageRequest) -> Result<t::KbDeletePageResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Canvas, Kind::Other);
            kb_edit::delete_page(sp, &core_id(&r.page), &actor(&r.author))?;
            Ok(t::KbDeletePageResponse::Map(t::KbDeletePageResponse_Map {}))
        }))
    }

    fn kb_headings(&self, r: t::KbHeadingsRequest) -> Result<t::KbHeadingsResponse, Failure> {
        answer(self.read(&r.space, |web| Ok(t::KbHeadingsResponse::MapHeadings(t::KbHeadingsResponse_MapHeadings { headings: kb::headings(web) }))))
    }

    fn kb_trash(&self, r: t::KbTrashRequest) -> Result<t::KbTrashResponse, Failure> {
        answer(self.read(&r.space, |web| {
            Ok(t::KbTrashResponse::MapPages(t::KbTrashResponse_MapPages { pages: trash::pages(web) }))
        }))
    }

    fn kb_put_back(&self, r: t::KbPutBackRequest) -> Result<t::KbPutBackResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Canvas, Kind::PutBack);
            trash::put_back(sp, &core_id(&r.page), &actor(&r.author))?;
            Ok(t::KbPutBackResponse::Map(t::KbPutBackResponse_Map {}))
        }))
    }

    fn kb_set_title(&self, r: t::KbSetTitleRequest) -> Result<t::KbSetTitleResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            let page = core_id(&r.page);
            let (scope, first) = (if r.canvas == Some(true) { Scope::Canvas } else { Scope::Page(page) }, kb::title_of(&sp.web, &page).is_empty());
            sp.undo.begin(scope, if first && scope == Scope::Canvas { Kind::Name(page) } else { Kind::Nudge(page) });
            let actor = r.author.as_ref().map(|a| Actor { author: a.as_str(), at_ms: unix_ms() });
            kb_edit::set_title(sp, &core_id(&r.page), r.title.as_str(), actor.as_ref())?;
            Ok(t::KbSetTitleResponse::Map(t::KbSetTitleResponse_Map {}))
        }))
    }

    fn kb_undo(&self, r: t::KbUndoRequest) -> Result<t::KbUndoResponse, Failure> {
        let scope = r.page.as_ref().map_or(Scope::Canvas, |p| Scope::Page(core_id(p)));
        let all = || {
            let mut went = None;
            // Steps that go together, each published as it was made.
            while let Some((to, more)) = self.author(&r.space, |sp| undo::undo(sp, scope, r.redo, went.is_some()))? {
                went = Some(if to == Went::Somewhere { went.unwrap_or(to) } else { to });
                if !more {
                    break;
                }
            }
            Ok(t::KbUndoResponse::MapDidOverruled(t::KbUndoResponse_MapDidOverruled {
                did: went.is_some_and(|w| w != Went::Overruled),
                overruled: went == Some(Went::Overruled),
                focus: went.and_then(|w| if let Went::Text(f) = w { Some(wire_focus(f)) } else { None }),
                node: went.and_then(|w| if let Went::To(n) = w { Some(wire_id(&n)) } else { None }),
            }))
        };
        answer(all())
    }

    fn kb_undo_group(&self, r: t::KbUndoGroupRequest) -> Result<t::KbUndoGroupResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.group(r.on);
            sp.undo.mend(r.on && r.mend == Some(true));
            Ok(t::KbUndoGroupResponse::Map(t::KbUndoGroupResponse_Map {}))
        }))
    }

    fn kb_move_page(&self, r: t::KbMovePageRequest) -> Result<t::KbMovePageResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Canvas, Kind::Other);
            kb_edit::move_page(sp, &core_id(&r.page), &core_id(&r.target), &r.zone)?;
            Ok(t::KbMovePageResponse::Map(t::KbMovePageResponse_Map {}))
        }))
    }

    fn kb_edit(&self, r: t::KbEditRequest) -> Result<t::KbEditResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::Type(core_id(&r.block)));
            let rev = kb_edit::type_seen(sp, &core_id(&r.block), r.base, idx(r.pos), idx(r.removed), r.inserted.as_str())?;
            Ok(t::KbEditResponse::MapRev(t::KbEditResponse_MapRev { rev }))
        }))
    }

    fn kb_insert_block(&self, r: t::KbInsertBlockRequest) -> Result<t::KbInsertBlockResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::Other);
            let f = kb_edit::insert_block(sp, &core_id(&r.page), r.after.as_ref().map(core_id), r.act.as_str())?;
            Ok(t::KbInsertBlockResponse::MapFocus(t::KbInsertBlockResponse_MapFocus { focus: wire_focus(f) }))
        }))
    }

    fn kb_append_block(&self, r: t::KbAppendBlockRequest) -> Result<t::KbAppendBlockResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::Other);
            let f = kb_edit::append_block(sp, &core_id(&r.page))?;
            Ok(t::KbAppendBlockResponse::MapFocus(t::KbAppendBlockResponse_MapFocus { focus: wire_focus(f) }))
        }))
    }

    fn kb_open_block(&self, r: t::KbOpenBlockRequest) -> Result<t::KbOpenBlockResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::Other);
            let block = kb_edit::open_block(sp, &core_id(&r.page), r.after.as_ref().map(core_id), core_id(&r.origin))?;
            Ok(t::KbOpenBlockResponse::MapBlock(t::KbOpenBlockResponse_MapBlock { block: wire_id(&block) }))
        }))
    }

    fn kb_open_blocks(&self, r: t::KbOpenBlocksRequest) -> Result<t::KbOpenBlocksResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::Other);
            let blocks: Vec<_> = r.blocks.iter().map(|b| (core_id(&b.origin), b.text.as_str())).collect();
            kb_edit::open_blocks(sp, &core_id(&r.page), core_id(&r.after), &blocks)?;
            Ok(t::KbOpenBlocksResponse::Map(t::KbOpenBlocksResponse_Map {}))
        }))
    }

    fn kb_split_block(&self, r: t::KbSplitBlockRequest) -> Result<t::KbSplitBlockResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::Split);
            let s = kb_edit::split_block(sp, &core_id(&r.page), &core_id(&r.block), r.base, idx(r.caret), core_id(&r.origin))?;
            Ok(t::KbSplitBlockResponse::MapMadeMadeRevRev(t::KbSplitBlockResponse_MapMadeMadeRevRev { rev: s.rev, made: wire_id(&s.new), made_rev: s.new_rev }))
        }))
    }

    fn kb_join_block(&self, r: t::KbJoinBlockRequest) -> Result<t::KbJoinBlockResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::Split);
            let rev = kb_edit::join_block(sp, &core_id(&r.page), &core_id(&r.block), r.base, &core_id(&r.into), r.into_base)?;
            Ok(t::KbJoinBlockResponse::MapRev(t::KbJoinBlockResponse_MapRev { rev }))
        }))
    }

    fn kb_follow(&self, r: t::KbFollowRequest) -> Result<t::KbFollowResponse, Failure> {
        let follow = |sp: &mut SpaceState| {
            let f = moved::follow(sp, &core_id(&r.page), &core_id(&r.block), r.base, idx(r.caret))?;
            // The version it counts in: the view may not show that one yet.
            let on = f.map_or(core_id(&r.block), |f| f.block);
            let rev = sp.web.seq(&on).map(|seq| sp.seen.current(on, seq));
            let stays = match (f, sp.web.seq(&core_id(&r.block))) {
                (None, Some(seq)) => Some(sp.seen.place(&core_id(&r.block), seq, Some(r.base), idx(r.caret)) as u32),
                _ => None,
            };
            Ok(t::KbFollowResponse::Map(t::KbFollowResponse_Map { focus: f.map(wire_focus), rev, stays }))
        };
        // Who only reads has written nothing that could go along.
        let writes = self.with_space(&r.space, |sp| Ok(sp.access.may_edit()));
        answer(if matches!(writes, Ok(true)) { self.author(&r.space, follow) } else { self.with_space(&r.space, follow) })
    }

    fn kb_delete_block(&self, r: t::KbDeleteBlockRequest) -> Result<t::KbDeleteBlockResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::Other);
            kb_edit::delete_seen(sp, &core_id(&r.page), &core_id(&r.block), r.base)?;
            Ok(t::KbDeleteBlockResponse::Map(t::KbDeleteBlockResponse_Map {}))
        }))
    }

    fn kb_set_block_kind(&self, r: t::KbSetBlockKindRequest) -> Result<t::KbSetBlockKindResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::At(core_id(&r.block)));
            kb_edit::set_block_kind(sp, &core_id(&r.page), &core_id(&r.block), r.kind.as_str())?;
            Ok(t::KbSetBlockKindResponse::Map(t::KbSetBlockKindResponse_Map {}))
        }))
    }

    fn kb_mark(&self, r: t::KbMarkRequest) -> Result<t::KbMarkResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::Other);
            let (start, end) = kb_edit::now_range(sp, &core_id(&r.block), r.base, idx(r.start), idx(r.end))?;
            kb_edit::mark_range(sp, &core_id(&r.block), start, end, r.kind.as_str(), r.value.as_str())?;
            Ok(t::KbMarkResponse::Map(t::KbMarkResponse_Map {}))
        }))
    }

    fn kb_unmark(&self, r: t::KbUnmarkRequest) -> Result<t::KbUnmarkResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::Other);
            let (start, end) = kb_edit::now_range(sp, &core_id(&r.block), r.base, idx(r.start), idx(r.end))?;
            kb_edit::unmark_range(sp, &core_id(&r.block), start, end, r.kind.as_str())?;
            Ok(t::KbUnmarkResponse::Map(t::KbUnmarkResponse_Map {}))
        }))
    }

    fn kb_make_heading(&self, r: t::KbMakeHeadingRequest) -> Result<t::KbMakeHeadingResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::At(core_id(&r.block)));
            kb_edit::make_heading(sp, &core_id(&r.block))?;
            Ok(t::KbMakeHeadingResponse::Map(t::KbMakeHeadingResponse_Map {}))
        }))
    }

    fn kb_make_region(&self, r: t::KbMakeRegionRequest) -> Result<t::KbMakeRegionResponse, Failure> {
        let kind = match r.kind {
            t::KbMakeRegionRequest_Kind::Codeblock => kb::CODE,
            t::KbMakeRegionRequest_Kind::Eqblock => kb::EQUATION,
        };
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::At(core_id(&r.block)));
            kb_edit::make_region(sp, &core_id(&r.page), &core_id(&r.block), kind)?;
            Ok(t::KbMakeRegionResponse::Map(t::KbMakeRegionResponse_Map {}))
        }))
    }

    fn kb_insert_image(&self, r: t::KbInsertImageRequest) -> Result<t::KbInsertImageResponse, Failure> {
        answer((|| {
            // Refuse what the network cannot carry before storing it (see provide_bytes).
            let image = Value::Bytes(r.bytes.as_bytes().to_vec());
            let frame_len = 1 + image.encoded().len();
            let max = self.shared.lock().net.max_frame;
            if frame_len > max {
                return Err(HubError::too_large(format!(
                    "a {frame_len}-byte image frame is past the {max}-byte cap"
                )));
            }
            self.author(&r.space, |sp| {
                sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::Fill(core_id(&r.block)));
                let (artifact, last) = kb_edit::insert_image(sp, &core_id(&r.page), &core_id(&r.block), &image, r.name.as_deref().unwrap_or_default())?;
                Ok(t::KbInsertImageResponse::MapArtifactLast(t::KbInsertImageResponse_MapArtifactLast {
                    artifact: wire_id(&artifact),
                    last: wire_id(&last),
                }))
            })
        })())
    }

    fn kb_insert_table(&self, r: t::KbInsertTableRequest) -> Result<t::KbInsertTableResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::Other);
            let pos = kb_edit::now(sp, &core_id(&r.block), r.base, idx(r.pos))?;
            kb_edit::insert_table(sp, &core_id(&r.block), pos)?;
            Ok(t::KbInsertTableResponse::Map(t::KbInsertTableResponse_Map {}))
        }))
    }

    fn kb_table_add_row(&self, r: t::KbTableAddRowRequest) -> Result<t::KbTableAddRowResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::Other);
            kb_edit::table_add_row(sp, &core_id(&r.table))?;
            Ok(t::KbTableAddRowResponse::Map(t::KbTableAddRowResponse_Map {}))
        }))
    }

    fn kb_table_add_col(&self, r: t::KbTableAddColRequest) -> Result<t::KbTableAddColResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::Other);
            kb_edit::table_add_col(sp, &core_id(&r.table))?;
            Ok(t::KbTableAddColResponse::Map(t::KbTableAddColResponse_Map {}))
        }))
    }

    fn kb_insert_page_link(&self, r: t::KbInsertPageLinkRequest) -> Result<t::KbInsertPageLinkResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::Other);
            let pos = kb_edit::now(sp, &core_id(&r.block), r.base, idx(r.pos))?;
            kb_edit::insert_page_link(sp, &core_id(&r.block), pos, &core_id(&r.target))?;
            Ok(t::KbInsertPageLinkResponse::Map(t::KbInsertPageLinkResponse_Map {}))
        }))
    }

    fn kb_move_block(&self, r: t::KbMoveBlockRequest) -> Result<t::KbMoveBlockResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::At(core_id(&r.block)));
            let f = kb_edit::move_block(sp, &core_id(&r.page), &core_id(&r.block), r.delta)?;
            Ok(t::KbMoveBlockResponse::Map(t::KbMoveBlockResponse_Map { focus: f.map(wire_focus) }))
        }))
    }

    fn kb_drop_block(&self, r: t::KbDropBlockRequest) -> Result<t::KbDropBlockResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::At(object_id(KIND_SEQ, &core_id(&r.src))));
            let f = kb_edit::drop_block(sp, &core_id(&r.page), &core_id(&r.src), &core_id(&r.target), &r.dir)?;
            Ok(t::KbDropBlockResponse::Map(t::KbDropBlockResponse_Map { focus: f.map(wire_focus) }))
        }))
    }

    fn kb_drop_to_end(&self, r: t::KbDropToEndRequest) -> Result<t::KbDropToEndResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::At(object_id(KIND_SEQ, &core_id(&r.src))));
            kb_edit::drop_to_end(sp, &core_id(&r.page), &core_id(&r.src))?;
            Ok(t::KbDropToEndResponse::Map(t::KbDropToEndResponse_Map {}))
        }))
    }

    fn kb_paste_markdown(&self, r: t::KbPasteMarkdownRequest) -> Result<t::KbPasteMarkdownResponse, Failure> {
        // Parsed before the space lock: a big paste must not stall every space.
        let md = r.md.as_str().replace(md::ATOM, "");
        let own = md.contains("(nool:");
        let mut blocks = if own { Vec::new() } else { md::parse(&md) };
        answer(self.author(&r.space, |sp| {
            if own {
                // Copied in Nool, and maybe in another space.
                blocks = md::parse(&md::known_only(&md, |id| sp.web.kv(id).is_some() || matches!(sp.web.resolve(id), Some(Value::Bytes(_)))));
            }
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::Other);
            let caret = kb_edit::now(sp, &core_id(&r.block), r.base, idx(r.caret))?;
            let f = kb_edit::paste_markdown(sp, &core_id(&r.page), &core_id(&r.block), caret, &blocks)?;
            Ok(t::KbPasteMarkdownResponse::MapFocus(t::KbPasteMarkdownResponse_MapFocus { focus: wire_focus(f) }))
        }))
    }

    fn kb_look(&self, r: t::KbLookRequest) -> Result<t::KbLookResponse, Failure> {
        answer((|| {
            let page = core_id(&r.page);
            let block = self.read(&r.space, |web| Ok(kb::source(web, &page).iter().position(|b| b.obj == core_id(&r.block))))?;
            let what = if r.is { nool_typeset::What::Is } else { nool_typeset::What::Next { asked: r.asked } };
            // One that is not there yet knows what all the others do.
            let look = self.typesetter.look(page, block.unwrap_or(usize::MAX), &r.text, crate::typesetter::byte(&r.text, r.at), what);
            let units = crate::typesetter::units((&r.text, &[]));
            Ok(t::KbLookResponse::MapFromOffers(t::KbLookResponse_MapFromOffers {
                from: units(look.from),
                offers: look.offers.into_iter().map(|o| t::KbOffer { label: o.label, put: o.put, kind: o.kind, says: o.says }).collect(),
                call: look.call.map(|c| t::KbCall { name: c.name, params: c.params, at: c.at.map(|n| n as u32), says: c.says }),
                about: look.about.map(|a| t::KbAbout { start: units(a.at.start), end: units(a.at.end), name: a.name, says: a.says }),
            }))
        })())
    }

    fn kb_as_typst(&self, r: t::KbAsTypstRequest) -> Result<t::KbAsTypstResponse, Failure> {
        let blocks = if r.formula { Ok(foreign::formula(&r.text).into_iter().collect()) } else { foreign::as_typst(&r.text) };
        answer(blocks.map(|blocks| t::KbAsTypstResponse::MapBlocks(t::KbAsTypstResponse_MapBlocks { blocks })))
    }

    fn kb_misspelt(&self, r: t::KbMisspeltRequest) -> Result<t::KbMisspeltResponse, Failure> {
        let wrong = |text: &BoundedText<0, 1048576>| self.shared.spelling.wrong(text.as_str(), r.typst).into_iter().map(|w| t::KbMisspeltResponse_MapWords_Words_Item_Item { start: wire_idx(w.start), end: wire_idx(w.end) }).collect();
        answer(Ok(t::KbMisspeltResponse::MapWords(t::KbMisspeltResponse_MapWords { words: r.texts.iter().map(wrong).collect() })))
    }

    fn kb_spelling(&self, r: t::KbSpellingRequest) -> Result<t::KbSpellingResponse, Failure> {
        let (spelling, word) = (&self.shared.spelling, r.word.as_str().replace('\u{2019}', "'"));
        let kept = r.own.map_or(Ok(()), |own| spelling.keep(&word, own));
        answer(kept.map_err(|e| HubError::failed(format!("keep a word: {e}"))).map(|()| {
            let known = spelling.knows(&word);
            let offers = if known { Vec::new() } else { spelling.offers(&word) };
            t::KbSpellingResponse::MapKnownOffersOwn(t::KbSpellingResponse_MapKnownOffersOwn { known, own: spelling.is_own(&word), offers })
        }))
    }

    fn kb_add_comment(&self, r: t::KbAddCommentRequest) -> Result<t::KbAddCommentResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::Other);
            let (start, end) = kb_edit::now_range(sp, &core_id(&r.block), r.base, idx(r.start), idx(r.end))?;
            let tag = kb_edit::add_comment(sp, &core_id(&r.page), &core_id(&r.block), start, end)?;
            sp.undo.is_kind(Kind::Comment(tag));
            Ok(t::KbAddCommentResponse::MapTag(t::KbAddCommentResponse_MapTag { tag: wire_id(&tag) }))
        }))
    }

    fn kb_reply_comment(&self, r: t::KbReplyCommentRequest) -> Result<t::KbReplyCommentResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            let author = r.author.as_ref().map_or("", |a| a.as_str());
            let (tag, instead) = (core_id(&r.tag), r.instead.as_deref());
            if let Some(page) = kb::Told::page_of(&sp.web, &tag) {
                sp.undo.begin(Scope::Page(page), Kind::Said(tag));
            }
            match instead {
                Some(lead) => kb_edit::reword_comment(sp, &tag, lead, r.text.as_str(), author)?,
                None => kb_edit::reply_comment(sp, &tag, r.text.as_str(), author)?,
            }
            sp.reads.by_user(&sp.web, &object_id(KIND_SEQ, &tag), instead);
            Ok(t::KbReplyCommentResponse::Map(t::KbReplyCommentResponse_Map {}))
        }))
    }

    fn kb_resolve_comment(&self, r: t::KbResolveCommentRequest) -> Result<t::KbResolveCommentResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            if kb_edit::is_said(sp, &core_id(&r.tag)) {
                sp.undo.begin(Scope::Page(core_id(&r.page)), Kind::Other);
            } else {
                sp.undo.unsaid(core_id(&r.tag));
            }
            kb_edit::resolve_comment(sp, &core_id(&r.page), &core_id(&r.tag), r.open == Some(true))?;
            Ok(t::KbResolveCommentResponse::Map(t::KbResolveCommentResponse_Map {}))
        }))
    }

    // -- kb canvas gestures (kb_edit.rs) --

    fn kb_create_board(&self, r: t::KbCreateBoardRequest) -> Result<t::KbCreateBoardResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Canvas, Kind::Other);
            let board = kb_edit::create_board(sp, r.parent.as_ref().map(core_id), at_of(r.x, r.y)?, &actor(&r.author))?;
            Ok(t::KbCreateBoardResponse::MapBoard(t::KbCreateBoardResponse_MapBoard { board: wire_id(&board) }))
        }))
    }

    fn kb_create_doc(&self, r: t::KbCreateDocRequest) -> Result<t::KbCreateDocResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Canvas, Kind::Other);
            let create = if r.typst == Some(true) { kb_edit::create_typst } else { kb_edit::create_doc };
            let (parent, at, actor) = (r.parent.as_ref().map(core_id), at_of(r.x, r.y)?, actor(&r.author));
            let page = match &r.like {
                Some(like) if r.typst == Some(true) => kb_edit::typst_like(sp, &core_id(like), parent, at, &actor)?,
                Some(like) => kb_edit::copy_of(sp, &core_id(like), parent, at, &actor)?,
                None => create(sp, parent, at, &actor)?,
            };
            Ok(t::KbCreateDocResponse::MapPage(t::KbCreateDocResponse_MapPage { page: wire_id(&page) }))
        }))
    }

    fn kb_set_pos(&self, r: t::KbSetPosRequest) -> Result<t::KbSetPosResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Canvas, Kind::Nudge(core_id(&r.child)));
            kb_edit::set_pos(sp, &core_id(&r.board), &core_id(&r.child), r.x, r.y, &actor(&r.author))?;
            Ok(t::KbSetPosResponse::Map(t::KbSetPosResponse_Map {}))
        }))
    }

    fn kb_keep(&self, r: t::KbKeepRequest) -> Result<t::KbKeepResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Canvas, Kind::Other);
            let at: Vec<_> = r.at.iter().map(|p| (core_id(&p.child), p.x, p.y)).collect();
            kb_edit::keep_places(sp, &core_id(&r.board), &at)?;
            Ok(t::KbKeepResponse::Map(t::KbKeepResponse_Map {}))
        }))
    }

    fn kb_tidy(&self, r: t::KbTidyRequest) -> Result<t::KbTidyResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Canvas, Kind::Other);
            kb_edit::tidy(sp, r.board.as_ref().map(core_id), &actor(&r.author))?;
            Ok(t::KbTidyResponse::Map(t::KbTidyResponse_Map {}))
        }))
    }

    fn kb_reparent(&self, r: t::KbReparentRequest) -> Result<t::KbReparentResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Canvas, Kind::Other);
            kb_edit::reparent(sp, &core_id(&r.node), &core_id(&r.board), Some((r.x, r.y)), &actor(&r.author))?;
            Ok(t::KbReparentResponse::Map(t::KbReparentResponse_Map {}))
        }))
    }

    fn kb_add_ref(&self, r: t::KbAddRefRequest) -> Result<t::KbAddRefResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Canvas, Kind::Other);
            kb_edit::add_ref(sp, &core_id(&r.board), &core_id(&r.doc), r.x, r.y, &actor(&r.author))?;
            Ok(t::KbAddRefResponse::Map(t::KbAddRefResponse_Map {}))
        }))
    }

    fn kb_remove_ref(&self, r: t::KbRemoveRefRequest) -> Result<t::KbRemoveRefResponse, Failure> {
        answer(self.author(&r.space, |sp| {
            sp.undo.begin(Scope::Canvas, Kind::Other);
            kb_edit::remove_ref(sp, &core_id(&r.board), &core_id(&r.doc), &actor(&r.author))?;
            Ok(t::KbRemoveRefResponse::Map(t::KbRemoveRefResponse_Map {}))
        }))
    }

    // -- cursors --

    fn cursor_create(&self, request: t::CursorCreateRequest) -> Result<t::CursorCreateResponse, Failure> {
        answer(self.with_space(&request.space, |sp| {
            let obj = core_id(&request.obj);
            let seq = sp.web.seq(&obj).ok_or_else(|| HubError::not_found("no such seq object"))?;
            let cur = HubCursor::at(seq, obj, idx(request.index)).map_err(HubError::out_of_range)?;
            let id = sp.next_cursor;
            sp.next_cursor += 1;
            sp.cursors.insert(id, cur);
            Ok(t::CursorCreateResponse::MapCursor(t::CursorCreateResponse_MapCursor {
                cursor: t::Cursor(id),
            }))
        }))
    }

    fn cursor_position(
        &self,
        request: t::CursorPositionRequest,
    ) -> Result<t::CursorPositionResponse, Failure> {
        answer(self.with_space(&request.space, |sp| {
            let index = caret(sp, &request.cursor)?;
            Ok(t::CursorPositionResponse::MapIndex(t::CursorPositionResponse_MapIndex { index }))
        }))
    }

    fn cursor_move(&self, request: t::CursorMoveRequest) -> Result<t::CursorMoveResponse, Failure> {
        answer(self.with_space(&request.space, |sp| {
            let cur = cursor(sp, &request.cursor)?;
            let obj = cur.obj;
            let seq = sp.web.seq(&obj).ok_or_else(|| HubError::not_found("no such seq object"))?;
            sp.cursors
                .get_mut(&request.cursor.0)
                .expect("looked up above")
                .move_to(seq, idx(request.index))
                .map_err(HubError::out_of_range)?;
            let index = caret(sp, &request.cursor)?;
            Ok(t::CursorMoveResponse::MapIndex(t::CursorMoveResponse_MapIndex { index }))
        }))
    }

    fn cursor_insert(&self, request: t::CursorInsertRequest) -> Result<t::CursorInsertResponse, Failure> {
        answer(self.author(&request.space, |sp| {
            let obj = cursor(sp, &request.cursor)?.obj;
            let mut cur = sp.cursors.remove(&request.cursor.0).expect("looked up above");
            let r = match sp.web.seq_mut(&obj) {
                Some(seq) => {
                    cur.insert(seq, request.text.as_str());
                    Ok(())
                }
                None => Err(HubError::not_found("the cursor's object is gone")),
            };
            sp.cursors.insert(request.cursor.0, cur);
            r?;
            let index = caret(sp, &request.cursor)?;
            Ok(t::CursorInsertResponse::MapIndex(t::CursorInsertResponse_MapIndex { index }))
        }))
    }

    fn cursor_delete(&self, request: t::CursorDeleteRequest) -> Result<t::CursorDeleteResponse, Failure> {
        answer(self.author(&request.space, |sp| {
            let obj = cursor(sp, &request.cursor)?.obj;
            let mut cur = sp.cursors.remove(&request.cursor.0).expect("looked up above");
            let r = match sp.web.seq_mut(&obj) {
                Some(seq) => {
                    if request.backward {
                        cur.backspace(seq, idx(request.count));
                    } else {
                        cur.delete(seq, idx(request.count));
                    }
                    Ok(())
                }
                None => Err(HubError::not_found("the cursor's object is gone")),
            };
            sp.cursors.insert(request.cursor.0, cur);
            r?;
            let index = caret(sp, &request.cursor)?;
            Ok(t::CursorDeleteResponse::MapIndex(t::CursorDeleteResponse_MapIndex { index }))
        }))
    }

    fn cursor_drop(&self, request: t::CursorDropRequest) -> Result<t::CursorDropResponse, Failure> {
        answer(self.with_space(&request.space, |sp| {
            sp.cursors.remove(&request.cursor.0);
            Ok(t::CursorDropResponse::Map(t::CursorDropResponse_Map {}))
        }))
    }

    // -- agents --

    fn agents(&self, _: t::AgentsRequest) -> Result<t::AgentsResponse, Failure> {
        let agents = &self.shared.agents;
        let mut spaces: Vec<String> = self.shared.lock().spaces.keys().cloned().collect();
        spaces.sort();
        Ok(t::AgentsResponse {
            on: agents.let_in(),
            program: agents.program(),
            agents: agents.known().into_iter().map(|(name, at_ms, did)| t::Agent { name, at_ms, did }).collect(),
            spaces: spaces.into_iter().filter_map(|space| Some(t::AgentsSpace { may: may_of(agents.may(&space)), space: t::Space(BoundedText::new(space).ok()?) })).collect(),
        })
    }

    fn agents_let(&self, r: t::AgentsLetRequest) -> Result<t::AgentsLetResponse, Failure> {
        answer(space_name(&r.space).and_then(|space| {
            let done = self.shared.agents.let_do(space, May::ALL.iter().map(|m| m.0).find(|m| may_of(*m) == r.may).unwrap_or_default());
            done.map(|()| t::AgentsLetResponse::Map(t::AgentsLetResponse_Map {})).map_err(|e| HubError::failed(format!("agents: {e}")))
        }))
    }

    fn agents_set(&self, r: t::AgentsSetRequest) -> Result<t::AgentsSetResponse, Failure> {
        let set = if r.on { Agents::open(&self.shared) } else { self.shared.agents.shut_out() };
        answer(set.map(|()| t::AgentsSetResponse::Map(t::AgentsSetResponse_Map {})).map_err(|e| HubError::failed(format!("agents: {e}"))))
    }

    fn agents_picture(&self, r: t::AgentsPictureRequest) -> Result<t::AgentsPictureResponse, Failure> {
        let made = r.bytes.ok_or_else(|| r.failure.unwrap_or_else(|| "it could not be read".into()));
        self.shared.agents.picture_made(r.id, made);
        Ok(t::AgentsPictureResponse::Map(t::AgentsPictureResponse_Map {}))
    }

    // -- presence --

    fn kb_anchor(&self, r: t::KbAnchorRequest) -> Result<t::KbAnchorResponse, Failure> {
        answer(self.with_space(&r.space, |sp| {
            let block = object_id(KIND_SEQ, &core_id(&r.origin));
            let seq = sp.web.seq(&block).ok_or_else(|| HubError::not_found("no such block"))?;
            let at = sp.seen.anchor(&block, seq, r.base, idx(r.pos));
            Ok(t::KbAnchorResponse::MapAnchor(t::KbAnchorResponse_MapAnchor { anchor: seen::anchor_text(&at) }))
        }))
    }

    fn announce_presence(
        &self,
        request: t::AnnouncePresenceRequest,
    ) -> Result<t::AnnouncePresenceResponse, Failure> {
        answer((|| {
            let name = space_name(&request.space)?;
            let mut st = self.shared.lock();
            if !st.spaces.contains_key(name) {
                return Err(HubError::not_joined(name));
            }
            // The worker's tick sends it, when it is news. Offline, nobody hears it: not a failure.
            let room = st.presence.entry(name.to_string()).or_default();
            room.announce(request.state.as_str(), Instant::now()).map_err(HubError::invalid)?;
            Ok(t::AnnouncePresenceResponse::Map(t::AnnouncePresenceResponse_Map {}))
        })())
    }

    fn presence(&self, request: t::PresenceRequest) -> Result<t::PresenceResponse, Failure> {
        answer((|| {
            let name = space_name(&request.space)?;
            let mut st = self.shared.lock();
            if !st.spaces.contains_key(name) {
                return Err(HubError::not_joined(name));
            }
            let peers = st.presence.entry(name.to_string()).or_default().peers(Instant::now());
            let web = &st.spaces[name].web;
            let told = |state: String| t::PresencePeer { caret: presence::caret(web, &state).map(|c| c as u32), state };
            Ok(t::PresenceResponse::MapPeers(t::PresenceResponse_MapPeers { peers: peers.into_iter().map(told).collect() }))
        })())
    }
}
