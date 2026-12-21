//! What `index` rules filed, kept in `.dxcache` (its `index` section) with
//! each file's length and modified time as its directory lists them: a file
//! whose listing stays put answers from here without being opened, as warm
//! lints trust unchanged directories ([`super::cache::Quick`]). `dxlint
//! search` and the language server's startup read it ([`KeptIndex::current`]);
//! every cache save writes it ([`Keeping`]). Lints never do: a filing may read
//! other files, which a file's own listing can't vouch for, so a lint run's
//! index takes saved lint results that still hold
//! ([`super::cache::Cache::kept_filing_diags`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::cache::{write_text, write_var, Reader};
use super::reads::{self, ListedKind};
use super::search::Filed;
use super::{Diagnostic, LintRun, Linter};

const MAGIC: &[u8; 4] = b"DXI2";

#[derive(Default, Debug, PartialEq)]
pub struct KeptIndex {
    /// The config and `index` rules that filed these ([`key`]).
    key: u64,
    /// Interned `index`, `label` and `key` strings referenced by [`KeptFiled`].
    strings: Vec<String>,
    /// By relative `/` path.
    files: Vec<KeptFile>,
}

#[derive(Clone, Debug, PartialEq)]
struct KeptFile {
    rel: String,
    /// The hash of the text its filings came from.
    content: u64,
    len: u64,
    /// In 100 ns ticks since the Unix epoch, as [`reads::dir_listings`] gives.
    modified: u64,
    /// Flat key string ids referenced by [`KeptFiled::keys_start`]/`keys_len`.
    keys: Vec<u32>,
    filed: Vec<KeptFiled>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct KeptFiled {
    index: u32,
    label: u32,
    keys_start: u32,
    keys_len: u32,
    start: usize,
    end: usize,
}

impl KeptFiled {
    /// Its keys' string ids, out of its file's `keys`.
    fn keys(self, file_keys: &[u32]) -> &[u32] {
        &file_keys[self.keys_start as usize..(self.keys_start + self.keys_len) as usize]
    }

    fn filed(self, strings: &[String], file_keys: &[u32]) -> Filed {
        let keys = self.keys(file_keys).iter().map(|&id| strings[id as usize].clone()).collect();
        Filed {
            index: strings[self.index as usize].clone(),
            keys,
            label: serde_json::from_str(&strings[self.label as usize]).unwrap_or_default(),
            start: self.start,
            end: self.end,
        }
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
        let bytes = super::cache::index_section(&linter.root)?;
        if KeptIndex::header_key(&bytes) != Some(key(linter)) { return None }
        KeptIndex::decode(&bytes)
    }

    fn header_key(bytes: &[u8]) -> Option<u64> {
        if bytes.len() < 12 || &bytes[..4] != MAGIC { return None }
        Some(u64::from_le_bytes(bytes[4..12].try_into().ok()?))
    }

