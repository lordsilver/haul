//! Looks over the whole list for what no row can see of itself: states that
//! are wrong whatever led to them. Each rule here is a mess that once got to
//! a person's screen with every test passing. The tests hold every list they
//! wait for to it, and a running Haul logs what it finds, once, so a report
//! names it.

use std::collections::{HashMap, HashSet};

use super::{Engine, State};
use crate::{hosts, parts::PartName};

/// What is wrong with the list, as row and words.
pub(super) fn findings(st: &State) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for row in st.items.values() {
        use crate::item::Status;
        // A dead copy held only for the archive summary is hidden by the view.
        if !row.wrapper
            && row.status == Status::Paused
            && !row.unstarted
            && row.done == 0
            && !row.tentative
            && !row.mirrors.is_empty()
            && row.mirrors.iter().all(|m| row.gone.contains(m.as_str()))
        {
            out.push((row.id.clone(), "paused with every link gone".into()));
        }
        if row.status == Status::Captcha
            && row.page_wants_person()
            && row.manual_urls.is_empty()
            && row.page_puzzles.is_empty()
        {
            out.push((
                row.id.clone(),
                "asks for a person without a page to open".into(),
            ));
        }
    }
    // Per wrapper: the names its files go by, and its rows with none.
    let mut named: HashMap<&str, HashMap<String, u64>> = HashMap::new();
    let mut nameless: HashMap<&str, Vec<&str>> = HashMap::new();
    for it in st.items.values().filter(|it| !it.wrapper) {
        let mut say = |what: String| out.push((it.id.clone(), what));
        if let (Some(name), Some(_)) = (&it.name, &it.source)
            && name.contains(char::is_whitespace)
            && !name.contains("://")
            && hosts::file_label(name).as_ref() != Some(name)
        {
            say(format!("named by a page's words, not a file's: {name:?}"));
        }
        let mut parts = it
            .mirrors
            .iter()
            .filter_map(|m| PartName::parse(&hosts::guess_name(m)?))
            .map(|p| (p.key(), p.number));
        if let Some(first) = parts.next()
            && parts.any(|p| p.0 == first.0 && p.1 != first.1)
        {
            say("different parts of one archive taken for copies of one file".into());
        }
        if it.hand_backs > super::pages::HAND_BACKS + super::AUTO_RETRIES {
            say(format!(
                "its page was opened {} times for links that came to nothing",
                it.hand_backs
            ));
        }
        if let Some(source) = it.source.as_deref().filter(|_| !it.conflict) {
            match it.key_name() {
                Some(name) => {
                    let size = it.listed_size.unwrap_or(it.size);
                    let names = named.entry(source).or_default();
                    let twice = names.insert(hosts::name_key(&name), size);
                    if twice.is_some_and(|other| {
                        other == 0 || size == 0 || hosts::about_the_same_size(other, size)
                    }) {
                        out.push((it.id.clone(), format!("{name:?} has two rows")));
                    }
                }
                None => nameless.entry(source).or_default().push(&it.id),
            }
        }
    }
    // A wrapper of one file on many hosts: the links it could not name are
    // that file's too, unless one host has two of them.
    for (source, ids) in nameless {
        let one = named.get(source).filter(|names| names.len() == 1);
        let Some(name) = one.and_then(|names| names.keys().next()) else {
            continue;
        };
        let mut seen = HashSet::new();
        let apart = st
            .items
            .values()
            .filter(|it| it.source.as_deref() == Some(source) && !it.conflict)
            .flat_map(|it| &it.mirrors)
            .all(|m| seen.insert(m.host.as_ref()));
        // `name.rar` may be the first part of an old-style set, whose others
        // would have names; a numbered part says there are others.
        let numbered = PartName::parse(name).is_some_and(|p| hosts::name_key(&p.archive) != *name);
        if apart && !numbered {
            out.push((
                source.to_string(),
                format!(
                    "{} of its links stand beside {name:?} as rows of their own",
                    ids.len()
                ),
            ));
        }
    }
    out
}

impl Engine {
    /// What is wrong with the list now, in words ([`findings`]).
    pub fn audit(&self) -> Vec<String> {
        findings(&self.lock())
            .into_iter()
            .map(|(id, what)| format!("{id}: {what}"))
            .collect()
    }

