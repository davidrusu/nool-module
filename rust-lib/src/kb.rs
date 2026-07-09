//! The kb editor's composed reads: kb.js's render-pass walks (childNodes2 /
//! allLeaves / openPagesUnder / bodyOf) done hub-side, one JSON per render.
//! Ported 1:1 from web/kb.js so a Qt peer and the web editor agree on
//! membership, dedup, and conflict surfacing. Reads only — mutations stay
//! primitive (seq_insert_ref / place_at / put_* …) so authoring semantics
//! have exactly one home, kb.js's conventions.

use hashseq::value::{object_id, Value, KIND_KV, KIND_SEQ, TOMBSTONE};
use hashseq::{HashKv, HashWeb, Id};

use crate::doc::{id_hex, marked_spans_json};

/// kb.js CONTAINER_MARK: the Bytes value `[0x1a,0x63,0x74,0x72]`. A layout
/// node whose first atom carries this payload is a container; the rest of
/// its elements are child refs. Pure derivation — no store needed.
pub(crate) fn container_mark_id() -> Id {
    Value::Bytes(vec![0x1a, 0x63, 0x74, 0x72]).value_id()
}

/// kb.js WS_ORIGIN: ASCII "hashweb-kb.workspace.v1" zero-padded to 32
/// bytes. The workspace kv every kb client in a space converges on.
pub(crate) fn ws_origin() -> Id {
    let mut b = [0u8; 32];
    let label = b"hashweb-kb.workspace.v1";
    b[..label.len()].copy_from_slice(label);
    Id(b)
}

pub(crate) fn ws_obj() -> Id {
    object_id(KIND_KV, &ws_origin())
}

/// kb.js childrenListOf: every object implicitly owns an ordered children
/// list — a seq whose ORIGIN is `seqId(parentObj)` (double derivation).
pub(crate) fn children_list_origin(parent_obj: &Id) -> Id {
    object_id(KIND_SEQ, parent_obj)
}

fn kv_placement_live(web: &HashWeb, kv_obj: &Id, atom: &Id) -> Option<bool> {
    let kv = web.kv(kv_obj)?;
    let pl = kv.placement();
    if pl.is_empty() {
        return Some(true);
    }
    let head = pl.chain().first().copied();
    Some(head == Some(*atom) && head != Some(*TOMBSTONE))
}

fn kv_conflicted(web: &HashWeb, kv_obj: &Id) -> bool {
    web.kv(kv_obj).map(|kv| kv.placement().conflicted()).unwrap_or(false)
}

fn seq_conflicted(web: &HashWeb, obj: &Id) -> bool {
    web.seq(obj).map(|s| s.placement().conflicted()).unwrap_or(false)
}

/// String values of a kv key (kb.js stringsOf): MVR-aware, resolve-filtered.
pub(crate) fn strings_of(web: &HashWeb, kv: &HashKv, key: &str) -> Vec<String> {
    let vids = match kv.read(&Value::String(key.to_owned())) {
        hashseq::hashkv::Read::Absent => return Vec::new(),
        hashseq::hashkv::Read::One(v) => vec![v],
        hashseq::hashkv::Read::Conflict(vs) => vs,
    };
    vids.iter()
        .filter_map(|vid| match web.resolve(vid).or_else(|| kv.resolve(vid)) {
            Some(Value::String(s)) => Some(s),
            _ => None,
        })
        .collect()
}

/// Ref-typed values of a kv key (kb.js refsOf): raw ids that resolve to no
/// artifact — links / origins by convention.
fn refs_of(web: &HashWeb, kv: &HashKv, key: &str) -> Vec<Id> {
    let vids = match kv.read(&Value::String(key.to_owned())) {
        hashseq::hashkv::Read::Absent => return Vec::new(),
        hashseq::hashkv::Read::One(v) => vec![v],
        hashseq::hashkv::Read::Conflict(vs) => vs,
    };
    vids.into_iter()
        .filter(|vid| *vid != *TOMBSTONE)
        .filter(|vid| web.resolve(vid).is_none() && kv.resolve(vid).is_none())
        .collect()
}

