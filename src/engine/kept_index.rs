//! What `index` rules filed, kept in `.dxcache` (its `index` section) with
//! each file's length and modified time as its directory lists them: a file
//! whose listing stays put answers from here without being opened, as warm
//! lints trust unchanged directories ([`super::cache::Quick`]). `dxlint
//! search` and the language server's startup read it ([`KeptIndex::current`]);
//! every cache save writes it ([`Keeping`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::reads::{self, ListedKind};
use super::search::Filed;
use super::{Diagnostic, Linter};

#[derive(Serialize, Deserialize, Default, Debug, PartialEq)]
pub struct KeptIndex {
    /// The config and `index` rules that filed these ([`key`]).
    key: u64,
    /// By relative `/` path.
    files: Vec<KeptFile>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct KeptFile {
    rel: String,
    /// The hash of the text its filings came from.
    content: u64,
    len: u64,
    /// In 100 ns ticks since the Unix epoch, as [`reads::dir_listings`] gives.
    modified: u64,
    filed: Vec<KeptFiled>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct KeptFiled {
    index: String,
    keys: Vec<String>,
    /// The label as JSON text.
    label: String,
    start: usize,
    end: usize,
}

impl KeptFiled {
    fn of(filed: &Filed) -> KeptFiled {
        KeptFiled { index: filed.index.clone(), keys: filed.keys.clone(), label: filed.label.to_string(), start: filed.start, end: filed.end }
    }

    fn filed(&self) -> Filed {
        Filed { index: self.index.clone(), keys: self.keys.clone(), label: serde_json::from_str(&self.label).unwrap_or_default(), start: self.start, end: self.end }
    }
}

/// Which config and `index` rules a kept index answers for: another one's
/// filings may differ.
pub fn key(linter: &Linter) -> u64 {
    let mut states: Vec<(&str, u64)> = linter.rules.iter().zip(&linter.rule_states)
        .filter(|(rule, _)| rule.files())
        .map(|(rule, state)| (rule.name.as_str(), *state))
        .collect();
    states.sort_unstable();
    reads::hash_bytes(&bincode::serialize(&(super::cache::key(linter.fingerprint), states)).unwrap_or_default())
}

/// What [`KeptIndex::current`] found.
#[derive(Default)]
pub struct Current {
    /// The non-empty filings of files whose listing stayed put.
    pub filed: Vec<(PathBuf, Vec<Filed>)>,
    /// How many files answered from the index, filings or not.
    pub kept: usize,
    /// Files to read: changed, new, held in a buffer, or never kept.
    pub stale: Vec<PathBuf>,
}

impl KeptIndex {
    /// The index kept beside the config at `linter`'s root, when it was
    /// filed by this config and these `index` rules.
    pub fn read(linter: &Linter) -> Option<KeptIndex> {
        let index = KeptIndex::decode(&super::cache::index_section(&linter.root)?)?;
        (index.key == key(linter)).then_some(index)
    }

    fn decode(bytes: &[u8]) -> Option<KeptIndex> {
        bincode::deserialize(bytes).ok()
    }

    fn encode(&self) -> Vec<u8> {
        bincode::serialize(self).unwrap_or_default()
    }

    fn get(&self, rel: &str) -> Option<&KeptFile> {
        self.files.binary_search_by(|file| file.rel.as_str().cmp(rel)).ok().map(|at| &self.files[at])
    }

    /// Splits `files` (under `root`) into those the index answers, `stamp`
    /// (length, modified ticks) as it kept them, and those to read again.
    pub fn current(&self, root: &Path, files: &[PathBuf], stamp: impl Fn(&Path) -> Option<(u64, u64)>) -> Current {
        let mut current = Current::default();
        for path in files {
            let kept = relative(root, path).and_then(|rel| self.get(&rel))
                .filter(|kept| reads::overlaid(path).is_none() && stamp(path) == Some((kept.len, kept.modified)));
            match kept {
                Some(kept) => {
                    current.kept += 1;
                    if !kept.filed.is_empty() { current.filed.push((path.clone(), kept.filed.iter().map(KeptFiled::filed).collect())) }
                }
                None => current.stale.push(path.clone()),
            }
        }
        current
    }
}

/// What [`Linter::index_now`] found.
pub struct Indexed {
    /// Every file's non-empty filings.
    pub filed: Vec<(PathBuf, Vec<Filed>)>,
    /// How many files answered from the kept index.
    pub kept: usize,
    /// How many files were read for their `index` rules.
    pub read: usize,
    /// The texts of read files filing something (for placing search rows).
    pub texts: HashMap<PathBuf, std::sync::Arc<str>>,
    /// By relative path, each read file's text hash and filings (for the
    /// next kept index).
    pub refiled: HashMap<String, (u64, Vec<Filed>)>,
}

impl Linter {
    /// What every one of `files` files now: from `kept` for files whose
    /// listing `stamp` shows unchanged, else by running just their `index`
    /// rules.
    pub fn index_now(&self, files: Vec<PathBuf>, kept: Option<&KeptIndex>, stamp: impl Fn(&Path) -> Option<(u64, u64)>) -> Indexed {
        let Current { mut filed, kept, stale } = match kept {
            Some(index) => index.current(&self.root, &files, stamp),
            None => Current { stale: files, ..Current::default() },
        };
        let (read, mut texts, mut refiled) = (stale.len(), HashMap::new(), HashMap::new());
        if !stale.is_empty() {
            let only: Vec<bool> = self.rules.iter().map(|rule| rule.files()).collect();
            let run = self.run().retiring().serial();
            for path in stale {
                let (Some(text), content) = reads::read_unrecorded(&path) else { continue };
                let found = self.split(run.lint_only(&path, &text, &only)).filed;
                refiled.insert(self.relative(&path).to_string_lossy().replace('\\', "/"), (content, found.clone()));
                if !found.is_empty() {
                    filed.push((path.clone(), found));
                    texts.insert(path, text);
                }
            }
        }
        Indexed { filed, kept, read, texts, refiled }
    }
    /// Like [`Self::index_now`], streaming each file's filings into `on_file`
    /// (and each newly read file into `on_refiled`) without retaining all files'
    /// raw [`Filed`] vectors or source texts in memory at once.
    pub fn index_stream(
        &self,
        files: Vec<PathBuf>,
        kept: Option<&KeptIndex>,
        stamp: impl Fn(&Path) -> Option<(u64, u64)>,
        mut on_file: impl FnMut(&Path, &[Filed]),
        mut on_refiled: impl FnMut(&str, u64, &[Filed]),
    ) {
        let Current { filed, stale, .. } = match kept {
            Some(index) => index.current(&self.root, &files, stamp),
            None => Current { stale: files, ..Current::default() },
        };
        for (path, found) in filed {
            on_file(&path, &found);
        }
        if !stale.is_empty() {
            let only: Vec<bool> = self.rules.iter().map(|rule| rule.files()).collect();
            let run = self.run().retiring().serial();
            for path in stale {
                let (Some(text), content) = reads::read_unrecorded(&path) else { continue };
                let found = self.split(run.lint_only(&path, &text, &only)).filed;
                let rel = self.relative(&path).to_string_lossy().replace('\\', "/");
                on_refiled(&rel, content, &found);
                if !found.is_empty() {
                    on_file(&path, &found);
                }
            }
        }
    }
}

/// What a cache save needs to write the index: what its run opened with.
pub struct Keeping {
    key: u64,
    filing: Vec<String>,
    /// When the run began, in listing ticks: a file listed as modified
    /// before then still has the text the run read.
    began: u64,
    before: Option<KeptIndex>,
}

impl Keeping {
    /// `None` when no `index` rule is on: nothing to keep.
    /// `before`: the section the cache file held when the run opened it.
    pub fn of(linter: &Linter, before: Option<&[u8]>) -> Option<Keeping> {
        let filing: Vec<String> = linter.rules.iter().filter(|rule| rule.files()).map(|rule| rule.name.clone()).collect();
        if filing.is_empty() { return None }
        let began = ticks(std::time::SystemTime::now());
        let key = key(linter);
        let before = before.and_then(KeptIndex::decode).filter(|index| index.key == key);
        Some(Keeping { key, filing, began, before })
    }

    /// The section for a save of `entries` (relative path, text hash,
    /// findings, whether this run linted or checked it) and of `only`, what
    /// runs of just the `index` rules filed (relative path to text hash and
    /// filings). One this run read gets its listing's stamp while that shows
    /// no change since it began (else while its text still hashes the same);
    /// another keeps the stamp it had, for the same text; files neither
    /// names keep their old record (asking it checks the file's listing). A
    /// file held in a buffer, or whose listing can't be read, gets none: it
    /// is read again.
    pub fn section<'a>(&self, root: &Path, entries: impl Iterator<Item = (&'a str, u64, &'a [Diagnostic], bool)>, only: &HashMap<String, (u64, Vec<Filed>)>) -> Vec<u8> {
        let entries: Vec<_> = entries.collect();
        let read = entries.iter().filter(|e| e.3).map(|(rel, ..)| *rel).chain(only.keys().map(String::as_str));
        let listed = listings(read.filter_map(|rel| root.join(rel).parent().map(Path::to_path_buf)).collect::<Vec<_>>().iter().map(PathBuf::as_path));
        let fresh = |rel: &str, content: u64, filed: Vec<KeptFiled>| -> Option<KeptFile> {
            let path = root.join(rel);
            if reads::overlaid(&path).is_some() { return None }
            let (len, modified) = listed.stamp(&path)?;
            if modified >= self.began && reads::read_unrecorded(&path).1 != content { return None }
            Some(KeptFile { rel: rel.to_owned(), content, len, modified, filed })
        };
        let mut files = Vec::new();
        let mut named: HashSet<&str> = HashSet::new();
        for (rel, content, diags, read) in entries {
            named.insert(rel);
            let file = if read {
                fresh(rel, content, diags.iter().filter(|d| self.filing.contains(&d.rule)).map(|d| KeptFiled::of(&Filed::of(d.clone()))).collect())
            } else {
                self.before.as_ref().and_then(|before| before.get(rel)).filter(|kept| kept.content == content).cloned()
            };
            files.extend(file);
        }
        let only: Vec<_> = only.iter().filter(|(rel, _)| !named.contains(rel.as_str())).collect();
        for (rel, (content, filed)) in only {
            named.insert(rel);
            files.extend(fresh(rel, *content, filed.iter().map(KeptFiled::of).collect()));
        }
        files.extend(self.before.iter().flat_map(|before| &before.files).filter(|kept| !named.contains(kept.rel.as_str())).cloned());
        files.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
        files.dedup_by(|a, b| a.rel == b.rel);
        KeptIndex { key: self.key, files }.encode()
    }
}

fn relative(root: &Path, path: &Path) -> Option<String> {
    Some(path.strip_prefix(root).ok()?.to_string_lossy().replace('\\', "/"))
}

/// A modified time in the ticks listings give ([`reads::dir_listings`]).
pub fn ticks(time: std::time::SystemTime) -> u64 {
    time.duration_since(std::time::UNIX_EPOCH).map_or(0, |since| u64::try_from(since.as_nanos() / 100).unwrap_or(u64::MAX))
}

/// Stamps for [`KeptIndex::current`] when no walk gave them: one listing
/// per directory of `files`.
pub fn listed_stamps(files: &[PathBuf]) -> impl Fn(&Path) -> Option<(u64, u64)> {
    let listed = listings(files.iter().filter_map(|path| path.parent()));
    move |path| listed.stamp(path)
}

/// Each directory's files as one listing gives them: length and modified
/// time, no file opened.
struct Listings(BTreeMap<PathBuf, Vec<reads::Listed>>);

fn listings<'a>(dirs: impl Iterator<Item = &'a Path>) -> Listings {
    let mut dirs: Vec<(PathBuf, bool)> = dirs.map(|dir| (dir.to_path_buf(), true)).collect();
    dirs.sort_unstable();
    dirs.dedup();
    let Some((listed, _)) = reads::dir_listings(&dirs, super::cache::FILE_NAME, false) else { return Listings(BTreeMap::new()) };
    Listings(dirs.into_iter().map(|(dir, _)| dir).zip(listed).collect())
}

