//! Structural document API helpers: id parsing, and the JSON read shapes
//! (placement / read_key / keys / kv_objects / marked_spans) ported 1:1 from
//! src/wasm.rs so the QML editor sees exactly what the web editor sees.

use hashseq::hash_node::Anchor;
use hashseq::hashweb::HashWeb;
use hashseq::value::{object_id, Value, KIND_KV, KIND_SEQ, TOMBSTONE};
use hashseq::{HashSeq, Id};

pub(crate) fn hex_id(hex: &str) -> Result<Id, String> {
    let raw = hex::decode(hex).map_err(|_| format!("bad id {hex:?}: not hex"))?;
    let bytes: [u8; 32] = raw
        .try_into()
        .map_err(|_| format!("bad id {hex:?}: need 32 bytes"))?;
    Ok(Id(bytes))
}

pub(crate) fn id_hex(id: &Id) -> String {
    hex::encode(id.0)
}

pub(crate) fn derive_seq_id(origin_hex: &str) -> Result<String, String> {
    Ok(id_hex(&object_id(KIND_SEQ, &hex_id(origin_hex)?)))
}

pub(crate) fn derive_kv_id(origin_hex: &str) -> Result<String, String> {
    Ok(id_hex(&object_id(KIND_KV, &hex_id(origin_hex)?)))
}

pub(crate) fn tombstone_hex() -> String {
    id_hex(&TOMBSTONE)
}

/// Anchors for a visible range `[start, end)`: expanding ends
/// (`Before(next)`), with the document tail falling back to `After(last)`.
pub(crate) fn anchor_range(seq: &HashSeq, start: i64, end: i64) -> Result<(Anchor, Anchor), String> {
    let (start, end) = range_bounds(seq, start, end)?;
    let s = Anchor::Before(seq.id_at(start).expect("start < len"));
    let e = if end < seq.len() {
        Anchor::Before(seq.id_at(end).expect("end < len"))
    } else {
        Anchor::After(seq.id_at(end - 1).expect("end-1 < len"))
    };
    Ok((s, e))
}

/// Anchors for a CLOSED range: end = `After(last covered)`, so text typed
/// right after the region deterministically lands outside it.
pub(crate) fn anchor_range_closed(
    seq: &HashSeq,
    start: i64,
    end: i64,
) -> Result<(Anchor, Anchor), String> {
    let (start, end) = range_bounds(seq, start, end)?;
    let s = Anchor::Before(seq.id_at(start).expect("start < len"));
    let e = Anchor::After(seq.id_at(end - 1).expect("end-1 < len"));
    Ok((s, e))
}

fn range_bounds(seq: &HashSeq, start: i64, end: i64) -> Result<(usize, usize), String> {
    if start < 0 || start >= end || end as usize > seq.len() {
        return Err(format!(
            "mark range {start}..{end} out of bounds (len {})",
            seq.len()
        ));
    }
    Ok((start as usize, end as usize))
}

/// The rendered document as coalesced marked spans (wasm markedSpans 1:1):
/// [{"text":s,"marks":[{"kind":s,"values":[s...]}]}].
pub(crate) fn marked_spans_json(web: &HashWeb, obj: &Id) -> Result<String, String> {
    let seq = web.seq(obj).ok_or("no such seq object")?;
    let resolve_str = |id: &Id| match web.resolve(id) {
        Some(Value::String(s)) => s,
        Some(other) => format!("{other:?}"),
        None => id_hex(id),
    };
    let spans: Vec<serde_json::Value> = seq
        .marked_spans()
        .iter()
        .map(|(text, set)| {
            let marks: Vec<serde_json::Value> = set
                .iter()
                .filter_map(|(kind, lives)| {
                    let values: Vec<String> = lives
                        .iter()
                        .filter(|(_, v)| *v != *TOMBSTONE)
                        .map(|(_, v)| resolve_str(v))
                        .collect();
                    if values.is_empty() {
                        return None; // fully unmarked
                    }
                    Some(serde_json::json!({
                        "kind": resolve_str(kind),
                        "values": values,
                    }))
                })
                .collect();
            serde_json::json!({ "text": text, "marks": marks })
        })
        .collect();
    Ok(serde_json::Value::Array(spans).to_string())
}

/// PLACEMENT_SPEC read: {"empty","conflicted","heads":[hex],"chain":[hex]}.
pub(crate) fn placement_json(web: &HashWeb, obj: &Id) -> Result<String, String> {
    let reg = if let Some(seq) = web.seq(obj) {
        seq.placement().clone()
    } else if let Some(kv) = web.kv(obj) {
        kv.placement().clone()
    } else {
        return Err("no such object".to_string());
    };
    Ok(serde_json::json!({
        "empty": reg.is_empty(),
        "conflicted": reg.conflicted(),
        "heads": reg.heads().iter().map(id_hex).collect::<Vec<_>>(),
        "chain": reg.chain().iter().map(id_hex).collect::<Vec<_>>(),
    })
    .to_string())
}

/// MVR key read: {"kind":absent|one|conflict,"values":[{type,...}]}.
pub(crate) fn read_key_json(web: &HashWeb, obj: &Id, key: &str) -> Result<String, String> {
    let kv = web.kv(obj).ok_or("no such kv object")?;
    let describe = |vid: &Id| -> serde_json::Value {
        if *vid == *TOMBSTONE {
            return serde_json::json!({"type": "deleted"});
        }
        match web.resolve(vid).or_else(|| kv.resolve(vid)) {
            Some(Value::String(s)) => serde_json::json!({"type": "string", "value": s}),
            Some(other) => serde_json::json!({"type": "string", "value": format!("{other:?}")}),
            // Unresolvable: a raw-id value (link/origin — never a provided
            // artifact) or an artifact whose bytes haven't arrived.
            None => serde_json::json!({"type": "ref", "id": id_hex(vid)}),
        }
    };
    let json = match kv.read(&Value::String(key.to_owned())) {
        hashseq::hashkv::Read::Absent => serde_json::json!({"kind": "absent"}),
        hashseq::hashkv::Read::One(vid) => {
            serde_json::json!({"kind": "one", "values": [describe(&vid)]})
        }
        hashseq::hashkv::Read::Conflict(vids) => serde_json::json!({
            "kind": "conflict",
            "values": vids.iter().map(describe).collect::<Vec<_>>(),
        }),
    };
    Ok(json.to_string())
}

/// Live string keys of a kv (artifact-unknown keys skipped), JSON array.
pub(crate) fn keys_json(web: &HashWeb, obj: &Id) -> Result<String, String> {
    let kv = web.kv(obj).ok_or("no such kv object")?;
    let mut out: Vec<String> = Vec::new();
    for kid in kv.keys() {
        if let Some(Value::String(s)) = web.resolve(kid).or_else(|| kv.resolve(kid)) {
            out.push(s);
        }
    }
    Ok(serde_json::to_string(&out).expect("plain data serializes"))
}

/// Every kv in the space as JSON [{"obj","origin"}], obj-sorted — the page /
/// orphan scan.
pub(crate) fn kv_objects_json(web: &HashWeb) -> String {
    let mut list: Vec<(Id, Id)> = web
        .objects()
        .filter_map(|obj| web.kv(obj).map(|kv| (*obj, kv.origin())))
        .collect();
    list.sort();
    let arr: Vec<serde_json::Value> = list
        .into_iter()
        .map(|(obj, origin)| serde_json::json!({"obj": id_hex(&obj), "origin": id_hex(&origin)}))
        .collect();
    serde_json::Value::Array(arr).to_string()
}