    fn decode(bytes: &[u8]) -> Option<KeptIndex> {
        let key = KeptIndex::header_key(bytes)?;
        let mut r = Reader::raw(&bytes[12..]);
        let strings = (0..r.count()?).map(|_| r.text()).collect::<Option<Vec<_>>>()?;
        let string = |r: &mut Reader<'_>| r.var().and_then(|id| u32::try_from(id).ok()).filter(|&id| (id as usize) < strings.len());
        let files = (0..r.count()?).map(|_| {
            let (rel, content, len, modified) = (r.text()?, r.u64()?, r.var()?, r.var()?);
            let mut keys = Vec::new();
            let filed = (0..r.count()?).map(|_| {
                let (index, label) = (string(&mut r)?, string(&mut r)?);
                let keys_len = u32::try_from(r.count()?).ok()?;
                let keys_start = u32::try_from(keys.len()).ok()?;
                for _ in 0..keys_len { keys.push(string(&mut r)?) }
                let start = usize::try_from(r.var()?).ok()?;
                let end = start.checked_add(usize::try_from(r.var()?).ok()?)?;
                Some(KeptFiled { index, label, keys_start, keys_len, start, end })
            }).collect::<Option<Vec<_>>>()?;
            Some(KeptFile { rel, content, len, modified, keys, filed })
        }).collect::<Option<Vec<_>>>()?;
        r.done().then_some(KeptIndex { key, strings, files })
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + self.strings.len() * 16 + self.files.len() * 32);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.key.to_le_bytes());
        write_var(&mut out, self.strings.len() as u64);
        for s in &self.strings {
            write_text(&mut out, s);
        }
        write_var(&mut out, self.files.len() as u64);
        for file in &self.files {
            write_text(&mut out, &file.rel);
            out.extend_from_slice(&file.content.to_le_bytes());
            write_var(&mut out, file.len);
            write_var(&mut out, file.modified);
            write_var(&mut out, file.filed.len() as u64);
            for f in &file.filed {
                write_var(&mut out, u64::from(f.index));
                write_var(&mut out, u64::from(f.label));
                write_var(&mut out, u64::from(f.keys_len));
                for &k in f.keys(&file.keys) {
                    write_var(&mut out, u64::from(k));
                }
                write_var(&mut out, f.start as u64);
                write_var(&mut out, f.end.saturating_sub(f.start) as u64);
            }
        }
        out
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
                    if !kept.filed.is_empty() {
                        current.filed.push((path.clone(), kept.filed.iter().map(|f| f.filed(&self.strings, &kept.keys)).collect()));
                    }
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
        let only: Vec<bool> = self.rules.iter().map(|rule| rule.files()).collect();
        let files: Vec<PathBuf> = files.into_iter().filter(|path| self.any_rule_applies(&self.relative(path), &only)).collect();
        let Current { mut filed, kept, stale } = match kept {
            Some(index) => index.current(&self.root, &files, stamp),
            None => Current { stale: files, ..Current::default() },
        };
        let (read, mut texts, mut refiled) = (stale.len(), HashMap::new(), HashMap::new());
        let run = self.run().retiring().serial();
        self.file_each_only_in(&run, self.graph_jobs.max(1), stale, &only, |path, rel, content, text, found| {
            refiled.insert(rel, (content, found.clone()));
            if !found.is_empty() {
                texts.insert(path.clone(), text);
                filed.push((path, found));
            }
        });
        Indexed { filed, kept, read, texts, refiled }
    }

    /// Runs only the `index` rules of each of `files`, one at a time (for
    /// background work and fixtures), and hands `each` its path, relative
    /// path, text hash, text and filings.
    pub fn file_each(&self, files: Vec<PathBuf>, each: impl FnMut(PathBuf, String, u64, std::sync::Arc<str>, Vec<Filed>)) {
        self.file_each_in(&self.run().retiring().serial(), 1, files, each);
    }

    /// Runs only the `index` rules of each of `files` inside `run` across up
    /// to `jobs` threads, delivering results to `each` in `files` order.
    pub fn file_each_in(&self, run: &LintRun<'_>, jobs: usize, files: Vec<PathBuf>, each: impl FnMut(PathBuf, String, u64, std::sync::Arc<str>, Vec<Filed>)) {
        let only: Vec<bool> = self.rules.iter().map(|rule| rule.files()).collect();
        self.file_each_only_in(run, jobs, files, &only, each);
    }

    /// Runs only the `index` rules marked in `only` of each of `files` inside
    /// `run` across up to `jobs` threads, delivering results to `each` in
    /// `files` order.
    pub fn file_each_only_in(&self, run: &LintRun<'_>, jobs: usize, files: Vec<PathBuf>, only: &[bool], mut each: impl FnMut(PathBuf, String, u64, std::sync::Arc<str>, Vec<Filed>)) {
        if !only.iter().any(|&on| on) { return }
        let files: Vec<PathBuf> = files.into_iter().filter(|path| self.any_rule_applies(&self.relative(path), only)).collect();
        if files.is_empty() { return }
        let threads = jobs.max(1).min(files.len());
        if threads <= 1 {
            for path in files {
                let (Some(text), content) = reads::read_unrecorded(&path) else { continue };
                let found = self.split(run.lint_only(&path, &text, only)).filed;
                let rel = self.relative(&path).to_string_lossy().replace('\\', "/");
                each(path, rel, content, text, found);
            }
            return;
        }
        let queue = super::WorkSteal::new(files.len(), threads);
        let mut results: Vec<(usize, PathBuf, String, u64, std::sync::Arc<str>, Vec<Filed>)> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..threads).map(|worker_id| {
                let (files, only, queue) = (&files, only, &queue);
                std::thread::Builder::new().stack_size(super::WORKER_STACK).spawn_scoped(s, move || {
                    let _worker = super::worker_active();
                    let _pool = crate::alloc::own_pool();
                    let mut out = Vec::new();
                    while let Some(idx) = queue.next(worker_id) {
                        let Some(path) = files.get(idx) else { break };
                        let (Some(text), content) = reads::read_unrecorded(path) else { continue };
                        let found = self.split(run.lint_only(path, &text, only)).filed;
                        let rel = self.relative(path).to_string_lossy().replace('\\', "/");
                        out.push((idx, path.clone(), rel, content, text, found));
                    }
                    crate::alloc::trim();
                    out
                }).expect("index worker thread")
            }).collect();
            handles.into_iter().flat_map(|h| h.join().expect("index worker")).collect()
        });
        results.sort_unstable_by_key(|(idx, ..)| *idx);
        for (_, path, rel, content, text, found) in results {
            each(path, rel, content, text, found);
        }
    }
}

