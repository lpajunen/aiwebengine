use crate::source_view::SourceView;
use crate::transpiler;
use moka::sync::Cache;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Component, Path};
use std::sync::{Arc, OnceLock};
use tracing::debug;

pub const MAX_MODULE_SPECIFIER_LENGTH: usize = 255;

/// Cache of fully-prepared executable programs, keyed by root `script_uri`.
///
/// Building an asset-backed program is expensive: every import triggers a
/// blocking DB fetch of the asset plus a transform/transpile pass, and the
/// results are concatenated and transpiled again as one bundle. That whole
/// pipeline ran on every request because the downstream bytecode cache is
/// content-addressed and needs the produced source to compute its key.
///
/// This cache short-circuits the pipeline. It is validated by a hash of the
/// root module content (so edits to the root script self-heal even without an
/// explicit invalidation), and invalidated by [`invalidate`] on any change to
/// the script *or its assets* — see `repository::upsert_asset`/`delete_asset`
/// and the notification handlers, which are the only inputs the content hash
/// cannot see.
#[derive(Clone)]
struct CachedPrepared {
    root_hash: String,
    code: Arc<str>,
}

/// How many programs built from something other than the deployed files are
/// kept at once, across every script.
///
/// A check cleans up after itself, but a test run at a revision does not, and
/// each of those entries is a whole transpiled bundle. Without a ceiling the
/// map grows for as long as anyone keeps exercising versions — slowly, and
/// with nothing to make it stop.
const MAX_DERIVED_PROGRAMS: u64 = 64;

/// How many request-serving programs are kept at once.
///
/// One per script, so this is a ceiling on scripts rather than on builds. It
/// exists because "one entry per row in a table anyone can insert into" is not
/// a bound; a deployment reaching it is one where a rebuilt program costs a
/// bundle, not one where anything is wrong.
const MAX_LIVE_PROGRAMS: u64 = 4096;

static LIVE_PROGRAMS: OnceLock<Cache<String, CachedPrepared>> = OnceLock::new();
static DERIVED_PROGRAMS: OnceLock<Cache<String, CachedPrepared>> = OnceLock::new();

fn build_program_cache(name: &'static str, capacity: u64) -> Cache<String, CachedPrepared> {
    Cache::builder().name(name).max_capacity(capacity).build()
}

/// Programs that serve requests, keyed by the bare script URI.
fn live_programs() -> &'static Cache<String, CachedPrepared> {
    LIVE_PROGRAMS.get_or_init(|| build_program_cache("live-programs", MAX_LIVE_PROGRAMS))
}

/// Programs built from something other than the deployed files.
fn derived_programs() -> &'static Cache<String, CachedPrepared> {
    DERIVED_PROGRAMS.get_or_init(|| build_program_cache("derived-programs", MAX_DERIVED_PROGRAMS))
}

/// Which of the two program caches `key` belongs in.
///
/// The separation is what makes "a burst of checks must not cost a script the
/// program that serves it" structural rather than a policy inside one map's
/// eviction pass: two caches cannot evict across each other at all.
fn program_cache(key: &str) -> &'static Cache<String, CachedPrepared> {
    if key.contains('\u{1}') {
        derived_programs()
    } else {
        live_programs()
    }
}

/// Which of a script's independently built programs a cache entry holds.
///
/// A script has one program that serves requests and one that runs its test
/// modules. Sharing a cache slot would make every test run evict the
/// request-serving program — and the next request evict the test program —
/// so both rebuild from cold on every alternation. Test programs additionally
/// vary by *which* modules a run bundles, so their key carries the root hash
/// and one script can keep several cached at once.
#[derive(Clone, Copy)]
enum ProgramKind {
    Runtime,
    Test,
}

impl ProgramKind {
    fn cache_key(self, script_uri: &str, root_hash: &str, view: &SourceView) -> String {
        // The request-serving program keeps the bare URI as its key. It is the
        // hot path, it is the one entry every existing invalidation already
        // names directly, and it is the one that must not be evicted to make
        // room for a check.
        //
        // A pinned script's serving program is built from a revision rather
        // than the live rows and still belongs in that slot: it is what
        // answers requests. Nothing is ambiguous about sharing the key,
        // because the entry is validated by the root's hash — a pin change
        // brings a different root and the entry rebuilds.
        if matches!(self, ProgramKind::Runtime)
            && crate::deployments::serving_view(script_uri) == *view
        {
            return script_uri.to_string();
        }
        let kind = match self {
            ProgramKind::Runtime => "run",
            ProgramKind::Test => "test",
        };
        format!(
            "{}{}\u{1}{}\u{1}{}",
            derived_key_prefix(script_uri),
            kind,
            view.cache_key(),
            root_hash
        )
    }
}

/// Prefix shared by every cached program of `script_uri` other than the
/// request-serving one. The separator is a control character, which no script
/// URI contains, so one script's derived keys can never collide with another
/// script's key of any kind.
fn derived_key_prefix(script_uri: &str) -> String {
    format!("{}\u{1}", script_uri)
}

fn hash_root(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    hex::encode(hasher.finalize())
}

/// Cache of imported module sources, keyed by `(script_uri, logical_path)`.
///
/// Building a program fetches every imported module from the database one at a
/// time — 70+ blocking round trips for a script with a large `server/` tree —
/// and [`PREPARED_CACHE`] is dropped whenever *any* of those modules changes.
/// Without this, editing one asset costs a full re-read of all of them.
///
/// Only modules that are actually imported land here, so the cache holds about
/// as much as the bundles themselves; unimported assets (client bundles,
/// images) never enter it.
/// `(script_uri, logical_path)` identifying one script's imported module.
type ModuleKey = (String, String);

/// Ceiling on the module sources held at once, in bytes.
///
/// Only imported modules land here, so this tracks the size of the bundles
/// themselves rather than of the asset tree; the bound is what stops an engine
/// hosting many scripts from keeping every module any of them ever imported.
const MAX_MODULE_SOURCE_BYTES: u64 = 32 * 1024 * 1024;

static MODULE_SOURCE_CACHE: OnceLock<Cache<ModuleKey, Arc<ModuleSource>>> = OnceLock::new();

fn module_source_cache() -> &'static Cache<ModuleKey, Arc<ModuleSource>> {
    MODULE_SOURCE_CACHE.get_or_init(|| {
        Cache::builder()
            .name("module-sources")
            .max_capacity(MAX_MODULE_SOURCE_BYTES)
            .weigher(|_key: &ModuleKey, source: &Arc<ModuleSource>| {
                source.content.len().try_into().unwrap_or(u32::MAX)
            })
            .build()
    })
}

/// Drop the prepared program for `script_uri` *and* every module source cached
/// for it. Use when the change is unknown or wholesale — a deletion, or an
/// upsert that happened on another instance and reached us as a notification.
pub fn invalidate(script_uri: &str) {
    invalidate_program(script_uri);
    let sources = module_source_cache();
    for (key, _) in sources.iter() {
        if key.0 == script_uri {
            sources.invalidate(key.as_ref());
        }
    }
}

/// Drop only the prepared programs for `script_uri` — the request-serving one
/// and every cached test program — keeping its module sources. Use when the
/// root script changed but its assets did not.
pub fn invalidate_program(script_uri: &str) {
    live_programs().invalidate(script_uri);

    // Every derived program of this script goes too: its test programs, and
    // the ones built from a revision or a candidate. Those cannot have become
    // *wrong* — the content behind them is immutable — but they are the only
    // entries nothing else ever drops, and a script being edited is the moment
    // its accumulated builds stop being worth keeping.
    let derived = derived_key_prefix(script_uri);
    let programs = derived_programs();
    for (key, _) in programs.iter() {
        if key.starts_with(&derived) {
            programs.invalidate(key.as_str());
        }
    }
}

/// Drop the prepared program for `script_uri` and the one module source backed
/// by `asset_path`. Use when a single asset was written or deleted: the rebuild
/// then re-reads that module only.
pub fn invalidate_asset(script_uri: &str, asset_path: &str) {
    invalidate_program(script_uri);
    module_source_cache().invalidate(&(script_uri.to_string(), asset_path.to_string()));
}

/// Clear the prepared-program and module-source caches.
/// Key by key rather than `invalidate_all`, which is applied lazily against
/// the time it was called: an entry stored in the same instant would be
/// ambiguous, and every caller here expects the caches to be cold on return.
pub fn clear() {
    for cache in [live_programs(), derived_programs()] {
        for (key, _) in cache.iter() {
            cache.invalidate(key.as_str());
        }
    }
    let sources = module_source_cache();
    for (key, _) in sources.iter() {
        sources.invalidate(key.as_ref());
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModuleLoaderError {
    InvalidSpecifier(String),
    UnsupportedImport(String),
    /// An import chain that leads back to a module already being compiled.
    ///
    /// Separate from [`ModuleLoaderError::UnsupportedImport`] because it is the
    /// one bundling failure a solution developer's own toolchain cannot see:
    /// `tsc` resolves a cycle happily, and only the engine's linker rejects it.
    /// Callers that report diagnostics classify on this variant.
    CircularImport(String),
    Transpilation(String),
}

impl std::fmt::Display for ModuleLoaderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ModuleLoaderError::InvalidSpecifier(message)
            | ModuleLoaderError::UnsupportedImport(message)
            | ModuleLoaderError::CircularImport(message)
            | ModuleLoaderError::Transpilation(message) => write!(f, "{}", message),
        }
    }
}

