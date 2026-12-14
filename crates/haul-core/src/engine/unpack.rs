//! Unpacking an archive in parts (see [`crate::extract`]) once its last
//! part is done: on its own with `auto_extract` on, or when the user asks.
//! The parts of one archive are the queue's files whose names make them
//! parts of the same archive in the same package, as the list groups them.
//!
//! One archive is unpacked at a time, since each reads and writes as much
//! as it holds. Every part carries where its archive stands, so the state
//! survives a restart, and an archive Haul stopped in the middle of is
//! unpacked again from the start.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use indexmap::IndexMap;

use super::{BIN, Engine, Event, State, recycle};
use crate::{
    extract::{self, Failure, Part, Progress},
    item::{Extract, Item, Status},
    parts::{self as names, PartName},
};

/// The parts of one archive in the queue: its files whose names make them
/// parts of the same archive (see [`crate::parts`]), in the same package.
pub(super) struct ArchiveSet {
    /// What tells it from every other, for the views to keep its row by.
    pub key: String,
    pub name: String,
    /// Its rows, in part order.
    pub ids: Vec<String>,
    /// The parts its names show are missing, by name.
    pub missing: Vec<String>,
}

/// Every archive in parts in the queue, in the order of its first row.
pub(super) fn archives(items: &IndexMap<String, Item>) -> Vec<ArchiveSet> {
    let mut sets: IndexMap<(String, names::Form, String), Vec<(PartName, String)>> =
        IndexMap::new();
    for it in items.values().filter(|it| !it.wrapper && !it.conflict) {
        let Some(part) = it.key_name().and_then(|n| PartName::parse(&n)) else {
            continue;
        };
        let (form, archive) = part.key();
        sets.entry((it.package.clone(), form, archive))
            .or_default()
            .push((part, it.id.clone()));
    }
    sets.into_iter()
        .filter_map(|((package, form, archive), mut parts)| {
            parts.sort_by_key(|(p, _)| p.number);
            // A part listed twice is the same file twice.
            parts.dedup_by_key(|(p, _)| p.number);
            if parts.len() < 2 {
                return None;
            }
            let found: Vec<PartName> = parts.iter().map(|(p, _)| p.clone()).collect();
            Some(ArchiveSet {
                key: format!("{package}\u{0}{form:?}\u{0}{archive}"),
                name: found[0].archive.clone(),
                missing: names::missing(&found),
                ids: parts.into_iter().map(|(_, id)| id).collect(),
            })
        })
        .collect()
}

/// Where a row came from, when it says: its package, or the name of
/// the wrapper it was unwrapped from.
fn origin(items: &IndexMap<String, Item>, it: &Item) -> Option<String> {
    (!it.package.is_empty())
        .then(|| it.package.clone())
        .or_else(|| items.get(it.source.as_ref()?)?.title.clone())
}

/// Pairs of archives that are the same files on other hosts, uploaded under
/// other names: as many parts, none missing, every part the same size as its
/// counterpart to the byte, and not from two sets of files that say otherwise.
/// The first of a pair is the one higher in the queue, which keeps its rows.
/// A copy that has started downloading is left as it is.
fn copies(items: &IndexMap<String, Item>) -> Vec<(Vec<String>, Vec<String>)> {
    // A set is whole only once every row that came with it (same package,
    // same wrapper) has been looked up: until then a part not yet named
    // makes it look shorter than it is, as long as another's first parts.
    // Worked out once for every package and wrapper, not per pair.
    let mut looked: HashMap<(&str, Option<&str>), bool> = HashMap::new();
    for o in items.values().filter(|o| !o.wrapper) {
        let all = looked
            .entry((o.package.as_str(), o.source.as_deref()))
            .or_insert(true);
        *all &= o.probed && o.name.is_some();
    }
    struct Whole {
        ids: Vec<String>,
        sizes: Vec<u64>,
        origin: Option<String>,
        untouched: bool,
    }
    // The sets that could be a copy or have one, each worked out once.
    let sets: Vec<Whole> = archives(items)
        .into_iter()
        .filter(|set| set.missing.is_empty())
        .filter_map(|set| {
            let first = items.get(&set.ids[0])?;
            if !looked
                .get(&(first.package.as_str(), first.source.as_deref()))
                .copied()
                .unwrap_or(false)
            {
                return None;
            }
            let sizes: Option<Vec<u64>> = set
                .ids
                .iter()
                .map(|id| items.get(id).map(|it| it.size).filter(|s| *s > 0))
                .collect();
            let untouched = set.ids.iter().all(|id| {
                items
                    .get(id)
                    .is_some_and(|it| it.done == 0 && !it.running() && it.status != Status::Done)
            });
            Some(Whole {
                origin: origin(items, first),
                sizes: sizes?,
                untouched,
                ids: set.ids,
            })
        })
        .collect();
    let mut pairs = Vec::new();
    let mut taken = HashSet::new();
    for (i, keep) in sets.iter().enumerate() {
        if taken.contains(&i) {
            continue;
        }
        for (j, copy) in sets.iter().enumerate().skip(i + 1) {
            // The cheap tells first: how many parts, and their sizes.
            if taken.contains(&j) || copy.sizes != keep.sizes || !copy.untouched {
                continue;
            }
            if keep.origin.is_some() && copy.origin.is_some() && keep.origin != copy.origin {
                continue;
            }
            taken.insert(j);
            pairs.push((keep.ids.clone(), copy.ids.clone()));
        }
    }
    pairs
}

