//! What agents do beside a page's text: files, what code comes to, putting things elsewhere, the
//! comments of a space, and what was before.

use super::*;
use crate::{trash, version};

/// The most of a value that is told.
const VALUE: usize = 20_000;
const HISTORY: usize = 40;

impl Call<'_> {
    // -- files --

    /// The files a page can read: its own, the formatting's, and those it names of other pages.
    fn files(&self, page: &Id) -> HubResult<Vec<(String, Id, Option<usize>)>> {
        self.web(|web| {
            let files = kb::files(web, page, &kb::source(web, page));
            let size = |id: &Id| match web.resolve(id)? { Value::Bytes(b) => Some(b.len()), _ => None };
            Ok(files.into_iter().map(|(name, id)| { let size = size(&id); (name, id, size) }).collect())
        })
    }

    pub(super) fn tell_files(&self, page: &Id, out: &mut String) -> HubResult<()> {
        let files = self.files(page)?;
        if files.is_empty() {
            return Ok(());
        }
        out.push_str("\nFiles it can read:\n");
        for (name, _, size) in files {
            writeln!(out, "  {name}, {}", size.map_or("still on its way".into(), kilobytes)).ok();
        }
        Ok(())
    }

    /// `nool-mcp` has read the file, when it was given a path.
    pub(super) fn add_file(&self) -> HubResult<Content> {
        let name = clean(self.text("name")?).replace(['\n', '"', '\\'], " ");
        let bytes = match self.args["data"].as_str() {
            Some(data) => hex::decode(data).map_err(|_| HubError::invalid("the file did not come over whole"))?,
            None => self.text("text")?.as_bytes().to_vec(),
        };
        let size = bytes.len();
        let file = Value::Bytes(bytes);
        let max = self.shared.max_frame();
        if 1 + file.encoded().len() > max {
            return Err(HubError::too_large(format!("{name} has {}, and at most {} fit: make it smaller, or leave out what the page does not need", kilobytes(size), kilobytes(max - 64))));
        }
        let ((page, block), next) = self.change(|sp, known| {
            if !is_typst(kb::page_kind(&sp.web, &known.page).as_deref()) {
                return Err(HubError::invalid("only Typst pages take files"));
            }
            let here: Vec<Id> = kb::source(&sp.web, &known.page).iter().map(|b| b.obj).collect();
            let after = match self.args["after"].as_str() {
                Some(b) => known.after(b, &here)?,
                None => None,
            };
            let after = after.or(here.last().copied()).ok_or_else(|| HubError::invalid("the page has no block to put it after"))?;
            Ok((known.page, kb_edit::insert_file(sp, &known.page, &after, &file, &name)?.1))
        })?;
        self.is_at(page, Some((block, 0)))?;
        let mut out = next.tell();
        out.push_str("The block that uses it, to be changed as you need it:\n");
        self.tell_written(&page, Some(&[block]), &mut out)?;
        Ok(say(out))
    }

    pub(super) fn read_file(&self) -> HubResult<Content> {
        let page = self.page()?;
        self.is_at(page, None)?;
        let name = self.text("name")?.trim();
        let files = self.files(&page)?;
        let Some((_, id, _)) = files.iter().find(|f| f.0 == name) else {
            return Err(HubError::not_found(format!("the page has no file {name:?}; read_page tells which it has")));
        };
        let Some(Value::Bytes(bytes)) = self.web(|web| Ok(web.resolve(id)))? else {
            return Err(HubError::not_found("the file is still on its way here: try again later"));
        };
        if let Some(kind) = kb::sniff_image(&bytes) {
            return Ok(vec![json!({ "type": "image", "data": base64(&bytes), "mimeType": kind })]);
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            return Err(HubError::invalid(format!("{name} is neither text nor a picture; it has {}", kilobytes(bytes.len()))));
        };
        let from = self.args["line"].as_u64().map_or(1, |l| l.max(1) as usize);
        let (all, mut out, mut to) = (text.lines().count(), String::new(), from - 1);
        for line in text.lines().skip(from - 1) {
            if !out.is_empty() && out.len() + line.len() > PART {
                break;
            }
            out.push_str(&clipped(line, PART));
            out.push('\n');
            to += 1;
        }
        let rest = if to < all { format!("; the rest from line {}", to + 1) } else { String::new() };
        Ok(say(format!("{name}, lines {from} to {to} of {all}{rest}\n{out}")))
    }

    // -- what code comes to --

    pub(super) fn compute(&self) -> HubResult<Content> {
        let page = self.page()?;
        let code = self.text("code")?.trim().trim_start_matches('#');
        let at = self.args["block"].as_str().map(|b| self.block(&page, b)).transpose()?;
        self.is_at(page, at.map(|b| (b, 0)))?;
        if !is_typst(self.web(|web| Ok(kb::page_kind(web, &page)))?.as_deref()) {
            return Err(HubError::invalid("only Typst pages compute"));
        }
        let (blocks, drawn, _) = self.set(&page)?;
        let i = at.and_then(|b| blocks.iter().position(|x| x.0 == b)).unwrap_or(blocks.len().saturating_sub(1));
        // The page was just set, so its process is there to be asked.
        let line = lock(&self.shared.agents.set).as_ref().filter(|s| s.0 == page).map(|s| s.1.line());
        let about = line.and_then(|l| l.look(i, code, 0, What::Comes).about);
        let Some(about) = about else {
            return Err(HubError::failed("it takes too long, or Typst broke down on it"));
        };
        if about.name.is_empty() {
            let mut out = format!("That is a mistake: {}\n", about.says);
            tell_mistakes(&mut out, &blocks[..=i.min(blocks.len() - 1)], &drawn, None);
            return Err(HubError::invalid(out));
        }
        let (size, says) = (about.says.len(), clipped(&about.says, VALUE));
        let more = if says.len() < size { format!("\nThat is the beginning of {}: ask for a part of it, or for its length", kilobytes(size)) } else { String::new() };
        Ok(say(format!("{}: {says}{more}", about.name)))
    }

    // -- putting things elsewhere --

    pub(super) fn move_page(&self) -> HubResult<Content> {
        let page = self.page()?;
        let to = self.args["on"].as_str();
        self.author(|sp| {
            let tree = kb::tree_walk(&sp.web);
            let board = match to {
                Some(on) => meant(tree.iter().map(|n| n.obj), on, "board")?,
                None => kb::ws_obj(),
            };
            sp.undo.begin(Scope::Agent(self.n, page), Kind::Other);
            let moved = kb_edit::reparent(sp, &page, &board, None, &self.actor());
            moved.map_err(|e| if e.detail == "loop" { HubError::invalid("a board cannot be put on itself, or on one that is on it") } else { e })
        })?;
        self.is_at(page, None)?;
        Ok(say("moved"))
    }

    pub(super) fn move_blocks(&self) -> HubResult<Content> {
        let said = self.texts("blocks")?;
        let (page, next) = self.change(|sp, known| {
            let here: Vec<Id> = kb::source(&sp.web, &known.page).iter().map(|b| b.obj).collect();
            let mut blocks = Vec::new();
            for said in &said {
                let block = known.block(said)?.0;
                if !here.contains(&block) {
                    return Err(HubError::not_found(format!("nothing is moved: block {} has been deleted since you read it", short(&block))));
                }
                blocks.push(block);
            }
            let stay: Vec<Id> = here.iter().filter(|b| !blocks.contains(b)).copied().collect();
            let mut after = match self.text("after")? {
                "start" => None,
                b => {
                    let named = known.block(b)?.0;
                    if blocks.contains(&named) {
                        return Err(HubError::invalid("`after` is one of the blocks that are to be moved"));
                    }
                    known.after(b, &stay)?
                }
            };
            use crate::generated::nool_module_types::nool::KbDropBlockRequest_Dir as Dir;
            let origin = |sp: &SpaceState, b: &Id| sp.web.seq(b).map(|s| s.origin()).ok_or_else(|| HubError::not_found("no such block"));
            for block in blocks {
                let (src, beside, dir) = match (after, stay.first()) {
                    (Some(a), _) => (block, a, Dir::Bottom),
                    (None, Some(first)) => (block, *first, Dir::Top),
                    (None, None) => { after = Some(block); continue }
                };
                let (from, to) = (origin(sp, &src)?, origin(sp, &beside)?);
                kb_edit::drop_block(sp, &known.page, &from, &to, &dir)?;
                after = Some(block);
            }
            Ok(known.page)
        })?;
        self.is_at(page, None)?;
        let mut out = format!("moved\n{}", next.tell());
        self.tell_written(&page, Some(&[]), &mut out)?;
        Ok(say(out))
    }

    // -- comments --

    pub(super) fn list_comments(&self) -> HubResult<Content> {
        let space = self.space()?;
        let pages = self.web(|web| Ok(kb::tree_walk(web)))?;
        let (mut out, mut more) = (String::new(), 0);
        for n in &pages {
            let threads = self.shared.with_space(space, |sp| threads_of(sp, &n.obj))?;
            if threads.is_empty() {
                continue;
            }
            let mut on = format!("page {} “{}”\n", short(&n.obj), n.title());
            threads.iter().for_each(|t| t.tell(&mut on));
            if out.len() + on.len() > PART { more += threads.len() } else { out.push_str(&on) }
        }
        if more > 0 {
            writeln!(out, "and {more} more threads, on pages further down").ok();
        }
        Ok(say(if out.is_empty() { "There are no open comments.".into() } else { out }))
    }

    // -- what was before --

    pub(super) fn list_trash(&self) -> HubResult<Content> {
        self.web(|web| {
            let mut out = String::new();
            for p in trash::pages(web) {
                let kind = if matches!(p.kind, crate::generated::nool_module_types::nool::KbDeletedPage_Kind::Board) { "board" } else { "page" };
                writeln!(out, "{kind} {} “{}”, deleted {} by {}{}", short(&core_id(&p.obj)), p.title, ago(p.at_ms), name_of(&p.author, false), if p.edited { ", and written in since" } else { "" }).ok();
            }
            Ok(say(if out.is_empty() { "The trash is empty.".into() } else { out }))
        })
    }

    pub(super) fn restore_page(&self) -> HubResult<Content> {
        let said = self.text("page")?;
        let page = self.author(|sp| {
            let page = meant(trash::pages(&sp.web).iter().map(|p| core_id(&p.obj)), said, "page in the trash")?;
            trash::put_back(sp, &page, &self.actor())?;
            Ok(page)
        })?;
        self.is_at(page, None)?;
        Ok(say("It is back where it was."))
    }

    pub(super) fn page_history(&self) -> HubResult<Content> {
        let page = self.page()?;
        self.is_at(page, None)?;
        self.web(|web| {
            // When, and what; those that wrote are told once for all their blocks.
            let mut all: Vec<(u64, String)> = Vec::new();
            let blocks: Vec<Id> = kb::source(web, &page).iter().map(|b| b.obj).collect();
            for w in hands::read(web) {
                let n = blocks.iter().filter(|b| w.in_block(b)).count();
                if n > 0 {
                    all.push((w.at_ms, format!("{} wrote in {}", writer(&w), if n == 1 { "a block".into() } else { format!("{n} blocks") })));
                }
            }
            for e in kb::board_log(web, usize::MAX).into_iter().filter(|e| core_id(&e.node) == page) {
                let did = match e.op.as_str() {
                    "create" => "made it".into(),
                    "rename" => format!("called it “{}”", e.title),
                    "delete" => "deleted it".into(),
                    "put_back" => "put it back".into(),
                    "reparent" => "moved it to another board".into(),
                    "move" => continue,
                    op => op.replace('_', " "),
                };
                all.push((e.at_ms, format!("{} {did}", name_of(&e.author, false))));
            }
            for c in version::review_of(web, &page).commits {
                let note = if c.note.is_empty() { String::new() } else { format!(": {}", clipped(&c.note, GIST)) };
                all.push((c.at_ms, format!("{} committed version {}{note}", name_of(&c.author, false), short(&c.version))));
            }
            all.sort_by_key(|a| std::cmp::Reverse(a.0));
            // The same again, next to it, is told once.
            all.dedup_by(|a, b| a.1 == b.1);
            let mut out: String = all.iter().take(HISTORY).map(|(at, what)| format!("{}: {what}\n", ago(*at))).collect();
            if all.len() > HISTORY {
                writeln!(out, "and {} things before that", all.len() - HISTORY).ok();
            }
            Ok(say(if out.is_empty() { "Nothing is known of it.".into() } else { out }))
        })
    }

    /// The page as it was committed.
    pub(super) fn read_version(&self, page: &Id, said: &str) -> HubResult<Content> {
        self.web(|web| {
            let commits = version::review_of(web, page).commits;
            let mut ids: Vec<Id> = commits.iter().map(|c| c.version).collect();
            ids.sort();
            ids.dedup();
            let at = version::web_at(web, &meant(ids, said, "version of this page")?)?;
            let title = at.kv(page).and_then(|kv| kb::strings_of(&at, kv, "title").into_iter().next()).unwrap_or_default();
            let mut out = format!("“{title}”, as it was committed. Here is no cursor: read the page as it is to change it.\n");
            for b in kb::source(&at, page) {
                if out.len() + b.text.len() > PART {
                    out.push_str("── it goes on ──\n");
                    break;
                }
                tell_block(&mut out, &b.obj, &b.text);
            }
            Ok(say(out))
        })
    }
}

