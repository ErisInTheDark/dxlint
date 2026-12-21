use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::super::question::{Known, QueryContext, ScopeRef};
use super::metadata;
pub use super::metadata::Json;
pub use super::configuration::Configuration;
pub use super::inputs::{program_anchor, program_inputs, program_sources};

pub use dx_core::reads::DiscoveryRequest;

pub trait Host {
    fn program(&self) -> Known<u32>;
    fn path(&self, file: u32) -> Known<PathBuf>;
    fn text(&self, path: &Path, question: &QueryContext) -> Known<Option<String>>;
    fn is_file(&self, path: &Path, question: &QueryContext) -> Known<bool>;
    /// Whether `path` is a directory (default: true so hosts that don't track
    /// directory existence still probe inside it).
    fn is_dir(&self, _path: &Path, _question: &QueryContext) -> Known<bool> {
        Known::Yes(true)
    }
    fn scope(&self, path: &Path, question: &QueryContext) -> Known<Option<ScopeRef>>;
    fn ambient(&self, importer: u32, name: &str, classes: u64, question: &QueryContext) -> Known<Option<ScopeRef>>;
    fn discover(&self, _: &DiscoveryRequest, _: &QueryContext) -> Known<Vec<PathBuf>> {
        Known::Unknown
    }
    /// `path`'s text as metadata (`None` when there is no such file; an
    /// error when unknown or malformed). Hosts may share parses of one text.
    fn metadata(&self, path: &Path, question: &QueryContext) -> Result<Option<Arc<Json>>, ()> {
        parse_metadata(self.text(path, question).known().ok_or(())?.as_deref())
    }
    /// The configuration `settings` loads for the program in `directory`,
    /// as `load` builds it. Hosts may share it between resolutions.
    fn configuration(&self, _settings: &Settings, _directory: &Path, load: &mut dyn FnMut() -> Result<Arc<Configuration>, ()>) -> Result<Arc<Configuration>, ()> {
        load()
    }
    /// What package directory `root` offers for `subpath` under
    /// `conditions`, as `probe` finds it. Every importer below `root` asks
    /// the same: hosts may share it (with its reads) between resolutions.
    fn package(&self, _settings: &Settings, _root: &Path, _subpath: &str, _conditions: &[&str], probe: &mut dyn FnMut() -> Result<Probe<PathBuf>, ()>) -> Result<Probe<PathBuf>, ()> {
        probe()
    }
    /// Where the directory link at `dir` leads (`None`: no link).
    fn link(&self, _dir: &Path, _question: &QueryContext) -> Known<Option<PathBuf>> {
        Known::Yes(None)
    }
}