/// kb.js bodyOf: the page's body seq origin — smallest ref under 'body'
/// (deterministic on conflict; the loser is unrendered, not lost).
pub(crate) fn body_origin_of(web: &HashWeb, page_obj: &Id) -> Option<Id> {
    let kv = web.kv(page_obj)?;
    let mut refs = refs_of(web, kv, "body");
    refs.sort();
    refs.into_iter().next()
}

struct LayoutChild {
    raw_idx: usize,
    origin: Id,
    atom: Id,
    conflicted: bool,
}

/// The freeze-walk substrate (PLACEMENT_SPEC.md "Freeze"): each registered
/// node's EFFECTIVE atom — the first chain entry that actually renders in
/// this page's tree. chain[0] alone is not enough: a placement can name an
/// atom inside a container that was itself deleted (normalize hygiene, or
/// a concurrent-drag freeze landing in a dead wrap), and the walk must
/// fall further down the chain — typically to the retained ghost at the
/// node's old slot — instead of rendering the node nowhere.
///
/// Fixpoint: which atoms are visible depends on which containers render,
/// which depends on effective atoms. Trees are tiny; iterate until stable.
fn effective_atoms(
    web: &HashWeb,
    body_origin: &Id,
) -> std::collections::HashMap<Id, Id> {
    let mark = container_mark_id();
    let mut eff: std::collections::HashMap<Id, Id> = Default::default();
    for _pass in 0..6 {
        // Live atoms of every container rendered under the CURRENT eff map.
        let mut atom_ids = std::collections::HashSet::new();
        let mut rendered = std::collections::HashSet::new();
        collect_rendered(web, body_origin, body_origin, &eff, &mut rendered, &mut atom_ids);

        let mut next: std::collections::HashMap<Id, Id> = Default::default();
        // Candidates: every payload seen in a rendered container.
        let mut candidates = std::collections::HashSet::new();
        for cont in &rendered {
            let obj = object_id(KIND_SEQ, cont);
            let Some(seq) = web.seq(&obj) else { continue };
            for i in 0..seq.len() {
                if let Some(id) = seq.id_at(i) {
                    if let Some(p) = seq.payload_of(&id) {
                        if p != mark {
                            candidates.insert(p);
                        }
                    }
                }
            }
        }
        for origin in candidates {
            let obj = object_id(KIND_SEQ, &origin);
            let Some(seq) = web.seq(&obj) else { continue };
            let reg = seq.placement();
            if reg.is_empty() {
                continue; // legacy rule: presence decides, no register walk
            }
            for (k, entry) in reg.chain().iter().enumerate() {
                if *entry == *TOMBSTONE {
                    if k == 0 {
                        break; // detached by intent: deletion semantics
                    }
                    continue; // skipped: tombstone with history below
                }
                if atom_ids.contains(entry) {
                    next.insert(origin, *entry);
                    break;
                }
                // else: names an atom no rendered container holds — dead
                // ghost hygiene or a foreign home; fall down the chain.
            }
        }
        if next == eff {
            break;
        }
        eff = next;
    }
    eff
}

/// Containers reachable under `eff`, plus the live atom-id set they hold.
fn collect_rendered(
    web: &HashWeb,
    node_origin: &Id,
    body_origin: &Id,
    eff: &std::collections::HashMap<Id, Id>,
    rendered: &mut std::collections::HashSet<Id>,
    atom_ids: &mut std::collections::HashSet<Id>,
) {
    if !rendered.insert(*node_origin) {
        return;
    }
    let obj = object_id(KIND_SEQ, node_origin);
    let Some(seq) = web.seq(&obj) else { return };
    let mark = container_mark_id();
    let mut seen = std::collections::HashSet::new();
    for i in 0..seq.len() {
        let Some(atom) = seq.id_at(i) else { continue };
        let Some(payload) = seq.payload_of(&atom) else { continue };
        if payload == mark {
            continue;
        }
        atom_ids.insert(atom);
        if seen.contains(&payload) {
            continue;
        }
        let live = child_live_at(web, &payload, &atom, eff);
        if !live {
            continue;
        }
        seen.insert(payload);
        if node_is_container(web, &payload) {
            let child = payload;
            let _ = body_origin;
            collect_rendered(web, &child, body_origin, eff, rendered, atom_ids);
        }
    }
}