impl Engine {
    /// Folds archives that are copies of one another on other hosts (see
    /// [`copies`]) into one: each part of the copy becomes more links of the
    /// same part, so the file downloads once, from whichever host serves
    /// each part, the others standing by.
    /// Returns the rows folded away, whose partial files are for the caller
    /// to discard once the lock is let go ([`Engine::discard_parts`]).
    pub(super) fn merge_copies(&self, st: &mut State) -> Vec<String> {
        let mut folded = Vec::new();
        for (keep, copy) in copies(&st.items) {
            for (k, c) in keep.iter().zip(&copy) {
                let Some(gone) = st.items.shift_remove(c) else {
                    continue;
                };
                tracing::info!(item = %k, "{} is a copy of it on another host", gone.key_name().unwrap_or_default());
                folded.push(c.clone());
                let Some(it) = st.items.get_mut(k) else {
                    continue;
                };
                it.absorb(gone);
            }
        }
        folded
    }

    /// The archive `id` is a part of, when the queue has two parts of it
    /// or more.
    fn archive_of(st: &State, id: &str) -> Option<ArchiveSet> {
        archives(&st.items)
            .into_iter()
            .find(|a| a.ids.iter().any(|i| i == id))
    }

    /// After row `id` is done: unpacks its archive when `auto_extract` is
    /// on, every part is done and none is missing from the list, and the
    /// archive is not unpacked or under way already. An archive all of
    /// whose parts were in the download folder before is left as it is:
    /// Haul downloaded none of it.
    pub(super) fn extract_when_complete(&self, st: &mut State, id: &str) {
        if !self.cfg().auto_extract {
            return;
        }
        let Some(set) = Self::archive_of(st, id).filter(|s| s.missing.is_empty()) else {
            return;
        };
        let parts: Vec<_> = set.ids.iter().filter_map(|i| st.items.get(i)).collect();
        if parts
            .iter()
            .all(|p| p.status == Status::Done && p.extract == Extract::No)
            && parts.iter().any(|p| !p.existing)
        {
            self.queue_extract(st, set.name, set.ids);
        }
    }

    /// Unpacks the archive `id` is a part of, because the user asked: again
    /// after it failed or was unpacked, and whatever `auto_extract` says.
    /// A `password` given is kept with the archive and tried first.
    /// `Ok(false)` when there is no such row.
    pub fn extract(&self, id: &str, password: Option<&str>) -> Result<bool, String> {
        let mut st = self.lock();
        if !st.items.contains_key(id) {
            return Ok(false);
        }
        let set = Self::archive_of(&st, id).ok_or("not a part of an archive in parts")?;
        if let Some(first) = set.missing.first() {
            return Err(match set.missing.len() {
                1 => format!("{first} is missing from the list"),
                n => format!("{first} and {} more are missing from the list", n - 1),
            });
        }
        let (archive, ids) = (set.name, set.ids);
        let parts: Vec<_> = ids.iter().filter_map(|i| st.items.get(i)).collect();
        if parts
            .iter()
            .any(|p| matches!(p.extract, Extract::Waiting | Extract::Extracting))
        {
            return Ok(true);
        }
        if let Some(p) = parts.iter().find(|p| p.status != Status::Done) {
            return Err(format!("{} is not downloaded yet", super::display_name(p)));
        }
        if let Some(password) = password.filter(|p| !p.is_empty()) {
            for id in &ids {
                if let Some(it) = st.items.get_mut(id) {
                    it.extract_password = Some(password.to_string());
                }
            }
        }
        self.queue_extract(&mut st, archive, ids);
        Ok(true)
    }