/// Interner for compact [`KeptIndex`] string tables.
#[derive(Default)]
struct Interner {
    strings: Vec<String>,
    ids: crate::fx_hash::FxHashMap<String, u32>,
}

impl Interner {
    fn intern(&mut self, s: &str) -> u32 {
        if let Some(&id) = self.ids.get(s) { return id }
        let id = self.strings.len() as u32;
        self.strings.push(s.to_owned());
        self.ids.insert(s.to_owned(), id);
        id
    }

    fn remap(&mut self, old: u32, old_strings: &[String], map: &mut [u32]) -> u32 {
        let slot = &mut map[old as usize];
        if *slot != u32::MAX { return *slot }
        let id = self.intern(&old_strings[old as usize]);
        *slot = id;
        id
    }

    fn pack_filed(&mut self, filed: impl Iterator<Item = Filed>) -> (Vec<u32>, Vec<KeptFiled>) {
        let mut keys = Vec::new();
        let mut out = Vec::new();
        for f in filed {
            let index = self.intern(&f.index);
            let label_str = f.label.to_string();
            let label = self.intern(&label_str);
            let keys_start = keys.len() as u32;
            let keys_len = f.keys.len() as u32;
            for k in &f.keys {
                keys.push(self.intern(k));
            }
            out.push(KeptFiled { index, label, keys_start, keys_len, start: f.start, end: f.end });
        }
        (keys, out)
    }

    fn carry(&mut self, kept: &KeptFile, old_strings: &[String], map: &mut [u32]) -> KeptFile {
        let keys = kept.keys.iter().map(|&id| self.remap(id, old_strings, map)).collect();
        let filed = kept.filed.iter().map(|f| KeptFiled {
            index: self.remap(f.index, old_strings, map),
            label: self.remap(f.label, old_strings, map),
            ..*f
        }).collect();
        KeptFile { rel: kept.rel.clone(), content: kept.content, len: kept.len, modified: kept.modified, keys, filed }
    }
}

/// What a cache save needs to write the index: what its run opened with.
pub struct Keeping {
    key: u64,
    filing: Vec<String>,
    /// When the run began, in listing ticks: a file listed as modified
    /// before then still has the text the run read.
    began: u64,
    /// Raw `index` section bytes from the cache file when opened, decoded
    /// lazily only if [`Self::section`] writes a new save.
    before: Option<Vec<u8>>,
}