pub fn parse_metadata(text: Option<&str>) -> Result<Option<Arc<Json>>, ()> {
    text.map(|text| metadata::parse(text).map(Arc::new).ok_or(())).transpose()
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub enum Search {
    Relative,
    Paths,
    Base,
    Ambient,
    Packages,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Config {
    pub files: Vec<Box<str>>,
    pub source_files: Box<str>,
    pub include: Box<str>,
    pub exclude: Box<str>,
    pub extends: Box<str>,
    pub references: Box<str>,
    /// Projection of the extensions a configuration adds to the profile's.
    pub extensions: Box<str>,
    pub options: Box<str>,
    pub paths: Box<str>,
    pub base: Box<str>,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Packages {
    pub directories: Vec<Box<str>>,
    pub metadata: Box<str>,
    pub entries: Vec<Box<str>>,
    pub exports: Box<str>,
    pub imports: Box<str>,
    pub scoped_prefix: Box<str>,
    pub type_directory: Box<str>,
    pub type_join: Box<str>,
    /// The compiler option that keeps a linked package's own path; without
    /// it, a file found through a link reads as the file it leads to.
    pub preserve_links_option: Box<str>,
}

impl Packages {
    /// Types package `name` as its directory is named (`@scope/x`: `scope__x`).
    pub(super) fn type_name(&self, name: &str) -> String {
        name.strip_prefix(&*self.scoped_prefix).filter(|_| !self.scoped_prefix.is_empty())
            .map_or_else(|| name.to_string(), |name| name.replace('/', &self.type_join))
    }
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Globals {
    /// Where a default library file lies, first found per package directory
    /// (one TypeScript release ships them in `typescript`, the next in a
    /// platform package).
    pub libraries: Vec<Box<str>>,
    /// When set: a specifier starting with it names a default library
    /// (`<prefix><name>`), found like the configured ones
    /// ([`Resolver::library`]).
    pub library_prefix: Box<str>,
    /// When set: a specifier starting with it names a types package by its
    /// own name, found in the program's type roots first.
    pub type_reference_prefix: Box<str>,
    pub library_option: Box<str>,
    /// Library names (option values and references, any case) that name
    /// another one's file: TypeScript's `es6` is `es2015`.
    pub library_names: Vec<(Box<str>, Box<str>)>,
    pub default_libraries: Vec<Box<str>>,
    pub types_option: Box<str>,
    pub type_roots_option: Box<str>,
    pub type_directories: Vec<Box<str>>,
    pub project_files: Vec<Box<str>>,
    pub references: bool,
    /// When set: a program file can publish a global name only if its text
    /// contains that name or one of these (escapes, re-export syntax...),
    /// so other files are never parsed for that name.
    pub name_hints: Vec<Box<str>>,
    /// When set: a program file can declare an ambient module scope only if
    /// its text contains one of these.
    pub ambient_hints: Vec<Box<str>>,
    pub ambient_patterns: Vec<Box<str>>,
    /// Text that pulls another file into the program, as a type checker
    /// follows imports and references: per specifier template (`{found}` is
    /// a pattern's first group), the patterns finding it. A cheap scan:
    /// text in comments counts too.
    pub pulls: Vec<(Box<str>, Vec<Box<str>>)>,
    /// Like `pulls`, counted only inside the text `leading` matches at the
    /// start of a file (directives a header must hold).
    pub leading_pulls: Vec<(Box<str>, Vec<Box<str>>)>,
    pub leading: Box<str>,
    /// A file only pulls reached joins the program when it may publish
    /// globals: one of `pulled_publishers` matches its text, or none of
    /// `pulled_modules` does (a module reached by import stays reachable
    /// through its importers alone).
    pub pulled_publishers: Vec<Box<str>>,
    pub pulled_modules: Vec<Box<str>>,
    /// A program file one of these matches is a module: it publishes global
    /// names only where `pulled_publishers` match, so global lookups never
    /// parse it otherwise. Exact where `pulled_modules` may over-match.
    pub global_modules: Vec<Box<str>>,
}

/// Whether `text` may publish globals: one of `publishers` matches it, or
/// none of `modules` does ([`Globals::pulled_publishers`]).
pub fn joins(publishers: &[Box<str>], modules: &[Box<str>], text: &str) -> bool {
    let any = |patterns: &[Box<str>]| patterns.iter().any(|pattern| dx_ir::re::compile(pattern).is_ok_and(|re| re.is_match(text)));
    any(publishers) || !any(modules)
}

impl Globals {
    /// Whether a file only pulls reached, reading `text`, joins the program.
    pub fn joins(&self, text: &str) -> bool {
        joins(&self.pulled_publishers, &self.pulled_modules, text)
    }

    /// The specifiers `text` pulls in, in order of appearance per pattern.
    pub fn pulled(&self, text: &str) -> Vec<String> {
        let mut found = Vec::new();
        pull(&self.pulls, text, &mut found);
        if !self.leading_pulls.is_empty() {
            let header = dx_ir::re::compile(&self.leading).ok()
                .and_then(|re| re.find(text)).filter(|at| at.start() == 0).map_or("", |at| &text[at.range()]);
            pull(&self.leading_pulls, header, &mut found);
        }
        found
    }

    /// Whether a file with `text` may publish global `name`.
    pub fn may_publish(&self, text: &str, name: &str) -> bool {
        self.name_hints.is_empty() || text.contains(name) || self.name_hints.iter().any(|hint| text.contains(&**hint))
    }

    /// Whether a file with `text` may declare an ambient module scope.
    pub fn may_declare_ambient(&self, text: &str) -> bool {
        if !self.ambient_hints.is_empty() && !self.ambient_hints.iter().any(|hint| text.contains(&**hint)) {
            return false;
        }
        self.ambient_patterns.is_empty()
            || self.ambient_patterns.iter().any(|pattern| dx_ir::re::compile(pattern).is_ok_and(|re| re.is_match(text)))
    }
}

/// Each specifier `patterns` find in `text` (a pattern's first group, put in
/// its template), in order of appearance per pattern.
fn pull(patterns: &[(Box<str>, Vec<Box<str>>)], text: &str, found: &mut Vec<String>) {
    for (template, patterns) in patterns {
        for pattern in patterns {
            let Ok(re) = dx_ir::re::compile(pattern) else { continue };
            for groups in re.captures_iter(text) {
                let Some(span) = groups.get_group(1) else { continue };
                if let Ok(specifier) = expand(template, &[("found", &text[span.range()])]) { found.push(specifier) }
            }
        }
    }
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Settings {
    pub search: Vec<Search>,
    pub ambient_scopes: u64,
    pub extensions: Vec<Box<str>>,
    pub substitutions: Vec<(Box<str>, Vec<Box<str>>)>,
    pub candidates: Vec<Box<str>>,
    pub config: Config,
    pub packages: Packages,
    pub globals: Globals,
    pub conditions: Vec<Box<str>>,
    pub star_excludes: Vec<Box<str>>,
    /// Where a file names another module: per node kind, the field paths
    /// (`a.b`) holding its quoted specifier.
    pub references: Vec<(Box<str>, Vec<Box<str>>)>,
}

pub struct Resolver<'a, H: ?Sized> {
    pub host: &'a H,
    pub settings: &'a Settings,
}

impl<H: Host + ?Sized> Resolver<'_, H> {
    pub(super) fn program_directory(&self) -> Result<PathBuf, ()> {
        let program = self.host.program().known().ok_or(())?;
        let path = self.host.path(program).known().ok_or(())?;
        path.parent().map(Path::to_path_buf).ok_or(())
    }

    /// The program's configuration, through the host's cache.
    pub fn configuration_for(&self, question: &QueryContext) -> Result<Arc<Configuration>, ()> {
        self.configuration(question)
    }

    /// The program's configuration, through the host's cache.
    pub(super) fn configuration(&self, question: &QueryContext) -> Result<Arc<Configuration>, ()> {
        let directory = self.program_directory()?;
        self.host.configuration(self.settings, &directory, &mut || Configuration::load(self, &directory, question).map(Arc::new))
    }

    /// The extensions a module file may have: the profile's, plus those the
    /// program's configuration adds (read only when the profile projects
    /// any). A configuration that cannot be read adds none: relative imports
    /// never depended on it.
    fn extensions(&self, question: &QueryContext) -> std::borrow::Cow<'_, [Box<str>]> {
        if self.settings.config.extensions.is_empty() { return std::borrow::Cow::Borrowed(&self.settings.extensions) }
        self.configuration(question).map_or(std::borrow::Cow::Borrowed(&self.settings.extensions), |config| config.extensions(self.settings))
    }

    pub fn context(&self, importer: u32, question: &QueryContext) -> Known<dx_ir::value::Value<'static>> {
        super::context::context(self, importer, question)
    }

    pub fn context_with(&self, importer: u32, need_package: bool, question: &QueryContext) -> Known<dx_ir::value::Value<'static>> {
        super::context::context_with(self, importer, need_package, question)
    }

    pub fn resolve(&self, importer: u32, specifier: &str, conditions: &[&str], question: &QueryContext) -> Known<Option<ScopeRef>> {
        self.resolve_tracked(importer, specifier, conditions, question).0
    }

    /// Like [`Self::resolve`], also reporting whether the resolution did not
    /// consult the importer's directory (e.g. config `paths`/`baseUrl` or
    /// ambient), so callers can share the answer across all directories of the
    /// same program.
    pub fn resolve_tracked(&self, importer: u32, specifier: &str, conditions: &[&str], question: &QueryContext) -> (Known<Option<ScopeRef>>, bool) {
        match self.resolve_inner(importer, specifier, conditions, question) {
            Ok((scope, dir_independent)) => (Known::Yes(scope), dir_independent),
            Err(()) => (Known::Unknown, false),
        }
    }

    fn resolve_inner(&self, importer: u32, specifier: &str, conditions: &[&str], question: &QueryContext) -> Result<(Option<ScopeRef>, bool), ()> {
        let path = self.host.path(importer).known().ok_or(())?;
        let dir = path.parent().ok_or(())?;
        let file = match (self.settings.library_name(specifier), self.settings.type_reference_name(specifier)) {
            (Some(name), _) => Some((self.library(dir, name, question)?, false)),
            (None, Some(name)) => Some(self.type_reference_tracked(dir, name, question)?),
            (None, None) => None,
        };
        if let Some((file, dir_independent)) = file {
            let scope = file.map(|path| self.host.scope(&path, question).known().ok_or(())).transpose().map(Option::flatten)?;
            return Ok((scope, dir_independent));
        }
        let scope = |path: &Path| self.host.scope(path, question).known().ok_or(());
        let ambient = || self.host.ambient(importer, specifier, self.settings.ambient_scopes, question).known().ok_or(());
        self.search_tracked(dir, specifier, conditions, question, &scope, &ambient)
    }

    /// The file `specifier` names from `dir`, without loading it. Ambient
    /// modules and default libraries name no file of the program's own.
    pub fn resolve_path(&self, dir: &Path, specifier: &str, question: &QueryContext) -> Result<Option<PathBuf>, ()> {
        if self.settings.library_name(specifier).is_some() { return Ok(None) }
        self.search_tracked(dir, specifier, &[], question, &|path| Ok(Some(path.to_path_buf())), &|| Ok(None)).map(|(path, _)| path)
    }

    /// The file `specifier` names from `dir`, default libraries and type
    /// references included.
    pub fn file_of(&self, dir: &Path, specifier: &str, question: &QueryContext) -> Result<Option<PathBuf>, ()> {
        self.file_of_tracked(dir, specifier, question).map(|(path, _)| path)
    }

    /// Like [`Self::file_of`], also reporting whether `dir` was not consulted.
    pub fn file_of_tracked(&self, dir: &Path, specifier: &str, question: &QueryContext) -> Result<(Option<PathBuf>, bool), ()> {
        if let Some(name) = self.settings.library_name(specifier) { return Ok((self.library(dir, name, question)?, false)) }
        if let Some(name) = self.settings.type_reference_name(specifier) { return self.type_reference_tracked(dir, name, question) }
        self.search_tracked(dir, specifier, &[], question, &|path| Ok(Some(path.to_path_buf())), &|| Ok(None))
    }

    /// The program's type roots: its configuration's type roots option, else
    /// the type directories in every ancestor of its `directory`.
    pub(super) fn type_roots(&self, config: &Configuration, directory: &Path) -> Result<Vec<PathBuf>, ()> {
        let globals = &self.settings.globals;
        Ok(match config.options.get(&*globals.type_roots_option) {
            Some(option) => option.value.array().ok_or(())?.iter()
                .map(|root| root.text().map(|root| clean(&option.directory.join(root))).ok_or(())).collect::<Result<_, _>>()?,
            None => directory.ancestors().flat_map(|directory| globals.type_directories.iter().map(move |root| clean(&directory.join(&**root)))).collect(),
        })
    }

    /// Types package `name` (`@scope/x` named `scope__x`) in the first of
    /// `roots` holding it.
    pub(super) fn type_package(&self, roots: &[PathBuf], name: &str, question: &QueryContext) -> Result<Option<PathBuf>, ()> {
        let name = self.settings.packages.type_name(name);
        for root in roots {
            spend(question)?;
            if !self.host.is_dir(root, question).known().ok_or(())? { continue }
            match self.package_path(&root.join(&name), ".", &[], question)? {
                Probe::Found(path) => return Ok(Some(path)),
                Probe::Blocked => return Err(()),
                Probe::Missing => {}
            }
        }
        Ok(None)
    }

    /// A type reference's package, as a type checker looks for it: in the
    /// program's type roots, else among the packages seen from `dir`.
    fn type_reference_tracked(&self, dir: &Path, name: &str, question: &QueryContext) -> Result<(Option<PathBuf>, bool), ()> {
        let config = self.configuration(question)?;
        let program = self.program_directory()?;
        let directory = config.path.as_deref().and_then(Path::parent).unwrap_or(&program);
        if let Some(path) = self.type_package(&self.type_roots(&config, directory)?, name, question)? {
            return Ok((Some(path), true));
        }
        let packaged = format!("{}/{}", self.settings.packages.type_directory, self.settings.packages.type_name(name));
        self.search_tracked(dir, &packaged, &[], question, &|path| Ok(Some(path.to_path_buf())), &|| Ok(None))
    }

    /// The configured search for `specifier`, each file it finds taken
    /// through `found` (which may turn it down, and the search goes on).
    /// Also returns whether the search did not consult `dir`.
    fn search_tracked<T>(&self, dir: &Path, specifier: &str, conditions: &[&str], question: &QueryContext,
        found: &dyn Fn(&Path) -> Result<Option<T>, ()>, ambient: &dyn Fn() -> Result<Option<T>, ()>) -> Result<(Option<T>, bool), ()> {
        let relative = is_relative(specifier);
        let mut config = None;
        let mut dir_used = false;
        for search in &self.settings.search {
            spend(question)?;
            let result = match search {
                Search::Relative if relative => {
                    dir_used = true;
                    self.candidates(dir, specifier, question, found)?
                }
                Search::Paths | Search::Base if !relative => {
                    if config.is_none() { config = Some(self.configuration(question)?); }
                    let config = config.as_ref().ok_or(())?;
                    let base = config.base(&self.settings.config.base)?;
                    match search {
                        Search::Base => match base { Some(base) => self.candidates(&base, specifier, question, found)?, None => None },
                        _ => self.paths(config, base.as_deref(), specifier, question, found)?,
                    }
                }
                Search::Ambient if !relative => ambient()?,
                Search::Packages if !relative => {
                    dir_used = true;
                    match self.packages(dir, specifier, conditions, question, found)? {
                        Probe::Found(scope) => Some(scope),
                        Probe::Blocked => return Ok((None, false)),
                        Probe::Missing => None,
                    }
                }
                _ => None,
            };
            if result.is_some() { return Ok((result, !dir_used)) }
        }
        Ok((None, !dir_used))
    }

    /// The default library `name`: the first `libraries` template that
    /// names an existing file, in the nearest package directory above `dir`.
    pub(super) fn library(&self, dir: &Path, name: &str, question: &QueryContext) -> Result<Option<PathBuf>, ()> {
        let name = self.settings.globals.library_names.iter()
            .find(|(alias, _)| alias.eq_ignore_ascii_case(name)).map_or(name, |(_, file)| file);
        for ancestor in dir.ancestors() {
            for package in &self.settings.packages.directories {
                let package_dir = ancestor.join(&**package);
                if !self.host.is_dir(&package_dir, question).known().ok_or(())? { continue }
                for template in &self.settings.globals.libraries {
                    spend(question)?;
                    let path = self.physical(Path::new(&expand(template, &[("package_dir", &package_dir.to_string_lossy()), ("name", name)])?), question)?;
                    let request = DiscoveryRequest {
                        root: path.parent().ok_or(())?.to_path_buf(),
                        include: vec![path.file_name().and_then(|name| name.to_str()).ok_or(())?.into()],
                        exclude: Vec::new(), extensions: Vec::new(),
                    };
                    if self.host.discover(&request, question).known().ok_or(())?.contains(&path) { return Ok(Some(path)) }
                }
            }
        }
        Ok(None)
    }

    /// `path` cleaned, each `..` stepping out of where a linked directory
    /// leads, as a package's own lookups start from its real folder (pnpm
    /// keeps a package's dependencies beside the real one, not its link).
    fn physical(&self, path: &Path, question: &QueryContext) -> Result<PathBuf, ()> {
        let mut at = PathBuf::new();
        for component in path.components() {
            match component {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    spend(question)?;
                    if let Some(target) = self.host.link(&at, question).known().ok_or(())? { at = target }
                    at.pop();
                }
                other => at.push(other),
            }
        }
        Ok(at)
    }

    fn candidates<T>(&self, dir: &Path, name: &str, question: &QueryContext, found: &dyn Fn(&Path) -> Result<Option<T>, ()>) -> Result<Option<T>, ()> {
        self.candidate_path(dir, name, question)?.map(|path| found(&path)).transpose().map(Option::flatten)
    }

    /// Resolves a non-relative `specifier` using ONLY `config`'s `Paths`/`Base`
    /// steps that precede any `Packages` or `Ambient` step, without consulting
    /// the host's configuration loader (so callers sharing `config.resolution_key`
    /// can cache the result and its filesystem probes across sibling programs).
    pub fn config_file_of(&self, config: &Configuration, specifier: &str, question: &QueryContext) -> Result<Option<PathBuf>, ()> {
        if is_relative(specifier) { return Ok(None) }
        let known = if self.settings.config.extensions.is_empty() {
            std::borrow::Cow::Borrowed(self.settings.extensions.as_slice())
        } else {
            config.extensions(self.settings)
        };
        let base = config.base(&self.settings.config.base)?;
        for search in &self.settings.search {
            spend(question)?;
            match search {
                Search::Relative => {}
                Search::Base => {
                    if let Some(base) = base.as_deref() {
                        if let Some(path) = self.candidate_path_with(base, specifier, &known, question)? {
                            return Ok(Some(path));
                        }
                    }
                }
                Search::Paths => {
                    if let Some(paths) = config.options.get(&*self.settings.config.paths) {
                        if let Some((targets, capture)) = mapped(&paths.value, specifier) {
                            let root = base.as_deref().unwrap_or(&paths.directory);
                            for target in targets.array().ok_or(())? {
                                let target = target.text().ok_or(())?.replace('*', capture);
                                if let Some(path) = self.candidate_path_with(root, &target, &known, question)? {
                                    return Ok(Some(path));
                                }
                            }
                        }
                    }
                }
                Search::Packages | Search::Ambient => break,
            }
        }
        Ok(None)
    }

    /// Whether this profile includes `Search::Packages` in its resolution order.
    pub fn searches_packages(&self) -> bool {
        self.settings.search.iter().any(|s| matches!(s, Search::Packages))
    }

    /// Whether this program's configuration sets `preserveSymlinks`.
    pub fn preserves_links_for(&self, question: &QueryContext) -> Result<bool, ()> {
        self.preserves_links(question)
    }

    /// Existing ancestor package directories (`node_modules`) visible from
    /// `dir`, nearest first, recording `Host::is_dir` for every ancestor probed.
    pub fn package_dirs(&self, dir: &Path, question: &QueryContext) -> Result<Vec<PathBuf>, ()> {
        let mut dirs = Vec::new();
        for ancestor in dir.ancestors() {
            spend(question)?;
            for directory in &self.settings.packages.directories {
                let candidate = ancestor.join(&**directory);
                if self.host.is_dir(&candidate, question).known().ok_or(())? {
                    dirs.push(candidate);
                }
            }
        }
        Ok(dirs)
    }

    /// Resolves a bare `specifier` through `package_dirs` (already filtered to
    /// existing directories), preserving `Found` / `Blocked` / `Missing`.
    pub fn package_probe_in(&self, package_dirs: &[PathBuf], specifier: &str, question: &QueryContext) -> Result<Probe<PathBuf>, ()> {
        let parts = specifier.split('/').collect::<Vec<_>>();
        if parts.is_empty() || parts.iter().any(|part| part.is_empty() || *part == "." || *part == "..") { return Ok(Probe::Blocked) }
        let count = if !self.settings.packages.scoped_prefix.is_empty() && specifier.starts_with(&*self.settings.packages.scoped_prefix) { 2 } else { 1 };
        if parts.len() < count { return Ok(Probe::Blocked) }
        let mut pkg_root = PathBuf::new();
        for part in &parts[..count] { pkg_root.push(part); }
        let subpath = if parts.len() == count { ".".to_owned() } else { format!("./{}", parts[count..].join("/")) };
        let types = &*self.settings.packages.type_directory;
        let typed = (!types.is_empty() && !parts[0].eq(types))
            .then(|| {
                let package = parts[..count].join("/");
                Path::new(types).join(self.settings.packages.type_name(&package))
            });
        let found = |path: &Path| Ok(Some(path.to_path_buf()));
        for directory in package_dirs {
            spend(question)?;
            let own = self.package(&directory.join(&pkg_root), &subpath, &[], question, &found)?;
            if let Probe::Found(_) = own { return Ok(own) }
            if let Some(typed) = &typed {
                match self.package(&directory.join(typed), &subpath, &[], question, &found)? {
                    Probe::Missing => {}
                    result => return Ok(result),
                }
            }
            if let Probe::Blocked = own { return Ok(own) }
        }
        Ok(Probe::Missing)
    }

    /// Resolves a bare `specifier` through `package_dirs` (already filtered to
    /// existing directories), returning `Ok(None)` when absent or blocked.
    pub fn package_file_in(&self, package_dirs: &[PathBuf], specifier: &str, question: &QueryContext) -> Result<Option<PathBuf>, ()> {
        Ok(match self.package_probe_in(package_dirs, specifier, question)? {
            Probe::Found(path) => Some(path),
            Probe::Missing | Probe::Blocked => None,
        })
    }

    fn candidate_path(&self, dir: &Path, name: &str, question: &QueryContext) -> Result<Option<PathBuf>, ()> {
        let known = if self.settings.substitutions.iter().any(|(suffix, _)| name.ends_with(&**suffix)) {
            std::borrow::Cow::Borrowed(&[][..])
        } else {
            self.extensions(question)
        };
        self.candidate_path_with(dir, name, &known, question)
    }

    fn candidate_path_with(&self, dir: &Path, name: &str, known: &[Box<str>], question: &QueryContext) -> Result<Option<PathBuf>, ()> {
        let substitution = self.settings.substitutions.iter().find(|(suffix, _)| name.ends_with(&**suffix));
        let (base, mut extensions): (&str, Vec<&str>) = match substitution {
            Some((suffix, replacements)) => (&name[..name.len() - suffix.len()], replacements.iter().map(|value| &**value).chain(std::iter::once(&**suffix)).collect()),
            None => (name, std::iter::once("").chain(known.iter().map(|value| &**value)).collect()),
        };
        extensions.dedup();
        // Templates join as text: a name with a root joins as a path first
        // (an absolute one replaces `dir`, a rooted one keeps its drive).
        let joined = Path::new(base).has_root().then(|| dir.join(base));
        let (dir, base) = match &joined {
            Some(path) => match (path.parent(), path.file_name().and_then(|name| name.to_str())) {
                (Some(parent), Some(name)) => (parent, name),
                _ => return Ok(None),
            },
            None => (dir, base),
        };
        for template in &self.settings.candidates {
            for extension in &extensions {
                spend(question)?;
                let candidate = expand(template, &[("dir", &dir.to_string_lossy()), ("name", base), ("ext", extension)])?;
                let candidate = clean(Path::new(&candidate));
                if self.host.is_file(&candidate, question).known().ok_or(())? {
                    return Ok(Some(candidate));
                }
            }
        }
        Ok(None)
    }

    pub(super) fn metadata(&self, path: &Path, question: &QueryContext) -> Result<Option<Arc<Json>>, ()> {
        spend(question)?;
        self.host.metadata(path, question)
    }

    fn paths<T>(&self, config: &Configuration, base: Option<&Path>, specifier: &str, question: &QueryContext, found: &dyn Fn(&Path) -> Result<Option<T>, ()>) -> Result<Option<T>, ()> {
        let Some(paths) = config.options.get(&*self.settings.config.paths) else { return Ok(None) };
        let Some((targets, capture)) = mapped(&paths.value, specifier) else { return Ok(None) };
        let base = base.unwrap_or(&paths.directory);
        for target in targets.array().ok_or(())? {
            let target = target.text().ok_or(())?.replace('*', capture);
            if let Some(scope) = self.candidates(base, &target, question, found)? { return Ok(Some(scope)) }
        }
        Ok(None)
    }

    fn packages<T>(&self, dir: &Path, specifier: &str, conditions: &[&str], question: &QueryContext, found: &dyn Fn(&Path) -> Result<Option<T>, ()>) -> Result<Probe<T>, ()> {
        let parts = specifier.split('/').collect::<Vec<_>>();
        if parts.is_empty() || parts.iter().any(|part| part.is_empty() || *part == "." || *part == "..") { return Ok(Probe::Blocked) }
        let count = if !self.settings.packages.scoped_prefix.is_empty() && specifier.starts_with(&*self.settings.packages.scoped_prefix) { 2 } else { 1 };
        if parts.len() < count { return Ok(Probe::Blocked) }
        let mut pkg_root = PathBuf::new();
        for part in &parts[..count] { pkg_root.push(part); }
        let subpath = if parts.len() == count { ".".to_owned() } else { format!("./{}", parts[count..].join("/")) };
        // A package without its own declarations reads its types package
        // (`pg` -> `@types/pg`) in the same directory, before going up.
        let types = &*self.settings.packages.type_directory;
        let typed = (!types.is_empty() && !parts[0].eq(types))
            .then(|| {
                let package = parts[..count].join("/");
                Path::new(types).join(self.settings.packages.type_name(&package))
            });
        for ancestor in dir.ancestors() {
            spend(question)?;
            for directory in &self.settings.packages.directories {
                let directory = ancestor.join(&**directory);
                if !self.host.is_dir(&directory, question).known().ok_or(())? { continue }
                let own = self.package(&directory.join(&pkg_root), &subpath, conditions, question, found)?;
                if let Probe::Found(_) = own { return Ok(own) }
                if let Some(typed) = &typed {
                    match self.package(&directory.join(typed), &subpath, conditions, question, found)? {
                        Probe::Missing => {}
                        result => return Ok(result),
                    }
                }
                if let Probe::Blocked = own { return Ok(own) }
            }
        }
        Ok(Probe::Missing)
    }

    fn package<T>(&self, root: &Path, subpath: &str, conditions: &[&str], question: &QueryContext, found: &dyn Fn(&Path) -> Result<Option<T>, ()>) -> Result<Probe<T>, ()> {
        // A linked package (a workspace's `node_modules/x` -> `packages/x`)
        // gives the file it leads to, as a type checker reads it: importers
        // through the link and through the real path then share one file.
        let probed = if self.preserves_links(question)? {
            self.package_path(root, subpath, conditions, question)?
        } else {
            self.host.package(self.settings, root, subpath, conditions, &mut || match self.package_path(root, subpath, conditions, question)? {
                Probe::Found(path) => Ok(Probe::Found(self.through_link(root, path, question)?)),
                probe => Ok(probe),
            })?
        };
        Ok(match probed {
            Probe::Found(path) => found(&path)?.map_or(Probe::Missing, Probe::Found),
            Probe::Blocked => Probe::Blocked,
            Probe::Missing => Probe::Missing,
        })
    }

    fn preserves_links(&self, question: &QueryContext) -> Result<bool, ()> {
        let option = &*self.settings.packages.preserve_links_option;
        if option.is_empty() { return Ok(true) }
        let config = self.configuration(question)?;
        Ok(matches!(config.options.get(option).map(|option| &option.value), Some(Json::Bool(true))))
    }

    /// `path` (found below package directory `root`) through `root`'s link.
    fn through_link(&self, root: &Path, path: PathBuf, question: &QueryContext) -> Result<PathBuf, ()> {
        spend(question)?;
        let Some(target) = self.host.link(root, question).known().ok_or(())? else { return Ok(path) };
        Ok(match path.strip_prefix(root) {
            Ok(rest) => clean(&target.join(rest)),
            Err(_) => path,
        })
    }

    pub(super) fn package_path(&self, root: &Path, subpath: &str, conditions: &[&str], question: &QueryContext) -> Result<Probe<PathBuf>, ()> {
        if let Some(metadata) = self.metadata(&root.join(&*self.settings.packages.metadata), question)? {
            if let Some(exports) = metadata.get(&self.settings.packages.exports) {
                let choice = match exports {
                    Json::Object(entries) if entries.iter().any(|(key, _)| key.starts_with('.')) => {
                        mapped(exports, subpath).map(|(value, capture)| (value, capture.to_owned()))
                    }
                    _ if subpath == "." => Some((exports, String::new())),
                    _ => None,
                };
                let Some((choice, capture)) = choice else { return Ok(Probe::Blocked) };
                let targets = self.export_targets(choice, conditions, &capture, question)?;
                for target in targets {
                    let path = Path::new(&target);
                    if path.is_absolute() || path.components().any(|part| part == std::path::Component::ParentDir) { continue }
                    if let Some(path) = self.candidate_path(root, &target, question)? { return Ok(Probe::Found(path)) }
                }
                return Ok(Probe::Blocked);
            }
            if subpath == "." {
                for entry in &self.settings.packages.entries {
                    if let Some(target) = metadata.get(entry).and_then(Json::text) {
                        if let Some(path) = self.candidate_path(root, target, question)? { return Ok(Probe::Found(path)) }
                    }
                }
            }
        }
        let name = subpath.strip_prefix("./").unwrap_or("");
        Ok(self.candidate_path(root, name, question)?.map_or(Probe::Missing, Probe::Found))
    }

    fn export_targets(&self, value: &Json, conditions: &[&str], capture: &str, question: &QueryContext) -> Result<Vec<String>, ()> {
        spend(question)?;
        match value {
            Json::Text(target) => Ok(vec![target.replace('*', capture)]),
            Json::Array(values) => {
                let mut targets = Vec::new();
                for value in values { targets.extend(self.export_targets(value, conditions, capture, question)?); }
                Ok(targets)
            }
            Json::Object(entries) => {
                for (condition, target) in entries {
                    if conditions.contains(&condition.as_str()) || self.settings.conditions.iter().any(|name| &**name == condition) {
                        let result = self.export_targets(target, conditions, capture, question)?;
                        if !result.is_empty() || matches!(target, Json::Null) { return Ok(result) }
                    }
                }
                Ok(Vec::new())
            }
            _ => Ok(Vec::new()),
        }
    }
}

