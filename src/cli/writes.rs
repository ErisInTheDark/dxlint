//! Writing what `--fix` and `dxlint suggest --apply` change: once, after
//! every change is known, so in a Workbench agent's shell one claim covers
//! every path written, or nothing is written.

use std::path::{Path, PathBuf};

use crate::engine::reads;

/// A file's new text, and where it lives once written.
pub struct Change {
    pub path: PathBuf,
    /// The file's new path, when a fix moves it.
    pub moved: Option<PathBuf>,
    pub text: String,
}

impl Change {
    /// Where the text is written.
    pub fn target(&self) -> &Path {
        self.moved.as_deref().unwrap_or(&self.path)
    }

    /// Every path writing it touches.
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.path.as_path()).chain(self.moved.as_deref())
    }
}

/// A change left unwritten, and why.
pub struct Refused {
    pub path: PathBuf,
    pub why: String,
}

/// Splits off moves that cannot happen: onto a file that exists, or onto a
/// path another change also moves to.
pub fn movable(changes: Vec<Change>) -> (Vec<Change>, Vec<Refused>) {
    let mut kept: Vec<Change> = Vec::with_capacity(changes.len());
    let mut refused = Vec::new();
    for change in changes {
        let Some(to) = &change.moved else {
            kept.push(change);
            continue;
        };
        let why = if reads::exists_unrecorded(to) {
            Some(format!("cannot move it to {}: that file exists", to.display()))
        } else if kept.iter().any(|other| other.moved.as_ref() == Some(to)) {
            Some(format!("cannot move it to {}: another file moves there", to.display()))
        } else {
            None
        };
        match why {
            Some(why) => refused.push(Refused { path: change.path, why }),
            None => kept.push(change),
        }
    }
    (kept, refused)
}

/// Writes every change, moving the moved ones. In a Workbench agent's shell
/// every path is claimed first, in one call: `Err` (wb's refusal) means
/// nothing was written. Each write that fails is refused on its own.
pub fn commit(root: &Path, changes: &[Change]) -> Result<Vec<Refused>, String> {
    if changes.is_empty() {
        return Ok(Vec::new());
    }
    if super::workbench::active() {
        let paths: Vec<PathBuf> = changes.iter().flat_map(Change::paths).map(Path::to_path_buf).collect();
        super::workbench::claim(root, &paths)?;
    }
    Ok(changes.iter().filter_map(|change| write(change).err().map(|why| Refused { path: change.path.clone(), why })).collect())
}

fn write(change: &Change) -> Result<(), String> {
    let target = change.target();
    if let Some(folder) = target.parent().filter(|_| change.moved.is_some()) {
        std::fs::create_dir_all(folder).map_err(|e| format!("cannot create {}: {e}", folder.display()))?;
    }
    std::fs::write(target, &change.text).map_err(|e| format!("cannot write fixes: {e}"))?;
    if change.moved.is_some() {
        std::fs::remove_file(&change.path).map_err(|e| format!("wrote {} but cannot remove it here: {e}", target.display()))?;
    }
    Ok(())
}
