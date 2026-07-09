//! The delivery bridge worker: drains delivery_module's events into the hub
//! replicas and forwards queued topic subscriptions once the node is online.
//! Modeled on logos-chat-module's inbound bridge, including its online-gating
//! and connectivity-transition rules.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use logos_rust_sdk::{EventData, EventSubscription};

use crate::delivery_module::DeliveryModuleClient;
use crate::module::{self, DeliveryStateKind};
use crate::space::{self, InboundOutcome};

const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Anti-entropy: re-broadcast each joined space's snapshot hello on this
/// cadence. Pubsub publishes are fire-and-forget — a frame sent before the
/// relay mesh formed (or dropped anywhere) is gone, and deltas are sent
/// exactly once — so the periodic hello is what heals losses: the quiesce
/// rule keeps it silent-by-byte-equality once everyone has converged.
const HELLO_INTERVAL_TICKS: u32 = 400; // 400 × 50ms = every 20s

/// The worker returns the event subscriptions it polled so the caller can
/// drop them on the thread that CREATED them (the dispatch thread):
/// `EventSubscription::drop` runs `lp_unsubscribe`, which tears down Qt-side
/// socket machinery with thread affinity — dropping from the bridge thread
/// segfaults the module process on shutdown.
pub(crate) type BridgeHandle = JoinHandle<(EventSubscription, Option<EventSubscription>)>;

pub(crate) fn spawn(
    stop: Arc<AtomicBool>,
    messages: EventSubscription,
    conn: Option<EventSubscription>,
    subscribe_rx: Receiver<String>,
) -> BridgeHandle {
    thread::Builder::new()
        .name("hashweb-bridge".into())
        .spawn(move || run(stop, messages, conn, subscribe_rx))
        .expect("failed to spawn bridge thread")
}