    /// Logs what is wrong with the list, each finding once.
    pub(super) fn log_audit(&self, st: &mut State) {
        for (id, what) in findings(st) {
            if st.audited.insert((id.clone(), what.clone())) {
                tracing::warn!(item = %id, "the list looks wrong: {what}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::Item;

    /// A wrapper, and `rows` read from it: each its mirrors and its name.
    fn list(rows: &[(&[&str], Option<&str>)]) -> State {
        let mut w = Item::new(["https://site.example/release"], None, String::new());
        w.wrapper = true;
        let root = w.id.clone();
        let mut items = indexmap::IndexMap::from([(root.clone(), w)]);
        for (mirrors, name) in rows {
            let mut it = Item::new(
                mirrors.iter().copied(),
                name.map(str::to_string),
                String::new(),
            );
            it.source = Some(root.clone());
            items.insert(it.id.clone(), it);
        }
        State::new(items, Default::default(), Default::default(), false, 4)
    }

    fn said(st: &State) -> String {
        let all: Vec<_> = findings(st).into_iter().map(|(_, what)| what).collect();
        all.join("; ")
    }

    #[test]
    fn a_list_in_order_is_left_alone() {
        let st = list(&[
            (
                &[
                    "https://one.example/1/example.part1.rar",
                    "https://two.example/a1",
                ],
                Some("example.part1.rar"),
            ),
            (
                &[
                    "https://one.example/2/example.part2.rar",
                    "https://two.example/b2",
                ],
                Some("example.part2.rar"),
            ),
            (&["https://three.example/c3"], None),
        ]);
        assert_eq!(said(&st), "");
    }

    #[test]
    fn a_pages_title_as_a_name_is_found() {
        for title in [
            "Just a moment...",
            "Down for Maintenance",
            "example.rar  Compressed archive file",
        ] {
            let st = list(&[(&["https://one.example/a1"], Some(title))]);
            assert!(said(&st).contains("named by a page's words"), "{title}");
        }
    }

    #[test]
    fn parts_sharing_a_row_are_found() {
        let st = list(&[(
            &[
                "https://one.example/1/example.part1.rar",
                "https://one.example/2/example.part2.rar",
            ],
            Some("example.part1.rar"),
        )]);
        assert!(said(&st).contains("different parts of one archive"));
    }

    #[test]
    fn copies_left_apart_are_found() {
        let st = list(&[
            (&["https://one.example/a1"], Some("example.rar")),
            (&["https://two.example/b2"], None),
        ]);
        assert!(said(&st).contains("rows of their own"), "{}", said(&st));
    }

    #[test]
    fn one_name_on_two_rows_is_found() {
        let st = list(&[
            (&["https://one.example/a1"], Some("example.rar")),
            (&["https://two.example/b2"], Some("example.rar")),
        ]);
        assert!(said(&st).contains("has two rows"), "{}", said(&st));
    }

    #[test]
    fn a_page_opened_without_end_is_found() {
        let mut st = list(&[(&["https://one.example/a1"], Some("example.rar"))]);
        st.items.values_mut().last().unwrap().hand_backs = 1000;
        assert!(said(&st).contains("opened 1000 times"));
    }

    #[test]
    fn dead_rows_and_empty_requests_for_help_are_visible_in_reports() {
        use crate::item::{PageTurn, Status};
        let url = "https://one.example/abc123";
        let mut st = list(&[(&[url], Some("archive.rar"))]);
        let row = st.items.values_mut().last().unwrap();
        row.status = Status::Paused;
        row.unstarted = false;
        row.gone.insert(url.into());
        assert!(said(&st).contains("every link gone"));
        let row = st.items.values_mut().last().unwrap();
        row.status = Status::Captcha;
        row.page = PageTurn::WithPerson;
        assert!(said(&st).contains("without a page"));
        st.items
            .values_mut()
            .last()
            .unwrap()
            .manual_urls
            .insert(url.into());
        assert!(said(&st).is_empty());
    }

    /// Looks over a saved queue, as one from a report:
    /// `HAUL_AUDIT_QUEUE=queue.json cargo test -p haul-core saved_queue -- --ignored --nocapture`.
    #[test]
    #[ignore = "wants a saved queue"]
    fn a_saved_queue_is_in_order() {
        let path = std::env::var("HAUL_AUDIT_QUEUE").expect("HAUL_AUDIT_QUEUE");
        let items = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let st = State::new(items, Default::default(), Default::default(), false, 4);
        let found = findings(&st);
        for (id, what) in &found {
            println!("{id}: {what}");
        }
        assert!(found.is_empty(), "{} findings", found.len());
    }
}
