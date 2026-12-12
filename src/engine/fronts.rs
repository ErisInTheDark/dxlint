//! The config's [`ScopedItem`]s: items that touch only the files their globs
//! match (`extend parser` blocks gated by `files`, `ignore` and `lang` lines,
//! layers by their languages), which the fingerprint leaves out, so an edit
//! to one only touches those files.

use std::path::Path;
use std::sync::Arc;

use crate::config::ast::{ScopedItem, ScopedKind};
use crate::path_globs::PathGlobs;

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub struct Fronts {
    items: Arc<[ScopedItem]>,
    globs: Vec<PathGlobs>,
}

impl Fronts {
    pub fn new(items: Vec<ScopedItem>) -> Fronts {
        // The parser compiled the same globs; a bad one never got this far.
        let globs = items.iter().map(|item| globs(&item.globs)).collect();
        Fronts { items: items.into(), globs }
    }

    pub fn items(&self) -> &[ScopedItem] {
        &self.items
    }

    /// A hash of the parse items matching `rel` (config-relative), in order:
    /// what shapes its parse besides the shared config. 0 when none does.
    pub fn state(&self, rel: &Path) -> u64 {
        self.state_of(rel, &[ScopedKind::Parse])
    }

    /// [`Self::state`] over the items of `kinds`.
    pub fn state_of(&self, rel: &Path, kinds: &[ScopedKind]) -> u64 {
        use std::hash::Hasher;
        let mut hash = crate::fx_hash::FxHasher::default();
        let mut any = false;
        for (item, _) in self.items.iter().zip(&self.globs).filter(|(item, globs)| kinds.contains(&item.kind) && globs.matches(rel)) {
            hash.write_u64(item.hash);
            any = true;
        }
        if any { hash.finish() | 1 } else { 0 }
    }
}

/// What changed between the scoped items a cache was saved with and these:
/// every item at a position where the two lists differ, either side's.
#[derive(Default)]
pub struct Moved {
    parse: Vec<PathGlobs>,
    ignore: Vec<PathGlobs>,
    layer: Vec<PathGlobs>,
}

impl Moved {
    pub fn between(then: &[ScopedItem], now: &[ScopedItem]) -> Moved {
        let mut moved = Moved::default();
        for at in 0..then.len().max(now.len()) {
            let (old, new) = (then.get(at), now.get(at));
            if old == new { continue }
            for item in [old, new].into_iter().flatten() {
                let list = match item.kind { ScopedKind::Parse => &mut moved.parse, ScopedKind::Ignore => &mut moved.ignore, ScopedKind::Layer => &mut moved.layer };
                list.push(globs(&item.globs));
            }
        }
        moved
    }

    pub fn is_empty(&self) -> bool {
        self.parse.is_empty() && self.ignore.is_empty() && self.layer.is_empty()
    }

    /// Whether any moved item can affect module parsing or graphs.
    pub fn affects_modules(&self) -> bool {
        !self.parse.is_empty() || !self.layer.is_empty()
    }

    /// Whether a moved layer or language matches `rel`: it reads anew.
    pub fn layer(&self, rel: &Path) -> bool {
        self.layer.iter().any(|globs| globs.matches(rel))
    }

    /// Whether a moved parse item matches `rel`: its parse may differ.
    pub fn parse(&self, rel: &Path) -> bool {
        self.parse.iter().any(|globs| globs.matches(rel))
    }

    /// Whether a moved ignore item matches `rel`: whether it is linted may differ.
    pub fn ignore(&self, rel: &Path) -> bool {
        self.ignore.iter().any(|globs| globs.matches(rel))
    }
}

fn globs(globs: &[String]) -> PathGlobs {
    PathGlobs::new(globs.iter().map(String::as_str)).unwrap_or_default()
}