/// Membership under an effective-atom map: registered nodes render only at
/// their effective atom; legacy nodes by presence.
fn child_live_at(
    web: &HashWeb,
    origin: &Id,
    atom: &Id,
    eff: &std::collections::HashMap<Id, Id>,
) -> bool {
    let obj = object_id(KIND_SEQ, origin);
    let Some(seq) = web.seq(&obj) else {
        // Never opened: no ops heard yet — legacy-present.
        return true;
    };
    if seq.placement().is_empty() {
        return true; // legacy presence rule
    }
    eff.get(origin) == Some(atom)
}

/// kb.js childNodes2: child node refs of a layout node (or the body),
/// membership-filtered — registered children only at their EFFECTIVE atom
/// (the freeze-walk result), legacy children by presence, deduped, ghosts
/// invisible. `is_body` skips the container-mark offset.
fn layout_children_eff(
    web: &HashWeb,
    node_origin: &Id,
    is_body: bool,
    eff: &std::collections::HashMap<Id, Id>,
) -> Vec<LayoutChild> {
    let obj = object_id(KIND_SEQ, node_origin);
    let Some(seq) = web.seq(&obj) else {
        return Vec::new();
    };
    let mark = container_mark_id();
    let off = if is_body || !node_is_container(web, node_origin) { 0 } else { 1 };
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for i in off..seq.len() {
        let Some(atom) = seq.id_at(i) else { continue };
        let Some(payload) = seq.payload_of(&atom) else { continue };
        if payload == mark || seen.contains(&payload) {
            continue;
        }
        if !child_live_at(web, &payload, &atom, eff) {
            continue;
        }
        seen.insert(payload);
        out.push(LayoutChild {
            raw_idx: i,
            origin: payload,
            atom,
            conflicted: seq_conflicted(web, &object_id(KIND_SEQ, &payload)),
        });
    }
    out
}

pub(crate) fn node_is_container(web: &HashWeb, origin: &Id) -> bool {
    let obj = object_id(KIND_SEQ, origin);
    let Some(seq) = web.seq(&obj) else {
        return false;
    };
    seq.len() > 0
        && seq
            .id_at(0)
            .and_then(|id| seq.payload_of(&id))
            .map(|p| p == container_mark_id())
            .unwrap_or(false)
}

/// kb.js allLeaves, with render context: every leaf block of the layout
/// tree under `body_origin` in document order, deduped across the WHOLE
/// tree. Emits (leaf, parent_origin, depth).
fn all_leaves(
    web: &HashWeb,
    node_origin: &Id,
    body_origin: &Id,
    depth: usize,
    eff: &std::collections::HashMap<Id, Id>,
    seen: &mut std::collections::HashSet<Id>,
    out: &mut Vec<(LayoutChild, Id, usize)>,
) {
    for c in layout_children_eff(web, node_origin, node_origin == body_origin, eff) {
        if seen.contains(&c.origin) {
            continue;
        }
        seen.insert(c.origin);
        if node_is_container(web, &c.origin) {
            let child_origin = c.origin;
            all_leaves(web, &child_origin, body_origin, depth + 1, eff, seen, out);
        } else {
            out.push((c, *node_origin, depth));
        }
    }
}

/// kb.js sniffImage: magic-number probe of decoded artifact bytes.
fn sniff_image(b: &[u8]) -> Option<&'static str> {
    if b.len() < 12 {
        return None;
    }
    if b[0] == 0x89 && b[1] == 0x50 {
        return Some("image/png");
    }
    if b[0] == 0xff && b[1] == 0xd8 {
        return Some("image/jpeg");
    }
    if b[0] == 0x47 && b[1] == 0x49 {
        return Some("image/gif");
    }
    if b[8] == 0x57 && b[9] == 0x45 && b[10] == 0x42 && b[11] == 0x50 {
        return Some("image/webp");
    }
    None
}