#[derive(Clone)]
pub enum Probe<T = ScopeRef> {
    Missing,
    Blocked,
    Found(T),
}

pub(super) fn spend(question: &QueryContext) -> Result<(), ()> {
    question.budget.step().then_some(()).ok_or(())
}

pub(super) fn clean(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => { result.pop(); }
            other => result.push(other),
        }
    }
    result
}

/// Where a program file comes from, by its path alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    /// A default library file (the `libraries` template, any name).
    Library,
    /// A file inside an installed package; the package name.
    Package(Box<str>),
    Project,
}

fn is_relative(specifier: &str) -> bool {
    Path::new(specifier).has_root() || specifier.starts_with("./") || specifier.starts_with("../")
}

impl Settings {
    /// The default library a specifier names (`globals.library_prefix`).
    fn library_name<'s>(&self, specifier: &'s str) -> Option<&'s str> {
        let prefix = &*self.globals.library_prefix;
        specifier.strip_prefix(prefix).filter(|_| !prefix.is_empty())
    }

    /// The types package a specifier names (`globals.type_reference_prefix`).
    fn type_reference_name<'s>(&self, specifier: &'s str) -> Option<&'s str> {
        let prefix = &*self.globals.type_reference_prefix;
        specifier.strip_prefix(prefix).filter(|_| !prefix.is_empty())
    }

    /// Whether `specifier` resolves from its importer's directory alone:
    /// relative paths and default libraries never consult the program's
    /// configuration, inputs or ambient modules, so every program (and
    /// every linted file outside one) gets the same answer.
    pub fn resolves_from_directory(&self, specifier: &str) -> bool {
        is_relative(specifier) || self.library_name(specifier).is_some()
    }

    /// Whether `specifier` is a plain bare specifier (not relative, not a
    /// library or type-reference prefix) eligible for `config_file_of`.
    pub fn is_config_bare(&self, specifier: &str) -> bool {
        !is_relative(specifier) && self.library_name(specifier).is_none() && self.type_reference_name(specifier).is_none()
    }

    /// Whether all `Paths`/`Base` search steps precede any `Ambient`/`Packages`
    /// step (so `config_file_of` covers every config step in order).
    pub fn config_before_rest(&self) -> bool {
        let mut saw_other = false;
        for search in &self.search {
            match search {
                Search::Paths | Search::Base if saw_other => return false,
                Search::Ambient | Search::Packages => saw_other = true,
                _ => {}
            }
        }
        true
    }

    pub fn origin(&self, path: &Path) -> Origin {
        let mut stack_buf = [0u8; 512];
        let owned: String;
        let text: &str = match path.to_str() {
            Some(raw) if !needs_clean(raw) => {
                if !raw.as_bytes().contains(&b'\\') {
                    raw
                } else if raw.len() <= stack_buf.len() {
                    let dst = &mut stack_buf[..raw.len()];
                    for (d, &b) in dst.iter_mut().zip(raw.as_bytes()) {
                        *d = if b == b'\\' { b'/' } else { b };
                    }
                    // SAFETY: replacing ASCII `\` with ASCII `/` preserves valid UTF-8.
                    unsafe { std::str::from_utf8_unchecked(dst) }
                } else {
                    owned = raw.replace('\\', "/");
                    &owned
                }
            }
            _ => {
                owned = clean(path).to_string_lossy().replace('\\', "/");
                &owned
            }
        };
        if self.is_library(text) { return Origin::Library }
        let mut count_after = 0usize;
        let mut s0 = "";
        let mut s1 = "";
        for part in text.rsplit('/') {
            if self.packages.directories.iter().any(|name| **name == *part) {
                if count_after > 0 {
                    let prefix = &*self.packages.scoped_prefix;
                    let count = if !prefix.is_empty() && s0.starts_with(prefix) { 2 } else { 1 };
                    if count_after > count {
                        return if count == 1 {
                            Origin::Package(s0.into())
                        } else {
                            let mut pkg = String::with_capacity(s0.len() + 1 + s1.len());
                            pkg.push_str(s0);
                            pkg.push('/');
                            pkg.push_str(s1);
                            Origin::Package(pkg.into())
                        };
                    }
                }
                break;
            }
            s1 = s0;
            s0 = part;
            count_after += 1;
        }
        Origin::Project
    }

    /// Whether `path` fits a `libraries` template.
    fn is_library(&self, path: &str) -> bool {
        if self.globals.libraries.is_empty() { return false }
        let mut has_pkg_dir: Option<bool> = None;
        self.globals.libraries.iter().any(|template| {
            let owned;
            let tpl = if template.contains("..") {
                owned = lexical(template);
                owned.as_str()
            } else {
                &**template
            };
            if tpl.contains("{package_dir}") {
                let present = *has_pkg_dir.get_or_insert_with(|| {
                    self.packages.directories.iter().any(|dir| !dir.is_empty() && path.contains(&**dir))
                });
                if !present { return false }
            }
            self.fits_library(tpl, path)
        })
    }

    /// Whether `path` fits `template`: `{package_dir}` is any prefix ending
    /// in a package directory, other placeholders one segment.
    fn fits_library(&self, template: &str, path: &str) -> bool {
        if template.is_empty() { return false }
        let mut stack_pieces = [Piece::Segment; 16];
        let mut stack_len = 0usize;
        let mut heap_pieces: Option<Vec<Piece<'_>>> = None;
        let mut rest = template;
        while !rest.is_empty() {
            let piece = match rest.find('{') {
                Some(0) => {
                    let Some(close) = rest.find('}') else { return false };
                    let (name, _) = TemplateTransform::parse(&rest[1..close]).unwrap_or(("", TemplateTransform::Identity));
                    rest = &rest[close + 1..];
                    if name == "package_dir" { Piece::PackageDir } else { Piece::Segment }
                }
                found => {
                    let end = found.unwrap_or(rest.len());
                    let literal = &rest[..end];
                    rest = &rest[end..];
                    Piece::Literal(literal)
                }
            };
            if let Some(vec) = &mut heap_pieces {
                vec.push(piece);
            } else if stack_len < stack_pieces.len() {
                stack_pieces[stack_len] = piece;
                stack_len += 1;
            } else {
                let mut vec = Vec::with_capacity(stack_pieces.len() + 8);
                vec.extend_from_slice(&stack_pieces);
                vec.push(piece);
                heap_pieces = Some(vec);
            }
        }
        let pieces: &[Piece<'_>] = match &heap_pieces {
            Some(vec) => vec.as_slice(),
            None => &stack_pieces[..stack_len],
        };
        match_library_pieces(pieces, path, 0, &self.packages.directories)
    }
}