impl std::error::Error for ModuleLoaderError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedExecutable {
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleSource {
    pub logical_path: String,
    pub content: String,
    pub mimetype: String,
}

pub fn prepare_executable_program(
    script_uri: &str,
    root_content: &str,
) -> Result<PreparedExecutable, ModuleLoaderError> {
    prepare_program(
        script_uri,
        root_content,
        ProgramKind::Runtime,
        &SourceView::Live,
    )
}

/// [`prepare_executable_program`] against a chosen view of the script's files.
///
/// The imports resolve through `view`, so a program can be built from a stored
/// revision, or from a candidate that has not been written anywhere, without
/// that content having to displace what is deployed.
pub fn prepare_executable_program_in(
    script_uri: &str,
    root_content: &str,
    view: &SourceView,
) -> Result<PreparedExecutable, ModuleLoaderError> {
    prepare_program(script_uri, root_content, ProgramKind::Runtime, view)
}

fn prepare_program(
    script_uri: &str,
    root_content: &str,
    kind: ProgramKind,
    view: &SourceView,
) -> Result<PreparedExecutable, ModuleLoaderError> {
    let root_hash = hash_root(root_content);
    let cache_key = kind.cache_key(script_uri, &root_hash, view);

    // Fast path: return the cached prepared program when the root content is
    // unchanged. Asset edits (which the hash cannot see) drop the entry via
    // `invalidate`, so a present entry with a matching hash is safe to serve.
    let cache = program_cache(&cache_key);
    if let Some(entry) = cache.get(&cache_key)
        && entry.root_hash == root_hash
    {
        debug!(uri = script_uri, "Prepared-program cache hit");
        return Ok(PreparedExecutable {
            code: entry.code.to_string(),
        });
    }

    debug!(uri = script_uri, "Prepared-program cache miss; bundling");
    let prepared = build_executable_program(script_uri, root_content, view)?;

    cache.insert(
        cache_key,
        CachedPrepared {
            root_hash,
            code: Arc::from(prepared.code.as_str()),
        },
    );

    Ok(prepared)
}

/// Bundle `test_modules` into one program that runs all of them when evaluated.
///
/// The modules are imported for their side effects: evaluating the program
/// executes each test file top to bottom, which is what registers its cases.
/// Callers pass paths from [`discover_test_modules`] — either all of them, for
/// one shared run, or one at a time when each file needs its own context. An
/// empty slice yields a program that does nothing, so report "no tests" from
/// the discovery result rather than from this.
pub fn prepare_test_program(
    script_uri: &str,
    test_modules: &[String],
) -> Result<PreparedExecutable, ModuleLoaderError> {
    prepare_test_program_in(script_uri, test_modules, &SourceView::Live)
}

/// [`prepare_test_program`] against a chosen view of the script's files, so a
/// revision's tests run against that revision's modules rather than against
/// whatever has been deployed since.
pub fn prepare_test_program_in(
    script_uri: &str,
    test_modules: &[String],
    view: &SourceView,
) -> Result<PreparedExecutable, ModuleLoaderError> {
    let root_path = root_module_path_in(script_uri, view)?;
    let root_content = build_test_root(&root_path, test_modules)?;
    prepare_program(script_uri, &root_content, ProgramKind::Test, view)
}

/// Synthesize the root module that imports every test module in turn.
fn build_test_root(root_path: &str, test_modules: &[String]) -> Result<String, ModuleLoaderError> {
    let mut root = String::new();

    for module_path in test_modules {
        let specifier = format!("./{}", module_path);
        // Resolve through the linker's own rules, so a path that cannot be
        // imported fails here — naming the offending module — instead of
        // producing a bundle that references a module the linker won't find.
        let resolved = normalize_asset_module_specifier(root_path, &specifier)?;
        if resolved != *module_path {
            return Err(ModuleLoaderError::InvalidSpecifier(format!(
                "Test module '{}' resolves to a different module ('{}')",
                module_path, resolved
            )));
        }
        root.push_str(&format!("import {:?};\n", specifier));
    }

    Ok(root)
}

/// Logical paths of the test modules owned by `script_uri`, in a stable order.
///
/// Order is alphabetical so a run reports its cases the same way twice, and so
/// a bundle of the same files hits the prepared-program cache.
pub fn discover_test_modules(script_uri: &str) -> Vec<String> {
    discover_test_modules_in(script_uri, &SourceView::Live)
}

/// [`discover_test_modules`] against a chosen view. A revision's test files
/// are the ones it contained — a test added since is not one of them, and a
/// test deleted since still is.
pub fn discover_test_modules_in(script_uri: &str, view: &SourceView) -> Vec<String> {
    let mut paths: Vec<String> = view
        .list_paths(script_uri)
        .into_iter()
        .filter(|path| is_test_module(path))
        .collect();
    paths.sort();
    paths
}

/// A test module is any asset named `*.test.<ext>` for an extension the bundler
/// compiles. The suffix, rather than a reserved `tests/` directory, so tests can
/// sit next to the code they cover and no existing asset folder becomes magic.
fn is_test_module(logical_path: &str) -> bool {
    matches!(
        logical_path.rsplit_once('.'),
        Some((stem, "js" | "ts" | "jsx" | "tsx")) if stem.ends_with(".test")
    )
}

fn build_executable_program(
    script_uri: &str,
    root_content: &str,
    view: &SourceView,
) -> Result<PreparedExecutable, ModuleLoaderError> {
    if contains_dynamic_import(root_content) {
        return Err(ModuleLoaderError::UnsupportedImport(
            "Dynamic import() is not supported. Use a static import at the top of the file, \
             e.g. `import { name } from \"./lib/name.ts\"`."
                .to_string(),
        ));
    }

    let root_path = root_module_path_in(script_uri, view)?;
    let mut linker = ModuleLinker::new(script_uri, view);
    let root_code = linker.compile_root_module(&root_path, root_content)?;

    if linker.module_order.is_empty() {
        return Ok(PreparedExecutable { code: root_code });
    }

    let mut bundled = String::from("const __asset_module_factories__ = Object.create(null);\n");
    bundled.push_str("const __asset_module_cache__ = Object.create(null);\n");
    bundled.push_str(
        "function __asset_module_define__(path, factory) { __asset_module_factories__[path] = factory; }\n",
    );
    bundled.push_str("function __asset_module_require__(path) {\n");
    bundled.push_str(
        "  if (__asset_module_cache__[path]) { return __asset_module_cache__[path].exports; }\n",
    );
    bundled.push_str("  const factory = __asset_module_factories__[path];\n");
    bundled.push_str("  if (!factory) { throw new Error(`Unknown asset module: ${path}`); }\n");
    bundled.push_str("  const module = { exports: {} };\n");
    bundled.push_str("  __asset_module_cache__[path] = module;\n");
    bundled.push_str("  factory(module.exports, module);\n");
    bundled.push_str("  return module.exports;\n");
    bundled.push_str("}\n");

    for module_path in &linker.module_order {
        let module_code = linker.compiled_modules.get(module_path).ok_or_else(|| {
            ModuleLoaderError::InvalidSpecifier(format!(
                "Compiled module '{}' was missing from the module cache",
                module_path
            ))
        })?;
        bundled.push_str(&format!(
            "__asset_module_define__({:?}, function(exports, module) {{\n{}\n}});\n",
            module_path, module_code
        ));
    }

    bundled.push_str(&root_code);

    // Keyed by the root's file name rather than by the script URI. Both spell
    // the same extension today, and the tree is the one that means it: the
    // URI's extension is a fact about an identifier, while `main.ts` is a
    // statement about what the file contains.
    let code = transpiler::transpile_if_needed(&root_path, &bundled).map_err(|error| {
        ModuleLoaderError::Transpilation(format!(
            "Failed transpiling bundled asset-backed program for '{}': {}",
            script_uri, error
        ))
    })?;

    Ok(PreparedExecutable { code })
}

struct ModuleLinker<'a> {
    root_script_uri: &'a str,
    /// Where this build reads imported modules from.
    view: &'a SourceView,
    compiled_modules: HashMap<String, String>,
    module_order: Vec<String>,
    /// The chain of modules currently being compiled, outermost first.
    ///
    /// A stack rather than a set: membership is what detects a cycle, but the
    /// *order* is what lets the error name the whole chain
    /// (`a.ts -> b.ts -> a.ts`) instead of only the module the cycle closed on.
    /// Chains are short — the depth of one import path — so the linear
    /// membership scan costs less than maintaining a second index.
    visiting: Vec<String>,
}

