//! hashweb_module — a Rust Logos Module (cdylib authoring model).
//!
//! The HashWeb hub replica: sync-server (sync-server/src/main.rs) reborn as a
//! Basecamp module. It holds one `HashWeb` per joined space, persists it
//! (debounced) under the instance path, and relays the tagged wire frames
//! (ENCODING_SPEC.md: 0xDE delta, 0xAF artifact, untagged snapshot) between
//! local peer replicas (editor UIs, over the `apply_frame` method / `frame`
//! event) and the delivery network (one content topic per space).
//!
//! The module-impl C ABI (`logos_module_*` exports, the `HashwebModule` trait,
//! dispatch) is generated from `hashweb_module.lidl` by logos-lidl-gen and
//! `include!`d below from `generated/provider_gen.rs`. The contract consumers
//! call is `hashweb_module.lidl`; we implement it here.
//!
//! Thread safety: all state lives behind one mutex (see [`module`]) taken by
//! method dispatch, the delivery bridge worker, and the persist worker alike;
//! critical sections are per-frame merges. Convergence never depends on
//! ordering — every frame application is a CRDT union, so replays and races
//! are no-ops, not bugs.
//!
//! Return conventions: status-bearing methods return `result`
//! (`Ok(Value)`/`Err(message)`); `snapshot`/`resolve_artifact` return raw
//! bytes, empty on miss (bstr returns carry no error channel).

mod bridge;
mod cursor;
mod doc;
mod kb;
mod module;
mod space;

use hashseq::hash_node::Anchor;
use serde_json::Value;

// The module-impl scaffold generated from hashweb_module.lidl: the
// `HashwebModule` trait, `RustModuleContext`, `install`, dispatch, the
// `emit_*` event emitters, the typed delivery_module client, and the
// `#[no_mangle] logos_module_*` exports. Machine output — not hand-maintained
// — so it lives in its own module that opts out of lints.
mod generated {
    #![allow(warnings)]
    #![allow(clippy::all)]
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/generated/provider_gen.rs"
    ));
}
pub(crate) use generated::*;

/// Error string for the unreachable lock-poison case. The process runs under
/// `panic = "abort"`, so a panic dies before it can poison the mutex; the arm
/// exists only to satisfy the `result` return type.
pub(crate) const ERR_LOCK_POISONED: &str = "internal error: module lock poisoned";

/// The `HashwebModule` contract implementation. Stateless: all module state
/// lives in the [`module`] singleton, so every method delegates and
/// `&mut self` is unused.
#[derive(Default)]
struct HashwebModuleImpl;

impl HashwebModule for HashwebModuleImpl {
    fn init(
        &mut self,
        instance_path: String,
        delivery_preset: String,
        tcp_port: i64,
    ) -> Result<Value, String> {
        module::init(&instance_path, &delivery_preset, tcp_port)
    }

    fn shutdown(&mut self) -> Result<Value, String> {
        module::shutdown()
    }

    fn join_space(&mut self, space_id: String) -> Result<Value, String> {
        space::validate_space_id(&space_id)?;
        module::with_state(|state| {
            if !state.spaces.contains_key(&space_id) {
                let loaded = space::load_or_create(&state.spaces_dir, &space_id);
                state.spaces.insert(space_id.clone(), loaded);
            }
            // (Re)queue the topic subscriptions (proto + presence); the
            // bridge worker forwards them once delivery is online.
            // Delivery-side duplicates are benign.
            state
                .subscribe_tx
                .send(module::topic_for(&space_id))
                .map_err(|e| e.to_string())?;
            state
                .subscribe_tx
                .send(module::presence_topic_for(&space_id))
                .map_err(|e| e.to_string())
        })?;
        emit_space_joined(&space_id);
        Ok(Value::Null)
    }

