//! Packed composite values: config constants, evaluation scratch, and
//! per-file attribute escapes. A handle never owns or borrows a payload.

use super::V;
use crate::expr::{value::Key, value::Text, Value};

/// A stored text's header byte: a borrow of the file's text, one whose
/// reading was recorded already ([`Text::Read`]), or its own bytes.
const BORROWED_TEXT: u8 = 0;
const OWNED_TEXT: u8 = 1;
const READ_TEXT: u8 = 2;

pub(crate) use super::{Handle, Region, CELL_OFFSET_MASK, SCRATCH_TEXT};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PackError {
    Cells,
    Text,
    RuntimeShapes,
    ConfigShapes,
}

impl std::fmt::Display for PackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Cells => "VM value cell arena limit exceeded",
            Self::Text => "VM text arena limit exceeded",
            Self::RuntimeShapes => "VM runtime record shape limit exceeded",
            Self::ConfigShapes => "VM config record shape limit exceeded",
        })
    }
}

fn cells_end(offset: usize, items: usize) -> Result<usize, PackError> {
    offset.checked_add(items.checked_add(1).ok_or(PackError::Cells)?)
        .filter(|&end| end <= CELL_OFFSET_MASK as usize).ok_or(PackError::Cells)
}

fn text_end(offset: usize, bytes: usize) -> Result<usize, PackError> {
    offset.checked_add(bytes).filter(|&end| end < SCRATCH_TEXT as usize).ok_or(PackError::Text)
}

fn runtime_shape_id(count: usize) -> Result<u16, PackError> {
    RUNTIME_SHAPE.checked_add(u16::try_from(count).map_err(|_| PackError::RuntimeShapes)?)
        .filter(|&id| id < u16::MAX).ok_or(PackError::RuntimeShapes)
}

#[derive(Default, Debug)]
pub(super) struct Arena {
    cells: Vec<u64>,
    texts: Vec<u8>,
}

/// Saved as its lists' values: a cell packs a text constant as its place in
/// this process's pool ([`super::records::encode`]), which another process
/// numbers otherwise. Lists are stored one after another, so allocating
/// them again in order gives every handle its saved offset.
impl serde::Serialize for Arena {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut lists = Vec::new();
        let mut at = 0;
        while at < self.cells.len() {
            let len = self.cells[at] as usize;
            lists.push(self.cells[at + 1..at + 1 + len].iter().map(|&cell| super::records::stored(cell)).collect::<Vec<V>>());
            at += 1 + len;
        }
        (lists, &self.texts).serialize(s)
    }
}

impl<'de> serde::Deserialize<'de> for Arena {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let (lists, texts) = <(Vec<Vec<V>>, Vec<u8>)>::deserialize(d)?;
        let mut arena = Arena { cells: Vec::new(), texts };
        for list in lists {
            arena.try_allocate(Region::Config, &list).map_err(|error| serde::de::Error::custom(format!("{error:?}")))?;
        }
        Ok(arena)
    }
}