impl<'a> ModuleLinker<'a> {
    fn new(root_script_uri: &'a str, view: &'a SourceView) -> Self {
        Self {
            root_script_uri,
            view,
            compiled_modules: HashMap::new(),
            module_order: Vec::new(),
            visiting: Vec::new(),
        }
    }

    fn compile_root_module(
        &mut self,
        root_path: &str,
        root_content: &str,
    ) -> Result<String, ModuleLoaderError> {
        let transformed = transform_module_source(root_content, root_path, true)?;
        // The root belongs on the stack for the same reason every other module
        // does. Without it, a dependency importing the root back is not seen as
        // a cycle here: the root is not in `compiled_modules` either, so it gets
        // fetched and compiled a second time as if it were an ordinary asset,
        // and the cycle is only reported one level deeper, naming the wrong
        // module.
        self.visiting.push(root_path.to_string());
        let resolved = self.resolve_dependencies(root_path, &transformed);
        self.visiting.pop();
        resolved?;

        transpiler::transpile_if_needed(root_path, &transformed.code).map_err(|error| {
            ModuleLoaderError::Transpilation(format!(
                "Failed transpiling root module '{}': {}",
                root_path, error
            ))
        })
    }

    fn compile_dependency_module(
        &mut self,
        module_path: &str,
        module_source: &ModuleSource,
    ) -> Result<(), ModuleLoaderError> {
        if self.compiled_modules.contains_key(module_path) {
            return Ok(());
        }

        self.visiting.push(module_path.to_string());
        // A data module is content, not source: nothing in it is transformed
        // and nothing in it is resolved as an import. Only code reaches the
        // linker's rewriting at all.
        let compiled = match module_kind(module_path) {
            ModuleKind::Json => transform_json_module(&module_source.content, module_path),
            ModuleKind::Text => Ok(transform_text_module(&module_source.content)),
            ModuleKind::Code => {
                let transformed =
                    match transform_module_source(&module_source.content, module_path, false) {
                        Ok(transformed) => transformed,
                        Err(error) => {
                            self.visiting.pop();
                            return Err(error);
                        }
                    };
                if let Err(error) = self.resolve_dependencies(module_path, &transformed) {
                    self.visiting.pop();
                    return Err(error);
                }

                transpiler::transpile_if_needed(module_path, &transformed.code)
                    .map_err(|error| {
                        ModuleLoaderError::Transpilation(format!(
                            "Failed transpiling asset module '{}': {}\nTransformed module source:\n{}",
                            module_path, error, transformed.code
                        ))
                    })
                    .map(|transpiled| {
                        if transformed.export_footer.is_empty() {
                            transpiled
                        } else {
                            format!("{}\n{}", transpiled, transformed.export_footer.join("\n"))
                        }
                    })
            }
        };
        let compiled = match compiled {
            Ok(compiled) => compiled,
            Err(error) => {
                self.visiting.pop();
                return Err(error);
            }
        };

        self.visiting.pop();
        self.compiled_modules
            .insert(module_path.to_string(), compiled);
        self.module_order.push(module_path.to_string());
        Ok(())
    }

    fn resolve_dependencies(
        &mut self,
        importer_path: &str,
        transformed: &TransformedModule,
    ) -> Result<(), ModuleLoaderError> {
        for dependency in &transformed.dependencies {
            if self.compiled_modules.contains_key(dependency) {
                continue;
            }

            // Before the fetch, not after: a module already on the stack has no
            // asset to load in the cycle-through-the-root case, so loading first
            // would report "asset not found" for what is really a cycle.
            if let Some(chain) = self.cycle_through(dependency) {
                return Err(ModuleLoaderError::CircularImport(chain));
            }

            let asset_source = load_owned_asset_module_by_path(
                self.root_script_uri,
                dependency,
                dependency,
                importer_path,
                self.view,
            )?;
            self.compile_dependency_module(dependency, &asset_source)?;
        }

        Ok(())
    }

    /// The import chain that closes on `dependency`, or `None` when importing
    /// it opens no cycle.
    ///
    /// Rendered from the point the cycle starts, so the message shows the loop
    /// itself rather than the whole path from the root:
    /// `server/a.ts -> server/b.ts -> server/a.ts`.
    fn cycle_through(&self, dependency: &str) -> Option<String> {
        let start = self.visiting.iter().position(|path| path == dependency)?;
        let mut chain: Vec<&str> = self.visiting[start..].iter().map(String::as_str).collect();
        chain.push(dependency);
        Some(format!(
            "Circular asset-backed module import: {}",
            chain.join(" -> ")
        ))
    }
}

#[derive(Debug, Clone)]
struct TransformedModule {
    code: String,
    dependencies: Vec<String>,
    export_footer: Vec<String>,
}

struct StaticImportPatterns {
    /// `import type { A } from "…"`, `import type A from "…"` and
    /// `import type * as A from "…"`: types only, erased with nothing loaded,
    /// as TypeScript erases them.
    type_only: Regex,
    default_and_named: Regex,
    named: Regex,
    default: Regex,
    side_effect: Regex,
}

