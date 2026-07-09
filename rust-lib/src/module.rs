//! Module-wide state: the singleton, the topic scheme, delivery bootstrap,
//! and the network send path.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;

use serde_json::Value;

use crate::space::SpaceState;
use crate::ERR_LOCK_POISONED;

/// The single home for the wire's topic scheme: one space = one content
/// topic. The inbound filter (bridge.rs) and outbound sends both derive from
/// it, so the scheme lives in exactly one place.
pub(crate) const TOPIC_PREFIX: &str = "/hashweb/1/";

pub(crate) fn topic_for(space_id: &str) -> String {
    format!("{TOPIC_PREFIX}{space_id}/proto")
}

pub(crate) fn space_of_topic(topic: &str) -> Option<&str> {
    topic.strip_prefix(TOPIC_PREFIX)?.strip_suffix("/proto")
}

/// Presence rides a SIBLING topic of the space's proto topic: ephemeral
/// editor state (who's here, which block, where's the caret) that must
/// never mix with CRDT frames — a presence packet is not a frame and a
/// frame is not presence, so the two suffixes keep the decode paths apart.
pub(crate) fn presence_topic_for(space_id: &str) -> String {
    format!("{TOPIC_PREFIX}{space_id}/presence")
}

pub(crate) fn presence_space_of_topic(topic: &str) -> Option<&str> {
    topic.strip_prefix(TOPIC_PREFIX)?.strip_suffix("/presence")
}

/// A peer is live while its last announce is younger than this. Announce
/// cadence is a few seconds (UI heartbeat), so 12s tolerates two drops.
pub(crate) const PRESENCE_TTL: std::time::Duration = std::time::Duration::from_secs(12);

/// Waku relay rejects large payloads (~150 KB class). Frames above this stay
/// local — persisted and re-emitted to local peers, just not networked —
/// until the storage-module integration carries big artifacts (phase 3 in
/// BASECAMP_MODULE.md).
pub(crate) const MAX_DELIVERY_FRAME: usize = 120 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum DeliveryStateKind {
    Initialising,
    Online,
    Error,
}

impl DeliveryStateKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            DeliveryStateKind::Initialising => "initialising",
            DeliveryStateKind::Online => "online",
            DeliveryStateKind::Error => "error",
        }
    }
}

pub(crate) struct State {
    pub spaces_dir: PathBuf,
    pub spaces: HashMap<String, SpaceState>,
    pub delivery: DeliveryStateKind,
    pub detail: String,
    /// Manual network mute (set_offline): the delivery node keeps running,
    /// but the hub neither publishes nor applies network frames. Local
    /// editing and persistence are unaffected.
    pub offline: bool,
    /// Topics queued for subscription; the bridge worker forwards them to
    /// delivery_module once the node is online (subscribe rejects before).
    pub subscribe_tx: Sender<String>,
    pub stop: Arc<AtomicBool>,
    pub bridge: Option<crate::bridge::BridgeHandle>,
    pub persist: Option<JoinHandle<()>>,
    /// Ephemeral presence heard per space: sid → (state, last_seen). Never
    /// persisted; pruned against PRESENCE_TTL on every read.
    pub presence: HashMap<String, HashMap<String, (Value, std::time::Instant)>>,
}

fn cell() -> &'static Mutex<Option<State>> {
    static CELL: OnceLock<Mutex<Option<State>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(None))
}

/// Run `f` on the installed state. Errs before init and after shutdown —
/// worker threads treat that as "skip this tick", methods surface it. Keep
/// critical sections short: the bridge worker takes the same lock per frame.
pub(crate) fn with_state<R>(f: impl FnOnce(&mut State) -> Result<R, String>) -> Result<R, String> {
    let mut guard = cell().lock().map_err(|_| ERR_LOCK_POISONED.to_string())?;
    match guard.as_mut() {
        Some(state) => f(state),
        None => Err("hashweb_module not initialised: call init first".to_string()),
    }
}

