//! Boards: which cards are on one, and where.

use super::*;

/// How large a page's card is on its board, as the view draws it.
const CARD: (i32, i32) = (480, 560);
/// Between a card and the next.
const GAP: i32 = 80;

impl Call<'_> {
    /// The board named by `key`: the top level of the space without it.
    fn board(&self, web: &HashWeb, key: &str) -> HubResult<Id> {
        let tree = kb::tree_walk(web);
        let Some(said) = self.args[key].as_str() else { return Ok(kb::ws_obj()) };
        let board = meant(tree.iter().map(|n| n.obj), said, "board")?;
        if kb::is_board(web, &kb::with_children(&tree), &board) { Ok(board) } else { Err(HubError::invalid(format!("{} is a page, not a board", short(&board)))) }
    }

    pub(super) fn read_board(&self) -> HubResult<Content> {
        let board = self.web(|web| self.board(web, "board"))?;
        if board != kb::ws_obj() {
            self.is_at(board, None)?;
        }
        self.tell_board(&board).map(say)
    }

    /// The cards on a board, those that are placed from the top down, then the others.
    pub(super) fn tell_board(&self, board: &Id) -> HubResult<String> {
        self.web(|web| {
            let tree = kb::tree_walk(web);
            let parents = kb::with_children(&tree);
            let mut cards: Vec<(Option<(i32, i32)>, String)> = Vec::new();
            for n in &tree {
                let own = n.parent.unwrap_or_else(kb::ws_obj) == *board;
                let key = if own { kb::pos_key(&n.origin) } else { kb::ref_key(&n.origin) };
                let at = kb::read_pos(web, board, &key).map(|p| p.0);
                if !own && at.is_none() {
                    continue;
                }
                let kind = kb::page_kind(web, &n.obj);
                let kind = if kb::is_board(web, &parents, &n.obj) { "board" } else { kind_of(kind.as_deref()) };
                let place = at.map_or("laid out by itself".into(), |(x, y)| format!("at {x}, {y}"));
                cards.push((at, format!("{} {kind} “{}”, {place}{}\n", short(&n.obj), n.title(), if own { "" } else { "; it belongs on another board, and is shown here too" })));
            }
            cards.sort_by_key(|c| c.0.map_or((true, 0, 0), |(x, y)| (false, y, x)));
            let title = tree.iter().find(|n| n.obj == *board).map_or("The top level of the space".into(), |n| format!("“{}”, a board", n.title()));
            Ok(format!("{title} with {} cards\n{}", cards.len(), cards.into_iter().map(|c| c.1).collect::<String>()))
        })
    }

    pub(super) fn arrange_board(&self) -> HubResult<Content> {
        let none = Vec::new();
        let list = |key: &str| self.args[key].as_array().unwrap_or(&none);
        let (place, off) = (list("place"), list("take_off"));
        let tidy = self.args["tidy"] == true;
        if place.is_empty() && off.is_empty() && !tidy {
            return Err(HubError::invalid("say what to do: `place`, `take_off` or `tidy`"));
        }
        let board = self.author(|sp| {
            let board = self.board(&sp.web, "board")?;
            let tree = kb::tree_walk(&sp.web);
            let parents = kb::with_children(&tree);
            let page = |said: &Json| {
                let id = meant(tree.iter().map(|n| n.obj), said.as_str().unwrap_or_default(), "page")?;
                Ok(tree.iter().find(|n| n.obj == id).expect("it is one of them"))
            };
            // All of it is looked at before any of it is done.
            let mut places = Vec::new();
            for p in place {
                let n = page(&p["page"])?;
                let own = n.parent.unwrap_or_else(kb::ws_obj) == board;
                if !own && kb::is_board(&sp.web, &parents, &n.obj) {
                    return Err(HubError::invalid(format!("nothing is done: {} is a board, and those are on one board only. move_page moves it", short(&n.obj))));
                }
                let number = |key: &str| p[key].as_i64().and_then(|n| i32::try_from(n).ok());
                let at = number("x").zip(number("y"));
                if own && at.is_none() {
                    return Err(HubError::invalid(format!("nothing is done: `x` or `y` of {} is missing, or no whole number", short(&n.obj))));
                }
                places.push((n.obj, own, at));
            }
            let off = off.iter().map(|p| {
                let n = page(p)?;
                if n.parent.unwrap_or_else(kb::ws_obj) == board {
                    return Err(HubError::invalid(format!("nothing is done: {} belongs on this board. move_page moves it to another, delete_page puts it in the trash", short(&n.obj))));
                }
                Ok(n.obj)
            });
            let off = off.collect::<HubResult<Vec<_>>>()?;
            sp.undo.begin(Scope::Agent(self.n, board), Kind::Other);
            if tidy {
                kb_edit::tidy(sp, Some(board), &self.actor())?;
            }
            for (page, own, at) in places {
                // Without a place it goes under what is there.
                let (x, y) = at.unwrap_or_else(|| (0, lowest(&sp.web, &board).map_or(0, |y| y + CARD.1 + GAP)));
                let shown = |sp: &SpaceState| tree.iter().find(|n| n.obj == page).is_some_and(|n| kb::read_pos(&sp.web, &board, &kb::ref_key(&n.origin)).is_some());
                if own || (shown(sp) && at.is_some()) {
                    kb_edit::set_pos(sp, &board, &page, x, y, &self.actor())?;
                } else if !shown(sp) {
                    kb_edit::add_ref(sp, &board, &page, x, y, &self.actor())?;
                }
            }
            for page in off {
                kb_edit::remove_ref(sp, &board, &page, &self.actor())?;
            }
            Ok(board)
        })?;
        if board != kb::ws_obj() {
            self.is_at(board, None)?;
        }
        Ok(say(format!("done\n{}", self.tell_board(&board)?)))
    }
}

/// How far down the lowest card is that has a place on a board.
fn lowest(web: &HashWeb, board: &Id) -> Option<i32> {
    let of = |n: &TreeNode| [kb::pos_key(&n.origin), kb::ref_key(&n.origin)].iter().filter_map(|k| kb::read_pos(web, board, k)).map(|p| p.0.1).max();
    kb::tree_walk(web).iter().filter_map(of).max()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_without_a_place_goes_below() {
        let mut sp = crate::space::in_memory();
        let actor = Actor { author: "ann", at_ms: 1 };
        let board = kb_edit::create_board(&mut sp, None, None, &actor).unwrap();
        assert_eq!(lowest(&sp.web, &board), None);
        let page = kb_edit::create_typst(&mut sp, Some(board), None, &actor).unwrap();
        kb_edit::set_pos(&mut sp, &board, &page, 10, 700, &actor).unwrap();
        assert_eq!(lowest(&sp.web, &board), Some(700));
    }
}