impl Arena {
    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.cells.is_empty() && self.texts.is_empty()
    }

    /// Empties the arena, keeping its capacity for reuse.
    pub(super) fn clear(&mut self) {
        self.cells.clear();
        self.texts.clear();
    }

    pub(super) fn try_allocate(&mut self, region: Region, items: &[V]) -> Result<Handle, PackError> {
        let offset = self.cells.len();
        cells_end(offset, items.len())?;
        self.cells.push(items.len() as u64);
        self.cells.extend(items.iter().copied().map(super::records::encode));
        Ok(Handle::from_bits(offset as u32 | (region as u32) << 30))
    }

    fn len(&self, handle: Handle) -> usize { self.cells[handle.offset()] as usize }
    pub(super) fn item(&self, handle: Handle, at: usize) -> V {
        super::records::stored(self.cells[handle.offset() + 1 + at])
    }
    pub(super) fn bytes(&self) -> usize { self.cells.capacity() * 8 }
    pub(super) fn text_bytes(&self) -> usize { self.texts.capacity() }
    pub(super) fn used_bytes(&self) -> usize { self.cells.len() * 8 + self.texts.len() }

    /// Stores `text` (a borrow when it lies in `source`); its offset, below
    /// [`SCRATCH_TEXT`].
    #[cfg(test)]
    pub(super) fn try_text(&mut self, text: &str, source: &str) -> Result<u32, PackError> {
        self.try_text_read(text, source, false)
    }

    /// Stores `text` (a borrow when it lies in `source`); `read` when
    /// reading the text was recorded already
    /// ([`crate::expr::value::Text::Read`]): reading the borrow records
    /// nothing again.
    pub(super) fn try_text_read(&mut self, text: &str, source: &str, read: bool) -> Result<u32, PackError> {
        let len = u32::try_from(text.len()).map_err(|_| PackError::Text)?;
        let source_offset = (text.as_ptr() as usize).checked_sub(source.as_ptr() as usize)
            .filter(|&start| start.checked_add(text.len()).is_some_and(|end| end <= source.len()))
            .and_then(|start| u32::try_from(start).ok());
        let entry_len = 5usize.checked_add(source_offset.map_or(text.len(), |_| 4)).ok_or(PackError::Text)?;
        let offset = u32::try_from(self.texts.len()).map_err(|_| PackError::Text)?;
        text_end(self.texts.len(), entry_len)?;
        self.texts.push(match source_offset {
            None => OWNED_TEXT,
            Some(_) if read => READ_TEXT,
            Some(_) => BORROWED_TEXT,
        });
        self.texts.extend_from_slice(&len.to_le_bytes());
        match source_offset {
            Some(start) => self.texts.extend_from_slice(&start.to_le_bytes()),
            None => self.texts.extend_from_slice(text.as_bytes()),
        }
        Ok(offset)
    }

    fn text_range(&self, handle: u32) -> (bool, std::ops::Range<usize>) {
        let at = handle as usize;
        let len = u32::from_le_bytes(self.texts[at + 1..at + 5].try_into().expect("text header holds a length")) as usize;
        if self.texts[at] != OWNED_TEXT {
            let start = u32::from_le_bytes(self.texts[at + 5..at + 9].try_into().expect("source text holds an offset")) as usize;
            (true, start..start + len)
        } else {
            (false, at + 5..at + 5 + len)
        }
    }

    /// Whether the borrow at `handle` was read when it was stored.
    fn text_read(&self, handle: u32) -> bool {
        self.texts[handle as usize] == READ_TEXT
    }

    fn text_value<'a>(&'a self, handle: u32, source: &'a str) -> &'a str {
        let (borrowed, range) = self.text_range(handle);
        if borrowed {
            let text = &source[range];
            if !self.text_read(handle) { crate::footprint::source_text(text) }
            text
        } else { std::str::from_utf8(&self.texts[range]).expect("stored text is UTF-8") }
    }

    /// Copies a text entry as stored (a borrow stays a borrow).
    fn copy_text(&self, handle: u32, target: &mut Arena) -> Result<u32, PackError> {
        let (borrowed, range) = self.text_range(handle);
        let at = handle as usize;
        let end = if borrowed { at + 9 } else { range.end };
        let offset = u32::try_from(target.texts.len()).map_err(|_| PackError::Text)?;
        text_end(target.texts.len(), end - at)?;
        target.texts.extend_from_slice(&self.texts[at..end]);
        Ok(offset)
    }

    /// Only scratch payloads need copying. Existing config/file handles
    /// remain shared; nested scratch descendants are promoted recursively.
    pub(super) fn try_promote(&self, value: V, target: &mut Arena) -> Result<V, PackError> {
        let (shape, handle) = match value {
            V::Text(handle) if handle & SCRATCH_TEXT != 0 => return Ok(V::Text(self.copy_text(handle & !SCRATCH_TEXT, target)?)),
            V::List(handle) => (None, handle),
            V::Record(shape, handle) => (Some(shape), handle),
            scalar => return Ok(scalar),
        };
        if handle.region() != Region::Scratch { return Ok(value); }
        let len = self.len(handle);
        let handle = if len <= 16 {
            let mut buf = [V::Null; 16];
            for (at, slot) in buf[..len].iter_mut().enumerate() {
                *slot = self.try_promote(self.item(handle, at), target)?;
            }
            target.try_allocate(Region::File, &buf[..len])?
        } else {
            let items = (0..len).map(|at| self.try_promote(self.item(handle, at), target)).collect::<Result<Vec<_>, _>>()?;
            target.try_allocate(Region::File, &items)?
        };
        Ok(shape.map_or(V::List(handle), |shape| V::Record(shape, handle)))
    }
}

