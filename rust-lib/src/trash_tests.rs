use super::*;
use crate::error::core_id;
use crate::kb_edit::*;
use crate::space;

const ANN: Actor = Actor { author: "ann", at_ms: 1 };
const BOB: Actor = Actor { author: "bob", at_ms: 2 };

fn meet(a: &mut SpaceState, b: &mut SpaceState) {
    let web = a.web.clone();
    a.web.merge(b.web.clone());
    b.web.merge(web);
    a.index.note_heard(&mut a.web);
    b.index.note_heard(&mut b.web);
}

fn first(sp: &SpaceState, page: &Id) -> Id {
    core_id(&kb::page_blocks(&sp.web, page).unwrap().leaves[0].block.obj)
}

fn doc(sp: &mut SpaceState, board: Option<Id>, title: &str) -> Id {
    let page = create_doc(sp, board, None, &ANN).unwrap();
    set_title(sp, &page, title, None).unwrap();
    page
}

/// Titles as listed, each on its board.
fn listed(sp: &SpaceState) -> Vec<String> {
    let title = |id: &t::Id| kb::strings_of(&sp.web, sp.web.kv(&core_id(id)).unwrap(), "title").concat();
    kb::page_tree(&sp.web)
        .iter()
        .map(|p| format!("{}/{}", p.parent.as_ref().map(title).unwrap_or_else(|| "?".into()), title(&p.obj)))
        .collect()
}

fn trash(sp: &SpaceState) -> Vec<(String, String, bool)> {
    pages(&sp.web).into_iter().map(|p| (p.title, p.author, p.edited)).collect()
}

#[test]
fn a_page_goes_back_where_it_was() {
    let mut sp = space::in_memory();
    let board = create_board(&mut sp, None, Some((0, 0)), &ANN).unwrap();
    set_title(&mut sp, &board, "Board", None).unwrap();
    let [_, b, _] = ["a", "b", "c"].map(|t| doc(&mut sp, Some(board), t));
    set_pos(&mut sp, &board, &b, 40, 50, &ANN).unwrap();
    let was = (listed(&sp), format!("{:?}", kb::canvas(&sp.web)));

    delete_page(&mut sp, &b, &BOB).unwrap();
    delete_page(&mut sp, &b, &ANN).unwrap(); // again: nothing more
    assert_eq!(listed(&sp), ["/Board", "Board/a", "Board/c"]);
    let t = &pages(&sp.web)[..];
    assert_eq!((t.len(), t[0].title.as_str(), t[0].author.as_str(), t[0].at_ms, t[0].edited, t[0].body), (1, "b", "bob", 2, false, true));
    assert_eq!(t[0].parent.as_ref().map(core_id), Some(board));

    put_back(&mut sp, &b, &ANN).unwrap();
    put_back(&mut sp, &b, &ANN).unwrap();
    assert_eq!((listed(&sp), format!("{:?}", kb::canvas(&sp.web))), was);
    assert!(pages(&sp.web).is_empty());
    let log = kb::board_log(&sp.web, 9);
    assert_eq!((log[0].op.as_str(), log[0].to.as_ref().map(core_id)), ("put_back", Some(board)));
    assert_eq!(log[1].op, "delete");
}

/// A page whose board is deleted too goes to the top level; one still on it, with the board.
#[test]
fn a_page_whose_board_is_gone() {
    let mut sp = space::in_memory();
    let board = create_board(&mut sp, None, None, &ANN).unwrap();
    set_title(&mut sp, &board, "Board", None).unwrap();
    let a = doc(&mut sp, Some(board), "a");
    doc(&mut sp, Some(board), "b");
    delete_page(&mut sp, &a, &ANN).unwrap();
    delete_page(&mut sp, &board, &ANN).unwrap();
    assert_eq!(trash(&sp).iter().map(|t| t.0.as_str()).collect::<Vec<_>>(), ["Board", "a"]);
    assert_eq!(pages(&sp.web)[1].parent, None);
    assert_eq!(listed(&sp), ["?/b"]);
    put_back(&mut sp, &a, &ANN).unwrap();
    assert_eq!(listed(&sp), ["/a", "?/b"]);
    put_back(&mut sp, &board, &ANN).unwrap();
    assert_eq!(listed(&sp), ["/Board", "Board/b", "/a"]);
}

