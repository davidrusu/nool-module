//! The trash: the pages and boards that were deleted. Deleting takes a page's place away and
//! nothing else (kb_edit.rs `delete_page`), so it can be read, and put back into the slot it had.
//! The board log says who deleted it, when, and what it said then.

use std::collections::{HashMap, HashSet};

use hashseq::value::{KIND_SEQ, TOMBSTONE, object_id};
use hashseq::{HashWeb, Id};

use crate::error::{HubError, HubResult, core_id, wire_id};
use crate::generated::nool_module_types::nool as t;
use crate::kb_edit::{self, Actor};
use crate::space::SpaceState;
use crate::{kb, version};

fn is_deleted(web: &HashWeb, page: &Id) -> bool {
    web.kv(page).is_some_and(|kv| kb::deleted(kv.placement()))
}

/// The slot a deleted page was in.
fn slot_of(web: &HashWeb, page: &Id) -> Option<Id> {
    web.kv(page)?.placement().chain().into_iter().find(|slot| *slot != *TOMBSTONE)
}

/// Every slot on the boards there are, and the board it is on.
fn slots(web: &HashWeb) -> HashMap<Id, Id> {
    let boards = kb::tree_walk(web).into_iter().map(|n| n.obj).chain([kb::ws_obj()]);
    boards
        .filter_map(|board| Some((board, web.seq(&object_id(KIND_SEQ, &kb::children_list_origin(&board)))?)))
        .flat_map(|(board, list)| (0..list.len()).filter_map(move |i| Some((list.id_at(i)?, board))))
        .collect()
}

/// What is deleted now, the last deleted first.
pub(crate) fn pages(web: &HashWeb) -> Vec<t::KbDeletedPage> {
    let slots = slots(web);
    let mut seen = HashSet::new();
    let log = kb::text_of(web, &object_id(KIND_SEQ, &kb::board_log_origin()));
    log.split('\n')
        .rev()
        .filter_map(kb::log_line)
        .filter(|(_, _, v)| v["op"] == "delete")
        .filter_map(|(author, at_ms, v)| {
            let page = kb::parse_tag(v["node"].as_str()?)?;
            if !seen.insert(page) || !is_deleted(web, &page) {
                return None;
            }
            let print = v["print"].as_str().and_then(kb::parse_tag);
            Some(t::KbDeletedPage {
                obj: wire_id(&page),
                title: kb::strings_of(web, web.kv(&page)?, "title").into_iter().next().unwrap_or_default(),
                kind: if v["kind"] == "board" { t::KbDeletedPage_Kind::Board } else { t::KbDeletedPage_Kind::Doc },
                author: author.to_string(),
                at_ms,
                parent: slot_of(web, &page).and_then(|slot| slots.get(&slot)).map(wire_id),
                edited: print.is_some_and(|p| p != version::print_of(web, &page)),
                body: kb::body_origin_of(web, &page).is_some(),
            })
        })
        .collect()
}

/// Puts a deleted page back, and with a board what was deleted along with it.
pub(crate) fn put_back(sp: &mut SpaceState, page: &Id, actor: &Actor) -> HubResult<()> {
    let of = |all: &[t::KbDeletedPage]| all.iter().find(|p| p.obj == wire_id(page)).cloned();
    let board = of(&pages(&sp.web)).filter(|p| p.kind == t::KbDeletedPage_Kind::Board);
    put_one_back(sp, page, actor)?;
    let Some(board) = board else { return Ok(()) };
    let along = |p: &t::KbDeletedPage| p.parent.as_ref() == Some(&board.obj) && p.author == board.author && p.at_ms.abs_diff(board.at_ms) < 5000;
    for p in pages(&sp.web).iter().filter(|p| along(p)) {
        put_back(sp, &core_id(&p.obj), actor)?;
    }
    Ok(())
}

/// Puts a deleted page back into its slot, or at the end of the top level when the board that was
/// on is gone, or has since been put somewhere inside the page itself.
fn put_one_back(sp: &mut SpaceState, page: &Id, actor: &Actor) -> HubResult<()> {
    let Some(kv) = sp.web.kv(page) else { return Err(HubError::not_found("no such page")) };
    if !is_deleted(&sp.web, page) {
        return Ok(());
    }
    let origin = kv.origin();
    let slot = slot_of(&sp.web, page).filter(|slot| slots(&sp.web).contains_key(slot));
    if let Some(slot) = slot {
        kb_edit::place(sp, page, slot)?;
    }
    if slot.is_none() || kb::tree_walk(&sp.web).iter().any(|n| n.obj == *page && n.looped) {
        let top = kb_edit::open_seq(sp, kb::children_list_origin(&kb::ws_obj()));
        let end = sp.web.seq(&top).map_or(0, |s| s.len());
        let slot = kb_edit::insert_ref(sp, &top, end, origin)?;
        kb_edit::place(sp, page, slot)?;
    }
    let tree = kb::tree_walk(&sp.web);
    let Some(n) = tree.iter().find(|n| n.obj == *page) else { return Ok(()) };
    let kind = kb_edit::kind_name(sp, &tree, page);
    kb_edit::log(sp, actor, "put_back", n, kind, None, n.parent, None)
}

#[cfg(test)]
#[path = "trash_tests.rs"]
mod tests;