    fn leave_space(&mut self, space_id: String) -> Result<Value, String> {
        space::validate_space_id(&space_id)?;
        let existed = module::with_state(|state| {
            let Some(mut left) = state.spaces.remove(&space_id) else {
                return Ok(false);
            };
            left.dirty = true; // final flush regardless of debounce state
            space::persist_space(&state.spaces_dir, &space_id, &mut left);
            state.presence.remove(&space_id);
            Ok(true)
        })?;
        if existed {
            for topic in [
                module::topic_for(&space_id),
                module::presence_topic_for(&space_id),
            ] {
                modules()
                    .delivery_module
                    .unsubscribe_async(&topic, move |res| {
                        if let Err(e) = res {
                            eprintln!("hashweb_module: delivery_module.unsubscribe failed: {e}");
                        }
                    });
            }
        }
        Ok(Value::Null)
    }

    fn announce_presence(&mut self, space_id: String, state: String) -> Result<Value, String> {
        space::validate_space_id(&space_id)?;
        module::announce_presence(&space_id, &state)
    }

    fn presence_json(&mut self, space_id: String) -> Result<Value, String> {
        space::validate_space_id(&space_id)?;
        module::presence_json(&space_id)
    }

    fn list_spaces(&mut self) -> Value {
        module::with_state(|state| {
            // Joined this run ∪ persisted on disk: the landing page's
            // rejoin list must survive restarts.
            let mut ids: std::collections::BTreeSet<String> =
                state.spaces.keys().cloned().collect();
            if let Ok(entries) = std::fs::read_dir(&state.spaces_dir) {
                for e in entries.flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if let Some(stem) = name.strip_suffix(".bin") {
                        if space::validate_space_id(stem).is_ok() {
                            ids.insert(stem.to_string());
                        }
                    }
                }
            }
            Ok(serde_json::json!(ids.iter().collect::<Vec<_>>()))
        })
        .unwrap_or_else(|_| serde_json::json!([]))
    }

    fn space_status(&mut self, space_id: String) -> Value {
        module::with_state(|state| {
            let Some(space) = state.spaces.get(&space_id) else {
                return Ok(serde_json::json!({ "error": "space not joined" }));
            };
            Ok(serde_json::json!({
                "space_id": space_id,
                "object_count": space.web.object_count(),
                "snapshot_bytes": space.snapshot().len(),
            }))
        })
        .unwrap_or_else(|e| serde_json::json!({ "error": e }))
    }

    fn apply_frame(&mut self, space_id: String, frame: Vec<u8>) -> Result<Value, String> {
        space::validate_space_id(&space_id)?;
        let outcome = module::with_state(|state| {
            let space = state
                .spaces
                .get_mut(&space_id)
                .ok_or_else(|| format!("space {space_id:?} not joined"))?;
            space::merge_frame(space, &frame)
        })?;
        // Relay to local peers — the author hears its own frame back; replays
        // are CRDT no-ops — and best-effort to the network.
        match outcome {
            space::InboundOutcome::Relay => {
                emit_frame(&space_id, &frame);
                module::send_to_topic(&space_id, frame);
            }
            space::InboundOutcome::Learned(merged) => {
                emit_frame(&space_id, &merged);
                module::send_to_topic(&space_id, merged);
            }
            // The submitting peer is strictly behind: catch every local peer
            // up (network peers didn't ask — silence quiesces the exchange).
            space::InboundOutcome::CatchUp(merged) => emit_frame(&space_id, &merged),
            space::InboundOutcome::Quiet => {}
        }
        Ok(Value::Null)
    }

    fn apply_frame_b64(&mut self, space_id: String, frame_b64: String) -> Result<Value, String> {
        // Reuse the SDK's canonical bytes codec by round-tripping through its
        // tagged form — the SDK strips padding-tolerantly, no new deps.
        let frame = logos_rust_sdk::bytes::decode(&serde_json::json!({ "_bytes": frame_b64 }))
            .ok_or_else(|| "frame_b64 is not valid base64url".to_string())?;
        self.apply_frame(space_id, frame)
    }

    fn snapshot(&mut self, space_id: String) -> Vec<u8> {
        module::with_state(|state| {
            state
                .spaces
                .get(&space_id)
                .map(|space| space.snapshot())
                .ok_or_else(|| format!("space {space_id:?} not joined"))
        })
        .unwrap_or_default()
    }

    fn snapshot_b64(&mut self, space_id: String) -> Result<Value, String> {
        let bytes = self.snapshot(space_id);
        let tagged = logos_rust_sdk::bytes::encode(&bytes);
        Ok(Value::String(
            tagged
                .get("_bytes")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
        ))
    }

    fn resolve_artifact(&mut self, space_id: String, artifact_id: String) -> Vec<u8> {
        let Some(id) = space::parse_id(&artifact_id) else {
            return Vec::new();
        };
        module::with_state(|state| {
            Ok(state
                .spaces
                .get(&space_id)
                .and_then(|space| space.web.artifact_bytes(&id).cloned())
                .unwrap_or_default())
        })
        .unwrap_or_default()
    }

    fn create_seq(&mut self, space_id: String, origin_hex: String) -> Result<Value, String> {
        space::validate_space_id(&space_id)?;
        let origin = space::parse_id(&origin_hex)
            .ok_or_else(|| format!("bad origin id {origin_hex:?}: need 64 hex chars"))?;
        let obj = module::with_state(|state| {
            let space = state
                .spaces
                .get_mut(&space_id)
                .ok_or_else(|| format!("space {space_id:?} not joined"))?;
            Ok(space.web.create_seq(origin))
        })?;
        Ok(Value::String(hex::encode(obj.0)))
    }

    fn text(&mut self, space_id: String, object_hex: String) -> Result<Value, String> {
        let obj = space::parse_id(&object_hex)
            .ok_or_else(|| format!("bad object id {object_hex:?}: need 64 hex chars"))?;
        module::with_state(|state| {
            let space = state
                .spaces
                .get(&space_id)
                .ok_or_else(|| format!("space {space_id:?} not joined"))?;
            let seq = space.web.seq(&obj).ok_or("no such seq object")?;
            Ok(Value::String(seq.iter().collect::<String>()))
        })
    }

    fn text_len(&mut self, space_id: String, object_hex: String) -> Result<Value, String> {
        let obj = space::parse_id(&object_hex)
            .ok_or_else(|| format!("bad object id {object_hex:?}: need 64 hex chars"))?;
        module::with_state(|state| {
            let space = state
                .spaces
                .get(&space_id)
                .ok_or_else(|| format!("space {space_id:?} not joined"))?;
            let seq = space.web.seq(&obj).ok_or("no such seq object")?;
            Ok(serde_json::json!(seq.len()))
        })
    }

    fn text_insert(
        &mut self,
        space_id: String,
        object_hex: String,
        idx: i64,
        text: String,
    ) -> Result<Value, String> {
        let obj = space::parse_id(&object_hex)
            .ok_or_else(|| format!("bad object id {object_hex:?}: need 64 hex chars"))?;
        // Author under the lock, publish outside it. Bounds are checked here
        // rather than trusted to the core: the process runs panic = "abort",
        // so a panicking insert would take the whole module down.
        let frame = module::with_state(|state| {
            let space = state
                .spaces
                .get_mut(&space_id)
                .ok_or_else(|| format!("space {space_id:?} not joined"))?;
            let seq = space.web.seq_mut(&obj).ok_or("no such seq object")?;
            let len = seq.len();
            if idx < 0 || idx as usize > len {
                return Err(format!("idx {idx} out of range (len {len})"));
            }
            seq.insert_batch(idx as usize, text.chars());
            Ok(space.drain_deltas())
        })?;
        module::publish_authored(&space_id, frame);
        Ok(Value::Null)
    }

    fn text_remove(
        &mut self,
        space_id: String,
        object_hex: String,
        idx: i64,
        len: i64,
    ) -> Result<Value, String> {
        let obj = space::parse_id(&object_hex)
            .ok_or_else(|| format!("bad object id {object_hex:?}: need 64 hex chars"))?;
        let frame = module::with_state(|state| {
            let space = state
                .spaces
                .get_mut(&space_id)
                .ok_or_else(|| format!("space {space_id:?} not joined"))?;
            let seq = space.web.seq_mut(&obj).ok_or("no such seq object")?;
            let seq_len = seq.len();
            if idx < 0 || len < 0 || (idx as usize) + (len as usize) > seq_len {
                return Err(format!("range {idx}+{len} out of range (len {seq_len})"));
            }
            seq.remove_batch(idx as usize, len as usize);
            Ok(space.drain_deltas())
        })?;
        module::publish_authored(&space_id, frame);
        Ok(Value::Null)
    }

    // ── structural document API (see doc.rs; ids cross as 64-hex) ──────────

    fn seq_id(&mut self, origin_hex: String) -> Result<Value, String> {
        Ok(Value::String(doc::derive_seq_id(&origin_hex)?))
    }

    fn kv_id(&mut self, origin_hex: String) -> Result<Value, String> {
        Ok(Value::String(doc::derive_kv_id(&origin_hex)?))
    }

    fn create_kv(&mut self, space_id: String, origin_hex: String) -> Result<Value, String> {
        space::validate_space_id(&space_id)?;
        let origin = doc::hex_id(&origin_hex)?;
        // create_kv authors no ops (idempotent open), so no publish needed.
        let obj = module::with_space(&space_id, |s| Ok(s.web.create_kv(origin)))?;
        Ok(Value::String(doc::id_hex(&obj)))
    }

    fn is_seq(&mut self, space_id: String, object_hex: String) -> Result<Value, String> {
        let obj = doc::hex_id(&object_hex)?;
        module::read(&space_id, |web| Ok(serde_json::json!(web.seq(&obj).is_some())))
    }

    fn is_kv(&mut self, space_id: String, object_hex: String) -> Result<Value, String> {
        let obj = doc::hex_id(&object_hex)?;
        module::read(&space_id, |web| Ok(serde_json::json!(web.kv(&obj).is_some())))
    }

    fn seq_insert_ref(
        &mut self,
        space_id: String,
        object_hex: String,
        idx: i64,
        ref_hex: String,
    ) -> Result<Value, String> {
        let obj = doc::hex_id(&object_hex)?;
        let payload = doc::hex_id(&ref_hex)?;
        if idx < 0 {
            return Err(format!("idx {idx} out of range"));
        }
        let id = module::author(&space_id, |web| {
            let seq = web.seq_mut(&obj).ok_or("no such seq object")?;
            if idx as usize > seq.len() {
                return Err(format!("idx {idx} out of range (len {})", seq.len()));
            }
            Ok(doc::id_hex(&seq.insert_value(idx as usize, payload).id()))
        })?;
        Ok(Value::String(id))
    }

    fn payload_at(
        &mut self,
        space_id: String,
        object_hex: String,
        idx: i64,
    ) -> Result<Value, String> {
        let obj = doc::hex_id(&object_hex)?;
        module::read(&space_id, |web| {
            let seq = web.seq(&obj).ok_or("no such seq object")?;
            let hex = if idx < 0 {
                String::new()
            } else {
                seq.id_at(idx as usize)
                    .and_then(|id| seq.payload_of(&id))
                    .map(|p| doc::id_hex(&p))
                    .unwrap_or_default()
            };
            Ok(Value::String(hex))
        })
    }

    fn seq_id_at(
        &mut self,
        space_id: String,
        object_hex: String,
        idx: i64,
    ) -> Result<Value, String> {
        let obj = doc::hex_id(&object_hex)?;
        module::read(&space_id, |web| {
            let seq = web.seq(&obj).ok_or("no such seq object")?;
            let hex = if idx < 0 {
                String::new()
            } else {
                seq.id_at(idx as usize).map(|id| doc::id_hex(&id)).unwrap_or_default()
            };
            Ok(Value::String(hex))
        })
    }

    fn seq_position_of(
        &mut self,
        space_id: String,
        object_hex: String,
        id_hex: String,
    ) -> Result<Value, String> {
        let obj = doc::hex_id(&object_hex)?;
        let elem = doc::hex_id(&id_hex)?;
        module::read(&space_id, |web| {
            let seq = web.seq(&obj).ok_or("no such seq object")?;
            Ok(serde_json::json!(seq.position_of(&elem).map(|p| p as i64).unwrap_or(-1)))
        })
    }

    fn seq_move(
        &mut self,
        space_id: String,
        object_hex: String,
        from: i64,
        to_slot: i64,
    ) -> Result<Value, String> {
        let obj = doc::hex_id(&object_hex)?;
        if from < 0 || to_slot < 0 {
            return Err("move index out of range".to_string());
        }
        module::author(&space_id, |web| {
            let seq = web.seq_mut(&obj).ok_or("no such seq object")?;
            let (from, to_slot, len) = (from as usize, to_slot as usize, seq.len());
            if from >= len || to_slot > len {
                return Err(format!("move {from}->{to_slot} out of bounds (len {len})"));
            }
            let target = seq.id_at(from).expect("from < len");
            let to = if to_slot == len {
                Anchor::After(seq.id_at(len - 1).expect("len > 0"))
            } else {
                Anchor::Before(seq.id_at(to_slot).expect("to_slot < len"))
            };
            if *to.id() != target {
                seq.move_element(target, to);
            }
            Ok(Value::Null)
        })
    }

    fn place_at(
        &mut self,
        space_id: String,
        object_hex: String,
        placed_at_hex: String,
    ) -> Result<Value, String> {
        let obj = doc::hex_id(&object_hex)?;
        let placed_at = doc::hex_id(&placed_at_hex)?;
        let id = module::author(&space_id, |web| {
            if let Some(seq) = web.seq_mut(&obj) {
                return Ok(doc::id_hex(&seq.place(placed_at).id()));
            }
            if let Some(kv) = web.kv_mut(&obj) {
                return Ok(doc::id_hex(&kv.place(placed_at).id()));
            }
            Err("no such object".to_string())
        })?;
        Ok(Value::String(id))
    }

    fn placement_of(&mut self, space_id: String, object_hex: String) -> Result<Value, String> {
        let obj = doc::hex_id(&object_hex)?;
        module::read(&space_id, |web| Ok(Value::String(doc::placement_json(web, &obj)?)))
    }

    fn tombstone_id(&mut self) -> Result<Value, String> {
        Ok(Value::String(doc::tombstone_hex()))
    }

    fn put_string(
        &mut self,
        space_id: String,
        object_hex: String,
        key: String,
        value: String,
    ) -> Result<Value, String> {
        let obj = doc::hex_id(&object_hex)?;
        let id = module::author(&space_id, |web| {
            let k = hashseq::value::Value::String(key);
            let v = hashseq::value::Value::String(value);
            web.provide_value(&k);
            web.provide_value(&v);
            let kv = web.kv_mut(&obj).ok_or("no such kv object")?;
            Ok(doc::id_hex(&kv.put(k, v).id()))
        })?;
        Ok(Value::String(id))
    }

    fn put_ref(
        &mut self,
        space_id: String,
        object_hex: String,
        key: String,
        ref_hex: String,
    ) -> Result<Value, String> {
        let obj = doc::hex_id(&object_hex)?;
        let vid = doc::hex_id(&ref_hex)?;
        let id = module::author(&space_id, |web| {
            let k = hashseq::value::Value::String(key);
            web.provide_value(&k);
            let kv = web.kv_mut(&obj).ok_or("no such kv object")?;
            let key_id = kv.provide_value(&k);
            Ok(doc::id_hex(&kv.put_ids(key_id, vid).id()))
        })?;
        Ok(Value::String(id))
    }

    fn del_key(
        &mut self,
        space_id: String,
        object_hex: String,
        key: String,
    ) -> Result<Value, String> {
        let obj = doc::hex_id(&object_hex)?;
        module::author(&space_id, |web| {
            let kv = web.kv_mut(&obj).ok_or("no such kv object")?;
            kv.del(hashseq::value::Value::String(key));
            Ok(Value::Null)
        })
    }

    fn read_key(
        &mut self,
        space_id: String,
        object_hex: String,
        key: String,
    ) -> Result<Value, String> {
        let obj = doc::hex_id(&object_hex)?;
        module::read(&space_id, |web| Ok(Value::String(doc::read_key_json(web, &obj, &key)?)))
    }

    fn keys(&mut self, space_id: String, object_hex: String) -> Result<Value, String> {
        let obj = doc::hex_id(&object_hex)?;
        module::read(&space_id, |web| Ok(Value::String(doc::keys_json(web, &obj)?)))
    }

    fn kv_objects(&mut self, space_id: String) -> Result<Value, String> {
        module::read(&space_id, |web| Ok(Value::String(doc::kv_objects_json(web))))
    }

    // ── kb composed reads (see kb.rs) ───────────────────────────────────────

    fn kb_page_tree(&mut self, space_id: String) -> Result<Value, String> {
        module::read(&space_id, |web| {
            Ok(Value::String(kb::page_tree_json(web, &kb::ws_obj())))
        })
    }

    fn kb_page_blocks(&mut self, space_id: String, page_obj: String) -> Result<Value, String> {
        let obj = doc::hex_id(&page_obj)?;
        module::read(&space_id, |web| Ok(Value::String(kb::page_blocks_json(web, &obj)?)))
    }

    fn kb_container_mark(&mut self) -> Result<Value, String> {
        Ok(Value::String(doc::id_hex(&kb::container_mark_id())))
    }

    fn kb_comments(&mut self, space_id: String, page_obj: String) -> Result<Value, String> {
        let obj = doc::hex_id(&page_obj)?;
        module::read(&space_id, |web| Ok(Value::String(kb::comments_json(web, &obj)?)))
    }

    // ── marks (formatting as ops; MARKS.md) ────────────────────────────────

    fn mark_range(
        &mut self,
        space_id: String,
        object_hex: String,
        start: i64,
        end: i64,
        kind: String,
        value: String,
    ) -> Result<Value, String> {
        let obj = doc::hex_id(&object_hex)?;
        let id = module::author(&space_id, |web| {
            let kind_id = web.provide_value(&hashseq::value::Value::String(kind));
            let value_id = web.provide_value(&hashseq::value::Value::String(value));
            let seq = web.seq_mut(&obj).ok_or("no such seq object")?;
            let (s, e) = doc::anchor_range(seq, start, end)?;
            Ok(doc::id_hex(&seq.mark_range(s, e, kind_id, value_id).id()))
        })?;
        Ok(Value::String(id))
    }

    fn mark_range_closed(
        &mut self,
        space_id: String,
        object_hex: String,
        start: i64,
        end: i64,
        kind: String,
        value: String,
    ) -> Result<Value, String> {
        let obj = doc::hex_id(&object_hex)?;
        let id = module::author(&space_id, |web| {
            let kind_id = web.provide_value(&hashseq::value::Value::String(kind));
            let value_id = web.provide_value(&hashseq::value::Value::String(value));
            let seq = web.seq_mut(&obj).ok_or("no such seq object")?;
            let (s, e) = doc::anchor_range_closed(seq, start, end)?;
            Ok(doc::id_hex(&seq.mark_range(s, e, kind_id, value_id).id()))
        })?;
        Ok(Value::String(id))
    }

    fn unmark_range(
        &mut self,
        space_id: String,
        object_hex: String,
        start: i64,
        end: i64,
        kind: String,
    ) -> Result<Value, String> {
        let obj = doc::hex_id(&object_hex)?;
        let id = module::author(&space_id, |web| {
            let kind_id = web.provide_value(&hashseq::value::Value::String(kind));
            let seq = web.seq_mut(&obj).ok_or("no such seq object")?;
            let (s, e) = doc::anchor_range(seq, start, end)?;
            Ok(doc::id_hex(&seq.unmark_range(s, e, kind_id).id()))
        })?;
        Ok(Value::String(id))
    }

    fn marked_spans(&mut self, space_id: String, object_hex: String) -> Result<Value, String> {
        let obj = doc::hex_id(&object_hex)?;
        module::read(&space_id, |web| {
            Ok(Value::String(doc::marked_spans_json(web, &obj)?))
        })
    }

    // ── artifacts (authoring; resolve_artifact is the GET) ─────────────────

    fn provide_bytes(&mut self, space_id: String, bytes: Vec<u8>) -> Result<Value, String> {
        space::validate_space_id(&space_id)?;
        // Store + build the 0xAF frame under the lock, publish outside it —
        // same discipline as text_insert. Dedupe means replays are no-ops,
        // but the frame is re-broadcast so late peers can hear it.
        let (id_hex, frame) = module::with_space(&space_id, |space| {
            let id = space.web.provide_value(&hashseq::value::Value::Bytes(bytes));
            let canonical = space
                .web
                .artifact_bytes(&id)
                .cloned()
                .ok_or("artifact bytes vanished after provide")?;
            space.dirty = true;
            let mut frame = Vec::with_capacity(1 + canonical.len());
            frame.push(hashseq::encoding::ARTIFACT_TAG);
            frame.extend_from_slice(&canonical);
            Ok((hex::encode(id.0), frame))
        })?;
        module::publish_authored(&space_id, Some(frame));
        Ok(Value::String(id_hex))
    }

    fn provide_bytes_b64(&mut self, space_id: String, bytes_b64: String) -> Result<Value, String> {
        let bytes = logos_rust_sdk::bytes::decode(&serde_json::json!({ "_bytes": bytes_b64 }))
            .ok_or_else(|| "bytes_b64 is not valid base64url".to_string())?;
        self.provide_bytes(space_id, bytes)
    }

    fn resolve_bytes(&mut self, space_id: String, artifact_id: String) -> Vec<u8> {
        let Some(id) = space::parse_id(&artifact_id) else {
            return Vec::new();
        };
        module::with_state(|state| {
            Ok(state
                .spaces
                .get(&space_id)
                .and_then(|space| match space.web.resolve(&id) {
                    Some(hashseq::value::Value::Bytes(b)) => Some(b),
                    _ => None,
                })
                .unwrap_or_default())
        })
        .unwrap_or_default()
    }

    fn resolve_bytes_b64(&mut self, space_id: String, artifact_id: String) -> Result<Value, String> {
        let bytes = self.resolve_bytes(space_id, artifact_id);
        // The SDK's canonical codec emits {"_bytes": <unpadded base64url>}.
        let tagged = logos_rust_sdk::bytes::encode(&bytes);
        let b64 = tagged
            .get("_bytes")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        Ok(Value::String(b64))
    }

    fn cursor_create(
        &mut self,
        space_id: String,
        object_hex: String,
        idx: i64,
    ) -> Result<Value, String> {
        space::validate_space_id(&space_id)?;
        let obj = space::parse_id(&object_hex)
            .ok_or_else(|| format!("bad object id {object_hex:?}: need 64 hex chars"))?;
        if idx < 0 {
            return Err(format!("idx {idx} out of range"));
        }
        module::with_space(&space_id, |space| {
            let seq = space.web.seq(&obj).ok_or("no such seq object")?;
            let cur = cursor::HubCursor::at(seq, obj, idx as usize)?;
            let cid = space.next_cursor_id;
            space.next_cursor_id += 1;
            space.cursors.insert(cid, cur);
            Ok(serde_json::json!(cid))
        })
    }

    fn cursor_pos(&mut self, space_id: String, cursor_id: i64) -> Result<Value, String> {
        module::with_space(&space_id, |space| {
            let cur = space
                .cursors
                .get_mut(&cursor_id)
                .ok_or_else(|| format!("no cursor {cursor_id}"))?;
            let seq = space.web.seq(&cur.obj).ok_or("no such seq object")?;
            Ok(serde_json::json!(cur.pos(seq)))
        })
    }

    fn cursor_move(&mut self, space_id: String, cursor_id: i64, idx: i64) -> Result<Value, String> {
        if idx < 0 {
            return Err(format!("idx {idx} out of range"));
        }
        module::with_space(&space_id, |space| {
            let cur = space
                .cursors
                .get_mut(&cursor_id)
                .ok_or_else(|| format!("no cursor {cursor_id}"))?;
            let seq = space.web.seq(&cur.obj).ok_or("no such seq object")?;
            cur.move_to(seq, idx as usize)?;
            Ok(Value::Null)
        })
    }

    fn cursor_insert(
        &mut self,
        space_id: String,
        cursor_id: i64,
        text: String,
    ) -> Result<Value, String> {
        let frame = module::with_space(&space_id, |space| {
            let cur = space
                .cursors
                .get_mut(&cursor_id)
                .ok_or_else(|| format!("no cursor {cursor_id}"))?;
            let seq = space.web.seq_mut(&cur.obj).ok_or("no such seq object")?;
            cur.insert(seq, &text);
            Ok(space.drain_deltas())
        })?;
        module::publish_authored(&space_id, frame);
        Ok(Value::Null)
    }

    fn cursor_backspace(
        &mut self,
        space_id: String,
        cursor_id: i64,
        n: i64,
    ) -> Result<Value, String> {
        if n < 0 {
            return Err(format!("n {n} out of range"));
        }
        let frame = module::with_space(&space_id, |space| {
            let cur = space
                .cursors
                .get_mut(&cursor_id)
                .ok_or_else(|| format!("no cursor {cursor_id}"))?;
            let seq = space.web.seq_mut(&cur.obj).ok_or("no such seq object")?;
            cur.backspace(seq, n as usize);
            Ok(space.drain_deltas())
        })?;
        module::publish_authored(&space_id, frame);
        Ok(Value::Null)
    }

    fn cursor_delete(&mut self, space_id: String, cursor_id: i64, n: i64) -> Result<Value, String> {
        if n < 0 {
            return Err(format!("n {n} out of range"));
        }
        let frame = module::with_space(&space_id, |space| {
            let cur = space
                .cursors
                .get_mut(&cursor_id)
                .ok_or_else(|| format!("no cursor {cursor_id}"))?;
            let seq = space.web.seq_mut(&cur.obj).ok_or("no such seq object")?;
            cur.delete(seq, n as usize);
            Ok(space.drain_deltas())
        })?;
        module::publish_authored(&space_id, frame);
        Ok(Value::Null)
    }

    fn cursor_drop(&mut self, space_id: String, cursor_id: i64) -> Result<Value, String> {
        // Idempotent: dropping an unknown cursor is a no-op, so UIs can
        // fire-and-forget on teardown.
        module::with_space(&space_id, |space| {
            space.cursors.remove(&cursor_id);
            Ok(Value::Null)
        })
    }

    fn set_offline(&mut self, offline: bool) -> Result<Value, String> {
        let flipped = module::with_state(|state| {
            let flipped = state.offline != offline;
            state.offline = offline;
            Ok(flipped)
        })?;
        if flipped {
            let (state, detail) = module::reported_state();
            emit_delivery_state_changed(&state, &detail);
            if !offline {
                // Reconnect heals NOW: push our offline edits out as snapshot
                // hellos (peers behind us catch up; peers ahead answer with
                // their own catch-up broadcasts).
                bridge::anti_entropy_hellos();
            }
        }
        Ok(serde_json::json!(offline))
    }

    fn status(&mut self) -> Value {
        let (delivery_state, detail) = module::reported_state();
        module::with_state(|state| {
            Ok(serde_json::json!({
                "delivery_state": delivery_state,
                "detail": detail,
                "space_count": state.spaces.len(),
            }))
        })
        .unwrap_or_else(|_| {
            serde_json::json!({
                "delivery_state": "uninitialised",
                "detail": "",
                "space_count": 0,
            })
        })
    }
}

/// Install hook resolved by the generated scaffold (invoked lazily on first
/// dispatch); wires `HashwebModuleImpl` as the module implementation.
#[no_mangle]
pub extern "Rust" fn logos_module_install() {
    install::<HashwebModuleImpl>();
}