/// What was deleted with its board comes back with it; what was deleted before, by itself.
#[test]
fn a_board_with_what_was_on_it() {
    let mut sp = space::in_memory();
    let board = create_board(&mut sp, None, None, &ANN).unwrap();
    set_title(&mut sp, &board, "Board", None).unwrap();
    let [a, b, c] = ["a", "b", "c"].map(|t| doc(&mut sp, Some(board), t));
    delete_page(&mut sp, &c, &ANN).unwrap();
    let later = Actor { author: "ann", at_ms: 60_000 };
    for page in [a, b, board] {
        delete_page(&mut sp, &page, &later).unwrap();
    }
    put_back(&mut sp, &board, &BOB).unwrap();
    assert_eq!(listed(&sp), ["/Board", "Board/a", "Board/b"]);
    assert_eq!(trash(&sp).iter().map(|t| t.0.as_str()).collect::<Vec<_>>(), ["c"]);
}

/// Its board has been moved inside it meanwhile: no loop comes of it.
#[test]
fn a_board_that_went_inside() {
    let mut sp = space::in_memory();
    let [outer, page, inner] = ["outer", "page", "inner"].map(|t| {
        let b = create_board(&mut sp, None, None, &ANN).unwrap();
        set_title(&mut sp, &b, t, None).unwrap();
        b
    });
    reparent(&mut sp, &page, &outer, Some((0, 0)), &ANN).unwrap();
    reparent(&mut sp, &inner, &page, Some((0, 0)), &ANN).unwrap();
    delete_page(&mut sp, &page, &ANN).unwrap();
    reparent(&mut sp, &outer, &inner, Some((0, 0)), &ANN).unwrap();
    put_back(&mut sp, &page, &ANN).unwrap();
    assert_eq!(listed(&sp), ["/page", "page/inner", "inner/outer"]);
}

/// Written in where the deletion was not known yet, or after it: it says so, and stays deleted.
/// Only looking at it is not writing in it.
#[test]
fn edited_since() {
    let mut ann = space::in_memory();
    let mut bob = space::in_memory();
    let page = doc(&mut ann, None, "p");
    let block = first(&ann, &page);
    edit(&mut ann, &block, 0, 0, "one").unwrap();
    insert_table(&mut ann, &block, 3).unwrap();
    meet(&mut ann, &mut bob);

    delete_page(&mut ann, &page, &ANN).unwrap();
    let mut render = kb::page_blocks(&ann.web, &page).unwrap();
    number_versions(&mut ann, &mut render);
    open_page(&mut ann, &page).unwrap();
    assert!(!pages(&ann.web)[0].edited);

    edit(&mut bob, &block, 3, 0, " two").unwrap();
    assert_eq!(trash(&bob), []);
    meet(&mut ann, &mut bob);
    for sp in [&ann, &bob] {
        assert_eq!(trash(sp), [("p".into(), "ann".into(), true)]);
        assert!(listed(sp).is_empty());
    }
    put_back(&mut bob, &page, &BOB).unwrap();
    delete_page(&mut bob, &page, &BOB).unwrap();
    assert_eq!(trash(&bob), [("p".into(), "bob".into(), false)], "seen by who deleted it this time");
    // A new title counts.
    set_title(&mut bob, &page, "q", None).unwrap();
    assert!(trash(&bob)[0].2);
}

/// Two people deleting a page at once is one deletion, whatever else either did to it.
#[test]
fn deleted_by_two_at_once() {
    let mut ann = space::in_memory();
    let mut bob = space::in_memory();
    let page = doc(&mut ann, None, "p");
    meet(&mut ann, &mut bob);
    set_title(&mut bob, &page, "p2", None).unwrap();
    delete_page(&mut ann, &page, &ANN).unwrap();
    delete_page(&mut bob, &page, &BOB).unwrap();
    meet(&mut ann, &mut bob);
    assert!(listed(&ann).is_empty(), "{:?}", listed(&ann));
    assert_eq!((trash(&ann).len(), trash(&ann)), (1, trash(&bob)));
    put_back(&mut ann, &page, &ANN).unwrap();
    meet(&mut ann, &mut bob);
    assert_eq!((listed(&ann), listed(&bob)), (vec!["/p2".to_string()], vec!["/p2".to_string()]));
}