impl Listings {
    fn stamp(&self, path: &Path) -> Option<(u64, u64)> {
        let name = path.file_name()?.to_str()?;
        self.0.get(path.parent()?)?.iter()
            .find(|entry| entry.name == name && entry.kind == ListedKind::File)
            .map(|entry| (entry.len, entry.modified))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filed(name: &str) -> Diagnostic {
        Filed { index: "items".into(), keys: vec![name.into()], label: serde_json::json!({ "type": "item" }), start: 0, end: 4 }.diagnostic()
    }

    #[test]
    fn a_file_answers_from_the_index_while_its_listing_stays_put() {
        let root = std::env::temp_dir().join("dxlint-kept-index").join("listing");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).expect("tmp dir");
        let (a, b) = (root.join("a.t"), root.join("sub/b.t"));
        std::fs::write(&a, "Axe 1").expect("a");
        std::fs::write(&b, "Bow 2").expect("b");
        let keeping = Keeping { key: 7, filing: vec!["items".into()], began: u64::MAX, before: None };
        let (found_a, found_b) = ([filed("Axe")], [filed("Bow")]);
        let none = HashMap::new();
        let section = keeping.section(&root, [("a.t", reads::hash_bytes(b"Axe 1"), &found_a[..], true), ("sub/b.t", reads::hash_bytes(b"Bow 2"), &found_b[..], true)].into_iter(), &none);
        let index = KeptIndex::decode(&section).expect("round trip");
        let files = [a.clone(), b.clone(), root.join("new.t")];
        let current = index.current(&root, &files, listed_stamps(&files));
        assert_eq!((current.kept, current.stale.as_slice()), (2, &[root.join("new.t")][..]));
        assert_eq!(current.filed.iter().map(|(_, filed)| filed[0].keys[0].as_str()).collect::<Vec<_>>(), ["Axe", "Bow"]);
        // A longer text lists differently: read again.
        std::fs::write(&b, "Bow 2\nCrossbow 3").expect("b");
        assert_eq!(index.current(&root, &files, listed_stamps(&files)).stale, [b.clone(), root.join("new.t")]);
        // A save naming no file (one relint elsewhere) keeps every record.
        let carried = Keeping { before: Some(index), ..keeping };
        let rels = |section: &[u8]| KeptIndex::decode(section).expect("round trip").files.into_iter().map(|file| file.rel).collect::<Vec<_>>();
        assert_eq!(rels(&carried.section(&root, std::iter::empty(), &none)), ["a.t", "sub/b.t"]);
        // An entry this run never read keeps its stamp only for the same text.
        assert_eq!(rels(&carried.section(&root, [("a.t", reads::hash_bytes(b"Axe 1"), &[][..], false), ("sub/b.t", 0, &[][..], false)].into_iter(), &none)), ["a.t"]);
        // An index-only run's filings count like a lint's.
        let only = HashMap::from([("sub/b.t".to_owned(), (reads::hash_bytes(b"Bow 2\nCrossbow 3"), vec![Filed::of(filed("Crossbow"))]))]);
        let index = KeptIndex::decode(&carried.section(&root, std::iter::empty(), &only)).expect("round trip");
        let current = index.current(&root, &files, listed_stamps(&files));
        assert_eq!(current.filed.iter().map(|(_, filed)| filed[0].keys[0].as_str()).collect::<Vec<_>>(), ["Axe", "Crossbow"]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