    fn queue_extract(&self, st: &mut State, archive: String, ids: Vec<String>) {
        for id in &ids {
            if let Some(it) = st.items.get_mut(id) {
                it.extract = Extract::Waiting;
                it.extract_error.clear();
            }
        }
        self.touch(st);
        tokio::spawn(self.clone().unpack(archive, ids));
    }

    /// Takes up the archives the last run left waiting or under way.
    pub(super) fn resume_extractions(&self) {
        let mut st = self.lock();
        // The archives worked out once, not once per waiting part.
        for set in archives(&st.items) {
            let waits = set.ids.iter().any(|id| {
                st.items
                    .get(id)
                    .is_some_and(|it| it.extract == Extract::Waiting)
            });
            if waits {
                self.queue_extract(&mut st, set.name, set.ids);
            }
        }
    }

    async fn unpack(self, archive: String, ids: Vec<String>) {
        let turn = tokio::select! {
            biased;
            _ = self.0.shutdown.cancelled() => return,
            permit = self.0.extractor.acquire() => permit,
        };
        let Ok(_turn) = turn else {
            return;
        };
        let mut own = None;
        let parts: Result<Vec<Part>, Failure> = {
            let mut st = self.lock();
            let mut parts = Vec::new();
            let mut missing = None;
            for id in &ids {
                let Some(it) = st.items.get(id) else {
                    missing.get_or_insert_with(|| "a part was removed from the list".to_string());
                    continue;
                };
                own = own.or_else(|| it.extract_password.clone());
                match (&it.path, it.key_name()) {
                    (Some(path), Some(name)) if it.status == Status::Done => parts.push(Part {
                        path: PathBuf::from(path),
                        name,
                    }),
                    _ => {
                        missing.get_or_insert_with(|| {
                            format!("{} is not downloaded", super::display_name(it))
                        });
                    }
                }
            }
            match missing {
                Some(why) => Err(Failure::Other(why)),
                None => {
                    for id in &ids {
                        if let Some(it) = st.items.get_mut(id) {
                            it.extract = Extract::Extracting;
                        }
                    }
                    self.touch(&mut st);
                    Ok(parts)
                }
            }
        };
        // The archive's own password first, then the list of the settings.
        let mut passwords: Vec<String> = own.into_iter().collect();
        for p in &self.cfg().archive_passwords {
            if !passwords.contains(p) {
                passwords.push(p.clone());
            }
        }
        tracing::info!("unpacking {archive}");
        struct UnpackingGuard<'a>(&'a Engine);
        impl Drop for UnpackingGuard<'_> {
            fn drop(&mut self) {
                *crate::lock::held(&self.0.0.unpacking) = None;
            }
        }
        let progress = Arc::new(Progress::default());
        *crate::lock::held(&self.0.unpacking) = Some(progress.clone());
        let _unpacking = UnpackingGuard(&self);
        let result = match parts {
            Ok(parts) => {
                let progress = progress.clone();
                let files = parts.iter().map(|p| p.path.clone()).collect::<Vec<_>>();
                tokio::task::spawn_blocking(move || extract::extract(&parts, &passwords, &progress))
                    .await
                    .unwrap_or_else(|e| Err(Failure::Other(e.to_string())))
                    .map(|done| (done, files))
            }
            Err(why) => Err(why),
        };
        drop(_unpacking);

        let notice = match &result {
            Ok((done, _)) => {
                tracing::info!("unpacked {archive}: {}", done.placed.len());
                Event::Notice {
                    title: "Extracted".into(),
                    body: archive.clone(),
                }
            }
            Err(e @ Failure::Password { .. }) => {
                tracing::info!("unpacking {archive}: {e}");
                Event::Notice {
                    title: "Archive needs a password".into(),
                    body: format!("{archive}: {e}"),
                }
            }
            Err(e) => {
                tracing::warn!("unpacking {archive}: {e}");
                Event::Notice {
                    title: "Extraction failed".into(),
                    body: format!("{archive}: {e}"),
                }
            }
        };
        {
            let mut st = self.lock();
            for id in &ids {
                if let Some(it) = st.items.get_mut(id) {
                    match &result {
                        Ok((done, _)) => {
                            it.extract = Extract::Done;
                            // The one that fit, to open it again.
                            if done.password.is_some() {
                                it.extract_password.clone_from(&done.password);
                            }
                        }
                        Err(e @ Failure::Password { .. }) => {
                            it.extract = Extract::Password;
                            it.extract_error = e.to_string();
                        }
                        Err(e) => {
                            it.extract = Extract::Failed;
                            it.extract_error = e.to_string();
                        }
                    }
                }
            }
            self.touch(&mut st);
        }
        self.emit([notice]);

        if let Ok((_, files)) = result
            && self.cfg().delete_after_extract
        {
            self.recycle_parts(&ids, files).await;
        }
    }

    /// Moves an unpacked archive's parts to the [`BIN`]. A row whose part
    /// went keeps no path, since its file is not there any more.
    async fn recycle_parts(&self, ids: &[String], files: Vec<PathBuf>) {
        let bin = self.0.recycle_bin.clone();
        let results = tokio::task::spawn_blocking(move || {
            files
                .into_iter()
                .map(|f| {
                    let r = recycle(&f, bin.as_deref());
                    (f, r)
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        let mut st = self.lock();
        for (file, r) in results {
            match r {
                Ok(_) => {
                    tracing::info!("moved {} to the {BIN}", file.display());
                    let path = file.display().to_string();
                    for id in ids {
                        if let Some(it) = st.items.get_mut(id)
                            && it.path.as_deref() == Some(path.as_str())
                        {
                            it.path = None;
                        }
                    }
                }
                Err(e) => tracing::warn!("could not move {} to the {BIN}: {e}", file.display()),
            }
        }
        self.touch(&mut st);
    }

    /// How far the archive being unpacked is, between 0 and 1.
    pub(super) fn unpack_progress(&self) -> Option<f32> {
        crate::lock::held(&self.0.unpacking)
            .as_ref()
            .map(|p| p.fraction())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: Option<&str>, size: u64) -> Item {
        let mut it = Item::new(
            vec![format!("https://h.example/{}", uuid::Uuid::new_v4())],
            name.map(str::to_string),
            "Example".into(),
        );
        it.size = size;
        it.probed = name.is_some();
        it
    }

    fn queue(rows: Vec<Item>) -> IndexMap<String, Item> {
        rows.into_iter().map(|it| (it.id.clone(), it)).collect()
    }

    /// A set whose last part is not looked up yet looks as long as another's
    /// first parts: it is not a copy of anything until it is whole.
    #[test]
    fn a_set_still_being_looked_up_is_no_copy() {
        let mut items = queue(vec![
            row(Some("A.part1.rar"), 100),
            row(Some("A.part2.rar"), 100),
            row(Some("C.part1.rar"), 100),
            row(Some("C.part2.rar"), 100),
            row(None, 0),
        ]);
        assert!(copies(&items).is_empty(), "C's third part is still unnamed");
        // Once named, C has three parts and is no copy of A's two.
        let last = items.keys().last().unwrap().clone();
        let it = items.get_mut(&last).unwrap();
        it.name = Some("C.part3.rar".into());
        it.size = 100;
        it.probed = true;
        assert!(copies(&items).is_empty());
        // B, a true copy of A, is.
        let (b1, b2) = (row(Some("B.part1.rar"), 100), row(Some("B.part2.rar"), 100));
        let ids = [b1.id.clone(), b2.id.clone()];
        items.insert(b1.id.clone(), b1);
        items.insert(b2.id.clone(), b2);
        let pairs = copies(&items);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].1, ids);
    }

    /// Many sets, one of them a copy: found, and quickly, since a wrapper's
    /// lookups ask for this again and again.
    #[test]
    fn copies_among_many_sets_are_found_quickly() {
        let mut rows = Vec::new();
        for set in ["A", "B", "C", "D"] {
            for n in 1..=50 {
                // C is a copy of A; B and D differ in their sizes.
                let size = match set {
                    "A" | "C" => 1000 + n,
                    "B" => 2000 + n,
                    _ => 3000 + n,
                };
                rows.push(row(Some(&format!("{set}.part{n:02}.rar")), size));
            }
        }
        let items = queue(rows);
        let started = std::time::Instant::now();
        for _ in 0..100 {
            let pairs = copies(&items);
            assert_eq!(pairs.len(), 1);
            assert!(items[&pairs[0].1[0]].name.as_deref() == Some("C.part01.rar"));
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }
}
