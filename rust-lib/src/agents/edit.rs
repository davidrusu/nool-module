//! A change of a page in steps, made as one: all of them or none.
//!
//! The steps are first gone through on the page as the agent has it in mind (`Plan`), each on what
//! those before it left. Whatever cannot be is found there, before anything is written. What is
//! left to do (`Do`) is then written into the page as it is now, block by block at the version the
//! agent has of it, so that what others wrote meanwhile stays (seen.rs).

use super::*;

/// A block that is told as a whole when it was changed; of a longer one it is what is other.
const WHOLE: usize = 1500;

#[derive(Debug)]
enum Do {
    /// `gone` units go at `at`, and `put` comes in their place. What others write right before or
    /// after them stays on its side: `put` goes in after the `first` of them.
    Write { block: Id, at: usize, first: usize, gone: usize, put: String },
    Open { after: Option<Id>, origin: Id, text: String },
    Move { block: Id, beside: Id, below: bool },
    Delete(Id),
    Split { block: Id, at: usize, origin: Id },
    Join { block: Id, into: Id },
    Limit { block: Id, seconds: u32 },
}

struct Plan {
    /// The blocks as the agent has them.
    mine: Vec<(Id, String)>,
    /// Those that are on the page, and what others have made of some since.
    here: Vec<Id>,
    theirs: HashMap<Id, String>,
    typst: bool,
    /// Those that somebody's caret is in.
    taken: HashSet<Id>,
    todo: Vec<Do>,
    /// Those whose text the steps change.
    touched: Vec<Id>,
    opened: Vec<Id>,
}

/// What a change came to.
#[derive(Debug, Default)]
pub(super) struct Edited {
    pub touched: Vec<Id>,
    pub opened: Vec<Id>,
    /// Those that others changed too, since the cursor.
    pub merged: Vec<Id>,
    pub caret: Option<(Id, usize)>,
}

impl Plan {
    fn new(web: &HashWeb, known: &Reading) -> Self {
        let now = kb::source(web, &known.page);
        let had: HashMap<_, _> = known.seen.blocks.iter().map(|(b, t)| (b, t)).collect();
        Plan {
            mine: known.seen.blocks.clone(),
            here: now.iter().map(|b| b.obj).collect(),
            theirs: now.into_iter().filter(|b| had.get(&b.obj) != Some(&&b.text)).map(|b| (b.obj, b.text)).collect(),
            typst: is_typst(kb::page_kind(web, &known.page).as_deref()),
            taken: known.taken.clone(),
            todo: Vec::new(),
            touched: Vec::new(),
            opened: Vec::new(),
        }
    }

    fn step(&mut self, web: &HashWeb, step: &Json) -> HubResult<()> {
        let text = |key: &str| step[key].as_str().ok_or_else(|| HubError::invalid(format!("`{key}` is missing, or no text")));
        let written = |text: &str| links::whole(web, &clean(text));
        match step["do"].as_str().unwrap_or_default() {
            "replace" => self.replace(text("block")?, &links::whole(web, &text("old")?.replace("\r\n", "\n")), &written(text("new")?)),
            "insert" => {
                let blocks = step["blocks"].as_array().filter(|b| !b.is_empty()).ok_or_else(|| HubError::invalid("`blocks` is missing, or no list"))?;
                let blocks = blocks.iter().map(|b| b.as_str().map(written).ok_or_else(|| HubError::invalid("`blocks` is a list of texts")));
                self.insert(step["after"].as_str(), blocks.collect::<HubResult<_>>()?)
            }
            "move" => self.move_to(text("block")?, text("after")?),
            "delete" => self.delete(text("block")?),
            "split" => self.split(text("block")?, &links::whole(web, text("before")?)),
            "join" => self.join(text("block")?, step["between"].as_str().unwrap_or("\n")),
            "limit" => self.limit(text("block")?, step["seconds"].as_u64()),
            other => Err(HubError::invalid(format!("there is no step {other:?}: `do` is one of replace, insert, move, delete, split, join and limit"))),
        }
    }