pub(crate) fn init(instance_path: &str, delivery_preset: &str, tcp_port: i64) -> Result<Value, String> {
    let mut guard = cell().lock().map_err(|_| ERR_LOCK_POISONED.to_string())?;
    if guard.is_some() {
        eprintln!(
            "hashweb_module init: already initialised; any new arguments are \
             ignored, call shutdown() first to reconfigure"
        );
        return Ok(Value::Null);
    }

    let spaces_dir = PathBuf::from(instance_path).join("spaces");
    std::fs::create_dir_all(&spaces_dir)
        .map_err(|e| format!("create {} failed: {e}", spaces_dir.display()))?;

    // Register listeners before the node starts — `connectionStateChanged`
    // fires during start and is not re-emitted, so a late subscribe misses
    // it. Nothing arrives until the bootstrap below starts the node.
    let mut dm = crate::modules().delivery_module;
    let messages = dm
        .on_message_received()
        .map_err(|e| format!("subscribe(messageReceived) failed: {e}"))?;
    let conn = match dm.on_connection_state_changed() {
        Ok(sub) => Some(sub),
        Err(e) => {
            // Non-fatal: sync still works; we just won't surface
            // delivery_state changes pushed by the node after startup.
            eprintln!("hashweb_module init: subscribe(connectionStateChanged) failed: {e}");
            None
        }
    };

    let (subscribe_tx, subscribe_rx) = std::sync::mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let bridge = crate::bridge::spawn(stop.clone(), messages, conn, subscribe_rx);
    let persist = crate::space::spawn_persist(stop.clone());

    *guard = Some(State {
        spaces_dir,
        spaces: HashMap::new(),
        delivery: DeliveryStateKind::Initialising,
        detail: String::new(),
        offline: false,
        subscribe_tx,
        stop,
        bridge: Some(bridge),
        persist: Some(persist),
        presence: HashMap::new(),
    });
    // Release the lock before touching delivery: the async completion
    // callbacks acquire it and must not re-enter the one init holds.
    drop(guard);

    let preset = if delivery_preset.is_empty() {
        "logos.dev"
    } else {
        delivery_preset
    };
    bootstrap_delivery(preset, tcp_port);
    Ok(Value::Null)
}

pub(crate) fn shutdown() -> Result<Value, String> {
    // Take the state out of the lock before joining the workers — they take
    // the same lock per tick, and holding it during `join` would deadlock.
    let taken = {
        let mut guard = cell().lock().map_err(|_| ERR_LOCK_POISONED.to_string())?;
        guard.take()
    };
    let Some(mut state) = taken else {
        return Ok(Value::Null);
    };
    state.stop.store(true, Ordering::Relaxed);
    if let Some(handle) = state.bridge.take() {
        // The bridge hands its EventSubscriptions back so they drop HERE, on
        // the dispatch thread that created them: their drop runs
        // lp_unsubscribe, whose Qt-side socket teardown is thread-affine —
        // dropping from the bridge thread segfaults the module process.
        if let Ok(subs) = handle.join() {
            drop(subs);
        }
    }
    if let Some(handle) = state.persist.take() {
        let _ = handle.join();
    }
    // Final flush of whatever the debounced worker hadn't written yet.
    for (space_id, space) in state.spaces.iter_mut() {
        crate::space::persist_space(&state.spaces_dir, space_id, space);
    }
    Ok(Value::Null)
}

