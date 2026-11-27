//! Which `extend parser` blocks shape a file's parse: the [`FrontItem`]s
//! (gated by `files`) the config's fingerprint leaves out, so an edit to one
//! only touches the files its globs match.

use std::path::Path;
use std::sync::Arc;

use crate::config::ast::FrontItem;
use crate::path_globs::PathGlobs;

#[derive(Default)]
pub struct Fronts {
    items: Arc<[FrontItem]>,
    globs: Vec<PathGlobs>,
}

impl Fronts {
    pub fn new(items: Vec<FrontItem>) -> Fronts {
        // The parser compiled the same globs; a bad one never got this far.
        let globs = items.iter().map(|item| PathGlobs::new(item.globs.iter().map(String::as_str)).unwrap_or_default()).collect();
        Fronts { items: items.into(), globs }
    }

    pub fn items(&self) -> &[FrontItem] {
        &self.items
    }

    /// A hash of the items matching `rel` (config-relative), in order; 0
    /// when none does.
    pub fn state(&self, rel: &Path) -> u64 {
        use std::hash::Hasher;
        let mut hash = crate::fx_hash::FxHasher::default();
        let mut any = false;
        for (item, _) in self.items.iter().zip(&self.globs).filter(|(_, globs)| globs.matches(rel)) {
            hash.write_u64(item.hash);
            any = true;
        }
        if any { hash.finish() | 1 } else { 0 }
    }
}