/// kb.js renderEmbed's classification, hub-side (placeholder-first for
/// unresolved values): page link / table / image / inert chip / pending.
fn classify_embed(web: &HashWeb, payload: &Id) -> &'static str {
    // A known kv OBJECT id is a page link (pure name, navigates).
    if web.kv(payload).is_some() {
        return "page";
    }
    // A table travels as ops: if its seq exists non-empty, it IS a table
    // now (empty seqs at the derived id are #13 debris, not tables).
    let table_obj = object_id(KIND_SEQ, payload);
    if web.seq(&table_obj).map(|s| s.len() > 0).unwrap_or(false) {
        return "table";
    }
    match web.resolve(payload) {
        Some(Value::Bytes(b)) => {
            if sniff_image(&b).is_some() {
                "image"
            } else {
                "chip"
            }
        }
        Some(_) => "chip",
        // Unresolved: PLACEHOLDER until the artifact frame arrives —
        // structural probes during the pending window lie (kb #13).
        None => "pending",
    }
}

/// kb.js objTableNode's read: rows of cells, each cell a text seq.
/// `table_origin` is the embed payload (the table seq's origin).
fn table_rows(web: &HashWeb, table_origin: &Id) -> Vec<serde_json::Value> {
    let table_obj = object_id(KIND_SEQ, table_origin);
    let Some(table) = web.seq(&table_obj) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for r in 0..table.len() {
        let Some(row_origin) = table.id_at(r).and_then(|id| table.payload_of(&id)) else {
            continue;
        };
        let row_obj = object_id(KIND_SEQ, &row_origin);
        let Some(row) = web.seq(&row_obj) else { continue };
        let mut cells = Vec::new();
        for c in 0..row.len() {
            let Some(cell_origin) = row.id_at(c).and_then(|id| row.payload_of(&id)) else {
                continue;
            };
            let cell_obj = object_id(KIND_SEQ, &cell_origin);
            let text: String = web
                .seq(&cell_obj)
                .map(|s| s.iter().collect())
                .unwrap_or_default();
            cells.push(serde_json::json!({
                "obj": id_hex(&cell_obj),
                "text": text,
            }));
        }
        rows.push(serde_json::Value::Array(cells));
    }
    rows
}

/// Embedded atoms of a leaf: visible position, payload id, classification —
/// plus the render payload the face needs (page title / table rows; tables
/// are tiny, so their content rides the read rather than a fetch path).
fn embeds_of(web: &HashWeb, obj: &Id) -> Vec<serde_json::Value> {
    let Some(seq) = web.seq(obj) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for i in 0..seq.len() {
        let Some(id) = seq.id_at(i) else { continue };
        let Some(payload) = seq.payload_of(&id) else { continue };
        let kind = classify_embed(web, &payload);
        let mut entry = serde_json::json!({
            "idx": i,
            "payload": id_hex(&payload),
            "kind": kind,
        });
        if kind == "page" {
            let title = web
                .kv(&payload)
                .map(|kv| strings_of(web, kv, "title"))
                .unwrap_or_default()
                .into_iter()
                .next()
                .unwrap_or_else(|| "Untitled".into());
            entry["title"] = serde_json::Value::String(title);
        } else if kind == "table" {
            entry["rows"] = serde_json::Value::Array(table_rows(web, &payload));
        }
        out.push(entry);
    }
    out
}