/// Keys retain written order, including duplicates: reads use the first.
/// One registry is shared by all lowered attributes and rule conditions.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct Config {
    pub(crate) lowering_errors: Vec<String>,
    shapes: Vec<Box<[Key]>>,
    /// Shape ids by [`shape_hash`] of their keys (collisions share a list).
    shape_ids: crate::fx_hash::FxHashMap<u64, Vec<u16>>,
    pub(super) constants: Arena,
    fact_shapes: crate::fx_hash::FxHashMap<usize, FactShape>,
    /// Lowered `fn` bodies by index (`None` while being lowered).
    functions: crate::fx_hash::FxHashMap<u32, Option<super::VExpr>>,
    function_errors: crate::fx_hash::FxHashMap<u32, String>,
    /// Shapes first met while linting (a native fact's records, say), ids
    /// from [`RUNTIME_SHAPE`]: records always pack. Append-only, shared by
    /// the lint threads.
    #[serde(skip)]
    shape_key_hashes: std::sync::OnceLock<Box<[Box<[u64]>]>>,
    #[serde(skip)]
    runtime_shapes: std::sync::RwLock<RuntimeShapes>,
    /// Globally unique epoch per `Config` instance (and incremented on
    /// `clear_runtime`), so thread-local runtime shape caches never alias
    /// across dropped and newly-allocated `Config`s at the same address.
    #[serde(skip, default = "next_runtime_epoch")]
    runtime_epoch: std::sync::atomic::AtomicU64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            lowering_errors: Vec::new(),
            shapes: Vec::new(),
            shape_ids: Default::default(),
            constants: Arena::default(),
            fact_shapes: Default::default(),
            functions: Default::default(),
            function_errors: Default::default(),
            shape_key_hashes: std::sync::OnceLock::new(),
            runtime_shapes: Default::default(),
            runtime_epoch: next_runtime_epoch(),
        }
    }
}

fn next_runtime_epoch() -> std::sync::atomic::AtomicU64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    std::sync::atomic::AtomicU64::new(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

/// The first id of a shape registered while linting.
const RUNTIME_SHAPE: u16 = 0x8000;

#[derive(Default, Debug)]
struct RuntimeShapes {
    keys: Vec<std::sync::Arc<[Key]>>,
    hashes: Vec<std::sync::Arc<[u64]>>,
    ids: crate::fx_hash::FxHashMap<u64, Vec<u16>>,
}

struct RuntimeShapeEntry {
    cfg: (usize, u64),
    hash: u64,
    id: u16,
    keys: std::sync::Arc<[Key]>,
    key_hashes: std::sync::Arc<[u64]>,
}

struct RuntimeShapeCache {
    entries: Vec<RuntimeShapeEntry>,
    next: usize,
}

thread_local! {
    static RUNTIME_SHAPE_CACHE: std::cell::RefCell<RuntimeShapeCache> =
        const { std::cell::RefCell::new(RuntimeShapeCache { entries: Vec::new(), next: 0 }) };
}

fn runtime_shape_cache_find<'k>(
    cfg: (usize, u64),
    hash: u64,
    names: impl ExactSizeIterator<Item = &'k str> + Clone,
) -> Option<u16> {
    RUNTIME_SHAPE_CACHE.with(|cache| {
        let cache = cache.borrow();
        cache.entries.iter()
            .find(|e| e.cfg == cfg && e.hash == hash && same_keys(&e.keys, names.clone()))
            .map(|e| e.id)
    })
}

fn runtime_shape_cache_get_keys(cfg: (usize, u64), id: u16) -> Option<std::sync::Arc<[Key]>> {
    RUNTIME_SHAPE_CACHE.with(|cache| {
        let cache = cache.borrow();
        cache.entries.iter()
            .find(|e| e.cfg == cfg && e.id == id)
            .map(|e| e.keys.clone())
    })
}

fn runtime_shape_cache_get_hashes(cfg: (usize, u64), id: u16) -> Option<std::sync::Arc<[u64]>> {
    RUNTIME_SHAPE_CACHE.with(|cache| {
        let cache = cache.borrow();
        cache.entries.iter()
            .find(|e| e.cfg == cfg && e.id == id)
            .map(|e| e.key_hashes.clone())
    })
}

fn key_hashes_of(keys: &[Key]) -> Box<[u64]> {
    use std::hash::BuildHasher;
    keys.iter().map(|key| crate::fx_hash::FxBuild::default().hash_one(&**key)).collect()
}

fn runtime_shape_cache_put(cfg: (usize, u64), hash: u64, id: u16, keys: std::sync::Arc<[Key]>, key_hashes: std::sync::Arc<[u64]>) {
    const CAP: usize = 32;
    let _ = RUNTIME_SHAPE_CACHE.try_with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.entries.iter().any(|e| e.cfg == cfg && e.id == id) { return }
        let entry = RuntimeShapeEntry { cfg, hash, id, keys, key_hashes };
        if cache.entries.len() < CAP {
            cache.entries.push(entry);
        } else {
            let slot = cache.next % CAP;
            cache.entries[slot] = entry;
            cache.next = slot + 1;
        }
    });
}

/// A hash of a shape's key names, in order: records are looked up by it
/// without building owned names.
fn shape_hash<'k>(keys: impl Iterator<Item = &'k str>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = crate::fx_hash::FxHasher::default();
    for key in keys { key.hash(&mut hasher) }
    hasher.finish()
}

fn same_keys<'k>(stored: &[Key], mut keys: impl ExactSizeIterator<Item = &'k str>) -> bool {
    stored.len() == keys.len() && stored.iter().all(|key| keys.next() == Some(&**key))
}