impl Keeping {
    /// `None` when no `index` rule is on: nothing to keep.
    /// `before`: the section the cache file held when the run opened it.
    pub fn of(linter: &Linter, before: Option<&[u8]>) -> Option<Keeping> {
        let filing: Vec<String> = linter.rules.iter().filter(|rule| rule.files()).map(|rule| rule.name.clone()).collect();
        if filing.is_empty() { return None }
        let began = ticks(std::time::SystemTime::now());
        let key = key(linter);
        let before = before.filter(|bytes| KeptIndex::header_key(bytes) == Some(key)).map(ToOwned::to_owned);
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
        let before = self.before.as_deref().and_then(KeptIndex::decode).filter(|index| index.key == self.key);
        let mut remap = before.as_ref().map_or_else(Vec::new, |b| vec![u32::MAX; b.strings.len()]);
        let mut interner = Interner::default();
        let entries: Vec<_> = entries.collect();
        let read = entries.iter().filter(|e| e.3).map(|(rel, ..)| *rel).chain(only.keys().map(String::as_str));
        let listed = listings(read.filter_map(|rel| root.join(rel).parent().map(Path::to_path_buf)).collect::<Vec<_>>().iter().map(PathBuf::as_path));
        let fresh = |rel: &str, content: u64, keys: Vec<u32>, filed: Vec<KeptFiled>| -> Option<KeptFile> {
            let path = root.join(rel);
            if reads::overlaid(&path).is_some() { return None }
            let (len, modified) = listed.stamp(&path)?;
            if modified >= self.began && reads::read_unrecorded(&path).1 != content { return None }
            Some(KeptFile { rel: rel.to_owned(), content, len, modified, keys, filed })
        };
        let mut files = Vec::new();
        let mut named: HashSet<&str> = HashSet::new();
        for (rel, content, diags, read) in entries {
            named.insert(rel);
            let file = if read {
                let (keys, filed) = interner.pack_filed(
                    diags.iter().filter(|d| self.filing.contains(&d.rule)).map(Filed::of),
                );
                fresh(rel, content, keys, filed)
            } else {
                before.as_ref().and_then(|b| b.get(rel).filter(|kept| kept.content == content).map(|kept| interner.carry(kept, &b.strings, &mut remap)))
            };
            files.extend(file);
        }
        let only: Vec<_> = only.iter().filter(|(rel, _)| !named.contains(rel.as_str())).collect();
        for (rel, (content, filed)) in only {
            named.insert(rel);
            let (keys, packed) = interner.pack_filed(filed.iter().cloned());
            files.extend(fresh(rel, *content, keys, packed));
        }
        if let Some(before) = &before {
            for kept in &before.files {
                if !named.contains(kept.rel.as_str()) {
                    files.push(interner.carry(kept, &before.strings, &mut remap));
                }
            }
        }
        files.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
        files.dedup_by(|a, b| a.rel == b.rel);
        KeptIndex { key: self.key, strings: interner.strings, files }.encode()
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
        let carried = Keeping { before: Some(section), ..keeping };
        let rels = |section: &[u8]| KeptIndex::decode(section).expect("round trip").files.into_iter().map(|file| file.rel).collect::<Vec<_>>();
        assert_eq!(rels(&carried.section(&root, std::iter::empty(), &none)), ["a.t", "sub/b.t"]);
        // An entry this run never read keeps its stamp only for the same text.
        assert_eq!(rels(&carried.section(&root, [("a.t", reads::hash_bytes(b"Axe 1"), &[][..], false), ("sub/b.t", 0, &[][..], false)].into_iter(), &none)), ["a.t"]);
        // An index-only run's filings count like a lint's.
        let only = HashMap::from([("sub/b.t".to_owned(), (reads::hash_bytes(b"Bow 2\nCrossbow 3"), vec![Filed::of(&filed("Crossbow"))]))]);
        let index = KeptIndex::decode(&carried.section(&root, std::iter::empty(), &only)).expect("round trip");
        let current = index.current(&root, &files, listed_stamps(&files));
        assert_eq!(current.filed.iter().map(|(_, filed)| filed[0].keys[0].as_str()).collect::<Vec<_>>(), ["Axe", "Crossbow"]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