/// Fast check for whether `raw` needs full `clean()` component normalization
/// (`.`, `..`, repeated separators, or trailing separator).
fn needs_clean(raw: &str) -> bool {
    let b = raw.as_bytes();
    if b.is_empty() { return false }
    if b[b.len() - 1] == b'/' || b[b.len() - 1] == b'\\' { return true }
    if b[0] == b'.' && (b.len() == 1 || b[1] == b'/' || b[1] == b'\\' || (b[1] == b'.' && (b.len() == 2 || b[2] == b'/' || b[2] == b'\\'))) {
        return true;
    }
    let mut i = 0;
    while i + 1 < b.len() {
        if b[i] == b'/' || b[i] == b'\\' {
            let next = b[i + 1];
            if next == b'/' || next == b'\\' { return true }
            if next == b'.' {
                if i + 2 == b.len() || b[i + 2] == b'/' || b[i + 2] == b'\\' { return true }
                if b[i + 2] == b'.' && (i + 3 == b.len() || b[i + 3] == b'/' || b[i + 3] == b'\\') { return true }
            }
        }
        i += 1;
    }
    false
}

fn match_library_pieces(pieces: &[Piece<'_>], path: &str, pos: usize, package_dirs: &[Box<str>]) -> bool {
    let Some((&first, rest)) = pieces.split_first() else {
        return pos == path.len();
    };
    match first {
        Piece::Literal(lit) => {
            path[pos..].starts_with(lit) && match_library_pieces(rest, path, pos + lit.len(), package_dirs)
        }
        Piece::Segment => {
            let seg_end = path[pos..].find('/').map_or(path.len(), |i| pos + i);
            if seg_end <= pos { return false }
            match rest.first() {
                None => seg_end == path.len(),
                Some(&Piece::Literal(lit)) if lit.starts_with('/') => {
                    path[seg_end..].starts_with(lit)
                        && match_library_pieces(&rest[1..], path, seg_end + lit.len(), package_dirs)
                }
                Some(&Piece::Literal(lit)) if rest.len() == 1 => {
                    path.ends_with(lit) && {
                        let to = path.len() - lit.len();
                        to > pos && to <= seg_end
                    }
                }
                Some(&Piece::Literal(lit)) if !lit.is_empty() => {
                    let mut search = pos + 1;
                    while search <= seg_end {
                        while search <= seg_end && !path.is_char_boundary(search) { search += 1; }
                        if search > seg_end { break }
                        let Some(found) = path[search..].find(lit) else { break };
                        let to = search + found;
                        if to > seg_end { break }
                        if match_library_pieces(&rest[1..], path, to + lit.len(), package_dirs) {
                            return true;
                        }
                        search = to + 1;
                    }
                    false
                }
                _ => {
                    for (rel, _) in path[pos..seg_end].char_indices().skip(1) {
                        if match_library_pieces(rest, path, pos + rel, package_dirs) { return true }
                    }
                    match_library_pieces(rest, path, seg_end, package_dirs)
                }
            }
        }
        Piece::PackageDir => {
            for dir in package_dirs {
                let d = &**dir;
                if d.is_empty() {
                    if pos == 0 && match_library_pieces(rest, path, 0, package_dirs) { return true }
                    let mut scan = pos.saturating_sub(1);
                    while let Some(rel) = path[scan..].find('/') {
                        let to = scan + rel + 1;
                        if to >= pos && match_library_pieces(rest, path, to, package_dirs) { return true }
                        scan = to;
                    }
                    continue;
                }
                let mut scan = pos.saturating_sub(d.len());
                while scan < path.len() && !path.is_char_boundary(scan) { scan -= 1; }
                while let Some(rel) = path[scan..].find(d) {
                    let start = scan + rel;
                    let end = start + d.len();
                    if end >= pos && (start == 0 || path.as_bytes()[start - 1] == b'/')
                        && match_library_pieces(rest, path, end, package_dirs)
                    {
                        return true;
                    }
                    scan = start + 1;
                    while scan < path.len() && !path.is_char_boundary(scan) { scan += 1; }
                }
            }
            false
        }
    }
}

/// A template with each `segment/..` pair dropped: the path a found file
/// has, whichever folder a `..` stepped out of.
fn lexical(template: &str) -> String {
    let mut segments: Vec<&str> = Vec::new();
    for segment in template.split('/') {
        if segment == ".." && segments.last().is_some_and(|last| *last != "..") { segments.pop(); } else { segments.push(segment) }
    }
    segments.join("/")
}

#[derive(Clone, Copy)]
enum Piece<'a> {
    Literal(&'a str),
    Segment,
    PackageDir,
}

pub(super) enum TemplateTransform {
    Identity,
    Lower,
}

impl TemplateTransform {
    pub(super) fn parse(placeholder: &str) -> Result<(&str, Self), ()> {
        match placeholder.split_once(':') {
            None => Ok((placeholder, Self::Identity)),
            Some((name, "lower")) => Ok((name, Self::Lower)),
            Some(_) => Err(()),
        }
    }
}

pub(super) fn expand(template: &str, values: &[(&str, &str)]) -> Result<String, ()> {
    let mut output = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        output.push_str(&rest[..open]);
        let close = rest[open + 1..].find('}').ok_or(())? + open + 1;
        let (key, transform) = TemplateTransform::parse(&rest[open + 1..close])?;
        let value = values.iter().find(|(name, _)| *name == key).ok_or(())?.1;
        match transform {
            TemplateTransform::Identity => output.push_str(value),
            TemplateTransform::Lower => output.push_str(&value.to_lowercase()),
        }
        rest = &rest[close + 1..];
    }
    if rest.contains('}') { return Err(()) }
    output.push_str(rest);
    Ok(output)
}