    // -- where --

    /// Where a block is in what the agent has.
    fn known(&self, said: &str) -> HubResult<usize> {
        let id = meant(self.mine.iter().map(|b| b.0), said, "block at this cursor")?;
        Ok(self.mine.iter().position(|b| b.0 == id).expect("it is one of them"))
    }

    /// As `known`, of one that is still there.
    fn still(&self, said: &str) -> HubResult<usize> {
        let i = self.known(said)?;
        if self.here.contains(&self.mine[i].0) { Ok(i) } else { Err(HubError::not_found(format!("block {} has been deleted since you read it", short(&self.mine[i].0)))) }
    }

    /// The block to be after, when it is to be after the one at `i`: if that is gone, the nearest
    /// above it that is not. `but` is none.
    fn above(&self, i: usize, but: Option<Id>) -> Option<Id> {
        self.mine[..=i].iter().rev().map(|b| b.0).find(|b| self.here.contains(b) && Some(*b) != but)
    }

    /// The only place in a block that has these words, in bytes.
    fn words(&self, i: usize, words: &str, key: &str) -> HubResult<usize> {
        let text = &self.mine[i].1;
        match text.matches(words).count() {
            1 if !words.is_empty() => Ok(text.find(words).expect("it is there once")),
            0 => Err(HubError::invalid(format!("`{key}` is not in block {}, which said at this cursor, and after the steps before:\n{text}", short(&self.mine[i].0)))),
            _ => Err(HubError::invalid(format!("`{key}` is in block {} more than once, or empty: give more of what is around it", short(&self.mine[i].0)))),
        }
    }

    // -- the steps --

    fn write(&mut self, i: usize, at: usize, first: usize, gone: usize, put: &str) {
        let (block, text) = &mut self.mine[i];
        self.todo.push(Do::Write { block: *block, at: units(&text[..at]), first, gone: units(&text[at..at + gone]), put: put.into() });
        text.replace_range(at..at + gone, put);
        if !self.touched.contains(block) {
            self.touched.push(*block);
        }
    }

    fn replace(&mut self, block: &str, old: &str, new: &str) -> HubResult<()> {
        let i = self.still(block)?;
        let at = if old.is_empty() && self.mine[i].1.is_empty() { 0 } else { self.words(i, old, "old")? };
        let (from, gone, put) = differs(old, new);
        let first = old[from..from + gone].chars().next().map_or(0, char::len_utf16);
        self.write(i, at + from, first, gone, put);
        Ok(())
    }

    fn insert(&mut self, after: Option<&str>, blocks: Vec<String>) -> HubResult<()> {
        let mut blocks = blocks.into_iter();
        // Where it goes in what the agent has, and which block it is to be after on the page.
        let (mut at, mut after) = match after {
            Some("start") => (0, None),
            None | Some("end") => (self.mine.len(), self.here.last().copied()),
            Some(b) => { let i = self.known(b)?; (i + 1, self.above(i, None)) }
        };
        // One that is empty and all there is takes the first of them, if nobody is about to write in it.
        if let [only] = self.here[..]
            && !self.taken.contains(&only)
            && !self.theirs.contains_key(&only)
            && let Some(i) = self.mine.iter().position(|b| b.0 == only && b.1.is_empty())
        {
            self.write(i, 0, 0, 0, &blocks.next().unwrap_or_default());
            self.touched.retain(|b| *b != only);
            self.opened.push(only);
            (at, after) = (i + 1, Some(only));
        }
        for text in blocks {
            let origin = kb_edit::random_origin()?;
            let block = object_id(KIND_SEQ, &origin);
            self.todo.push(Do::Open { after, origin, text: text.clone() });
            self.here.insert(after.map_or(0, |a| self.place(&a) + 1), block);
            self.mine.insert(at, (block, text));
            self.opened.push(block);
            (at, after) = (at + 1, Some(block));
        }
        Ok(())
    }