/// The leaf payload every render face needs.
fn leaf_json(
    web: &HashWeb,
    kv: &HashKv,
    c: &LayoutChild,
    parent_origin: &Id,
    depth: usize,
    num: i64,
) -> serde_json::Value {
    let obj = object_id(KIND_SEQ, &c.origin);
    let text: String = web.seq(&obj).map(|s| s.iter().collect()).unwrap_or_default();
    let spans_json = marked_spans_json(web, &obj).unwrap_or_else(|_| "[]".into());
    let kind = leaf_kind(web, kv, &c.origin);
    serde_json::json!({
        "t": "leaf",
        "origin": id_hex(&c.origin),
        "obj": id_hex(&obj),
        "atom": id_hex(&c.atom),
        "parent_origin": id_hex(parent_origin),
        "parent_obj": id_hex(&object_id(KIND_SEQ, parent_origin)),
        "raw_idx": c.raw_idx,
        "depth": depth,
        "conflicted": c.conflicted,
        "kind": kind,
        "num": num, // ordinal within a run of numbered siblings (kb renumberLists)
        "text": text,
        "spans": serde_json::from_str::<serde_json::Value>(&spans_json)
            .unwrap_or(serde_json::Value::Array(vec![])),
        "embeds": embeds_of(web, &obj),
    })
}

fn leaf_kind(web: &HashWeb, kv: &HashKv, origin: &Id) -> String {
    strings_of(web, kv, &format!("blockKind:{}", id_hex(origin)))
        .into_iter()
        .next()
        .unwrap_or_default()
}

/// kb.js renderNodeInto: the layout SUBTREE under `node_origin`, recursive.
/// Containers carry children; orientation is depth parity (render-side).
/// Numbered-list ordinals count consecutive numbered siblings within one
/// container (kb renumberLists: any other block or boundary resets).
fn layout_tree(
    web: &HashWeb,
    kv: &HashKv,
    node_origin: &Id,
    body_origin: &Id,
    depth: usize,
    eff: &std::collections::HashMap<Id, Id>,
    seen: &mut std::collections::HashSet<Id>,
) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let mut num = 0i64;
    for c in layout_children_eff(web, node_origin, node_origin == body_origin, eff) {
        if seen.contains(&c.origin) {
            continue;
        }
        seen.insert(c.origin);
        if node_is_container(web, &c.origin) {
            num = 0;
            let children = layout_tree(web, kv, &c.origin, body_origin, depth + 1, eff, seen);
            out.push(serde_json::json!({
                "t": "cont",
                "origin": id_hex(&c.origin),
                "obj": id_hex(&object_id(KIND_SEQ, &c.origin)),
                "atom": id_hex(&c.atom),
                "parent_origin": id_hex(node_origin),
                "parent_obj": id_hex(&object_id(KIND_SEQ, node_origin)),
                "raw_idx": c.raw_idx,
                "depth": depth,
                "conflicted": c.conflicted,
                "children": children,
            }));
        } else {
            if leaf_kind(web, kv, &c.origin) == "number" {
                num += 1;
            } else {
                num = 0;
            }
            out.push(leaf_json(web, kv, &c, node_origin, depth, num));
        }
    }
    out
}

/// One page's full render state: title (+MVR conflict), body ids, the
/// recursive layout TREE (split layouts), and the flattened leaf list
/// (structural-op anchors + text-sync bookkeeping).
pub(crate) fn page_blocks_json(web: &HashWeb, page_obj: &Id) -> Result<String, String> {
    let kv = web.kv(page_obj).ok_or("no such page kv")?;
    let titles = strings_of(web, kv, "title");
    let body_origin = body_origin_of(web, page_obj);

    let mut leaves: Vec<serde_json::Value> = Vec::new();
    let mut tree: Vec<serde_json::Value> = Vec::new();
    if let Some(body_origin) = body_origin {
        let eff = effective_atoms(web, &body_origin);
        let mut seen = std::collections::HashSet::new();
        let mut flat = Vec::new();
        all_leaves(web, &body_origin, &body_origin, 0, &eff, &mut seen, &mut flat);
        for (c, parent_origin, depth) in flat {
            leaves.push(leaf_json(web, kv, &c, &parent_origin, depth, 0));
        }
        let mut seen_tree = std::collections::HashSet::new();
        tree = layout_tree(web, kv, &body_origin, &body_origin, 1, &eff, &mut seen_tree);
    }

    Ok(serde_json::json!({
        "title": titles.first().cloned().unwrap_or_else(|| "Untitled".into()),
        "title_conflict": if titles.len() > 1 { titles.clone() } else { Vec::new() },
        "body_origin": body_origin.map(|o| id_hex(&o)).unwrap_or_default(),
        "body_obj": body_origin.map(|o| id_hex(&object_id(KIND_SEQ, &o))).unwrap_or_default(),
        "leaves": leaves,
        "tree": tree,
    })
    .to_string())
}

