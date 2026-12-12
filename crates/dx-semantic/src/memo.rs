use std::cell::RefCell;
use std::hash::Hash;

use dx_tree::footprint::{self, Atom, Dirty, Footprint};
use dx_core::fx_hash::FxHashMap;

/// One kind of memoised semantic answer for a file's session. Every entry
/// is a fact computed on its own allowance ([`super::question::Budget::fact`]),
/// so it stays right whichever root question wrote it.
///
/// Each entry also keeps what its computation read of the editor's file
/// ([`dx_tree::footprint`]), handed to every reader, so an editor session can
/// keep every entry an edit leaves standing ([`Memo::forget`]).
///
/// A walled memo ([`Walled`]) hands its readers one atom per entry instead:
/// an entry the edit reached is computed again ([`Memo::take_suspects`])
/// and changes its readers only when its answer does.
enum Entries<K, V> {
    /// No entry carries a footprint (every CLI run, or before any tracked
    /// read is stored): zero bytes of footprint storage per entry.
    Plain(FxHashMap<K, V>),
    /// Tracked mode (editor): each entry keeps what computing it read.
    Tracked(FxHashMap<K, (V, Footprint)>),
}

impl<K, V> Default for Entries<K, V> {
    fn default() -> Self {
        Self::Plain(FxHashMap::default())
    }
}

pub(super) struct Memo<K, V> {
    entries: RefCell<Entries<K, V>>,
    /// The table naming each entry's atom, when walled.
    wall: Option<u8>,
    /// Entries an edit reached, with their answers before it.
    suspects: RefCell<Vec<(K, V)>>,
}

impl<K, V> Default for Memo<K, V> {
    fn default() -> Self {
        Self { entries: RefCell::default(), wall: None, suspects: RefCell::default() }
    }
}

impl<K: Eq + Hash, V: Clone> Memo<K, V> {
    pub(super) fn get(&self, key: &K) -> Option<V> {
        let entries = self.entries.borrow();
        match &*entries {
            Entries::Plain(map) => map.get(key).cloned(),
            Entries::Tracked(map) => {
                let (value, read) = map.get(key)?;
                match self.wall {
                    Some(table) if !read.is_none() => footprint::enter_atom(Self::atom(table, key)),
                    Some(_) => {}
                    None => footprint::enter(read),
                }
                Some(value.clone())
            }
        }
    }

    /// The entry's answer, its reading unrecorded.
    pub(super) fn peek(&self, key: &K) -> Option<V> {
        match &*self.entries.borrow() {
            Entries::Plain(map) => map.get(key).cloned(),
            Entries::Tracked(map) => map.get(key).map(|(value, _)| value.clone()),
        }
    }

    /// Kept with what the computation it answers read so far (and, unless
    /// it began its own, what the work around it read).
    pub(super) fn insert(&self, key: K, value: V) {
        self.insert_read(key, value, footprint::current());
    }

    /// Kept with `read`: what computing it read.
    pub(super) fn insert_read(&self, key: K, value: V, read: Footprint) {
        let mut entries = self.entries.borrow_mut();
        match &mut *entries {
            Entries::Plain(map) if read.is_none() => {
                map.insert(key, value);
            }
            Entries::Plain(map) => {
                let mut tracked = FxHashMap::with_capacity_and_hasher(map.len() + 1, Default::default());
                for (k, v) in map.drain() {
                    tracked.insert(k, (v, Footprint::NONE));
                }
                tracked.insert(key, (value, read));
                *entries = Entries::Tracked(tracked);
            }
            Entries::Tracked(map) => {
                map.insert(key, (value, read));
            }
        }
    }

    pub(super) fn remove(&self, key: &K) {
        match &mut *self.entries.borrow_mut() {
            Entries::Plain(map) => { map.remove(key); }
            Entries::Tracked(map) => { map.remove(key); }
        }
    }

    /// The atom readers of `key`'s entry record in a memo walled by `table`.
    fn atom(table: u8, key: &K) -> Atom {
        use std::hash::BuildHasher;
        Atom::table(table, dx_core::fx_hash::FxBuild::default().hash_one(key) as u32)
    }

    /// The atom readers of `key`'s entry record (walled memos only).
    pub(super) fn entry_atom(&self, key: &K) -> Option<Atom> {
        self.wall.map(|table| Self::atom(table, key))
    }
}

impl<K, V> Memo<K, V> {
    /// A walled memo whose entries' atoms `table` names.
    pub(super) fn walled(table: u8) -> Self {
        Self { wall: Some(table), ..Self::default() }
    }

    /// Drops the entries `dirty`'s edit may change (a walled memo keeps
    /// them as suspects); the rest move to the edited text's positions.
    pub(super) fn forget(&self, dirty: &Dirty) where K: Eq + Hash {
        self.forget_unless(dirty, |_| true);
    }

    /// [`Memo::forget`], also dropping the values `keep` refuses.
    pub(super) fn forget_unless(&self, dirty: &Dirty, keep: impl Fn(&V) -> bool) where K: Eq + Hash {
        let mut entries = self.entries.borrow_mut();
        match &mut *entries {
            Entries::Plain(map) => {
                map.retain(|_, value| keep(value));
            }
            Entries::Tracked(map) => {
                let mut suspects = self.suspects.borrow_mut();
                let walled = self.wall.is_some();
                for (key, (value, _)) in map.extract_if(|_, (value, read)| {
                    let stays = !read.meets(dirty) && keep(value);
                    if stays { read.shift(dirty) }
                    !stays
                }) {
                    if walled && keep(&value) { suspects.push((key, value)) }
                }
            }
        }
    }

    /// The entries the last edits reached, with their answers before them.
    pub(super) fn take_suspects(&self) -> Vec<(K, V)> {
        std::mem::take(&mut self.suspects.borrow_mut())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dx_tree::footprint::tables;

    #[test]
    fn walled_answers_hand_readers_only_themselves_and_are_rechecked_when_reached() {
        let memo: Memo<u32, u32> = Memo::walled(tables::MEMBER_KEYS);
        memo.insert_read(7, 70, Footprint::atom(Atom::whole(1)));
        let outer = footprint::begin();
        assert_eq!(memo.get(&7), Some(70));
        let read = footprint::end(outer);
        let mut edit = Dirty::default();
        edit.add_atom(Atom::whole(1));
        assert!(!read.meets(&edit));
        memo.forget(&edit);
        assert_eq!(memo.peek(&7), None);
        assert_eq!(memo.take_suspects(), vec![(7, 70)]);
        let mut changed = Dirty::default();
        changed.add_atom(memo.entry_atom(&7).unwrap());
        assert!(read.meets(&changed));
    }
}

/// A [`Memo`] walled by table `TABLE` from the start.
pub(super) struct Walled<K, V, const TABLE: u8>(Memo<K, V>);

impl<K, V, const TABLE: u8> Default for Walled<K, V, TABLE> {
    fn default() -> Self {
        Self(Memo::walled(TABLE))
    }
}

impl<K, V, const TABLE: u8> std::ops::Deref for Walled<K, V, TABLE> {
    type Target = Memo<K, V>;
    fn deref(&self) -> &Memo<K, V> {
        &self.0
    }
}
