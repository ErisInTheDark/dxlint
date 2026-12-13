//! A lint run's compiled config, kept in `.dxcache` ([`super::cache`]): the
//! next run whose config sources all read as they did loads it instead of
//! parsing and compiling them again. Only a config without errors is kept
//! (a failed import can start resolving with no source changing).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::build::Built;
use super::commands::{Commands, Declared};
use super::{Compiled, Linter};
use crate::config::error::ConfigError;
use crate::config::source::{SourceMap, SourceProvider};
use crate::path_globs::PathGlobs;

/// One source of the kept config, as the next run checks it.
#[derive(serde::Serialize, serde::Deserialize)]
enum Source {
    File { name: String, path: PathBuf, hash: u64 },
    /// A built-in library file (`std/ts`, `rules/recommended`).
    Library { name: String, hash: u64 },
    /// Text no file holds (the prelude): kept whole.
    Text { name: String, text: String },
}

/// What a kept build holds; `C` is the compiled config, borrowed to save.
#[derive(serde::Serialize, serde::Deserialize)]
struct Kept<C> {
    /// The config file built: another in the same folder (`-c ci.dx`
    /// beside `.dx`) shares its `.dxcache`.
    entry: PathBuf,
    library: Option<PathBuf>,
    sources: Vec<Source>,
    /// What the nested configs below the root were looked for with, and
    /// each one found with its text's hash (`None`: unreadable): folding
    /// reads them.
    ignores: PathGlobs,
    nested: Vec<(PathBuf, Option<u64>)>,
    folded: Vec<PathBuf>,
    notices: Vec<ConfigError>,
    commands: Vec<(String, Declared)>,
    compiled: C,
}

/// A kept build whose sources and library read as they did ([`candidate`]):
/// it holds when the nested configs do too ([`Candidate::built`]).
pub struct Candidate {
    kept: Kept<Compiled>,
    sources: SourceMap,
    started: std::time::Instant,
}

fn hash(text: &str) -> u64 {
    super::reads::hash_bytes(text.as_bytes())
}

/// The library text a source names, as an import reads it.
fn library_text(name: &str) -> Option<&'static str> {
    if let Some(module) = name.strip_prefix("std/") { return crate::config::std_lib::get(module) }
    name.strip_prefix("rules/").and_then(crate::config::std_lib::ruleset)
}

fn nested_texts(nested: &[PathBuf], provider: &dyn SourceProvider) -> Vec<(PathBuf, Option<u64>)> {
    nested.iter().map(|path| (path.clone(), provider.read(path).ok().map(|text| hash(&text)))).collect()
}

/// The build kept beside the config file `entry`, when it is that config's
/// and every source and the library read as they did then.
pub fn candidate(entry: &Path, provider: &dyn SourceProvider) -> Option<Candidate> {
    let started = std::time::Instant::now();
    let bytes = miniz_oxide::inflate::decompress_to_vec(&super::cache::kept_build(entry.parent()?)?).ok()?;
    let kept = load::<Kept<Compiled>>(&bytes).ok()?;
    if kept.entry != entry || kept.library.as_deref() != crate::config::std_lib::root() { return None }
    let mut sources = SourceMap::default();
    for source in &kept.sources {
        let (name, path, text) = match source {
            Source::File { name, path, hash: then } => provider.read(path).ok()
                .filter(|text| hash(text) == *then).map(|text| (name, Some(path.clone()), text))?,
            Source::Library { name, hash: then } => library_text(name)
                .filter(|text| hash(text) == *then).map(|text| (name, None, text.to_owned()))?,
            Source::Text { name, text } => (name, None, text.clone()),
        };
        sources.add(name.clone(), path, text.into());
    }
    Some(Candidate { kept, sources, started })
}

impl Candidate {
    /// What the root's nested configs are looked for with
    /// ([`crate::config::load_tree`]'s `nested`).
    pub fn ignores(&self) -> &PathGlobs {
        &self.kept.ignores
    }

    /// The kept build and the configs it folded, when `nested` (the
    /// nested configs found) and their texts are as then.
    pub fn built(self, root: &Path, nested: &[PathBuf], provider: &dyn SourceProvider) -> Option<(Built, Vec<PathBuf>)> {
        if nested_texts(nested, provider) != self.kept.nested { return None }
        let Kept { notices, commands, compiled, folded, .. } = self.kept;
        let sources = Arc::new(self.sources);
        let commands = Arc::new(Commands::new(root.to_path_buf(), commands));
        let linter = Linter::new(Arc::new(compiled), sources.clone(), root.to_path_buf(), commands);
        let built = Built { linter: Some(linter), errors: Vec::new(), notices, sources, symbols: None, phases: vec![("kept", self.started.elapsed())] };
        Some((built, folded))
    }
}

/// `built` with its compiled config saved and loaded again as a kept build
/// is (env `DXLINT_BUILD_CHECK`, for check runs: whatever they lint, a
/// loaded config must lint the same).
pub fn round_trip(mut built: Built) -> Built {
    let Some(linter) = built.linter.take() else { return built };
    let bytes = save(&*linter.compiled).expect("a compiled config saves");
    let compiled: Compiled = load(&bytes).expect("a saved compiled config loads");
    built.linter = Some(Linter::new(Arc::new(compiled), linter.sources.clone(), linter.root.clone(), linter.commands.clone()));
    built
}