    /// Where a block is on the page.
    fn place(&self, block: &Id) -> usize {
        self.here.iter().position(|b| b == block).expect("it is on the page")
    }

    fn move_to(&mut self, block: &str, after: &str) -> HubResult<()> {
        let from = self.still(block)?;
        let block = self.mine[from].0;
        let (to, above) = match after {
            "start" => (None, None),
            "end" => (Some(self.mine.len() - 1), self.here.iter().rev().find(|b| **b != block).copied()),
            _ => { let i = self.known(after)?; (Some(i), self.above(i, Some(block))) }
        };
        if to == Some(from) && after != "end" {
            return Err(HubError::invalid("a block cannot go after itself"));
        }
        let moved = self.mine.remove(from);
        self.mine.insert(to.map_or(0, |i| if i >= from { i } else { i + 1 }), moved);
        let was = self.place(&block);
        self.here.remove(was);
        let is = above.map_or(0, |a| self.place(&a) + 1);
        let beside = above.or(self.here.first().copied());
        self.here.insert(is, block);
        if let Some(beside) = beside.filter(|_| was != is) {
            self.todo.push(Do::Move { block, beside, below: above.is_some() });
        }
        Ok(())
    }

    fn delete(&mut self, block: &str) -> HubResult<()> {
        let i = self.known(block)?;
        let block = self.mine[i].0;
        if !self.here.contains(&block) {
            self.mine.remove(i); // somebody was first
            return Ok(());
        }
        if let Some(now) = self.theirs.get(&block) {
            return Err(HubError::invalid(format!("block {} has been changed since you read it, and says:\n{now}\nTake a cursor from wait_for_changes if it is still to go", short(&block))));
        }
        if self.here.len() == 1 {
            // A page keeps its last block.
            let all = self.mine[i].1.len();
            self.write(i, 0, 0, all, "");
            return Ok(());
        }
        self.mine.remove(i);
        self.here.retain(|b| *b != block);
        self.touched.retain(|b| *b != block);
        self.opened.retain(|b| *b != block);
        self.todo.push(Do::Delete(block));
        Ok(())
    }

    fn split(&mut self, block: &str, before: &str) -> HubResult<()> {
        let i = self.still(block)?;
        let at = self.words(i, before, "before")?;
        let kept = self.mine[i].1[..at].trim_end().len();
        if kept == 0 {
            return Err(HubError::invalid("nothing is before these words: the block begins with them"));
        }
        // The spaces between the two parts belong to neither.
        self.write(i, kept, 0, at - kept, "");
        let origin = kb_edit::random_origin()?;
        let (block, new) = (self.mine[i].0, object_id(KIND_SEQ, &origin));
        let rest = self.mine[i].1.split_off(kept);
        self.todo.push(Do::Split { block, at: units(&self.mine[i].1), origin });
        self.here.insert(self.place(&block) + 1, new);
        self.mine.insert(i + 1, (new, rest));
        self.touched.push(new);
        if let Some(now) = self.theirs.get(&block).cloned() {
            self.theirs.insert(new, now);
        }
        Ok(())
    }

    fn join(&mut self, block: &str, between: &str) -> HubResult<()> {
        let i = self.still(block)?;
        let Some(next) = self.mine.get(i + 1).map(|b| b.0) else { return Err(HubError::invalid("there is no block after it")) };
        self.still(&hex::encode(next.0))?;
        let (into, end) = (self.mine[i].0, self.mine[i].1.len());
        let between = if end == 0 || self.mine[i + 1].1.is_empty() { "" } else { between };
        self.write(i, end, 0, 0, between);
        let (_, rest) = self.mine.remove(i + 1);
        self.mine[i].1.push_str(&rest);
        self.here.retain(|b| *b != next);
        self.touched.retain(|b| *b != next);
        self.opened.retain(|b| *b != next);
        if let Some(now) = self.theirs.remove(&next) {
            self.theirs.insert(into, now);
        }
        self.todo.push(Do::Join { block: next, into });
        Ok(())
    }