impl StaticImportPatterns {
    fn new() -> Self {
        Self {
            type_only: Regex::new(
                r#"^\s*import\s+type\s+(?:\{[^}]*\}|\*\s+as\s+[A-Za-z_$][\w$]*|[A-Za-z_$][\w$]*)\s+from\s+['\"][^'\"]+['\"]\s*;?\s*$"#,
            )
            .expect("type-only import regex should compile"),
            default_and_named: Regex::new(
                r#"^\s*import\s+([A-Za-z_$][\w$]*)\s*,\s*\{([^}]*)\}\s+from\s+['\"]([^'\"]+)['\"]\s*;?\s*$"#,
            )
            .expect("default and named import regex should compile"),
            named: Regex::new(r#"^\s*import\s+\{([^}]*)\}\s+from\s+['\"]([^'\"]+)['\"]\s*;?\s*$"#)
                .expect("named import regex should compile"),
            default: Regex::new(r#"^\s*import\s+([A-Za-z_$][\w$]*)\s+from\s+['\"]([^'\"]+)['\"]\s*;?\s*$"#)
                .expect("default import regex should compile"),
            side_effect: Regex::new(r#"^\s*import\s+['\"]([^'\"]+)['\"]\s*;?\s*$"#)
                .expect("side effect import regex should compile"),
        }
    }
}

fn transform_module_source(
    source: &str,
    importer_path: &str,
    is_root: bool,
) -> Result<TransformedModule, ModuleLoaderError> {
    if contains_dynamic_import(source) {
        return Err(ModuleLoaderError::UnsupportedImport(
            "Dynamic import() is not supported. Use a static import at the top of the file, \
             e.g. `import { name } from \"./lib/name.ts\"`."
                .to_string(),
        ));
    }

    let import_patterns = StaticImportPatterns::new();

    let mut generated_imports = Vec::new();
    let mut kept_lines = Vec::new();
    let mut dependencies = Vec::new();
    let mut pending_import: Option<String> = None;

    for line in source.lines() {
        if let Some(statement) = pending_import.as_mut() {
            statement.push('\n');
            statement.push_str(line);

            if try_rewrite_import_statement(
                statement,
                importer_path,
                &import_patterns,
                &mut generated_imports,
                &mut dependencies,
            )? {
                pending_import = None;
            } else if line.trim_end().ends_with(';') {
                kept_lines.extend(statement.lines().map(str::to_string));
                pending_import = None;
            }
            continue;
        }

        if try_rewrite_import_statement(
            line,
            importer_path,
            &import_patterns,
            &mut generated_imports,
            &mut dependencies,
        )? {
            continue;
        }

        if line.trim_start().starts_with("import ") {
            pending_import = Some(line.to_string());
            continue;
        }

        kept_lines.push(line.to_string());
    }

    if let Some(statement) = pending_import
        && !try_rewrite_import_statement(
            &statement,
            importer_path,
            &import_patterns,
            &mut generated_imports,
            &mut dependencies,
        )?
    {
        kept_lines.extend(statement.lines().map(str::to_string));
    }

    let mut body = kept_lines.join("\n");
    if is_root && contains_static_export(&body) {
        return Err(ModuleLoaderError::UnsupportedImport(
            "The entrypoint (main.*) cannot use export syntax. Remove `export`: handlers are \
             top-level functions named by string in registerRoute / registerTool, and `init` \
             needs no export. Code other files import belongs in a module such as lib/name.ts."
                .to_string(),
        ));
    }

    let mut export_footer = Vec::new();
    if !is_root {
        body = rewrite_exports(&body, &mut export_footer)?;
    }

    let code = if generated_imports.is_empty() {
        body
    } else if body.trim().is_empty() {
        generated_imports.join("\n")
    } else {
        format!("{}\n{}", generated_imports.join("\n"), body)
    };

    Ok(TransformedModule {
        code,
        dependencies,
        export_footer,
    })
}

fn try_rewrite_import_statement(
    statement: &str,
    importer_path: &str,
    import_patterns: &StaticImportPatterns,
    generated_imports: &mut Vec<String>,
    dependencies: &mut Vec<String>,
) -> Result<bool, ModuleLoaderError> {
    if import_patterns.type_only.is_match(statement) {
        return Ok(true);
    }

    if let Some(captures) = import_patterns.default_and_named.captures(statement) {
        let default_binding = captures.get(1).expect("default binding capture").as_str();
        let named_bindings = captures.get(2).expect("named binding capture").as_str();
        let specifier = captures.get(3).expect("specifier capture").as_str();
        let resolved = normalize_asset_module_specifier(importer_path, specifier)?;
        dependencies.push(resolved.clone());
        let temp_binding = format!("__asset_module_{}", generated_imports.len());
        generated_imports.push(format!(
            "const {} = __asset_module_require__({:?});",
            temp_binding, resolved
        ));
        generated_imports.push(format!(
            "const {} = {}.default;",
            default_binding, temp_binding
        ));
        generated_imports.push(render_named_binding_assignment(
            &temp_binding,
            named_bindings,
        )?);
        return Ok(true);
    }

    if let Some(captures) = import_patterns.named.captures(statement) {
        let named_bindings = captures.get(1).expect("named binding capture").as_str();
        let specifier = captures.get(2).expect("specifier capture").as_str();
        let resolved = normalize_asset_module_specifier(importer_path, specifier)?;
        dependencies.push(resolved.clone());
        generated_imports.push(render_named_binding_assignment(
            &format!("__asset_module_require__({:?})", resolved),
            named_bindings,
        )?);
        return Ok(true);
    }

    if let Some(captures) = import_patterns.default.captures(statement) {
        let default_binding = captures.get(1).expect("default binding capture").as_str();
        let specifier = captures.get(2).expect("specifier capture").as_str();
        let resolved = normalize_asset_module_specifier(importer_path, specifier)?;
        dependencies.push(resolved.clone());
        generated_imports.push(format!(
            "const {} = __asset_module_require__({:?}).default;",
            default_binding, resolved
        ));
        return Ok(true);
    }

    if let Some(captures) = import_patterns.side_effect.captures(statement) {
        let specifier = captures.get(1).expect("specifier capture").as_str();
        let resolved = normalize_asset_module_specifier(importer_path, specifier)?;
        dependencies.push(resolved.clone());
        generated_imports.push(format!("__asset_module_require__({:?});", resolved));
        return Ok(true);
    }

    Ok(false)
}

fn render_named_binding_assignment(
    source_expr: &str,
    named_bindings: &str,
) -> Result<String, ModuleLoaderError> {
    let mut bindings = Vec::new();
    let mut type_only = false;
    for binding in named_bindings.split(',') {
        let trimmed = binding.trim();
        if trimmed.is_empty() {
            continue;
        }
        // `import { type Name }` names a type, which the transpiler erases;
        // there is no value to bind.
        if is_inline_type_specifier(trimmed) {
            type_only = true;
            continue;
        }

        let mut parts = trimmed.split(" as ").map(str::trim);
        let exported = parts.next().unwrap_or_default();
        let local = parts.next().unwrap_or(exported);
        if exported.is_empty() || local.is_empty() {
            return Err(ModuleLoaderError::InvalidSpecifier(format!(
                "Unsupported named import binding '{}'. Write `import {{ name }} from \"./file.ts\"` \
                 or `import {{ name as other }} from \"./file.ts\"`",
                trimmed
            )));
        }
        if exported == local {
            bindings.push(exported.to_string());
        } else {
            bindings.push(format!("{}: {}", exported, local));
        }
    }

    if bindings.is_empty() {
        if type_only {
            // Only types: the module is still a dependency, so it still loads.
            return Ok(format!("{};", source_expr));
        }
        return Err(ModuleLoaderError::InvalidSpecifier(
            "Named import list cannot be empty".to_string(),
        ));
    }

    Ok(format!(
        "const {{ {} }} = {};",
        bindings.join(", "),
        source_expr
    ))
}

/// Whether one specifier of a named import is `type Name` (or
/// `type Name as Other`) rather than a value.
///
/// `type` alone, and `type as other`, import a value that happens to be called
/// `type`; what tells them apart is how many words follow.
fn is_inline_type_specifier(specifier: &str) -> bool {
    let Some(rest) = specifier.strip_prefix("type") else {
        return false;
    };
    rest.starts_with(char::is_whitespace) && matches!(rest.split_whitespace().count(), 1 | 3)
}

fn rewrite_exports(
    source: &str,
    export_footer: &mut Vec<String>,
) -> Result<String, ModuleLoaderError> {
    let mut rewritten = source.to_string();

    if rewritten.contains("export default") {
        return Err(ModuleLoaderError::UnsupportedImport(
            "Default exports are only supported for JSON asset modules. Use a named export: \
             `export function name() {}` and `import { name } from \"./file.ts\"`."
                .to_string(),
        ));
    }

    let export_function = Regex::new(r"(?m)^(\s*)export\s+function\s+([A-Za-z_$][\w$]*)")
        .expect("export function regex should compile");
    for capture in export_function.captures_iter(source) {
        export_footer.push(format!(
            "exports.{0} = {0};",
            capture.get(2).expect("function export name").as_str()
        ));
    }
    rewritten = export_function
        .replace_all(&rewritten, "${1}function ${2}")
        .to_string();

    let export_binding =
        Regex::new(r"(?m)^(\s*)export\s+(const|let|var|class)\s+([A-Za-z_$][\w$]*)")
            .expect("export binding regex should compile");
    for capture in export_binding.captures_iter(source) {
        export_footer.push(format!(
            "exports.{0} = {0};",
            capture.get(3).expect("binding export name").as_str()
        ));
    }
    rewritten = export_binding
        .replace_all(&rewritten, "${1}${2} ${3}")
        .to_string();

    // `export type { A, B }` and `export type { A } from "…"` name types
    // only: nothing exists at runtime to export, so the statement goes. Before
    // the rule below, which would otherwise leave `type { A };` behind.
    // The line breaks inside a list written over several lines stay, so the
    // lines after it keep their numbers in an error.
    let export_type_list = Regex::new(
        r#"(?m)^[ \t]*export[ \t]+type[ \t]*\{[^}]*\}[ \t]*(?:from[ \t]+['"][^'"]+['"])?[ \t]*;?[ \t]*$"#,
    )
    .expect("export type list regex should compile");
    rewritten = export_type_list
        .replace_all(&rewritten, |found: &regex::Captures| {
            "\n".repeat(found[0].matches('\n').count())
        })
        .to_string();

    let export_type = Regex::new(r"(?m)^(\s*)export\s+type\s+([A-Za-z_$])")
        .expect("export type regex should compile");
    rewritten = export_type
        .replace_all(&rewritten, "${1}type ${2}")
        .to_string();

    let export_interface = Regex::new(r"(?m)^(\s*)export\s+interface\s+")
        .expect("export interface regex should compile");
    rewritten = export_interface
        .replace_all(&rewritten, "${1}interface ")
        .to_string();

    let export_list = Regex::new(r"(?m)^\s*export\s*\{([^}]*)\}\s*;?\s*$")
        .expect("export list regex should compile");
    for capture in export_list.captures_iter(source) {
        let list = capture.get(1).expect("export list capture").as_str();
        for binding in list.split(',') {
            let trimmed = binding.trim();
            // `export { type A }` names a type, which has no runtime value.
            if trimmed.is_empty() || is_inline_type_specifier(trimmed) {
                continue;
            }
            let mut parts = trimmed.split(" as ").map(str::trim);
            let local = parts.next().unwrap_or_default();
            let exported = parts.next().unwrap_or(local);
            export_footer.push(format!("exports.{exported} = {local};"));
        }
    }
    rewritten = export_list.replace_all(&rewritten, "").to_string();

    Ok(rewritten)
}

/// What a module's source is, which decides how it becomes JavaScript.
///
/// The distinction is not cosmetic. A data module's bytes are *content*, so
/// nothing in them may be read as source — and that is what the previous
/// arrangement got wrong for JSON: every module went through
/// `transform_module_source` and `resolve_dependencies` first, and only then
/// was a `.json` file's transformed form thrown away. A string inside the
/// JSON that happened to read like an import was therefore resolved as one,
/// against a module that need not exist. Harmless in practice for JSON and
/// not harmless at all for Markdown, whose whole job is to contain code
/// examples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModuleKind {
    /// Transformed, its imports resolved, transpiled.
    Code,
    /// Parsed, and its value becomes the default export.
    Json,
    /// The file's text becomes the default export, verbatim.
    Text,
}

fn module_kind(logical_path: &str) -> ModuleKind {
    match logical_path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("json") => ModuleKind::Json,
        Some("md" | "txt") => ModuleKind::Text,
        _ => ModuleKind::Code,
    }
}

fn transform_json_module(content: &str, module_path: &str) -> Result<String, ModuleLoaderError> {
    let parsed: serde_json::Value = serde_json::from_str(content).map_err(|error| {
        ModuleLoaderError::InvalidSpecifier(format!(
            "JSON module '{}' is invalid: {}",
            module_path, error
        ))
    })?;

    Ok(format!("exports.default = {};", parsed))
}

/// A text file as a module exporting its own content.
///
/// `import policy from "./skills/refund.md"` in place of
/// `files.read("skills/refund.md")`. The import resolves at link
/// time, is cached in the prepared program, is dropped when the file is
/// written, is part of the revision's pinned content and is visible to `tsc`;
/// the fetch is a database read on every call that returns a string through
/// the JSON-in-a-string idiom. For content that does not change without a
/// redeploy — a system prompt, a skill definition, a few-shot example — the
/// import is strictly better, and people reached for `fetchAsset` only
/// because it was the one that was obviously *for* files.
///
/// Escaped by the JSON serializer rather than by hand: a prompt is exactly
/// the kind of text that contains quotes, backslashes, newlines and the odd
/// `</script>`, and a string literal assembled by hand gets one of those
/// wrong eventually.
fn transform_text_module(content: &str) -> String {
    format!(
        "exports.default = {};",
        serde_json::Value::String(content.to_string())
    )
}

/// The names a script's root module may have, in the order a tree holding
/// more than one of them is resolved.
///
/// The root is a file of the tree like any other, so it needs a name the tree
/// can carry. `main.*` is the name a repository already gives it — `git_sync`
/// has inferred a script from exactly these four file names since it shipped
/// — so a pulled repository and what the engine stores agree rather than
/// being translated between.
///
/// Four rather than every extension the bundler reads: the extension is
/// load-bearing only insofar as [`crate::transpiler::needs_transpilation`]
/// reads it, and that is true of `.ts`, `.tsx` and `.jsx` alone. A `main.mjs`
/// would be a fifth spelling of `main.js`.
pub const ROOT_MODULE_NAMES: [&str; 4] = ["main.ts", "main.js", "main.tsx", "main.jsx"];

/// Whether `path` is one of the names a root module may have.
pub fn is_root_module_name(path: &str) -> bool {
    ROOT_MODULE_NAMES.contains(&path)
}

/// The root module's name for a script that has no files yet.
///
/// Carried over from the script URI's last segment, which is the only thing
/// the URI was ever load-bearing for. A script created as `.../shop.ts` gets a
/// `main.ts`, so its source is transpiled as the caller wrote it. Everything
/// else is `main.js`, which is what those scripts already were.
pub fn default_root_module_name(script_uri: &str) -> &'static str {
    let extension = script_uri
        .rsplit('/')
        .next()
        .and_then(|segment| segment.rsplit_once('.'))
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "ts" => "main.ts",
        "tsx" => "main.tsx",
        "jsx" => "main.jsx",
        _ => "main.js",
    }
}