/// Deflate level of a kept build: written only when the config changed.
const KEPT_LEVEL: u8 = 6;

/// A lint build without errors, kept if a run saves its cache
/// ([`Pending::encode`]): saving a whole compiled config costs, and a
/// command that saves no cache never pays it.
pub struct Pending {
    entry: PathBuf,
    ignores: PathGlobs,
    nested: Vec<PathBuf>,
    folded: Vec<PathBuf>,
    notices: Vec<ConfigError>,
}

/// `built`'s [`Pending`] keep, with what [`candidate`] checks it against:
/// its config file, the ignores the nested configs were looked for with,
/// those found, and those folded. `None` for a build with errors.
pub fn pending(built: &Built, entry: PathBuf, ignores: PathGlobs, nested: Vec<PathBuf>, folded: Vec<PathBuf>) -> Option<Pending> {
    (built.linter.is_some() && built.errors.is_empty()).then(|| Pending { entry, ignores, nested, folded, notices: built.notices.clone() })
}

impl Pending {
    /// The kept build of `linter`, the build this was made for, as bytes.
    pub fn encode(self, linter: &Linter, provider: &dyn SourceProvider) -> Option<Vec<u8>> {
        let sources = linter.sources.files().map(|(_, file)| match &file.path {
            Some(path) => Source::File { name: file.name.clone(), path: path.clone(), hash: hash(&file.text) },
            None if library_text(&file.name).is_some() => Source::Library { name: file.name.clone(), hash: hash(&file.text) },
            None => Source::Text { name: file.name.clone(), text: file.text.to_string() },
        }).collect();
        let kept = Kept {
            entry: self.entry,
            library: crate::config::std_lib::root().map(Path::to_path_buf),
            sources,
            nested: nested_texts(&self.nested, provider),
            ignores: self.ignores,
            folded: self.folded,
            notices: self.notices,
            commands: linter.commands.declared(),
            compiled: &*linter.compiled,
        };
        // Compiled configs repeat themselves: a ninth of the bytes to write
        // and read, for a few milliseconds of inflating.
        save(&kept).ok().map(|bytes| miniz_oxide::deflate::compress_to_vec(&bytes, KEPT_LEVEL))
    }
}

/// `value`'s bytes, shared values once ([`dx_core::serial::shared`]). One
/// pass: `bincode::serialize` would size it first, numbering every shared
/// value in a pass that writes nothing.
fn save(value: &impl serde::Serialize) -> bincode::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    dx_core::serial::shared::writing(|| bincode::serialize_into(&mut bytes, value))?;
    Ok(bytes)
}

/// What [`save`] wrote, built-in functions found by name.
fn load<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> bincode::Result<T> {
    dx_ir::functions::loading(crate::expr::functions::lookup, || dx_core::serial::shared::reading(|| bincode::deserialize(bytes)))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use crate::config::{self, source::Disk};

    use super::super::build::build_for_lint;
    use super::*;

    /// Every std language and rule, loaded from its saved form, lints as
    /// built: a check run (`DXLINT_BUILD_CHECK`) covers each scenario.
    #[test]
    fn a_loaded_compiled_config_lints_as_the_built_one() {
        let source = "import .rs\nimport .ts\nimport .py\nimport .c\nimport .dx\nimport .md\nimport .toml\nrule *\n";
        let build = || build_for_lint(config::load_text("test.dx", source, &Disk), PathBuf::from("/root"));
        let built = build();
        assert!(built.errors.is_empty(), "{:#?}", built.errors);
        let (built, loaded) = (built.linter.expect("built"), round_trip(build()).linter.expect("loaded"));
        assert!(!std::sync::Arc::ptr_eq(&built.compiled, &loaded.compiled));
        let files = [
            ("a.ts", "var x = 1;\nlet y = x == 2 ? 'a' : \"b\";\nfunction f(a: any, b) { if (a) { return } else { debugger; } }\nexport default class C { m() { return this } }\n"),
            ("a.rs", "fn main() {\n    let x = 1;\n    let v = vec![x];\n    println!(\"{}\", v.len());\n}\n"),
            // Trailing spaces: the shared text rules report in every language.
            ("a.py", "def f(x):  \n  if x == None:\n    return x\n"),
            ("a.c", "int main(void) { int x = 1; return x; }  \n"),
            ("a.md", "# Title\n\nText  \n* item\n"),
            ("a.toml", "[a]  \nb = 1\n"),
            ("b.dx", "in .t match x /x/  \nin x rule y warn \"z\"\n"),
        ];
        let summary = |linter: &Linter, rel: &str, text: &str| linter.lint(&Path::new("/root").join(rel), text).into_iter()
            .map(|d| (d.rule, d.severity, d.message, d.start, d.end, d.fix)).collect::<Vec<_>>();
        for (rel, text) in files {
            let expected = summary(&built, rel, text);
            assert!(!expected.is_empty(), "{rel} reports something");
            assert_eq!(summary(&loaded, rel, text), expected, "{rel}");
        }
    }
}