    fn limit(&mut self, block: &str, seconds: Option<u64>) -> HubResult<()> {
        let i = self.still(block)?;
        let seconds = seconds.filter(|s| (1..=60).contains(s)).ok_or_else(|| HubError::invalid("`seconds` is from 1 to 60"))?;
        if !self.typst {
            return Err(HubError::invalid("only blocks of a Typst page run, and have a time to do so"));
        }
        self.todo.push(Do::Limit { block: self.mine[i].0, seconds: seconds as u32 });
        Ok(())
    }
}

impl Reading {
    /// Makes the steps, or none of them. `each` is told before one is written and after it.
    pub(super) fn edit(&mut self, sp: &mut SpaceState, steps: &[Json], each: &dyn Fn(&mut SpaceState, bool)) -> HubResult<Edited> {
        let mut plan = Plan::new(&sp.web, self);
        for (i, step) in steps.iter().enumerate() {
            let of = |mut e: HubError| {
                e.detail = format!("Nothing is changed, for step {} cannot be made: {}", i + 1, e.detail);
                e
            };
            plan.step(&sp.web, step).map_err(of)?;
        }
        let Plan { mine, todo, touched, opened, .. } = plan;
        // The version the agent has of each block that it has read, and then of what it made of it.
        let mut at: HashMap<Id, u64> = self.versions.iter().map(|(b, v)| (*b, sp.seen.hold(*b, v))).collect();
        let mut done = Edited { touched, opened, ..Edited::default() };
        // Words that are gone have nothing in their place: what is there now is somebody else's.
        let mut written = HashSet::new();
        for one in &todo {
            let Do::Write { block, at: from, gone, put, .. } = one else { continue };
            // Behind the first change to a block its places are no longer those of its version.
            let Some(base) = at.get(block).filter(|_| written.insert(*block)) else { continue };
            if *gone > 0 && !put.is_empty() {
                let (start, end) = kb_edit::now_range(sp, block, Some(*base), *from, from + gone)?;
                if start == end {
                    return Err(HubError::invalid(format!("Nothing is changed: somebody has rewritten the words to replace in block {} since you read them. It says now:\n{}", short(block), kb::text_of(&sp.web, block))));
                }
            }
        }
        for one in todo {
            each(sp, false);
            let caret = one.make(sp, &self.page, &mut at);
            each(sp, true);
            done.caret = caret?.or(done.caret);
        }
        for b in &done.touched {
            let now = kb::text_of(&sp.web, b);
            if mine.iter().any(|m| m.0 == *b && m.1 != now) {
                done.merged.push(*b);
            }
            // It is told what they say now, whoever wrote it.
            self.seen.says(b, &now);
        }
        Ok(done)
    }
}