/// Bootstrap delivery_module's node and report readiness, asynchronously.
/// createNode → start are chained (start rejects until the node exists), and
/// every step runs off the dispatch thread, so bootstrap — which can take
/// tens of seconds — never blocks it.
///
/// "Already exists / already started" failures are treated as success so we
/// can coexist with another module (e.g. chat_module) that bootstrapped the
/// node first. The node's lifecycle should really be owned by the host — see
/// the matching TODO in logos-chat-module — until then this tolerance is the
/// least-bad option.
fn bootstrap_delivery(preset: &str, tcp_port: i64) {
    let config_json = serde_json::json!({
        "mode": "Core",
        "preset": preset,
        "tcpPort": tcp_port,
        "discv5UdpPort": tcp_port,
        "logLevel": "ERROR",
    })
    .to_string();

    crate::modules()
        .delivery_module
        .create_node_async(&config_json, move |res| match res {
            Ok(_) => start_node(),
            Err(e) if is_already(&e.to_string()) => {
                eprintln!("hashweb_module: delivery node already created ({e}); starting");
                start_node()
            }
            Err(e) => set_delivery_error(format!("delivery_module.createNode failed: {e}")),
        });
}

fn is_already(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error.contains("already") || error.contains("exist")
}

/// Bootstrap step 2 of 2: start the node and report readiness. Once online,
/// the bridge worker forwards the queued topic subscriptions (see
/// `bridge::forward_subscriptions`), each followed by its snapshot hello.
fn start_node() {
    crate::modules().delivery_module.start_async(move |res| match res {
        Ok(_) => set_delivery_state(DeliveryStateKind::Online, ""),
        Err(e) if is_already(&e.to_string()) => {
            eprintln!("hashweb_module: delivery node already started ({e})");
            set_delivery_state(DeliveryStateKind::Online, "")
        }
        Err(e) => set_delivery_error(format!("delivery_module.start failed: {e}")),
    });
}

/// Record an async-bootstrap failure: log it and reflect it in status.
pub(crate) fn set_delivery_error(detail: String) {
    eprintln!("hashweb_module: {detail}");
    set_delivery_state(DeliveryStateKind::Error, &detail);
}

/// Record + emit a delivery-state transition; no event when unchanged.
/// While manually offline, the underlying state keeps updating but the mask
/// stays what consumers see — no event escapes the mute.
pub(crate) fn set_delivery_state(next: DeliveryStateKind, detail: &str) {
    let changed = with_state(|state| {
        let changed = !state.offline && (state.delivery != next || state.detail != detail);
        state.delivery = next;
        state.detail = detail.to_string();
        Ok(changed)
    })
    .unwrap_or(false);
    if changed {
        crate::emit_delivery_state_changed(next.as_str(), detail);
    }
}

pub(crate) fn is_offline() -> bool {
    with_state(|state| Ok(state.offline)).unwrap_or(false)
}

/// True when frames should actually flow: delivery started AND not muted.
/// Every network path (publish, inbound apply, subscription forwarding,
/// anti-entropy) gates on this, so set_offline is one switch, not four.
pub(crate) fn network_active() -> bool {
    with_state(|state| Ok(!state.offline && state.delivery == DeliveryStateKind::Online))
        .unwrap_or(false)
}

/// The state string reported outward: the manual mute masks the underlying
/// delivery state (which keeps evolving for when we unmute).
pub(crate) fn reported_state() -> (String, String) {
    with_state(|state| {
        let kind = if state.offline {
            "offline".to_string()
        } else {
            state.delivery.as_str().to_string()
        };
        Ok((kind, state.detail.clone()))
    })
    .unwrap_or_else(|_| ("uninitialised".to_string(), String::new()))
}

/// `with_state` narrowed to one joined space.
pub(crate) fn with_space<R>(
    space_id: &str,
    f: impl FnOnce(&mut SpaceState) -> Result<R, String>,
) -> Result<R, String> {
    with_state(|state| {
        let space = state
            .spaces
            .get_mut(space_id)
            .ok_or_else(|| format!("space {space_id:?} not joined"))?;
        f(space)
    })
}

