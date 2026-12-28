//! Links to pages, and to the blocks on them: `nool:<page>` and `nool:<page>/<block>`.
//!
//! An agent has ids as they are shown to it, shortened, and writes them so. A link is kept with all
//! of both, for what begins one id today may begin two tomorrow.

use super::*;

const SCHEME: &str = "nool:";

/// Each link to a page in a text: where its ids are, and those.
fn ids(text: &str) -> Vec<(std::ops::Range<usize>, &str, Option<&str>)> {
    let hex = |from: usize| {
        let len = text[from..].bytes().take_while(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')).count();
        (4..=64).contains(&len).then(|| &text[from..from + len])
    };
    let link = |at: usize| {
        let from = at + SCHEME.len();
        let page = hex(from)?;
        let mut end = from + page.len();
        let block = if text[end..].starts_with('/') { hex(end + 1) } else { None };
        end += block.map_or(0, |b| b.len() + 1);
        // Not the start of a word, or of a space's name.
        let over = text[end..].chars().next().is_none_or(|c| !c.is_alphanumeric() && !matches!(c, '~' | '-' | '_'));
        over.then_some((from..end, page, block))
    };
    text.match_indices(SCHEME).filter_map(|(at, _)| link(at)).collect()
}

/// The page and the block a link leads to.
fn leads(web: &HashWeb, pages: &[TreeNode], page: &str, block: Option<&str>) -> HubResult<(Id, Option<Id>)> {
    let page = meant(pages.iter().map(|n| n.obj), page, "page")?;
    let block = block.map(|b| meant(kb::source(web, &page).iter().map(|b| b.obj), b, "block on that page")).transpose()?;
    Ok((page, block))
}

/// The text with whole ids in its links. One that leads nowhere stays as it is: it is told of after
/// (`dead`).
pub(super) fn whole(web: &HashWeb, text: &str) -> String {
    let all = ids(text);
    if all.is_empty() {
        return text.into();
    }
    let pages = kb::tree_walk(web);
    let mut out = text.to_string();
    for (at, page, block) in all.into_iter().rev() {
        if let Ok((page, block)) = leads(web, &pages, page, block) {
            let block = block.map(|b| format!("/{}", hex::encode(b.0))).unwrap_or_default();
            out.replace_range(at, &(hex::encode(page.0) + &block));
        }
    }
    out
}

/// The links of a page that lead nowhere, and why.
pub(super) fn dead(web: &HashWeb, page: &Id) -> Vec<(Id, String, String)> {
    let blocks = kb::source(web, page);
    let pages = std::cell::LazyCell::new(|| kb::tree_walk(web));
    let mut out = Vec::new();
    for b in &blocks {
        for (at, page, block) in ids(&b.text) {
            let why = match leads(web, &pages, page, block) {
                // A link that is not whole is followed by nobody.
                Ok(_) if page.len() == 64 && block.is_none_or(|b| b.len() == 64) => continue,
                Ok(_) => "its ids are not whole: write the link again with `replace`".into(),
                Err(e) => e.detail,
            };
            out.push((b.obj, format!("{SCHEME}{}", &b.text[at]), why));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_are_found() {
        let of = |t: &str| ids(t).into_iter().map(|(_, p, b)| format!("{p} {}", b.unwrap_or("-"))).collect::<Vec<_>>();
        assert_eq!(of(r#"#link("nool:ab12cd34")[x] and #link("nool:ab12/0099ff")[y]"#), ["ab12cd34 -", "ab12 0099ff"]);
        assert_eq!(of("nool:abc nool:beef~0123456789abcdef nool:beefy nool:"), Vec::<String>::new());
    }
}
