//! The guide in the settings window: `docs/guide.md`, a page for each "# " heading.

/// One piece of a page. `lead` is the bold start of a paragraph or point.
#[derive(Debug, PartialEq, Clone, Default)]
pub struct Block {
    /// h (heading) | p (paragraph) | li (point) | n (numbered: `mark` has the number) | code
    pub kind: &'static str,
    pub mark: String,
    pub lead: String,
    pub text: String,
}

pub struct Page {
    pub title: String,
    pub blocks: Vec<Block>,
}

/// The gateway's address as the text has it.
const USUAL: &str = "http://127.0.0.1:8090/v1";
const TEXT: &str = include_str!("../docs/guide.md");

/// The pages, with the gateway's address filled in.
pub fn pages(gateway: &str) -> Vec<Page> {
    parse(&if gateway.is_empty() { TEXT.to_string() } else { TEXT.replace(USUAL, gateway) })
}

fn parse(text: &str) -> Vec<Page> {
    let mut pages: Vec<Page> = vec![];
    let mut code = false;
    for line in text.lines() {
        if let Some(t) = line.strip_prefix("# ").filter(|_| !code) {
            pages.push(Page { title: t.trim().into(), blocks: vec![] });
            continue;
        }
        let Some(p) = pages.last_mut() else { continue };
        if line.starts_with("```") {
            code = !code;
        } else if code {
            p.blocks.push(Block { kind: "code", text: line.into(), ..Default::default() });
        } else if let Some(t) = line.strip_prefix("## ") {
            p.blocks.push(Block { kind: "h", text: t.trim().into(), ..Default::default() });
        } else if let Some(t) = line.strip_prefix("- ") {
            p.blocks.push(block("li", "•".into(), t));
        } else if let Some((n, t)) = line.split_once(". ").filter(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
            p.blocks.push(block("n", format!("{n}."), t));
        } else if !line.trim().is_empty() {
            p.blocks.push(block("p", String::new(), line));
        }
    }
    pages
}

fn block(kind: &'static str, mark: String, t: &str) -> Block {
    let plain = |t: &str| t.replace("**", "").replace('`', "").trim().to_string();
    match t.strip_prefix("**").and_then(|r| r.split_once("**")) {
        // the bold start is a line of its own on screen: no colon after it, and what follows starts a sentence
        Some((lead, rest)) => {
            let mut text = plain(rest).chars().collect::<Vec<_>>();
            if let Some(c) = text.first_mut() {
                *c = c.to_uppercase().next().unwrap_or(*c);
            }
            Block { kind, mark, lead: plain(lead).trim_end_matches([':', '.']).into(), text: text.into_iter().collect() }
        }
        None => Block { kind, mark, lead: String::new(), text: plain(t) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guide_reads_as_pages() {
        let p = pages("http://127.0.0.1:9/v1");
        assert_eq!(p[0].title, "Start here");
        assert!(p.len() >= 4 && p.iter().all(|p| !p.blocks.is_empty()));
        assert!(p[0].blocks.contains(&Block { kind: "code", text: "http://127.0.0.1:9/v1".into(), ..Default::default() }));
        for b in p.iter().flat_map(|p| &p.blocks) {
            assert!(!b.text.contains("**") && !b.text.contains('`') && !b.text.contains('{') && !b.lead.contains('*'), "{b:?}");
        }
        assert_eq!(parse("# A\n- **One:** two `x`\n2. **Go.** Now")[0].blocks, [
            Block { kind: "li", mark: "•".into(), lead: "One".into(), text: "Two x".into() },
            Block { kind: "n", mark: "2.".into(), lead: "Go".into(), text: "Now".into() },
        ]);
    }
}