/// kb.js collectComments, hub-side: every comment:<tag> mark across the
/// page's leaves, coalesced into contiguous fragments, with the thread's
/// messages (the tag IS the thread seq's origin; messages are the
/// non-empty newline-delimited lines).
pub(crate) fn comments_json(web: &HashWeb, page_obj: &Id) -> Result<String, String> {
    let Some(body_origin) = body_origin_of(web, page_obj) else {
        return Ok("[]".into());
    };
    let eff = effective_atoms(web, &body_origin);
    let mut seen = std::collections::HashSet::new();
    let mut flat = Vec::new();
    all_leaves(web, &body_origin, &body_origin, 0, &eff, &mut seen, &mut flat);

    struct Frag {
        obj: Id,
        start: usize,
        end: usize,
        quote: String,
    }
    let mut by_tag: std::collections::BTreeMap<String, Vec<Frag>> = Default::default();

    for (c, _, _) in &flat {
        let obj = object_id(KIND_SEQ, &c.origin);
        let Some(seq) = web.seq(&obj) else { continue };
        let mut pos = 0usize;
        for (text, set) in seq.marked_spans().iter() {
            let n = text.chars().count();
            for (kind_id, lives) in set.iter() {
                if !lives.iter().any(|(_, v)| *v != *TOMBSTONE) {
                    continue; // fully unmarked
                }
                let Some(Value::String(kind)) = web.resolve(kind_id) else {
                    continue;
                };
                let Some(tag) = kind.strip_prefix("comment:") else {
                    continue;
                };
                if tag.len() != 64 || !tag.bytes().all(|b| b.is_ascii_hexdigit()) {
                    continue; // not a thread-tagged comment
                }
                let frags = by_tag.entry(tag.to_string()).or_default();
                match frags.last_mut() {
                    Some(last) if last.obj == obj && last.end == pos => {
                        last.quote.push_str(text);
                        last.end = pos + n;
                    }
                    _ => frags.push(Frag {
                        obj,
                        start: pos,
                        end: pos + n,
                        quote: text.clone(),
                    }),
                }
            }
            pos += n;
        }
    }

    let mut out = Vec::new();
    for (tag, frags) in by_tag {
        let Some(tag_id) = crate::space::parse_id(&tag) else {
            continue;
        };
        let thread_obj = object_id(KIND_SEQ, &tag_id);
        let thread_text: String = web
            .seq(&thread_obj)
            .map(|s| s.iter().collect())
            .unwrap_or_default();
        let messages: Vec<&str> = thread_text.split('\n').filter(|l| !l.is_empty()).collect();
        out.push(serde_json::json!({
            "tag": tag,
            "thread_obj": id_hex(&thread_obj),
            "fragments": frags.iter().map(|f| serde_json::json!({
                "obj": id_hex(&f.obj),
                "start": f.start,
                "end": f.end,
                "quote": f.quote,
            })).collect::<Vec<_>>(),
            "messages": messages,
        }));
    }
    Ok(serde_json::Value::Array(out).to_string())
}

struct PageChild {
    raw_idx: usize,
    origin: Id,
    atom: Id,
    list_obj: Id,
    conflicted: bool,
}

/// kb.js childrenOf: child PAGES of a parent object, membership-filtered
/// like the layout tree but against the page KV's placement register.
fn page_children(web: &HashWeb, parent_obj: &Id) -> Vec<PageChild> {
    let list_origin = children_list_origin(parent_obj);
    let list_obj = object_id(KIND_SEQ, &list_origin);
    let Some(seq) = web.seq(&list_obj) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for i in 0..seq.len() {
        let Some(atom) = seq.id_at(i) else { continue };
        let Some(origin) = seq.payload_of(&atom) else { continue };
        if seen.contains(&origin) {
            continue;
        }
        let page_obj = object_id(KIND_KV, &origin);
        let live = kv_placement_live(web, &page_obj, &atom).unwrap_or(true);
        if !live {
            continue;
        }
        seen.insert(origin);
        out.push(PageChild {
            raw_idx: i,
            origin,
            atom,
            list_obj,
            conflicted: kv_conflicted(web, &page_obj),
        });
    }
    out
}

