//! Per-space state: the replica, its persistence, and frame application — a
//! port of sync-server's relay semantics (sync-server/src/main.rs) onto
//! module soil. Disk gets the FULL encoding (artifacts included — the state
//! file is the artifact store); the wire carries ops-only snapshots.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use hashseq::encoding::{
    apply_delta, decode_hashweb, encode_hashweb, encode_hashweb_ops, ARTIFACT_TAG, DELTA_TAG,
};
use hashseq::{HashWeb, Id};

pub(crate) struct SpaceState {
    pub web: HashWeb,
    /// Ops or artifacts landed since the state file was last written; cleared
    /// by the debounced persist worker.
    pub dirty: bool,
    /// Hub-held caret state (see cursor.rs). Replica-local, never encoded:
    /// cursors die with leave_space/shutdown.
    pub cursors: std::collections::HashMap<i64, crate::cursor::HubCursor>,
    pub next_cursor_id: i64,
}

impl SpaceState {
    /// The ops-only wire snapshot (hello / bootstrap / quiesce compare).
    pub(crate) fn snapshot(&self) -> Vec<u8> {
        encode_hashweb_ops(&self.web)
    }

    /// Drain locally-authored ops into one 0xDE delta frame; None when
    /// nothing was authored since the last drain. (Inbound applies never
    /// land in outboxes — only the hub's own document-API edits do.)
    pub(crate) fn drain_deltas(&mut self) -> Option<Vec<u8>> {
        let groups = self.web.take_deltas();
        if groups.is_empty() {
            None
        } else {
            self.dirty = true;
            Some(hashseq::encoding::encode_delta(&groups))
        }
    }
}

/// Space ids become file names and topic segments; keep them boring.
pub(crate) fn validate_space_id(space_id: &str) -> Result<(), String> {
    let ok = !space_id.is_empty()
        && space_id.len() <= 64
        && !space_id.starts_with('.')
        && space_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "bad space id {space_id:?}: use [A-Za-z0-9._-], max 64 chars, no leading dot"
        ))
    }
}

/// A 32-byte id from its 64-hex wire form.
pub(crate) fn parse_id(hex_id: &str) -> Option<Id> {
    let raw = hex::decode(hex_id).ok()?;
    let bytes: [u8; 32] = raw.try_into().ok()?;
    Some(Id(bytes))
}

fn state_path(dir: &Path, space_id: &str) -> PathBuf {
    dir.join(format!("{space_id}.bin"))
}

pub(crate) fn load_or_create(dir: &Path, space_id: &str) -> SpaceState {
    let path = state_path(dir, space_id);
    let mut web = match std::fs::read(&path) {
        Ok(bytes) => match decode_hashweb(&bytes) {
            Ok(web) => {
                eprintln!(
                    "hashweb_module: loaded space {space_id:?}: {} bytes, {} objects",
                    bytes.len(),
                    web.object_count()
                );
                web
            }
            Err(e) => {
                eprintln!(
                    "hashweb_module: state file {} undecodable ({e:?}); starting empty",
                    path.display()
                );
                HashWeb::new()
            }
        },
        Err(_) => HashWeb::new(),
    };
    // The hub authors ops through the document API; outboxes capture them
    // for delta broadcast. Idempotent, and retrofits objects loaded from
    // disk. Inbound (applied) ops never enter outboxes.
    web.enable_outbox();
    SpaceState {
        web,
        dirty: false,
        cursors: std::collections::HashMap::new(),
        next_cursor_id: 1,
    }
}

/// Atomic (tmp + rename) write of the full encoding; no-op unless dirty.
pub(crate) fn persist_space(dir: &Path, space_id: &str, space: &mut SpaceState) {
    if !space.dirty {
        return;
    }
    let bytes = encode_hashweb(&space.web);
    let path = state_path(dir, space_id);
    let tmp = path.with_extension("tmp");
    if let Err(e) = std::fs::write(&tmp, &bytes) {
        eprintln!("hashweb_module: persist {} failed: {e}", path.display());
        return;
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        eprintln!("hashweb_module: persist rename {} failed: {e}", path.display());
        return;
    }
    space.dirty = false;
}

const PERSIST_TICK: Duration = Duration::from_millis(200);
const PERSIST_EVERY: u32 = 15; // 15 × 200ms = every 3s, like sync-server

/// Debounced persistence: frames mark spaces dirty; this worker folds them
/// into the state files at most every few seconds. Short sleep ticks keep
/// shutdown's join prompt.
pub(crate) fn spawn_persist(stop: Arc<AtomicBool>) -> JoinHandle<()> {
    thread::Builder::new()
        .name("hashweb-persist".into())
        .spawn(move || {
            let mut ticks = 0u32;
            while !stop.load(Ordering::Relaxed) {
                thread::sleep(PERSIST_TICK);
                ticks += 1;
                if ticks < PERSIST_EVERY {
                    continue;
                }
                ticks = 0;
                // Errs only before init / after shutdown — skip the tick.
                let _ = crate::module::with_state(|state| {
                    let dir = state.spaces_dir.clone();
                    for (space_id, space) in state.spaces.iter_mut() {
                        persist_space(&dir, space_id, space);
                    }
                    Ok(())
                });
            }
        })
        .expect("failed to spawn persist thread")
}

/// What the hub should do after merging an inbound frame — sync-server's
/// per-client reply logic, ported to broadcast form. All snapshot comparisons
/// happen in ops-encoding space; "equal op sets ⟺ identical snapshots" makes
/// byte equality the convergence test, so exchanges provably quiesce.
pub(crate) enum InboundOutcome {
    /// Delta/artifact merged: relay the raw frame onward.
    Relay,
    /// Snapshot merged and it taught us something: relay the carried merged
    /// snapshot locally AND broadcast it (everyone should hear the new state).
    Learned(Vec<u8>),
    /// Snapshot merged, nothing new here, sender is strictly behind: answer
    /// with our merged snapshot to catch them up.
    CatchUp(Vec<u8>),
    /// Converged — silence ends the exchange.
    Quiet,
}

pub(crate) fn merge_frame(space: &mut SpaceState, frame: &[u8]) -> Result<InboundOutcome, String> {
    match frame.first() {
        // Steady state: a delta of authored ops. Apply (opens unknown objects
        // from kind+origin, idempotent) and relay the raw bytes — no re-encode.
        Some(&DELTA_TAG) => match apply_delta(&mut space.web, frame) {
            Ok(_) => {
                space.dirty = true;
                Ok(InboundOutcome::Relay)
            }
            Err(e) => Err(format!("bad delta ({} bytes): {e:?}", frame.len())),
        },
        // An artifact travels once, at upload: store + relay.
        Some(&ARTIFACT_TAG) => {
            space.web.provide_artifact_bytes(frame[1..].to_vec());
            space.dirty = true;
            Ok(InboundOutcome::Relay)
        }
        // Anything else: a snapshot (hello / resync). Merge and quiesce.
        Some(_) => {
            let theirs = decode_hashweb(frame)
                .map_err(|e| format!("undecodable snapshot ({} bytes): {e:?}", frame.len()))?;
            let theirs_ops = encode_hashweb_ops(&theirs);
            let before = space.snapshot();
            space.web.merge(theirs);
            let merged = space.snapshot();
            if merged != before {
                space.dirty = true;
                Ok(InboundOutcome::Learned(merged))
            } else if theirs_ops != merged {
                Ok(InboundOutcome::CatchUp(merged))
            } else {
                Ok(InboundOutcome::Quiet)
            }
        }
        None => Err("empty frame".to_string()),
    }
}
