//! The docs that come with the app, as they were when it was built: the gateway gives them out under /docs, for
//! people and for LLMs. They're also in the `docs` folder beside the app, when the installer put it there.

/// The first one is the list of the others.
const PAGES: [(&str, &str); 9] = [
    ("README.md", include_str!("../docs/README.md")),
    ("guide.md", include_str!("../docs/guide.md")),
    ("troubleshooting.md", include_str!("../docs/troubleshooting.md")),
    ("settings.md", include_str!("../docs/settings.md")),
    ("gateway.md", include_str!("../docs/gateway.md")),
    ("addons.md", include_str!("../docs/addons.md")),
    ("how-it-works.md", include_str!("../docs/how-it-works.md")),
    ("building.md", include_str!("../docs/building.md")),
    ("linux.md", include_str!("../docs/linux.md")),
];

/// The page at an address of the gateway: `/docs`, `/docs/gateway.md` (or without `.md`), `/docs/all.md` for all in one.
pub fn at(path: &str) -> Option<String> {
    let name = match path {
        "/docs" | "/llms.txt" => "README",
        p => p.strip_prefix("/docs/")?,
    };
    let name = name.strip_suffix(".md").unwrap_or(name);
    if name.eq_ignore_ascii_case("all") {
        return Some(PAGES.iter().map(|(file, text)| format!("<!-- {file} -->\n{}\n", text.trim_end())).collect::<Vec<_>>().join("\n"));
    }
    PAGES.iter().find(|(file, _)| file.trim_end_matches(".md").eq_ignore_ascii_case(name)).map(|(_, text)| text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn every_page_is_there_and_listed() {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs");
        let mut files: Vec<String> =
            std::fs::read_dir(folder).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".md")).collect();
        let mut ours: Vec<&str> = PAGES.iter().map(|(f, _)| *f).collect();
        files.sort();
        ours.sort();
        assert_eq!(files, ours, "a page in docs that the app doesn't have, or the other way round");
        for (file, _) in &PAGES[1..] {
            assert!(PAGES[0].1.contains(&format!("]({file})")), "{file} isn't in the list");
        }
        assert_eq!(at("/docs"), at("/docs/readme"));
        assert_eq!(at("/docs/gateway.md"), at("/docs/gateway"));
        assert!(at("/docs/all.md").unwrap().contains(PAGES[7].1.trim_end()));
        assert!(at("/docs/../Cargo.toml").is_none() && at("/docs/").is_none() && at("/docsx").is_none());
    }

    #[test]
    fn the_examples_can_be_used() {
        let after = |heading: &str| {
            let part = PAGES[3].1.split_once(heading).unwrap().1.split_once("```json").unwrap().1;
            part.split_once("```").unwrap().0.to_string()
        };
        let s: crate::config::Settings = serde_json::from_str(&after("## Example tray-settings.json")).unwrap();
        assert!(s.ext("gateway") && s.llama_models[0].ctx == 16384 && s.items[1].other == "cache" && s.setups["llama:example-7b"][0].ctx == 65536);
        let pack: crate::config::Service = serde_json::from_str(&after("## Voice and image servers")).unwrap();
        assert_eq!((pack.id.as_str(), pack.port), ("example-voice", 8100));
        // every setting has its line
        let all = serde_json::to_value(crate::config::Settings::default()).unwrap();
        let old = ["pins", "services"];
        for key in all.as_object().unwrap().keys().filter(|k| !old.contains(&k.as_str())) {
            assert!(PAGES[3].1.contains(&format!("`{key}`")), "settings.md doesn't have {key}");
        }
    }

    /// The part of an address after "#" that GitHub gives a heading.
    fn anchor(heading: &str) -> String {
        heading.trim().to_lowercase().chars().filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_')).map(|c| if c == ' ' { '-' } else { c }).collect()
    }

    #[test]
    fn links_between_the_pages_work() {
        let headings = |text: &str| -> Vec<String> {
            let mut code = false;
            text.lines()
                .filter(|l| {
                    if l.trim_start().starts_with("```") {
                        code = !code;
                    }
                    !code && l.starts_with('#')
                })
                .map(|l| anchor(l.trim_start_matches('#')))
                .collect()
        };
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs");
        for (file, text) in PAGES {
            for link in text.split("](").skip(1).filter_map(|t| t.split(')').next()).filter(|l| !l.contains("://")) {
                let (to, part) = link.split_once('#').unwrap_or((link, ""));
                let to = if to.is_empty() { file } else { to };
                assert!(folder.join(to).exists(), "{file}: {link}");
                if let Some((_, there)) = PAGES.iter().find(|(f, _)| *f == to).filter(|_| !part.is_empty()) {
                    assert!(headings(there).iter().any(|h| h == part), "{file}: no heading for {link}");
                }
            }
        }
    }
}