fn mapped<'a>(value: &'a Json, name: &'a str) -> Option<(&'a Json, &'a str)> {
    let Json::Object(entries) = value else { return None };
    if let Some((_, value)) = entries.iter().find(|(key, _)| key == name) { return Some((value, "")) }
    entries.iter().filter_map(|(key, value)| {
        let (prefix, suffix) = key.split_once('*')?;
        let middle = name.strip_prefix(prefix)?.strip_suffix(suffix)?;
        Some((prefix.len(), suffix.len(), value, middle))
    }).max_by_key(|(prefix, suffix, _, _)| (*prefix, *suffix)).map(|(_, _, value, middle)| (value, middle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct Files {
        paths: BTreeMap<PathBuf, (u32, String)>,
        links: BTreeMap<PathBuf, PathBuf>,
    }

    impl Files {
        fn add(&mut self, path: &str, text: &str) -> ScopeRef {
            let file = self.paths.len() as u32;
            self.paths.insert(path.into(), (file, text.into()));
            ScopeRef { file, scope: 0 }
        }
    }

    impl Host for Files {
        fn program(&self) -> Known<u32> { Known::Yes(0) }
        fn path(&self, file: u32) -> Known<PathBuf> {
            self.paths.iter().find_map(|(path, (id, _))| (*id == file).then(|| Known::Yes(path.clone()))).unwrap_or(Known::Unknown)
        }
        fn text(&self, path: &Path, _: &QueryContext) -> Known<Option<String>> {
            Known::Yes(self.paths.get(path).map(|(_, text)| text.clone()))
        }
        fn is_file(&self, path: &Path, _: &QueryContext) -> Known<bool> {
            Known::Yes(self.paths.contains_key(path))
        }
        fn scope(&self, path: &Path, _: &QueryContext) -> Known<Option<ScopeRef>> {
            Known::Yes(self.paths.get(path).map(|(file, _)| ScopeRef { file: *file, scope: 0 }))
        }
        fn ambient(&self, _: u32, _: &str, _: u64, _: &QueryContext) -> Known<Option<ScopeRef>> {
            Known::Yes(None)
        }
        fn discover(&self, request: &DiscoveryRequest, _: &QueryContext) -> Known<Vec<PathBuf>> {
            let [name] = &*request.include else { return Known::Unknown };
            let path = request.root.join(&**name);
            Known::Yes(self.paths.contains_key(&path).then_some(path).into_iter().collect())
        }
        fn link(&self, dir: &Path, _: &QueryContext) -> Known<Option<PathBuf>> {
            Known::Yes(self.links.get(dir).cloned())
        }
    }

    fn settings() -> Settings {
        Settings {
            search: vec![Search::Relative, Search::Packages],
            extensions: vec![".ts".into(), ".d.ts".into()],
            substitutions: vec![(".js".into(), vec![".ts".into(), ".d.ts".into()])],
            candidates: vec!["{dir}/{name}{ext}".into(), "{dir}/{name}/index{ext}".into()],
            packages: Packages {
                directories: vec!["node_modules".into()],
                metadata: "package.json".into(),
                entries: vec!["types".into()],
                exports: "exports".into(),
                imports: "imports".into(),
                scoped_prefix: "@".into(),
                type_directory: "@types".into(),
                type_join: "__".into(),
                preserve_links_option: "preserveSymlinks".into(),
            },
            ..Settings::default()
        }
    }

    /// A workspace's `node_modules/@app/data` links to `src/data`: importing
    /// through the package reads the one real file (relative imports inside
    /// it then resolve from there too), unless the program preserves links.
    #[test]
    fn linked_packages_resolve_to_the_files_they_lead_to() {
        let mut files = Files::default();
        let importer = files.add("/app/mods/m/main.ts", "");
        let real = files.add("/app/src/data/Gather.ts", "");
        let linked = files.add("/app/node_modules/@app/data/Gather.ts", "");
        files.links.insert("/app/node_modules/@app/data".into(), "/app/src/data".into());
        let settings = configured();
        let resolve = |files: &Files| Resolver { host: files, settings: &settings }.resolve(importer.file, "@app/data/Gather", &[], &QueryContext::default());
        assert_eq!(resolve(&files), Known::Yes(Some(real)));
        files.add("/app/mods/m/tsconfig.json", r#"{"compilerOptions":{"preserveSymlinks":true}}"#);
        assert_eq!(resolve(&files), Known::Yes(Some(linked)));
    }

    /// A package without declarations (`pg`, plain JavaScript) reads its
    /// types package from the same `node_modules`, before any further up.
    #[test]
    fn untyped_packages_read_their_types_package() {
        let mut files = Files::default();
        let importer = files.add("/app/src/main.ts", "");
        files.add("/app/node_modules/pg/package.json", r#"{"main":"lib/index.js"}"#);
        files.add("/app/node_modules/pg/lib/index.js", "");
        let typed = files.add("/app/node_modules/@types/pg/index.d.ts", "");
        files.add("/node_modules/@types/pg/index.d.ts", "");
        let own = files.add("/app/node_modules/typed/index.d.ts", "");
        files.add("/app/node_modules/@types/typed/index.d.ts", "");
        let settings = configured();
        let resolve = |specifier: &str| Resolver { host: &files, settings: &settings }.resolve(importer.file, specifier, &[], &QueryContext::default());
        assert_eq!(resolve("pg"), Known::Yes(Some(typed)));
        assert_eq!(resolve("typed"), Known::Yes(Some(own)));
    }

    /// pnpm links `node_modules/typescript` into its store and keeps the
    /// platform package beside the real folder: a template's `..` steps out
    /// of where the link leads, and the found file still counts as a library.
    #[test]
    fn library_templates_step_out_of_linked_package_folders() {
        let mut files = Files::default();
        let user = files.add("/app/src/main.ts", "");
        let store = "/app/node_modules/.pnpm/typescript@7/node_modules";
        let base = files.add(&format!("{store}/@typescript/typescript-linux-x64/lib/lib.es5.d.ts"), "");
        files.links.insert("/app/node_modules/typescript".into(), format!("{store}/typescript").into());
        let mut settings = settings();
        settings.globals.libraries = vec!["{package_dir}/typescript/lib/lib.{name:lower}.d.ts".into(), "{package_dir}/typescript/../@typescript/typescript-linux-x64/lib/lib.{name:lower}.d.ts".into()];
        settings.globals.library_prefix = "lib:".into();
        let resolve = |files: &Files| Resolver { host: files, settings: &settings }.resolve(user.file, "lib:es5", &[], &QueryContext::default());
        assert_eq!(resolve(&files), Known::Yes(Some(base)));
        assert_eq!(settings.origin(Path::new(&format!("{store}/@typescript/typescript-linux-x64/lib/lib.es5.d.ts"))), Origin::Library);
        files.links.clear();
        assert_eq!(resolve(&files), Known::Yes(None));
    }

    #[test]
    fn origins_tell_libraries_from_packages_and_project_files() {
        let mut settings = settings();
        settings.globals.libraries = vec!["{package_dir}/typescript/lib/lib.{name:lower}.d.ts".into(), "{package_dir}/@typescript/typescript-linux-x64/lib/lib.{name:lower}.d.ts".into()];
        let origin = |path: &str| settings.origin(Path::new(path));
        assert_eq!(origin("/app/node_modules/typescript/lib/lib.es2015.promise.d.ts"), Origin::Library);
        assert_eq!(origin("/app/node_modules/@typescript/typescript-linux-x64/lib/lib.dom.d.ts"), Origin::Library);
        assert_eq!(origin("/app/node_modules/typescript/lib/typescript.d.ts"), Origin::Package("typescript".into()));
        assert_eq!(origin("/app/node_modules/.pnpm/x@1/node_modules/@types/node/globals.d.ts"), Origin::Package("@types/node".into()));
        assert_eq!(origin("/app/lib/lib.dom.d.ts"), Origin::Project);
        assert_eq!(origin("/app/src/promise.ts"), Origin::Project);
    }

    #[test]
    fn library_requests_find_libraries_wherever_the_release_keeps_them() {
        let mut files = Files::default();
        let user = files.add("/app/src/main.ts", "");
        let full = files.add("/app/node_modules/@typescript/typescript-linux-x64/lib/lib.es2015.d.ts", "");
        let base = files.add("/app/node_modules/@typescript/typescript-linux-x64/lib/lib.es5.d.ts", "");
        let mut settings = settings();
        settings.globals.libraries = vec!["{package_dir}/typescript/lib/lib.{name:lower}.d.ts".into(), "{package_dir}/@typescript/typescript-linux-x64/lib/lib.{name:lower}.d.ts".into()];
        let resolve = |settings: &Settings, importer: u32, specifier: &str| Resolver { host: &files, settings }.resolve(importer, specifier, &[], &QueryContext::default());
        settings.globals.library_prefix = "lib:".into();
        assert_eq!(resolve(&settings, full.file, "lib:ES5"), Known::Yes(Some(base)));
        assert_eq!(resolve(&settings, user.file, "lib:es2015"), Known::Yes(Some(full)));
        assert_eq!(resolve(&settings, user.file, "lib:missing"), Known::Yes(None));
        settings.globals.library_prefix = "".into();
        assert_eq!(resolve(&settings, user.file, "lib:es5"), Known::Yes(None));
    }

    #[test]
    fn extensions_a_configuration_adds_resolve_through_its_extends() {
        let mut files = Files::default();
        let importer = files.add("/app/src/main.ts", "");
        files.add("/app/tsconfig.base.json", r#"{"contentMappers":[{"package":"m","extensions":[".wts"]}]}"#);
        files.add("/app/src/tsconfig.json", r#"{"extends":"../tsconfig.base.json"}"#);
        let mapped = files.add("/app/src/Human.wts", "");
        let mut settings = settings();
        settings.config.files = vec!["tsconfig.json".into()];
        settings.config.extends = "extends".into();
        let resolve = |settings: &Settings| Resolver { host: &files, settings }.resolve(importer.file, "./Human", &[], &QueryContext::default());
        assert_eq!(resolve(&settings), Known::Yes(None));
        settings.config.extensions = "contentMappers[].extensions[]".into();
        assert_eq!(resolve(&settings), Known::Yes(Some(mapped)));
    }

    /// A specifier with a root names its own file wherever the importer is,
    /// with the usual extensions and substitutions.
    #[test]
    fn rooted_specifiers_resolve_to_their_own_file() {
        let mut files = Files::default();
        let importer = files.add("/app/src/main.ts", "");
        let globals = files.add("/lib/globals.ts", "");
        files.add("/app/src/lib/globals.ts", "");
        let settings = settings();
        let resolve = |specifier| Resolver { host: &files, settings: &settings }.resolve(importer.file, specifier, &[], &QueryContext::default());
        assert_eq!(resolve("/lib/globals.ts"), Known::Yes(Some(globals)));
        assert_eq!(resolve("/lib/globals"), Known::Yes(Some(globals)));
        assert_eq!(resolve("/lib/globals.js"), Known::Yes(Some(globals)));
    }

    #[test]
    fn ordered_substitution_candidates_choose_the_first_existing_file() {
        let mut files = Files::default();
        let importer = files.add("/app/main.ts", "");
        let preferred = files.add("/app/leaf.ts", "");
        files.add("/app/leaf.d.ts", "");
        let settings = settings();
        assert_eq!(Resolver { host: &files, settings: &settings }.resolve(importer.file, "./leaf.js", &[], &QueryContext::default()), Known::Yes(Some(preferred)));
    }

    #[test]
    fn package_conditions_keep_metadata_order_instead_of_sorting_keys() {
        let mut files = Files::default();
        let importer = files.add("/app/main.ts", "");
        files.add("/app/node_modules/pkg/package.json", r#"{"exports":{".":{"z-custom":"./custom.d.ts","a-custom":"./other.d.ts"}}}"#);
        let preferred = files.add("/app/node_modules/pkg/custom.d.ts", "");
        files.add("/app/node_modules/pkg/other.d.ts", "");
        let settings = settings();
        assert_eq!(Resolver { host: &files, settings: &settings }.resolve(importer.file, "pkg", &["z-custom", "a-custom"], &QueryContext::default()), Known::Yes(Some(preferred)));
    }

    #[test]
    fn an_explicit_null_export_does_not_fall_back_to_package_types() {
        let mut files = Files::default();
        let importer = files.add("/app/main.ts", "");
        files.add("/app/node_modules/pkg/package.json", r#"{"exports":{".":null},"types":"fallback.d.ts"}"#);
        files.add("/app/node_modules/pkg/fallback.d.ts", "");
        let settings = settings();
        assert_eq!(Resolver { host: &files, settings: &settings }.resolve(importer.file, "pkg", &[], &QueryContext::default()), Known::Yes(None));
    }

    #[test]
    fn duplicate_conditions_replace_values_without_changing_priority() {
        let mut files = Files::default();
        let importer = files.add("/app/main.ts", "");
        files.add("/app/node_modules/pkg/package.json", r#"{"exports":{".":{"z-custom":"./old.d.ts","a-custom":"./other.d.ts","z-custom":"./current.d.ts"}}}"#);
        files.add("/app/node_modules/pkg/old.d.ts", "");
        files.add("/app/node_modules/pkg/other.d.ts", "");
        let preferred = files.add("/app/node_modules/pkg/current.d.ts", "");
        let settings = settings();
        assert_eq!(Resolver { host: &files, settings: &settings }.resolve(importer.file, "pkg", &["z-custom", "a-custom"], &QueryContext::default()), Known::Yes(Some(preferred)));
    }

    fn configured() -> Settings {
        let mut settings = settings();
        settings.search = vec![Search::Relative, Search::Paths, Search::Base, Search::Packages];
        settings.config = Config {
            files: vec!["tsconfig.json".into()],
            extends: "extends".into(),
            options: "compilerOptions".into(),
            paths: "paths".into(),
            base: "baseUrl".into(),
            ..Config::default()
        };
        settings
    }

    #[test]
    fn inherited_base_is_relative_to_the_file_that_declared_it() {
        let mut files = Files::default();
        let importer = files.add("/app/main.ts", "");
        files.add("/app/tsconfig.json", r#"{"extends":"../base/tsconfig.json"}"#);
        files.add("/base/tsconfig.json", "{/* base */\"compilerOptions\":{\"baseUrl\":\"./src\",},}");
        let preferred = files.add("/base/src/leaf.ts", "");
        files.add("/app/src/leaf.ts", "");
        let settings = configured();
        assert_eq!(Resolver { host: &files, settings: &settings }.resolve(importer.file, "leaf", &[], &QueryContext::default()), Known::Yes(Some(preferred)));
    }

    #[test]
    fn a_package_named_base_config_is_found_in_node_modules_above_the_config() {
        let mut files = Files::default();
        let importer = files.add("/app/main.ts", "");
        files.add("/app/tsconfig.json", r#"{"extends":"@scope/types/tsconfig.base.json"}"#);
        files.add("/node_modules/@scope/types/tsconfig.base.json", r#"{"compilerOptions":{"baseUrl":"./src",},}"#);
        let preferred = files.add("/node_modules/@scope/types/src/leaf.ts", "");
        files.add("/app/leaf.ts", "");
        let settings = configured();
        assert_eq!(Resolver { host: &files, settings: &settings }.resolve(importer.file, "leaf", &[], &QueryContext::default()), Known::Yes(Some(preferred)));
    }

    #[test]
    fn overriding_base_relocates_inherited_path_targets_but_not_the_base_option() {
        let mut files = Files::default();
        let importer = files.add("/app/main.ts", "");
        files.add("/app/tsconfig.json", r#"{"extends":"../base/tsconfig.json","compilerOptions":{"baseUrl":"./child"}}"#);
        files.add("/base/tsconfig.json", r#"{"compilerOptions":{"baseUrl":"./src","paths":{"x":["leaf"]}}}"#);
        let preferred = files.add("/app/child/leaf.ts", "");
        files.add("/base/src/leaf.ts", "");
        let settings = configured();
        assert_eq!(Resolver { host: &files, settings: &settings }.resolve(importer.file, "x", &[], &QueryContext::default()), Known::Yes(Some(preferred)));
    }

    #[test]
    fn foreign_imports_keep_program_config_but_resolve_relative_to_their_source() {
        let mut files = Files::default();
        files.add("/app/main.ts", "");
        files.add("/app/tsconfig.json", r#"{"compilerOptions":{"baseUrl":"./src","paths":{"alias":["leaf"]}}}"#);
        let target = files.add("/app/src/leaf.ts", "");
        let importer = files.add("/foreign/main.ts", "");
        files.add("/foreign/tsconfig.json", r#"{"compilerOptions":{"baseUrl":"./wrong","paths":{"alias":["leaf"]}}}"#);
        files.add("/foreign/wrong/leaf.ts", "");
        let relative = files.add("/foreign/leaf.ts", "");
        let package = files.add("/foreign/node_modules/pkg/index.ts", "");
        let settings = configured();
        let resolver = Resolver { host: &files, settings: &settings };
        let question = QueryContext::default();
        assert_eq!(resolver.resolve(importer.file, "./leaf", &[], &question), Known::Yes(Some(relative)));
        assert_eq!(resolver.resolve(importer.file, "pkg", &[], &question), Known::Yes(Some(package)));
        assert_eq!(resolver.resolve(importer.file, "alias", &[], &question), Known::Yes(Some(target)));
        assert_eq!(resolver.resolve(importer.file, "leaf", &[], &question), Known::Yes(Some(target)));
    }
}