/// Run an authoring closure on a joined space's replica, then drain and
/// publish whatever ops it wrote — the single seam every mutating document
/// method goes through, so none can forget to broadcast its edit.
pub(crate) fn author<R>(
    space_id: &str,
    f: impl FnOnce(&mut hashseq::HashWeb) -> Result<R, String>,
) -> Result<R, String> {
    let (r, frame) = with_space(space_id, |space| {
        let r = f(&mut space.web)?;
        Ok((r, space.drain_deltas()))
    })?;
    publish_authored(space_id, frame);
    Ok(r)
}

/// Read-only access to a joined space's replica.
pub(crate) fn read<R>(
    space_id: &str,
    f: impl FnOnce(&hashseq::HashWeb) -> Result<R, String>,
) -> Result<R, String> {
    with_space(space_id, |space| f(&space.web))
}

/// Publish a locally-authored frame: local peers hear it as `frame`
/// (replays are CRDT no-ops), the network via the space's topic.
pub(crate) fn publish_authored(space_id: &str, frame: Option<Vec<u8>>) {
    if let Some(frame) = frame {
        crate::emit_frame(space_id, &frame);
        send_to_topic(space_id, frame);
    }
}

/// Best-effort publish to the space's topic: online and size-capped only.
/// Failures are logged, never surfaced — convergence tolerates lost frames
/// (the snapshot-hello exchange heals them); it must not block dispatch.
pub(crate) fn send_to_topic(space_id: &str, frame: Vec<u8>) {
    if frame.len() > MAX_DELIVERY_FRAME {
        eprintln!(
            "hashweb_module: frame for {space_id:?} too large for delivery \
             ({} > {MAX_DELIVERY_FRAME} bytes); kept local only",
            frame.len()
        );
        return;
    }
    if !network_active() {
        return;
    }
    let topic = topic_for(space_id);
    let space_id = space_id.to_string();
    crate::modules()
        .delivery_module
        .send_async(&topic, &frame, move |res| {
            if let Err(e) = res {
                eprintln!("hashweb_module: delivery_module.send({space_id}) failed: {e}");
            }
        });
}

/// Fire-and-forget presence announce: UTF-8 state JSON on the presence
/// topic. Requires a joined space (so leave_space stops the chatter) but
/// touches no replica.
pub(crate) fn announce_presence(space_id: &str, state: &str) -> Result<Value, String> {
    with_state(|s| {
        if !s.spaces.contains_key(space_id) {
            return Err(format!("space {space_id:?} not joined"));
        }
        Ok(())
    })?;
    if !network_active() {
        return Ok(Value::Null); // offline: nobody to tell, not an error
    }
    let topic = presence_topic_for(space_id);
    let space = space_id.to_string();
    crate::modules()
        .delivery_module
        .send_async(&topic, state.as_bytes(), move |res| {
            if let Err(e) = res {
                eprintln!("hashweb_module: presence send({space}) failed: {e}");
            }
        });
    Ok(Value::Null)
}

/// A presence packet heard on the wire: keep the freshest state per sid.
pub(crate) fn record_presence(space_id: &str, payload: &[u8]) {
    let Ok(state) = serde_json::from_slice::<Value>(payload) else {
        return; // not JSON: ignore quietly (ephemeral channel)
    };
    let Some(sid) = state.get("sid").and_then(Value::as_str).map(str::to_string) else {
        return;
    };
    let _ = with_state(|s| {
        s.presence
            .entry(space_id.to_string())
            .or_default()
            .insert(sid, (state, std::time::Instant::now()));
        Ok(())
    });
}

/// Live peers (pruned against PRESENCE_TTL) as a JSON array string.
pub(crate) fn presence_json(space_id: &str) -> Result<Value, String> {
    with_state(|s| {
        let now = std::time::Instant::now();
        let peers = s.presence.entry(space_id.to_string()).or_default();
        peers.retain(|_, (_, seen)| now.duration_since(*seen) < PRESENCE_TTL);
        let list: Vec<Value> = peers.values().map(|(state, _)| state.clone()).collect();
        Ok(Value::String(
            serde_json::to_string(&list).unwrap_or_else(|_| "[]".into()),
        ))
    })
}