/// Which of the script's files is its root module, under `view`.
///
/// Read from the tree rather than derived from the identifier, because the
/// tree is where the answer now lives: renaming `main.ts` to `main.js` is how
/// a solution developer says the root is no longer TypeScript, and a rule that
/// went on consulting the URI would ignore them.
///
/// A tree holding none of the names has not been written yet — the create path
/// reaches here before the first file exists — so the derived default answers,
/// which is the name that write is about to use.
pub fn root_module_path_in(
    script_uri: &str,
    view: &SourceView,
) -> Result<String, ModuleLoaderError> {
    Ok(view
        .root_path(script_uri)
        .unwrap_or_else(|| default_root_module_name(script_uri).to_string()))
}

pub fn load_owned_asset_module(
    root_script_uri: &str,
    importer_path: &str,
    specifier: &str,
) -> Result<ModuleSource, ModuleLoaderError> {
    load_owned_asset_module_in(root_script_uri, importer_path, specifier, &SourceView::Live)
}

/// [`load_owned_asset_module`] against a chosen view of the script's files.
pub fn load_owned_asset_module_in(
    root_script_uri: &str,
    importer_path: &str,
    specifier: &str,
    view: &SourceView,
) -> Result<ModuleSource, ModuleLoaderError> {
    let logical_path = normalize_asset_module_specifier(importer_path, specifier)?;
    load_owned_asset_module_by_path(
        root_script_uri,
        &logical_path,
        specifier,
        importer_path,
        view,
    )
    .map(|source| (*source).clone())
}

fn load_owned_asset_module_by_path(
    root_script_uri: &str,
    logical_path: &str,
    original_specifier: &str,
    importer_path: &str,
    view: &SourceView,
) -> Result<Arc<ModuleSource>, ModuleLoaderError> {
    // Only the live view is cached here. Every other view is read for a check
    // or a test run rather than to serve requests, and caching those would
    // grow a map that nothing invalidates — a revision's content cannot
    // change, so an entry for it would never be evicted and never be wrong,
    // only permanent. The prepared-program cache still keeps a repeated build
    // of the same revision from re-reading anything.
    let cache_key = (root_script_uri.to_string(), logical_path.to_string());
    if view.is_live()
        && let Some(source) = module_source_cache().get(&cache_key)
    {
        return Ok(source);
    }

    let file = view.fetch(root_script_uri, logical_path).ok_or_else(|| {
        ModuleLoaderError::InvalidSpecifier(format!(
            "Module '{}' imported from '{}' was not found in assets for '{}'. The specifier is \
             relative to the importing file and must include the extension (`./lib/name.ts`); \
             create the file or correct the path",
            original_specifier, importer_path, root_script_uri
        ))
    })?;

    if !is_supported_module_asset(logical_path, &file.mimetype) {
        return Err(ModuleLoaderError::InvalidSpecifier(format!(
            "Module '{}' has unsupported asset type '{}'",
            logical_path, file.mimetype
        )));
    }

    let content = String::from_utf8(file.content).map_err(|_| {
        ModuleLoaderError::InvalidSpecifier(format!(
            "Module '{}' must be valid UTF-8 text content",
            logical_path
        ))
    })?;

    let source = Arc::new(ModuleSource {
        logical_path: logical_path.to_string(),
        content,
        mimetype: file.mimetype,
    });

    if view.is_live() {
        module_source_cache().insert(cache_key, Arc::clone(&source));
    }

    Ok(source)
}

pub fn normalize_asset_module_specifier(
    importer_path: &str,
    specifier: &str,
) -> Result<String, ModuleLoaderError> {
    if specifier.is_empty() {
        return Err(ModuleLoaderError::InvalidSpecifier(
            "Module specifier cannot be empty".to_string(),
        ));
    }

    if specifier.len() > MAX_MODULE_SPECIFIER_LENGTH {
        return Err(ModuleLoaderError::InvalidSpecifier(format!(
            "Module specifier too long (max {} characters)",
            MAX_MODULE_SPECIFIER_LENGTH
        )));
    }

    if specifier.contains('\\') {
        return Err(ModuleLoaderError::InvalidSpecifier(
            "Module specifier cannot contain backslashes".to_string(),
        ));
    }

    if specifier.starts_with('/') {
        return Err(ModuleLoaderError::InvalidSpecifier(
            "Module specifier must be relative".to_string(),
        ));
    }

    if !specifier.starts_with("./") && !specifier.starts_with("../") {
        if is_root_asset_specifier(specifier) {
            return normalize_relative_path(Path::new(specifier));
        }

        return Err(ModuleLoaderError::InvalidSpecifier(
            unusable_specifier_message(importer_path, specifier),
        ));
    }

    let importer_dir = Path::new(importer_path)
        .parent()
        .unwrap_or_else(|| Path::new(""));
    let candidate = importer_dir.join(specifier);
    let normalized = normalize_relative_path(&candidate)?;

    if normalized.is_empty() {
        return Err(ModuleLoaderError::InvalidSpecifier(
            "Module specifier resolved to an empty path".to_string(),
        ));
    }

    Ok(normalized)
}