/// As people say how much is in a file.
fn kilobytes(n: usize) -> String {
    if n < 1000 { format!("{n} bytes") } else { format!("{} KB", n.div_ceil(1000)) }
}

fn ago(at_ms: u64) -> String {
    let min = unix_ms().saturating_sub(at_ms) / 60_000;
    match min {
        0 => "just now".into(),
        1..60 => format!("{min} min ago"),
        60..1440 => format!("{} h ago", min / 60),
        _ => format!("{} days ago", min / 1440),
    }
}

/// Who wrote, and whose agent that is.
pub(super) fn writer(w: &hands::Wrote) -> String {
    let who = name_of(&w.who, false);
    w.of.as_ref().map_or(who.clone(), |of| format!("{who}, for {}", name_of(of, false)))
}

/// Who wrote in a block, since something: `new` are the lines of the log that came after. If none
/// did, whoever goes on from before.
pub(super) fn by(hands: &[hands::Wrote], new: &HashSet<Id>, block: &Id) -> String {
    let mut all: Vec<String> = Vec::new();
    let its = || hands.iter().filter(|w| w.in_block(block));
    for w in its().filter(|w| new.contains(&w.id)).map(writer) {
        if !all.contains(&w) {
            all.push(w);
        }
    }
    if all.is_empty() {
        all.extend(its().next_back().map(writer));
    }
    if all.is_empty() { String::new() } else { format!(", by {}", all.join(" and ")) }
}