impl Do {
    /// Answers with where the caret is after it. `versions`: of the blocks, as the agent has them.
    fn make(self, sp: &mut SpaceState, page: &Id, versions: &mut HashMap<Id, u64>) -> HubResult<Option<(Id, usize)>> {
        let caret = match self {
            Do::Write { block, at, first, gone, put } => {
                let mut rev = kb_edit::edit_seen(sp, &block, versions.get(&block).copied(), at + first, 0, &put)?;
                rev = kb_edit::edit_seen(sp, &block, Some(rev), at + first + units(&put), gone - first, "")?;
                rev = kb_edit::edit_seen(sp, &block, Some(rev), at, first, "")?;
                versions.insert(block, rev);
                (block, kb_edit::now(sp, &block, Some(rev), at + units(&put))?)
            }
            Do::Open { after, origin, text } => {
                let block = kb_edit::open_block(sp, page, after, origin)?;
                kb_edit::insert_text(sp, &block, 0, &text)?;
                (block, units(&text))
            }
            Do::Move { block, beside, below } => {
                use crate::generated::nool_module_types::nool::KbDropBlockRequest_Dir as Dir;
                let origin = |b: &Id| sp.web.seq(b).map(|s| s.origin()).ok_or_else(|| HubError::not_found("no such block"));
                let (src, to) = (origin(&block)?, origin(&beside)?);
                kb_edit::drop_block(sp, page, &src, &to, if below { &Dir::Bottom } else { &Dir::Top })?;
                (block, 0)
            }
            Do::Delete(block) => {
                kb_edit::delete_block(sp, page, &block)?;
                return Ok(None);
            }
            Do::Split { block, at, origin } => {
                let split = kb_edit::split_block(sp, page, &block, versions.get(&block).copied(), at, origin)?;
                versions.extend([(block, split.rev), (split.new, split.new_rev)]);
                (split.new, 0)
            }
            Do::Join { block, into } => {
                let rev = kb_edit::join_block(sp, page, &block, versions.get(&block).copied(), &into, versions.get(&into).copied())?;
                versions.insert(into, rev);
                return Ok(None);
            }
            Do::Limit { block, seconds } => {
                let kind = if seconds == kb::LIMIT { String::new() } else { format!("typst:{seconds}") };
                kb_edit::set_block_kind(sp, page, &block, &kind)?;
                (block, 0)
            }
        };
        Ok(Some(caret))
    }
}

impl Call<'_> {
    pub(super) fn edit(&self) -> HubResult<Content> {
        let steps = self.args["steps"].as_array().filter(|s| !s.is_empty()).ok_or_else(|| HubError::invalid("`steps` is missing, or no list"))?;
        let ((page, was, done), next) = self.at_cursor(|sp, known| {
            let (page, was) = (known.page, known.seen.blocks.clone());
            // Each is a step of its own to undo, for one may go on with what another carried off;
            // `author` has them go together.
            let each = |sp: &mut SpaceState, done: bool| if done { self.step_done(sp) } else { sp.undo.begin(Scope::Agent(self.n, page), Kind::Other) };
            Ok((page, was, known.edit(sp, steps, &each)?))
        })?;
        self.is_at(page, done.caret)?;
        let mut out = next.tell();
        let now: HashMap<Id, String> = self.web(|web| Ok(kb::source(web, &page).into_iter().map(|b| (b.obj, b.text)).collect()))?;
        for b in &done.touched {
            let Some(text) = now.get(b) else { continue };
            let merged = done.merged.contains(b);
            if merged {
                out.push_str("Others have changed this block since your cursor too. Nothing is lost; with both it says:\n");
            }
            match was.iter().find(|w| w.0 == *b) {
                Some((_, had)) if text.len() > WHOLE && !merged => { writeln!(out, "block {} is long; what is other in it: {}", short(b), difference(had, text)).ok(); }
                _ => tell_block(&mut out, b, text),
            }
        }
        for b in &done.opened {
            writeln!(out, "new block {}: {}", short(b), clipped(now.get(b).and_then(|t| t.lines().next()).unwrap_or_default(), 60)).ok();
        }
        let ours: Vec<Id> = done.touched.iter().chain(&done.opened).copied().collect();
        self.tell_wrong(&page, &ours, &mut out)?;
        Ok(say(out))
    }
}

/// What the steps would make of the page, were nobody else on it.
#[cfg(test)]
pub(super) fn goes(sp: &SpaceState, known: &Reading, steps: &[Json]) -> HubResult<Vec<String>> {
    let mut plan = Plan::new(&sp.web, known);
    steps.iter().try_for_each(|s| plan.step(&sp.web, s))?;
    Ok(plan.mine.into_iter().filter(|b| plan.here.contains(&b.0)).map(|b| b.1).collect())
}