/// What to tell an author whose import cannot be resolved: which import, in
/// which file, and what to write instead.
///
/// A bare file name (`testing.ts`) is the usual slip and the fix is to say it is
/// relative; a package name or a URL cannot be fixed that way, and the message
/// says so rather than letting the author keep guessing at spellings.
fn unusable_specifier_message(importer_path: &str, specifier: &str) -> String {
    let file_like = [".ts", ".tsx", ".js", ".jsx", ".json", ".md", ".txt"]
        .iter()
        .any(|extension| specifier.ends_with(extension))
        && !specifier.contains(':')
        && !specifier.starts_with("//");
    if file_like {
        format!(
            "Import '{specifier}' in '{importer_path}' must start with './' or '../'. \
             For a file beside it, write './{specifier}'; for a file elsewhere in the script, \
             give its path from the script's root, like 'lib/{specifier}'."
        )
    } else {
        format!(
            "Import '{specifier}' in '{importer_path}' cannot be loaded: packages and URLs are \
             not available. Import a file of this script by a relative path such as \
             './name.ts', or write the code in the script."
        )
    }
}

fn is_root_asset_specifier(specifier: &str) -> bool {
    specifier.contains('/')
        && !specifier.starts_with('@')
        && !specifier.contains(":")
        && !specifier.starts_with("//")
}

fn normalize_relative_path(path: &Path) -> Result<String, ModuleLoaderError> {
    let mut normalized_parts = Vec::new();

    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => normalized_parts.push(part.to_string_lossy().to_string()),
            Component::ParentDir => {
                if normalized_parts.pop().is_none() {
                    return Err(ModuleLoaderError::InvalidSpecifier(
                        "Module specifier escapes the owning script assets".to_string(),
                    ));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(ModuleLoaderError::InvalidSpecifier(
                    "Module specifier must stay within relative asset paths".to_string(),
                ));
            }
        }
    }

    Ok(normalized_parts.join("/"))
}

fn is_supported_module_asset(logical_path: &str, mimetype: &str) -> bool {
    logical_path.ends_with(".js")
        || logical_path.ends_with(".ts")
        || logical_path.ends_with(".jsx")
        || logical_path.ends_with(".tsx")
        || logical_path.ends_with(".json")
        || logical_path.ends_with(".md")
        || logical_path.ends_with(".txt")
        || matches!(
            mimetype,
            "text/javascript"
                | "application/javascript"
                | "text/plain"
                | "application/json"
                | "text/markdown"
        )
}

fn contains_dynamic_import(source: &str) -> bool {
    source.contains("import(")
}

/// A snippet rewritten so it can run against a script's prepared program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedSnippet {
    /// The snippet with its imports rewritten into `__asset_module_require__`
    /// calls. Evaluating this in a context that already holds the script's
    /// program gives the snippet the same view of the module graph the script
    /// has.
    pub code: String,
    /// Logical paths the snippet imported, in source order, so the caller can
    /// say which one is missing before the runtime says only that one is.
    pub dependencies: Vec<String>,
}

/// Rewrite an ad hoc snippet's imports the way the linker rewrites a module's.
///
/// `/engine/eval_script` runs a snippet against a script's already-evaluated program.
/// The program was bundled, so its modules live in a factory table rather than
/// in the module system, and `import` in a snippet is a syntax error — the
/// snippet is evaluated as a script. Passing it through the same rewrite every
/// module gets means `import { x } from "./server/m.ts"` resolves by exactly
/// the engine's rules, against exactly the graph the script itself sees.
///
/// This reaches every module the entrypoint imports, transitively — which is
/// every module the running application uses. A module nothing reaches from the
/// entrypoint is not in the bundle, and the caller reports that from
/// [`PreparedSnippet::dependencies`] rather than leaving it to fail as an
/// unknown module at run time.
pub fn prepare_snippet(
    root_script_uri: &str,
    source: &str,
    view: &SourceView,
) -> Result<PreparedSnippet, ModuleLoaderError> {
    // The same view the program was bundled from, because the snippet's
    // imports have to resolve against the graph that program actually holds.
    let root_path = root_module_path_in(root_script_uri, view)?;
    let normalized = split_leading_imports(source);
    let transformed = transform_module_source(&normalized, &root_path, false)?;

    // A snippet has no module record to export into: `rewrite_exports` emits a
    // footer assigning to `module.exports`, which is not bound here. Say so
    // rather than letting it fail as an unbound identifier.
    if !transformed.export_footer.is_empty() || contains_static_export(&transformed.code) {
        return Err(ModuleLoaderError::UnsupportedImport(
            "A snippet cannot use export syntax - it is evaluated for its value, not imported"
                .to_string(),
        ));
    }

    // Anything still starting with `import` is a form the linker does not
    // rewrite anywhere: namespace imports (`import * as ns`) and side-effect
    // imports of a non-asset specifier. Left in place it becomes an opaque
    // syntax error, so name the forms that do work.
    if let Some(line) = transformed
        .code
        .lines()
        .find(|line| line.trim_start().starts_with("import "))
    {
        return Err(ModuleLoaderError::UnsupportedImport(format!(
            "Unsupported import in snippet: {}. Supported forms are \
             `import x from \"./m.ts\"`, `import {{ a, b }} from \"./m.ts\"`, \
             `import x, {{ a }} from \"./m.ts\"` and `import \"./m.ts\"`.",
            line.trim()
        )));
    }

    Ok(PreparedSnippet {
        // A block, so the snippet's declarations cannot collide with the
        // program's. The script's top level runs in the same realm, and the
        // linker turns its imports into top-level `const` bindings — so a
        // snippet importing the same name the entrypoint already imported,
        // which is the common case for anything worth poking at, would fail
        // with `redeclaration of 'x'` and nothing to act on. A block nests
        // inside the global lexical scope, where shadowing is legal, and a
        // block's completion value is still its last expression's, so the
        // caller gets the value it asked for.
        code: format!("{{\n{}\n}}", transformed.code),
        dependencies: transformed.dependencies,
    })
}

/// Put each leading `import` statement on a line of its own.
///
/// The import patterns are line-anchored, because in a module file an import
/// occupies its whole line. A snippet is typically one line — `import { total }
/// from "./basket.ts"; total(items)` is exactly what someone types into a
/// request body — and without this the import is not recognised, survives the
/// rewrite, and fails as a syntax error naming nothing useful.
fn split_leading_imports(source: &str) -> String {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        Regex::new(
            r#"^[ \t]*import\s+(?:[A-Za-z_$][\w$]*\s*,\s*)?(?:\{[^}]*\}|[A-Za-z_$][\w$]*)\s+from\s+['"][^'"]+['"]\s*;|^[ \t]*import\s+['"][^'"]+['"]\s*;"#,
        )
        .expect("leading import regex should compile")
    });

    let mut remaining = source;
    let mut out = String::with_capacity(source.len());

    loop {
        // Only leading whitespace may precede the next import; once real code
        // has started, an `import` is not a leading one and is left alone.
        let offset = remaining.len() - remaining.trim_start().len();
        let Some(found) = pattern.find(&remaining[offset..]) else {
            break;
        };
        let end = offset + found.end();
        out.push_str(&remaining[..end]);
        out.push('\n');
        remaining = &remaining[end..];
    }

    out.push_str(remaining);
    out
}