/// A shape's keys, from the config or the runtime registry.
pub(super) enum Keys<'a> {
    Config(&'a [Key]),
    Runtime(std::sync::Arc<[Key]>),
}

impl std::ops::Deref for Keys<'_> {
    type Target = [Key];
    fn deref(&self) -> &[Key] {
        match self {
            Keys::Config(keys) => keys,
            Keys::Runtime(keys) => keys,
        }
    }
}

/// A shape's precomputed key hashes, from the config or the runtime registry.
pub(super) enum KeyHashes<'a> {
    Config(&'a [u64]),
    Runtime(std::sync::Arc<[u64]>),
}

impl std::ops::Deref for KeyHashes<'_> {
    type Target = [u64];
    fn deref(&self) -> &[u64] {
        match self {
            KeyHashes::Config(hashes) => hashes,
            KeyHashes::Runtime(hashes) => hashes,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
enum FactShape {
    Scalar,
    Record(u16, Box<[FactShape]>),
    List(Box<FactShape>),
}

impl Config {
    pub fn clear_runtime(&self) {
        *self.runtime_shapes.write().expect("shape registry") = RuntimeShapes::default();
        self.runtime_epoch.store(
            next_runtime_epoch().into_inner(),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    pub fn take_lowering_errors(&mut self, owner: &str) -> Vec<String> {
        self.lowering_errors.drain(..).map(|error| format!("{owner}: {error}")).collect()
    }
    pub(super) fn register_fact(&mut self, fact: usize) -> Option<()> {
        fn register(config: &mut Config, shape: crate::expr::facts::Shape) -> Option<FactShape> {
            Some(match shape {
                crate::expr::facts::Shape::Scalar => FactShape::Scalar,
                crate::expr::facts::Shape::Record(fields) => {
                    let shape = config.shape(fields.iter().map(|(key, _)| (*key).into()))?;
                    let fields = fields.iter().map(|(_, shape)| register(config, *shape)).collect::<Option<Box<[_]>>>()?;
                    FactShape::Record(shape, fields)
                }
                crate::expr::facts::Shape::List(item) => FactShape::List(Box::new(register(config, *item)?)),
            })
        }
        if !self.fact_shapes.contains_key(&fact) {
            let shape = register(self, crate::expr::facts::FACTS[fact].shape)?;
            self.fact_shapes.insert(fact, shape);
        }
        Some(())
    }

    pub(super) fn try_fact_value(&self, value: &Value, fact: usize, listed: bool, arena: &mut Arena, source: &str) -> Result<V, PackError> {
        fn convert(config: &Config, value: &Value, shape: &FactShape, arena: &mut Arena, source: &str) -> Result<V, PackError> {
            Ok(match value {
                Value::Str(text) => V::Text(arena.try_text_read(text, source, matches!(text, Text::Read(_)))?),
                Value::Node(node, _) => V::Node(*node),
                Value::Record(entries) => match shape {
                    FactShape::Record(shape, fields) if {
                        let keys = config.shape_keys(*shape);
                        entries.len() == keys.len() && entries.iter().zip(keys.iter()).all(|((key, _), expected)| key == expected)
                    } => {
                        let handle = if entries.len() <= 16 {
                            let mut buf = [V::Null; 16];
                            for ((slot, (_, value)), field) in buf.iter_mut().zip(entries.iter()).zip(fields.iter()) {
                                *slot = convert(config, value, field, arena, source)?;
                            }
                            arena.try_allocate(Region::File, &buf[..entries.len()])?
                        } else {
                            let items = entries.iter().zip(fields.iter()).map(|((_, value), field)| convert(config, value, field, arena, source)).collect::<Result<Vec<_>, _>>()?;
                            arena.try_allocate(Region::File, &items)?
                        };
                        V::Record(*shape, handle)
                    }
                    // Undeclared or differing: packed as it comes.
                    _ => config.try_value_into(value, arena, Region::File, source)?,
                },
                Value::List(items) => match shape {
                    FactShape::List(shape) => {
                        let handle = if items.len() <= 16 {
                            let mut buf = [V::Null; 16];
                            for (slot, value) in buf.iter_mut().zip(items.iter()) {
                                *slot = convert(config, value, shape, arena, source)?;
                            }
                            arena.try_allocate(Region::File, &buf[..items.len()])?
                        } else {
                            let items = items.iter().map(|value| convert(config, value, shape, arena, source)).collect::<Result<Vec<_>, _>>()?;
                            arena.try_allocate(Region::File, &items)?
                        };
                        V::List(handle)
                    }
                    _ => config.try_value_into(value, arena, Region::File, source)?,
                },
                Value::Null => V::Null,
                Value::Bool(value) => V::Bool(*value),
                Value::Num(value) => V::Num(*value),
            })
        }
        let scalar = FactShape::Scalar;
        let shape = self.fact_shapes.get(&fact).unwrap_or(&scalar);
        // Multi-field reads wrap results; that list is not the fact's own shape.
        if listed {
            if let Value::List(items) = value {
                let items = items.iter().map(|value| convert(self, value, shape, arena, source)).collect::<Result<Vec<_>, _>>()?;
                return Ok(V::List(arena.try_allocate(Region::File, &items)?));
            }
        }
        convert(self, value, shape, arena, source)
    }
    /// A value packed into `arena` (scratch or the file's).
    pub(super) fn try_value_into(&self, value: &Value, arena: &mut Arena, region: Region, source: &str) -> Result<V, PackError> {
        Ok(match value {
            Value::Str(text) => V::Text(arena.try_text_read(text, source, matches!(text, Text::Read(_)))? | if region == Region::Scratch { SCRATCH_TEXT } else { 0 }),
            Value::Node(node, _) => V::Node(*node),
            Value::List(items) => {
                let handle = if items.len() <= 16 {
                    let mut buf = [V::Null; 16];
                    for (slot, item) in buf.iter_mut().zip(items.iter()) {
                        *slot = self.try_value_into(item, arena, region, source)?;
                    }
                    arena.try_allocate(region, &buf[..items.len()])?
                } else {
                    let items = items.iter().map(|item| self.try_value_into(item, arena, region, source)).collect::<Result<Vec<_>, _>>()?;
                    arena.try_allocate(region, &items)?
                };
                V::List(handle)
            }
            Value::Record(entries) => {
                let shape = self.record_shape(entries)?;
                let handle = if entries.len() <= 16 {
                    let mut buf = [V::Null; 16];
                    for (slot, (_, item)) in buf.iter_mut().zip(entries.iter()) {
                        *slot = self.try_value_into(item, arena, region, source)?;
                    }
                    arena.try_allocate(region, &buf[..entries.len()])?
                } else {
                    let items = entries.iter().map(|(_, item)| self.try_value_into(item, arena, region, source)).collect::<Result<Vec<_>, _>>()?;
                    arena.try_allocate(region, &items)?
                };
                V::Record(shape, handle)
            }
            Value::Null => V::Null,
            Value::Bool(value) => V::Bool(*value),
            Value::Num(value) => V::Num(*value),
        })
    }

    /// Claims lowering `fn` `i`: false when it is lowered or being lowered.
    pub(super) fn begin_function(&mut self, i: u32) -> bool {
        match self.functions.entry(i) {
            std::collections::hash_map::Entry::Occupied(_) => false,
            std::collections::hash_map::Entry::Vacant(slot) => { slot.insert(None); true }
        }
    }

    pub(super) fn set_function(&mut self, i: u32, body: super::VExpr) {
        self.functions.insert(i, Some(body));
    }

    pub(super) fn reject_function(&mut self, i: u32, name: &str, start: usize) {
        let message = format!("fn `{name}`: {}", self.lowering_errors[start..].join("; "));
        self.lowering_errors.truncate(start);
        self.lowering_errors.push(message.clone());
        self.function_errors.insert(i, message);
    }

    pub(super) fn function_error(&self, i: u32) -> Option<&str> {
        self.function_errors.get(&i).map(String::as_str)
    }

    /// `fn` `i`'s lowered body.
    pub(super) fn function(&self, i: u32) -> Option<&super::VExpr> {
        self.functions.get(&i)?.as_ref()
    }

    /// A shape's keys.
    pub(super) fn shape_keys(&self, shape: u16) -> Keys<'_> {
        if shape < RUNTIME_SHAPE {
            return Keys::Config(&self.shapes[shape as usize]);
        }
        let cfg = (self as *const Config as usize, self.runtime_epoch.load(std::sync::atomic::Ordering::Relaxed));
        if let Some(keys) = runtime_shape_cache_get_keys(cfg, shape) {
            return Keys::Runtime(keys);
        }
        let (keys, key_hashes) = {
            let shapes = self.runtime_shapes.read().expect("shape registry");
            let idx = (shape - RUNTIME_SHAPE) as usize;
            (shapes.keys[idx].clone(), shapes.hashes[idx].clone())
        };
        let hash = shape_hash(keys.iter().map(|k| &**k));
        runtime_shape_cache_put(cfg, hash, shape, keys.clone(), key_hashes);
        Keys::Runtime(keys)
    }

    /// A shape's precomputed per-key hashes (matching `FxBuild::hash_one(&**key)`).
    pub(super) fn shape_key_hashes(&self, shape: u16) -> KeyHashes<'_> {
        if shape < RUNTIME_SHAPE {
            let table = self.shape_key_hashes.get_or_init(|| {
                self.shapes.iter().map(|keys| key_hashes_of(keys)).collect()
            });
            return KeyHashes::Config(&table[shape as usize]);
        }
        let cfg = (self as *const Config as usize, self.runtime_epoch.load(std::sync::atomic::Ordering::Relaxed));
        if let Some(hashes) = runtime_shape_cache_get_hashes(cfg, shape) {
            return KeyHashes::Runtime(hashes);
        }
        let (keys, key_hashes) = {
            let shapes = self.runtime_shapes.read().expect("shape registry");
            let idx = (shape - RUNTIME_SHAPE) as usize;
            (shapes.keys[idx].clone(), shapes.hashes[idx].clone())
        };
        let hash = shape_hash(keys.iter().map(|k| &**k));
        runtime_shape_cache_put(cfg, hash, shape, keys, key_hashes.clone());
        KeyHashes::Runtime(key_hashes)
    }

    /// The id of a record's shape, registering it at run time when the
    /// config never named it.
    fn record_shape(&self, entries: &[(Key, Value)]) -> Result<u16, PackError> {
        let names = || entries.iter().map(|(key, _)| &**key);
        let hash = shape_hash(names());
        let config = self.shape_ids.get(&hash).into_iter().flatten()
            .find(|&&id| same_keys(&self.shapes[id as usize], names()));
        if let Some(&id) = config { return Ok(id); }
        let cfg = (self as *const Config as usize, self.runtime_epoch.load(std::sync::atomic::Ordering::Relaxed));
        if let Some(id) = runtime_shape_cache_find(cfg, hash, names()) {
            return Ok(id);
        }
        let runtime = |shapes: &RuntimeShapes| shapes.ids.get(&hash).into_iter().flatten()
            .find(|&&id| same_keys(&shapes.keys[(id - RUNTIME_SHAPE) as usize], names()))
            .map(|&id| {
                let idx = (id - RUNTIME_SHAPE) as usize;
                (id, shapes.keys[idx].clone(), shapes.hashes[idx].clone())
            });
        if let Some((id, keys, key_hashes)) = runtime(&self.runtime_shapes.read().expect("shape registry")) {
            runtime_shape_cache_put(cfg, hash, id, keys, key_hashes);
            return Ok(id);
        }
        let mut shapes = self.runtime_shapes.write().expect("shape registry");
        if let Some((id, keys, key_hashes)) = runtime(&shapes) {
            runtime_shape_cache_put(cfg, hash, id, keys, key_hashes);
            return Ok(id);
        }
        let id = runtime_shape_id(shapes.keys.len())?;
        let keys: std::sync::Arc<[Key]> = entries.iter().map(|(key, _)| key.clone()).collect();
        let key_hashes: std::sync::Arc<[u64]> = std::sync::Arc::from(key_hashes_of(&keys));
        shapes.keys.push(keys.clone());
        shapes.hashes.push(key_hashes.clone());
        shapes.ids.entry(hash).or_default().push(id);
        drop(shapes);
        runtime_shape_cache_put(cfg, hash, id, keys, key_hashes);
        Ok(id)
    }

    pub(super) fn shape(&mut self, keys: impl Iterator<Item = Key>) -> Option<u16> {
        let keys: Box<[Key]> = keys.collect();
        let hash = shape_hash(keys.iter().map(|key| &**key));
        let known = self.shape_ids.get(&hash).into_iter().flatten()
            .find(|&&id| same_keys(&self.shapes[id as usize], keys.iter().map(|key| &**key)));
        if let Some(&id) = known { return Some(id); }
        let Some(id) = u16::try_from(self.shapes.len()).ok().filter(|&id| id < RUNTIME_SHAPE) else {
            self.lowering_errors.push(PackError::ConfigShapes.to_string());
            return None;
        };
        self.shapes.push(keys);
        self.shape_ids.entry(hash).or_default().push(id);
        Some(id)
    }

    /// `items` as one constant list's storage, when every one is a constant.
    pub(super) fn constant_items(&mut self, items: &[super::VExpr]) -> Option<Handle> {
        let items = items.iter().map(|item| match item {
            super::VExpr::Const(value) => Some(*value),
            _ => None,
        }).collect::<Option<Vec<_>>>()?;
        self.constants.try_allocate(Region::Config, &items).map_err(|error| self.lowering_errors.push(error.to_string())).ok()
    }

    pub(super) fn constant(&mut self, value: &Value) -> Option<V> {
        Some(match value {
            Value::List(items) => {
                let items = items.iter().map(|v| self.constant(v)).collect::<Option<Vec<_>>>()?;
                V::List(self.constants.try_allocate(Region::Config, &items).map_err(|error| self.lowering_errors.push(error.to_string())).ok()?)
            }
            Value::Record(entries) => {
                let shape = self.shape(entries.iter().map(|(key, _)| key.clone()))?;
                let items = entries.iter().map(|(_, v)| self.constant(v)).collect::<Option<Vec<_>>>()?;
                V::Record(shape, self.constants.try_allocate(Region::Config, &items).map_err(|error| self.lowering_errors.push(error.to_string())).ok()?)
            }
            scalar => super::constant(scalar)?,
        })
    }
}

pub(super) struct View<'a> {
    pub config: &'a Config,
    pub scratch: &'a Arena,
    pub file: &'a Arena,
}

impl View<'_> {
    fn arena(&self, handle: Handle) -> &Arena {
        match handle.region() {
            Region::Config => &self.config.constants,
            Region::Scratch => self.scratch,
            Region::File => self.file,
        }
    }

    /// The pool holding a text handle, and the entry's offset there.
    fn text_pool(&self, handle: u32) -> (&Arena, u32) {
        if handle & SCRATCH_TEXT != 0 { (self.scratch, handle & !SCRATCH_TEXT) } else { (self.file, handle) }
    }

    fn pooled<'a>(&'a self, handle: u32, source: &'a str) -> &'a str {
        let (pool, at) = self.text_pool(handle);
        pool.text_value(at, source)
    }

    pub fn len(&self, handle: Handle) -> usize { self.arena(handle).len(handle) }
    pub fn item(&self, handle: Handle, at: usize) -> V { self.arena(handle).item(handle, at) }

    #[cfg(test)]
    pub fn key(&self, shape: u16, handle: Handle, key: &str) -> V {
        self.config.shape_keys(shape).iter().position(|k| &**k == key)
            .map_or(V::Null, |at| self.item(handle, at))
    }

    pub fn truthy(&self, value: V, tree: &crate::grammar::Tree) -> bool {
        match value {
            V::List(handle) | V::Record(_, handle) => self.len(handle) != 0,
            V::Text(handle) => {
                let (pool, at) = self.text_pool(handle);
                !pool.text_range(at).1.is_empty()
            }
            scalar => scalar.truthy(tree),
        }
    }

    pub fn equal(&self, a: V, b: V, tree: &crate::grammar::Tree, source: &str) -> bool {
        match (a, b) {
            (V::List(a), V::List(b)) => self.len(a) == self.len(b)
                && (0..self.len(a)).all(|at| self.equal(self.item(a, at), self.item(b, at), tree, source)),
            (V::Record(sa, a), V::Record(sb, b)) => self.len(a) == self.len(b)
                && self.config.shape_keys(sa).iter().enumerate().all(|(at, key)| {
                    self.config.shape_keys(sb).iter().enumerate().any(|(bt, other)| {
                        key == other && self.equal(self.item(a, at), self.item(b, bt), tree, source)
                    })
                }),
            (a, b) if matches!(a, V::Text(_)) || matches!(b, V::Text(_)) => match (a, b) {
                (V::Num(number), text) | (text, V::Num(number)) => self.text(text, tree, source)
                    .is_some_and(|text| text.trim().parse::<f64>().is_ok_and(|other| number == other)),
                // Only null equals null: empty text is present.
                (V::Null, _) | (_, V::Null) => false,
                (a, b) => self.text(a, tree, source).zip(self.text(b, tree, source)).is_some_and(|(a, b)| a == b),
            },
            (a, b) => a.loose_eq(b, tree, source),
        }
    }

    /// A hash values [`Self::equal`] calls equal share: lists by position,
    /// records by key whatever their field order.
    pub fn fingerprint(&self, value: V, tree: &crate::grammar::Tree, source: &str) -> u64 {
        match value {
            V::List(handle) => (0..self.len(handle)).fold(self.len(handle) as u64 ^ 0x1157, |print, at| {
                print.rotate_left(7).wrapping_mul(0x100_0000_01B3) ^ self.fingerprint(self.item(handle, at), tree, source)
            }),
            V::Record(shape, handle) => self.config.shape_key_hashes(shape).iter().enumerate().fold(self.len(handle) as u64 ^ 0x2EC, |print, (at, &key)| {
                print.wrapping_add(key ^ self.fingerprint(self.item(handle, at), tree, source).rotate_left(29))
            }),
            V::Text(handle) => super::text_fingerprint(self.pooled(handle, source)),
            scalar => scalar.fingerprint(tree, source),
        }
    }

    pub fn contains(&self, value: V, target: V) -> bool {
        if value == target { return true; }
        match value {
            V::List(handle) | V::Record(_, handle) => {
                (0..self.len(handle)).any(|at| self.contains(self.item(handle, at), target))
            }
            _ => false,
        }
    }

    pub fn value<'s>(&self, value: V, tree: &crate::grammar::Tree, source: &'s str) -> Value<'s> {
        match value {
            V::List(handle) => Value::list((0..self.len(handle)).map(|at| self.value(self.item(handle, at), tree, source)).collect()),
            V::Record(shape, handle) => Value::record(self.config.shape_keys(shape).iter().enumerate()
                .map(|(at, key)| (key.clone(), self.value(self.item(handle, at), tree, source))).collect::<Vec<_>>()),
            V::Text(handle) => {
                let (pool, at) = self.text_pool(handle);
                let (borrowed, range) = pool.text_range(at);
                match (borrowed, pool.text_read(at)) {
                    (true, true) => Value::Str(Text::Read(&source[range])),
                    (true, false) => Value::from(&source[range]),
                    _ => Value::text_copy(pool.text_value(at, source)),
                }
            }
            scalar => scalar.value(tree, source),
        }
    }

    pub fn text<'a>(&'a self, value: V, tree: &crate::grammar::Tree, source: &'a str) -> Option<&'a str> {
        match value {
            V::Text(handle) => Some(self.pooled(handle, source)),
            scalar => scalar.text(tree, source),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packing_bounds_report_the_limit_without_wrapping_offsets_or_ids() {
        let cell_limit = CELL_OFFSET_MASK as usize;
        assert_eq!(cells_end(cell_limit - 1, 0), Ok(cell_limit));
        assert_eq!(cells_end(cell_limit, 0), Err(PackError::Cells));
        assert_eq!(cells_end(0, usize::MAX), Err(PackError::Cells));
        assert_eq!(text_end(SCRATCH_TEXT as usize - 2, 1), Ok(SCRATCH_TEXT as usize - 1));
        assert_eq!(text_end(SCRATCH_TEXT as usize - 1, 1), Err(PackError::Text));
        assert_eq!(text_end(usize::MAX, 1), Err(PackError::Text));
        assert_eq!(runtime_shape_id(usize::from(u16::MAX - RUNTIME_SHAPE - 1)), Ok(u16::MAX - 1));
        assert_eq!(runtime_shape_id(usize::from(u16::MAX - RUNTIME_SHAPE)), Err(PackError::RuntimeShapes));
        assert_eq!(runtime_shape_id(usize::MAX), Err(PackError::RuntimeShapes));
    }

    #[test]
    fn native_text_keeps_source_borrows_and_owned_values_after_pool_growth() {
        let source = "a\u{1f600}42";
        let mut file = Arena::default();
        let borrowed = file.try_text(&source[1..5], source).unwrap();
        let owned = {
            let text = String::from("5.5");
            file.try_text(&text, source).unwrap()
        };
        let empty = file.try_text("", source).unwrap();
        for _ in 0..1000 { file.try_text("padding", source).unwrap(); }
        let config = Config::default();
        let scratch = Arena::default();
        let tree = crate::grammar::Tree::from_native(vec![crate::grammar::Node {
            matcher: crate::grammar::ROOT, start: 0, end: source.len() as u32, children: Vec::new(),
        }], 0);
        let view = View { config: &config, scratch: &scratch, file: &file };
        assert_eq!(view.text(V::Text(borrowed), &tree, source), Some(&source[1..5]));
        assert!(matches!(view.value(V::Text(borrowed), &tree, source), Value::Str(crate::expr::value::Text::Borrowed(_))));
        assert_eq!(view.value(V::Text(owned), &tree, source), Value::from("5.5"));
        assert!(view.equal(V::Text(owned), V::Num(5.5), &tree, source));
        assert!(!view.truthy(V::Text(empty), &tree));
        // Only null equals null, as for constant text and `Value::loose_eq`.
        assert!(!view.equal(V::Text(empty), V::Null, &tree, source));
    }

    #[test]
    fn attribute_escapes_keep_nested_values_after_scratch_is_dropped() {
        let mut config = Config::default();
        let shape = config.shape(["value", "constant"].into_iter().map(Into::into)).unwrap();
        let constant = config.constant(&Value::list(vec![Value::Num(5.0)])).unwrap();
        let mut file = Arena::default();
        let escaped = {
            let mut scratch = Arena::default();
            let list = scratch.try_allocate(Region::Scratch, &[V::Num(2.0), constant]).unwrap();
            let record = scratch.try_allocate(Region::Scratch, &[V::List(list), constant]).unwrap();
            scratch.try_promote(V::Record(shape, record), &mut file).unwrap()
        };
        let scratch = Arena::default();
        for _ in 0..1000 { file.try_allocate(Region::File, &[V::Null; 7]).unwrap(); }
        let view = View { config: &config, scratch: &scratch, file: &file };
        let V::Record(shape, handle) = escaped else { panic!("record"); };
        let V::List(list) = view.key(shape, handle, "value") else { panic!("nested list"); };
        assert_eq!(view.item(list, 0), V::Num(2.0));
        assert_eq!(view.item(list, 1), constant);
        assert_eq!(view.key(shape, handle, "constant"), constant);
        assert_eq!(view.key(shape, handle, "missing"), V::Null);
    }
}