/// kb.js openPagesUnder + the orphan scan, flattened pre-order. Each entry:
/// {obj, origin, title, conflict, parent (obj|""), depth, orphan, atom,
/// list_obj, raw_idx} — the anchors deletePage/reorder need.
pub(crate) fn page_tree_json(web: &HashWeb, ws_obj: &Id) -> String {
    let mut out: Vec<serde_json::Value> = Vec::new();
    let mut visited = std::collections::HashSet::new();
    walk_pages(web, ws_obj, 0, None, &mut visited, &mut out, false);

    // Unplaced strip: any REGISTERED page the walk never reached (cycle,
    // conflict without agreement, stale delete) surfaces instead of
    // silently vanishing. Legacy-unreachable stays buried.
    let mut kvs: Vec<(Id, Id)> = web
        .objects()
        .filter_map(|obj| web.kv(obj).map(|kv| (*obj, kv.origin())))
        .collect();
    kvs.sort();
    for (obj, origin) in kvs {
        if obj == *ws_obj || visited.contains(&obj) {
            continue;
        }
        let Some(kv) = web.kv(&obj) else { continue };
        let titles = strings_of(web, kv, "title");
        if titles.is_empty() {
            continue; // not a page
        }
        let pl = kv.placement();
        if pl.is_empty() || pl.chain().first() == Some(&*TOMBSTONE) {
            continue; // legacy-dead or deleted
        }
        visited.insert(obj);
        out.push(page_entry(&obj, &origin, &titles, None, 0, true, None));
        walk_pages(web, &obj, 1, Some(obj), &mut visited, &mut out, true);
    }

    serde_json::json!({ "pages": out }).to_string()
}

#[allow(clippy::too_many_arguments)]
fn walk_pages(
    web: &HashWeb,
    parent_obj: &Id,
    depth: usize,
    parent: Option<Id>,
    visited: &mut std::collections::HashSet<Id>,
    out: &mut Vec<serde_json::Value>,
    orphan: bool,
) {
    for c in page_children(web, parent_obj) {
        let page_obj = object_id(KIND_KV, &c.origin);
        if visited.contains(&page_obj) {
            continue; // duplicate-atom / cycle guard
        }
        visited.insert(page_obj);
        let titles = web
            .kv(&page_obj)
            .map(|kv| strings_of(web, kv, "title"))
            .unwrap_or_default();
        out.push(page_entry(
            &page_obj,
            &c.origin,
            &titles,
            parent.or(Some(*parent_obj)),
            depth,
            orphan,
            Some(&c),
        ));
        walk_pages(web, &page_obj, depth + 1, Some(page_obj), visited, out, orphan);
    }
}

fn page_entry(
    obj: &Id,
    origin: &Id,
    titles: &[String],
    parent: Option<Id>,
    depth: usize,
    orphan: bool,
    child: Option<&PageChild>,
) -> serde_json::Value {
    serde_json::json!({
        "obj": id_hex(obj),
        "origin": id_hex(origin),
        "title": titles.first().cloned().unwrap_or_else(|| "Untitled".into()),
        "conflict": if titles.len() > 1 { titles.to_vec() } else { Vec::new() },
        "parent": parent.map(|p| id_hex(&p)).unwrap_or_default(),
        "depth": depth,
        "orphan": orphan,
        "conflicted": child.map(|c| c.conflicted).unwrap_or(false),
        "atom": child.map(|c| id_hex(&c.atom)).unwrap_or_default(),
        "list_obj": child.map(|c| id_hex(&c.list_obj)).unwrap_or_default(),
        "raw_idx": child.map(|c| c.raw_idx as i64).unwrap_or(-1),
    })
}