fn contains_static_export(source: &str) -> bool {
    source
        .lines()
        .any(|line| line.trim_start().starts_with("export "))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The snippet body inside the scope block `prepare_snippet` wraps it in.
    fn snippet_body(prepared: &PreparedSnippet) -> String {
        prepared
            .code
            .trim()
            .trim_start_matches('{')
            .trim_end_matches('}')
            .trim()
            .to_string()
    }

    #[test]
    fn a_snippet_import_on_its_own_line_is_rewritten() {
        let prepared = prepare_snippet(
            "https://example.com/app",
            "import { total } from \"./basket.ts\";\ntotal([])",
            &SourceView::Live,
        )
        .expect("a supported import should rewrite");
        assert!(
            prepared
                .code
                .contains("__asset_module_require__(\"basket.ts\")"),
            "{}",
            prepared.code
        );
        assert_eq!(prepared.dependencies, vec!["basket.ts".to_string()]);
        // The value the caller wants must stay the last expression.
        assert!(
            snippet_body(&prepared).ends_with("total([])"),
            "{}",
            prepared.code
        );
    }

    #[test]
    fn a_one_line_snippet_import_is_rewritten_too() {
        // The shape someone actually types into a request body.
        let prepared = prepare_snippet(
            "https://example.com/app",
            "import { total } from \"./basket.ts\"; total([{ cents: 1 }])",
            &SourceView::Live,
        )
        .expect("a one-line import should rewrite");
        assert!(
            prepared
                .code
                .contains("__asset_module_require__(\"basket.ts\")"),
            "{}",
            prepared.code
        );
        assert!(
            !prepared.code.contains("import "),
            "the import must not survive the rewrite: {}",
            prepared.code
        );
        assert!(
            snippet_body(&prepared).ends_with("total([{ cents: 1 }])"),
            "{}",
            prepared.code
        );
    }

    #[test]
    fn several_one_line_snippet_imports_are_split_apart() {
        let prepared = prepare_snippet(
            "https://example.com/app",
            "import a from \"./a.ts\"; import { b } from \"./b.ts\"; a(b)",
            &SourceView::Live,
        )
        .expect("both imports should rewrite");
        assert_eq!(
            prepared.dependencies,
            vec!["a.ts".to_string(), "b.ts".to_string()]
        );
        assert!(
            snippet_body(&prepared).ends_with("a(b)"),
            "{}",
            prepared.code
        );
    }

    #[test]
    fn an_import_after_real_code_is_left_alone() {
        // Not a leading import, so splitting it would change what the snippet
        // means. It fails as an unsupported form instead.
        let error = prepare_snippet(
            "https://example.com/app",
            "const x = 1;\nimport { b } from \"./b.ts\"; b(x)",
            &SourceView::Live,
        )
        .expect_err("an import after code is not a leading import");
        assert!(
            matches!(error, ModuleLoaderError::UnsupportedImport(_)),
            "{:?}",
            error
        );
    }

    #[test]
    fn a_snippet_without_imports_is_unchanged() {
        let prepared = prepare_snippet("https://example.com/app", "1 + 1", &SourceView::Live)
            .expect("a plain expression is a valid snippet");
        assert_eq!(snippet_body(&prepared), "1 + 1");
        assert!(prepared.dependencies.is_empty());
    }

    #[test]
    fn a_namespace_import_names_the_forms_that_work() {
        let error = prepare_snippet(
            "https://example.com/app",
            "import * as basket from \"./basket.ts\";\nbasket.total([])",
            &SourceView::Live,
        )
        .expect_err("namespace imports are not supported by the linker");
        let message = error.to_string();
        assert!(message.contains("import { a, b }"), "{}", message);
    }

    #[test]
    fn a_snippet_cannot_export() {
        let error = prepare_snippet(
            "https://example.com/app",
            "export const x = 1;",
            &SourceView::Live,
        )
        .expect_err("a snippet has no module record to export into");
        assert!(error.to_string().contains("export syntax"), "{}", error);
    }

    #[test]
    fn normalize_relative_specifier_in_same_folder() {
        let normalized = normalize_asset_module_specifier("server/main.ts", "./utils.ts")
            .expect("specifier should normalize");
        assert_eq!(normalized, "server/utils.ts");
    }

    #[test]
    fn default_root_module_name_carries_the_uri_extension() {
        assert_eq!(
            default_root_module_name("https://example.com/apps/shop.ts"),
            "main.ts"
        );
        assert_eq!(
            default_root_module_name("https://example.com/apps/shop.tsx"),
            "main.tsx"
        );
        assert_eq!(
            default_root_module_name("https://example.com/apps/shop.jsx"),
            "main.jsx"
        );
        assert_eq!(
            default_root_module_name("https://example.com/apps/shop.js"),
            "main.js"
        );
    }

    #[test]
    fn a_uri_with_no_extension_roots_at_plain_javascript() {
        // `needs_transpilation` is false for these already, so naming them
        // `main.js` changes how they are spelled and not how they run.
        assert_eq!(
            default_root_module_name("https://example.com/core"),
            "main.js"
        );
        assert_eq!(
            default_root_module_name("https://example.com/apps/shop.mjs"),
            "main.js"
        );
    }

    #[test]
    fn normalize_relative_specifier_in_parent_folder() {
        let normalized =
            normalize_asset_module_specifier("server/routes/index.ts", "../shared/format.ts")
                .expect("specifier should normalize");
        assert_eq!(normalized, "server/shared/format.ts");
    }

    #[test]
    fn normalize_asset_root_path_specifier() {
        let normalized = normalize_asset_module_specifier("server/main.ts", "shared/format.ts")
            .expect("asset-root specifier should normalize");
        assert_eq!(normalized, "shared/format.ts");
    }

    #[test]
    fn normalize_root_asset_specifier() {
        let normalized = normalize_asset_module_specifier("main.ts", "server/world-domain.ts")
            .expect("root asset specifier should normalize");
        assert_eq!(normalized, "server/world-domain.ts");
    }

    #[test]
    fn reject_url_style_specifier() {
        let error = normalize_asset_module_specifier(
            "server/main.ts",
            "https://example.com/shared/format.ts",
        )
        .expect_err("url specifier should be rejected");
        let ModuleLoaderError::InvalidSpecifier(message) = error else {
            panic!("expected an invalid specifier, got {error:?}");
        };
        assert!(
            message.contains("'https://example.com/shared/format.ts'"),
            "{message}"
        );
        assert!(message.contains("'server/main.ts'"), "{message}");
        assert!(
            message.contains("packages and URLs are not available"),
            "{message}"
        );
    }

    #[test]
    fn reject_package_name_specifier() {
        let error = normalize_asset_module_specifier("server/main.ts", "react")
            .expect_err("package-name specifier should be rejected");
        let ModuleLoaderError::InvalidSpecifier(message) = error else {
            panic!("expected an invalid specifier, got {error:?}");
        };
        assert!(
            message.contains("Import 'react' in 'server/main.ts'"),
            "{message}"
        );
        assert!(
            message.contains("packages and URLs are not available"),
            "{message}"
        );
    }

    #[test]
    fn a_bare_file_name_is_told_to_say_it_is_relative() {
        let error = normalize_asset_module_specifier("lib/handlers.test.ts", "testing.ts")
            .expect_err("a bare file name should be rejected");
        let ModuleLoaderError::InvalidSpecifier(message) = error else {
            panic!("expected an invalid specifier, got {error:?}");
        };
        assert!(message.contains("write './testing.ts'"), "{message}");
        assert!(message.contains("'lib/handlers.test.ts'"), "{message}");
    }

    #[test]
    fn reject_absolute_specifier() {
        let error = normalize_asset_module_specifier("server/main.ts", "/shared/format.ts")
            .expect_err("absolute specifier should be rejected");
        assert_eq!(
            error,
            ModuleLoaderError::InvalidSpecifier("Module specifier must be relative".to_string(),)
        );
    }

    #[test]
    fn reject_backslash_specifier() {
        let error = normalize_asset_module_specifier("server/main.ts", ".\\shared\\format.ts")
            .expect_err("backslashes should be rejected");
        assert_eq!(
            error,
            ModuleLoaderError::InvalidSpecifier(
                "Module specifier cannot contain backslashes".to_string(),
            )
        );
    }

    #[test]
    fn reject_path_escape() {
        let error = normalize_asset_module_specifier("server/main.ts", "../../secret.ts")
            .expect_err("path escape should be rejected");
        assert_eq!(
            error,
            ModuleLoaderError::InvalidSpecifier(
                "Module specifier escapes the owning script assets".to_string(),
            )
        );
    }

    #[test]
    fn prepare_executable_program_transpiles_without_imports() {
        let prepared = prepare_executable_program(
            "server/main.ts",
            "const message: string = 'hello';\nconsole.log(message);",
        )
        .expect("script without imports should prepare");

        assert!(prepared.code.contains("message"));
        assert!(!prepared.code.contains(": string"));
    }

    #[test]
    fn transform_module_source_rewrites_multiline_named_imports() {
        let transformed = transform_module_source(
            r#"
import {
  foo,
  bar as baz,
} from "server/world-domain.ts";

function handle() {
  return foo + baz;
}
"#,
            "main.ts",
            true,
        )
        .expect("multiline import should rewrite");

        assert!(transformed.code.contains(
            "const { foo, bar: baz } = __asset_module_require__(\"server/world-domain.ts\");"
        ));
        assert!(transformed.code.contains("function handle()"));
        assert_eq!(
            transformed.dependencies,
            vec!["server/world-domain.ts".to_string()]
        );
    }

    #[test]
    fn transform_module_source_drops_inline_type_specifiers() {
        let transformed = transform_module_source(
            r#"
import { type Deps, home, type Other as Alias, type as kind } from "./lib/handlers.ts";
import { type OnlyTypes } from "./lib/types.ts";
"#,
            "main.ts",
            true,
        )
        .expect("inline type specifiers should rewrite");

        assert!(transformed.code.contains(
            "const { home, type: kind } = __asset_module_require__(\"lib/handlers.ts\");"
        ));
        assert!(
            transformed
                .code
                .contains("__asset_module_require__(\"lib/types.ts\");")
        );
        assert!(!transformed.code.contains("Deps"));
        assert!(!transformed.code.contains("OnlyTypes"));
        assert_eq!(
            transformed.dependencies,
            vec!["lib/handlers.ts".to_string(), "lib/types.ts".to_string()]
        );
    }

    #[test]
    fn transform_module_source_rewrites_type_only_exports() {
        let transformed = transform_module_source(
            r#"
export type WorldType = "forest" | "cave";

export interface WorldTileDef {
  value: number;
}

export const WORLD_TYPE_FOREST: WorldType = "forest";
"#,
            "server/world-domain.ts",
            false,
        )
        .expect("type-only exports should rewrite");

        assert!(!transformed.code.contains("export type"));
        assert!(!transformed.code.contains("export interface"));
        assert!(!transformed.code.contains("export const"));
        assert!(transformed.code.contains("type WorldType"));
        assert!(transformed.code.contains("interface WorldTileDef"));
        assert_eq!(
            transformed.export_footer,
            vec!["exports.WORLD_TYPE_FOREST = WORLD_TYPE_FOREST;".to_string()]
        );
    }

    /// What a module becomes, through the transpiler too: the failures this
    /// guards against were rewrites that left source oxc could not parse.
    fn transform_and_transpile(source: &str, path: &str) -> TransformedModule {
        let transformed =
            transform_module_source(source, path, false).expect("the module should transform");
        transpiler::transpile_if_needed(path, &transformed.code).unwrap_or_else(|e| {
            panic!(
                "the transformed module should parse: {}\n{}",
                e, transformed.code
            )
        });
        transformed
    }

    #[test]
    fn type_only_imports_are_erased_and_load_nothing() {
        let transformed = transform_and_transpile(
            r#"import type { Event } from "./kit.ts";
import type { Event as KitEvent, Other } from "./kit.ts";
import type Whole from "./whole.ts";
import type * as Everything from "./all.ts";
import type {
  Spread,
  Over,
} from "./lines.ts";
import type from "./named-type.ts";

export function first(e: KitEvent): Event { return e; }
"#,
            "server/rules.ts",
        );

        assert!(!transformed.code.contains("import"), "{}", transformed.code);
        assert!(!transformed.code.contains("kit.ts"), "{}", transformed.code);
        assert_eq!(
            transformed.dependencies,
            vec!["server/named-type.ts".to_string()],
            "a value that happens to be called `type` is still a default import"
        );
        assert!(
            transformed.code.contains(
                "const type = __asset_module_require__(\"server/named-type.ts\").default;"
            )
        );
    }

    #[test]
    fn type_only_export_lists_are_erased() {
        let source = r#"import { type Event } from "./kit.ts";
export type { Event };
export type { Other } from "./kit.ts";
export type {
  A,
  B,
};
export type Alias = Event;
export { type Event as Again, value };
const value = 1;
"#;
        let transformed = transform_and_transpile(source, "server/rules.ts");

        assert!(!transformed.code.contains("type {"), "{}", transformed.code);
        assert!(transformed.code.contains("type Alias = Event;"));
        assert_eq!(
            transformed.export_footer,
            vec!["exports.value = value;".to_string()],
            "types have no runtime value to export"
        );
        assert_eq!(
            transformed.code.lines().count(),
            source.lines().count(),
            "erased lists keep their lines, so later errors keep their numbers"
        );
    }

    #[test]
    fn prepare_executable_program_rejects_dynamic_imports() {
        let error = prepare_executable_program("server/main.ts", "const x = import('./x.ts');")
            .expect_err("dynamic imports should be rejected");

        assert_eq!(
            error,
            ModuleLoaderError::UnsupportedImport(
                "Dynamic import() is not supported. Use a static import at the top of the file, \
             e.g. `import { name } from \"./lib/name.ts\"`."
                    .to_string(),
            )
        );
    }

    #[test]
    fn test_modules_are_recognized_by_suffix() {
        assert!(is_test_module("tests/orders.test.ts"));
        assert!(is_test_module("server/orders.test.js"));
        assert!(is_test_module("orders.test.tsx"));

        assert!(!is_test_module("server/orders.ts"));
        assert!(!is_test_module("tests/fixtures.json"));
        assert!(!is_test_module("tests/test.ts"));
        assert!(!is_test_module("tests/orders.test.json"));
        assert!(!is_test_module("orders.test"));
    }

    #[test]
    fn build_test_root_imports_every_module_for_side_effects() {
        let root = build_test_root(
            "main.ts",
            &[
                "tests/orders.test.ts".to_string(),
                "server/basket.test.ts".to_string(),
            ],
        )
        .expect("test modules should resolve");

        assert_eq!(
            root,
            "import \"./tests/orders.test.ts\";\nimport \"./server/basket.test.ts\";\n"
        );
    }

    #[test]
    fn build_test_root_rejects_a_module_outside_the_asset_tree() {
        let error = build_test_root("main.ts", &["../elsewhere.test.ts".to_string()])
            .expect_err("escaping paths should be rejected");

        assert_eq!(
            error,
            ModuleLoaderError::InvalidSpecifier(
                "Module specifier escapes the owning script assets".to_string(),
            )
        );
    }

    #[test]
    fn build_test_root_of_no_modules_is_empty() {
        let root = build_test_root("main.ts", &[]).expect("an empty set should build");
        assert!(root.is_empty());
    }

    #[test]
    fn synthesized_test_root_bundles_its_imports() {
        let root = build_test_root("main.ts", &["tests/orders.test.ts".to_string()])
            .expect("test module should resolve");
        let transformed = transform_module_source(&root, "main.ts", true)
            .expect("synthesized root should transform");

        assert_eq!(
            transformed.dependencies,
            vec!["tests/orders.test.ts".to_string()]
        );
        assert!(
            transformed
                .code
                .contains("__asset_module_require__(\"tests/orders.test.ts\");")
        );
    }

    #[test]
    fn test_programs_do_not_share_a_cache_slot_with_the_runtime_program() {
        let live = SourceView::Live;
        let runtime_key = ProgramKind::Runtime.cache_key("apps/main.ts", "abc", &live);
        let test_key = ProgramKind::Test.cache_key("apps/main.ts", "abc", &live);

        assert_eq!(runtime_key, "apps/main.ts");
        assert_ne!(runtime_key, test_key);
        assert!(test_key.starts_with(&derived_key_prefix("apps/main.ts")));
        assert_ne!(
            test_key,
            ProgramKind::Test.cache_key("apps/main.ts", "def", &live),
            "bundles of different test modules need their own slots"
        );
    }

    #[test]
    fn a_program_built_from_a_revision_keeps_its_own_cache_slot() {
        let live = ProgramKind::Runtime.cache_key("apps/main.ts", "abc", &SourceView::Live);
        let at_40 =
            ProgramKind::Runtime.cache_key("apps/main.ts", "abc", &SourceView::Revision(40));
        let at_41 =
            ProgramKind::Runtime.cache_key("apps/main.ts", "abc", &SourceView::Revision(41));

        assert_eq!(
            live, "apps/main.ts",
            "the served program keeps the bare key"
        );
        assert_ne!(live, at_40);
        assert_ne!(at_40, at_41, "two revisions are two programs");
    }

    #[test]
    fn a_burst_of_derived_programs_cannot_evict_the_served_one() {
        // Local instances rather than the process-wide caches: what is under
        // test is the configuration, and a test that reaches for a global
        // depends on which other tests shared its process.
        let live = build_program_cache("live-under-test", MAX_LIVE_PROGRAMS);
        let derived = build_program_cache("derived-under-test", MAX_DERIVED_PROGRAMS);
        let entry = || CachedPrepared {
            root_hash: "hash".to_string(),
            code: Arc::from("code"),
        };

        let served = "apps/main.ts";
        live.insert(served.to_string(), entry());

        // Far more checked revisions than the derived ceiling allows.
        for revision in 0..(MAX_DERIVED_PROGRAMS as i32 + 10) {
            let key =
                ProgramKind::Runtime.cache_key(served, "abc", &SourceView::Revision(revision));
            assert!(
                std::ptr::eq(program_cache(&key), derived_programs()),
                "a revision's program belongs in the derived cache"
            );
            derived.insert(key, entry());
        }

        live.run_pending_tasks();
        derived.run_pending_tasks();

        assert!(
            derived.entry_count() <= MAX_DERIVED_PROGRAMS,
            "the derived cache should hold at most {} programs, held {}",
            MAX_DERIVED_PROGRAMS,
            derived.entry_count()
        );
        assert!(
            live.get(served).is_some(),
            "a burst of checks must not cost a script the program that serves it"
        );
        assert!(
            std::ptr::eq(program_cache(served), live_programs()),
            "the served program's bare key routes to the live cache"
        );
    }

    #[test]
    fn invalidating_a_script_drops_the_programs_derived_from_it() {
        // Checking a revision leaves a cached program behind. Editing the
        // script is the point at which those accumulated builds stop earning
        // their memory, so the wholesale invalidation has to reach them.
        let derived = derived_key_prefix("apps/main.ts");
        for view in [
            SourceView::Revision(40),
            SourceView::overlay(Default::default()),
        ] {
            let key = ProgramKind::Runtime.cache_key("apps/main.ts", "abc", &view);
            assert!(
                key.starts_with(&derived),
                "{} is not reachable from the invalidation prefix",
                key
            );
        }
    }
}