/// What is other in a text, with some words around it: `[old → new]`, `[+new]`, `[-old]`.
pub(super) fn difference(old: &str, new: &str) -> String {
    use crate::generated::nool_module_types::nool::KbChangePart_Op as Op;
    const AROUND: usize = 30;
    let parts = version::words(old, new);
    let (mut out, last) = (String::new(), parts.len().saturating_sub(1));
    let mut gone = "";
    for (i, p) in parts.iter().enumerate() {
        let text = p.text.as_str();
        match p.op {
            Op::Removed => gone = text,
            Op::Added if gone.is_empty() => { write!(out, "[+{}]", clipped(text, GIST)).ok(); }
            Op::Added => { write!(out, "[{} → {}]", clipped(std::mem::take(&mut gone), GIST), clipped(text, GIST)).ok(); }
            Op::Same => {
                if !gone.is_empty() {
                    write!(out, "[-{}]", clipped(std::mem::take(&mut gone), GIST)).ok();
                }
                let letters: Vec<char> = text.chars().collect();
                let (head, tail) = (if i == 0 { 0 } else { AROUND }, if i == last { 0 } else { AROUND });
                if letters.len() <= head + tail {
                    out.push_str(text);
                } else {
                    out.extend(&letters[..head]);
                    out.push('…');
                    out.extend(&letters[letters.len() - tail..]);
                }
            }
        }
    }
    if !gone.is_empty() {
        write!(out, "[-{}]", clipped(gone, GIST)).ok();
    }
    out.replace('\n', " ⏎ ")
}