fn run(
    stop: Arc<AtomicBool>,
    messages: EventSubscription,
    conn: Option<EventSubscription>,
    subscribe_rx: Receiver<String>,
) -> (EventSubscription, Option<EventSubscription>) {
    // On Disconnected the subscription stops being polled but is RETAINED —
    // it still has to travel back for its dispatch-thread drop.
    let mut conn_live = conn.is_some();
    let mut ticks = 0u32;
    while !stop.load(Ordering::Relaxed) {
        match messages.receiver().recv_timeout(POLL_INTERVAL) {
            Ok(evt) => handle_message(&evt),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        ticks += 1;
        if ticks >= HELLO_INTERVAL_TICKS {
            ticks = 0;
            anti_entropy_hellos();
        }

        if conn_live {
            let events = conn.as_ref().expect("conn_live implies conn");
            loop {
                match events.receiver().try_recv() {
                    Ok(evt) => {
                        if let Some(state) =
                            DeliveryModuleClient::decode_connection_state_changed(&evt)
                        {
                            handle_connection_state(&state.status);
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        conn_live = false;
                        break;
                    }
                }
            }
        }

        forward_subscriptions(&subscribe_rx);
    }
    (messages, conn)
}

/// An inbound frame from the network: merge it into the space's replica,
/// relay to local peers, and answer snapshot exchanges per the quiesce rule.
/// libp2p delivers every message in the shard regardless of subscribed topic,
/// so non-hashweb traffic and spaces we haven't joined are dropped here.
fn handle_message(evt: &EventData) {
    // Manual mute: the network doesn't exist while offline (set_offline).
    if module::is_offline() {
        return;
    }
    let Some(msg) = DeliveryModuleClient::decode_message_received(evt) else {
        eprintln!("hashweb_module inbound: messageReceived payload missing or malformed");
        return;
    };
    // Presence packets are ephemeral editor state, not frames: record and
    // stop before the CRDT path ever sees them.
    if let Some(space_id) = module::presence_space_of_topic(&msg.content_topic) {
        module::record_presence(space_id, &msg.payload);
        return;
    }
    let Some(space_id) = module::space_of_topic(&msg.content_topic) else {
        return;
    };
    let space_id = space_id.to_string();

    let outcome = module::with_state(|state| {
        let Some(space) = state.spaces.get_mut(&space_id) else {
            return Ok(None); // not joined here
        };
        space::merge_frame(space, &msg.payload).map(Some)
    });

    match outcome {
        Ok(Some(InboundOutcome::Relay)) => crate::emit_frame(&space_id, &msg.payload),
        Ok(Some(InboundOutcome::Learned(merged))) => {
            crate::emit_frame(&space_id, &merged);
            module::send_to_topic(&space_id, merged);
        }
        Ok(Some(InboundOutcome::CatchUp(merged))) => module::send_to_topic(&space_id, merged),
        Ok(Some(InboundOutcome::Quiet)) | Ok(None) => {}
        Err(e) => eprintln!("hashweb_module inbound: frame for {space_id:?} rejected: {e}"),
    }
}

/// Forward queued topic subscriptions to delivery_module, but only once its
/// node is online (`subscribe` rejects until the node is started — requests
/// queued by join_space wait in the channel until then). Each successful
/// subscribe is followed by that space's snapshot hello: two hubs with
/// divergent history converge through the snapshot exchange (deltas alone
/// only cover the future), and an EMPTY hello is the pull — peers answer a
/// behind-us snapshot with a catch-up broadcast.
fn forward_subscriptions(subscribe_rx: &Receiver<String>) {
    if !module::network_active() {
        return;
    }
    while let Ok(topic) = subscribe_rx.try_recv() {
        // Proto topics answer their subscribe with the snapshot hello;
        // presence topics just subscribe (nothing to converge).
        let hello_space = module::space_of_topic(&topic).map(str::to_string);
        if hello_space.is_none() && module::presence_space_of_topic(&topic).is_none() {
            continue;
        }
        crate::modules()
            .delivery_module
            .subscribe_async(&topic, move |res| match res {
                Ok(_) => {
                    if let Some(space_id) = &hello_space {
                        hello(space_id);
                    }
                }
                Err(e) => eprintln!("hashweb_module: delivery_module.subscribe failed: {e}"),
            });
    }
}

/// Re-hello every joined space (see HELLO_INTERVAL_TICKS; also called by
/// set_offline(false) so a reconnect heals immediately instead of waiting a
/// tick). Snapshots are collected under the lock, sent outside it.
pub(crate) fn anti_entropy_hellos() {
    if !module::network_active() {
        return;
    }
    let snapshots = module::with_state(|state| {
        Ok(state
            .spaces
            .iter()
            .map(|(id, space)| (id.clone(), space.snapshot()))
            .collect::<Vec<_>>())
    })
    .unwrap_or_default();
    for (space_id, snapshot) in snapshots {
        module::send_to_topic(&space_id, snapshot);
    }
}

/// Broadcast the space's ops snapshot on its topic.
fn hello(space_id: &str) {
    let snapshot = module::with_state(|state| {
        Ok(state.spaces.get(space_id).map(|space| space.snapshot()))
    })
    .ok()
    .flatten();
    if let Some(snapshot) = snapshot {
        module::send_to_topic(space_id, snapshot);
    }
}

fn handle_connection_state(status: &str) {
    let current = module::with_state(|state| Ok(state.delivery)).ok();
    if let Some(next) = current.and_then(|current| connection_transition(current, status)) {
        module::set_delivery_state(next, "");
    }
}

/// The delivery state to move to for an upstream connectivity `status`, or
/// `None` to ignore the event. While still `Initialising`, connectivity is
/// ignored: delivery reports `Connected` mid-bootstrap, well before the
/// transport can service a call, so readiness gates on the start handshake
/// (module::bootstrap_delivery) — not on this event. Once started,
/// connectivity drives online/offline for reconnect handling. Unknown
/// statuses map to `Error` so a degraded state isn't reported as healthy.
fn connection_transition(current: DeliveryStateKind, status: &str) -> Option<DeliveryStateKind> {
    if current == DeliveryStateKind::Initialising {
        return None;
    }
    Some(match status {
        "Connected" | "PartiallyConnected" => DeliveryStateKind::Online,
        _ => DeliveryStateKind::Error,
    })
}
