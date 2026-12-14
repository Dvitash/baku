//! script.run's modules: psychoscript-std's module system (static and dynamic imports, live
//! bindings, one instance of each module per run) over ba's [`Loader`]. The builtins "bpy",
//! "mathutils" and "bpy_extras.object_utils" are answered first, compiled once per process;
//! `ext:<32hex>` and `ext-file:<32hex>/<rel>` specifiers are answered next by the host-owned
//! verified extension pin resolver (never falling back to `module_paths`, re-checking lock
//! generation, BLAKE3 root, ABI and grants on every load, and keying compiled bytecode by
//! `(pkg_root, rel_path, blob_b3, abi)`); every other specifier names a file under the module
//! paths, read through an [`FsLoader`] (read-only, confined to the paths, cached by path, size
//! and modification time). Absolute specifiers, `..` and symlinks that leave the paths are
//! refused.

use psychoscript::{CompiledModule, Limits};
use psychoscript_std::modules::{FsLoader, LoadedModule, ModuleLoader, Modules};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

/// Canonical module roots.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Roots(pub Vec<PathBuf>);

impl Roots {
    /// Canonicalise configured roots; a missing one is an error naming it.
    pub fn new(paths: &[PathBuf]) -> Result<Self, String> {
        paths
            .iter()
            .map(|p| {
                std::fs::canonicalize(p)
                    .map_err(|e| format!("module path '{}' is not readable: {e}", p.display()))
                    .and_then(|c| {
                        if c.is_dir() {
                            Ok(c)
                        } else {
                            Err(format!("module path '{}' is not a directory", p.display()))
                        }
                    })
            })
            .collect::<Result<_, _>>()
            .map(Roots)
    }

    /// A module's name relative to the root that holds it, for errors and stack traces.
    pub fn display(&self, name: &str) -> String {
        if name.starts_with("ext:") || name.starts_with(ba_ext::EXT_FILE_PREFIX) {
            return name.to_string();
        }
        let path = Path::new(name);
        self.0
            .iter()
            .find_map(|root| path.strip_prefix(root).ok())
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|| name.to_string())
    }
}

const NO_MODULE_PATHS: &str =
    "no module paths are configured (script.run module_paths or config.script_module_paths)";

fn append_ext(path: &Path, ext: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(ext);
    PathBuf::from(s)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// A specifier that names no path: a builtin, or a file under the module paths.
fn is_bare(spec: &str) -> bool {
    !spec.starts_with('.')
        && !spec.starts_with('/')
        && !spec.starts_with('\\')
        && !Path::new(spec).is_absolute()
}

fn is_ext_id(s: &str) -> bool {
    s.starts_with("ext:") || s.starts_with(ba_ext::EXT_FILE_PREFIX)
}

/// Resolve `spec` imported from the file `from` (None: the program without a file). `Ok(None)`:
/// not a module file (a bare name such as `url`, left to psychoscript).
fn resolve(spec: &str, from: Option<&Path>, roots: &Roots) -> Result<Option<PathBuf>, String> {
    if !spec.starts_with('.') && !is_bare(spec) {
        return Err(format!(
            "import '{spec}': an absolute path is outside the module paths and refused; import relative to a module path"
        ));
    }
    let relative = !is_bare(spec);
    let bases: Vec<PathBuf> = match from {
        Some(file) if relative => vec![file.parent().unwrap_or(Path::new("")).to_path_buf()],
        // The program has no file of its own: a relative import from it resolves against each
        // module path in order, as a bare specifier does.
        _ => roots.0.clone(),
    };
    let mut escaped = false;
    for base in bases {
        let path = base.join(spec);
        let lex = lexical_normalize(&path);
        if !roots.0.iter().any(|root| lex.starts_with(root)) {
            escaped = true;
            continue;
        }
        let candidates = [
            path.clone(),
            append_ext(&path, ".js"),
            append_ext(&path, ".mjs"),
            path.join("index.js"),
        ];
        let Some(found) = candidates.iter().find(|c| c.is_file()) else {
            continue;
        };
        let canonical =
            std::fs::canonicalize(found).map_err(|e| format!("import '{spec}': {e}"))?;
        if !roots.0.iter().any(|root| canonical.starts_with(root)) {
            escaped = true;
            continue;
        }
        return Ok(Some(canonical));
    }
    if escaped {
        return Err(format!(
            "import '{spec}' resolves outside the module paths and is refused"
        ));
    }
    if relative {
        Err(format!("import '{spec}': module not found"))
    } else {
        Ok(None)
    }
}

/// What a run's file imports cost.
#[derive(Default, Debug, Clone)]
pub struct Stats {
    pub loaded: u64,
    pub cache_hits: u64,
    pub compile_ms: f64,
}

#[derive(Default)]
struct RunStats {
    /// Each file module the run loaded, and whether its first load came from the cache.
    seen: HashMap<String, bool>,
    /// When each module given as source started compiling.
    compiling: HashMap<String, Instant>,
    compile_ms: f64,
}

/// Digest-keyed cache for compiled extension ESM modules.
/// Lock generation, canonical BLAKE3 root, ABI, and grants are STILL re-verified on every hit!
#[derive(Default)]
struct ExtCompileCache {
    /// `(pkg_root, rel_path, blob_b3, abi)` -> `(CompiledModule, has_tla)`.
    compiled: HashMap<String, (CompiledModule, bool)>,
    /// Psychoscript module id (`ext:...` / `ext-file:...`) -> digest cache key currently compiling.
    pending_keys: HashMap<String, String>,
}

/// ba's module loader: builtins, then verified extension pins (`ext:`), then files under `module_paths`.
pub struct Loader {
    builtins: Vec<(String, CompiledModule)>,
    ext_project: Option<PathBuf>,
    unbound_lockfile: Option<PathBuf>,
    ext_cache: Mutex<ExtCompileCache>,
    files: Option<FsLoader>,
    stats: Mutex<RunStats>,
}

impl Loader {
    /// `entry` is the program's file, whose directory its own relative imports resolve against.
    pub fn new(
        roots: &Roots,
        entry: Option<&Path>,
        builtins: Vec<(String, CompiledModule)>,
    ) -> Self {
        Self::with_extensions(roots, entry, builtins, None)
    }

    /// Loader with an optional bound extension project directory for `ext:<32hex>` pins.
    pub fn with_extensions(
        roots: &Roots,
        entry: Option<&Path>,
        builtins: Vec<(String, CompiledModule)>,
        ext_project: Option<PathBuf>,
    ) -> Self {
        Self::with_extensions_and_unbound(roots, entry, builtins, ext_project, None)
    }

    /// Loader with explicit bound project (never auto-bound) plus an optional unbound lockfile hint.
    pub fn with_extensions_and_unbound(
        roots: &Roots,
        entry: Option<&Path>,
        builtins: Vec<(String, CompiledModule)>,
        ext_project: Option<PathBuf>,
        unbound_lockfile: Option<PathBuf>,
    ) -> Self {
        let files = (!roots.0.is_empty()).then(|| {
            let roots_for = roots.clone();
            let entry = entry.map(Path::to_path_buf);
            FsLoader::in_roots(roots.0.clone())
                .with_bare_in_roots(true)
                .with_resolver(move |from, spec, _| {
                    resolve(spec, from.or(entry.as_deref()), &roots_for)
                })
        });
        Self {
            builtins,
            ext_project,
            unbound_lockfile,
            ext_cache: Mutex::default(),
            files,
            stats: Mutex::default(),
        }
    }

    /// Start counting a run's imports.
    pub fn begin(&self) {
        *self.stats.lock().unwrap_or_else(|e| e.into_inner()) = RunStats::default();
    }

    /// What the run's imports cost since [`Loader::begin`].
    pub fn stats(&self) -> Stats {
        let stats = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        Stats {
            loaded: stats.seen.len() as u64,
            cache_hits: stats.seen.values().filter(|hit| **hit).count() as u64,
            compile_ms: stats.compile_ms,
        }
    }

    fn load_extension(
        &self,
        referrer: Option<&str>,
        specifier: &str,
    ) -> Result<Option<LoadedModule>, String> {
        let project_dir = self.ext_project.as_deref().ok_or_else(|| {
            if let Some(ref unbound) = self.unbound_lockfile {
                format!(
                    "{}: cannot resolve '{specifier}': found unbound {} in '{}'; extensions never auto-bind from script.run root (opt in explicitly with --extensions or BAKU_EXTENSIONS)",
                    ba_ext::ExtErrorCode::ExtNotInstalled,
                    ba_ext::LOCKFILE_NAME,
                    unbound.display()
                )
            } else {
                format!(
                    "{}: cannot resolve '{specifier}': no extension project is bound to this session (opt in with --extensions or BAKU_EXTENSIONS)",
                    ba_ext::ExtErrorCode::ExtNotInstalled
                )
            }
        })?;

        // Case 1: `ext:<32hex>` facade import from program or `ba.extensions.use`.
        // NEVER allow an extension module (`ext:` / `ext-file:`) to import another `ext:` selector!
        if specifier.starts_with("ext:") {
            if referrer.is_some_and(is_ext_id) {
                return Err(format!(
                    "{}: extension module cannot import '{specifier}' directly",
                    ba_ext::ExtErrorCode::UndeclaredImport
                ));
            }
            let resolved = ba_ext::resolve_selector(project_dir, specifier)
                .map_err(|e| format!("{}: {}", e.code, e.message))?;
            let cache_key = resolved.facade_cache_key();
            let mut cache = self.ext_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((module, has_tla)) = cache.compiled.get(&cache_key) {
                return Ok(Some(LoadedModule::Compiled {
                    id: specifier.to_string(),
                    module: module.clone(),
                    has_tla: *has_tla,
                }));
            }
            cache.pending_keys.insert(specifier.to_string(), cache_key);
            return Ok(Some(LoadedModule::Source {
                id: specifier.to_string(),
                code: resolved.facade_source(),
                typescript: false,
            }));
        }

        // Case 2: `ext-file:<32hex>/<rel>` imported ONLY by the host-owned `ext:<32hex>` facade.
        if specifier.starts_with(ba_ext::EXT_FILE_PREFIX) {
            let (selector, rel_path) = ba_ext::parse_ext_file_id(specifier)
                .map_err(|e| format!("{}: {}", e.code, e.message))?;
            if referrer != Some(selector.as_str()) {
                return Err(format!(
                    "{}: direct import of internal extension file '{specifier}' is refused; import '{selector}' instead",
                    ba_ext::ExtErrorCode::UndeclaredImport
                ));
            }
            return self.load_ext_closure_file(project_dir, &selector, &rel_path);
        }

        // Case 3: Package-local import from an already verified `ext-file:<32hex>/<rel>`.
        if let Some(ref_id) = referrer
            && ref_id.starts_with(ba_ext::EXT_FILE_PREFIX)
        {
            let (selector, target_rel) = ba_ext::resolve_ext_relative_import(ref_id, specifier)
                .map_err(|e| format!("{}: {}", e.code, e.message))?;
            return self.load_ext_closure_file(project_dir, &selector, &target_rel);
        }

        Err(format!(
            "{}: import '{specifier}' is refused in extension context",
            ba_ext::ExtErrorCode::UndeclaredImport
        ))
    }

    fn load_ext_closure_file(
        &self,
        project_dir: &Path,
        selector: &str,
        rel_path: &str,
    ) -> Result<Option<LoadedModule>, String> {
        // Always re-verify lock generation, BLAKE3 root, ABI, and grants before reading or
        // serving a compiled cache hit!
        let resolved = ba_ext::resolve_selector(project_dir, selector)
            .map_err(|e| format!("{}: {}", e.code, e.message))?;
        let source = resolved
            .read_closure_source(project_dir, rel_path)
            .map_err(|e| format!("{}: {}", e.code, e.message))?;
        let module_id = format!(
            "{}{}/{}",
            ba_ext::EXT_FILE_PREFIX,
            resolved.selector_hex(),
            rel_path
        );
        let cache_key = resolved.file_cache_key(rel_path).ok_or_else(|| {
            format!(
                "{}: missing integrity entry for '{rel_path}'",
                ba_ext::ExtErrorCode::HashMismatch
            )
        })?;
        let mut cache = self.ext_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((module, has_tla)) = cache.compiled.get(&cache_key) {
            return Ok(Some(LoadedModule::Compiled {
                id: module_id,
                module: module.clone(),
                has_tla: *has_tla,
            }));
        }
        cache.pending_keys.insert(module_id.clone(), cache_key);
        Ok(Some(LoadedModule::Source {
            id: module_id,
            code: source,
            typescript: false,
        }))
    }
}

impl ModuleLoader for Loader {
    fn load(
        &self,
        referrer: Option<&str>,
        specifier: &str,
    ) -> Result<Option<LoadedModule>, String> {
        if let Some((id, module)) = self.builtins.iter().find(|(id, _)| id == specifier) {
            return Ok(Some(LoadedModule::Compiled {
                id: id.clone(),
                module: module.clone(),
                has_tla: false,
            }));
        }
        // Reserved `ext:` / `ext-file:` specifiers and imports originating inside an extension
        // are ALWAYS handled by the verified pin resolver and NEVER fall back to `module_paths`.
        if is_ext_id(specifier) || referrer.is_some_and(is_ext_id) {
            let loaded = self.load_extension(referrer, specifier)?;
            let mut stats = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            match &loaded {
                Some(LoadedModule::Source { id, .. }) => {
                    stats.seen.entry(id.clone()).or_insert(false);
                    stats.compiling.insert(id.clone(), Instant::now());
                }
                Some(LoadedModule::Compiled { id, .. }) => {
                    stats.seen.entry(id.clone()).or_insert(true);
                }
                _ => {}
            }
            return Ok(loaded);
        }
        let Some(files) = &self.files else {
            return if is_bare(specifier) {
                Ok(None)
            } else {
                Err(format!("import '{specifier}': {NO_MODULE_PATHS}"))
            };
        };
        let loaded = files.load(referrer, specifier)?;
        let mut stats = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        match &loaded {
            Some(LoadedModule::Source { id, .. }) => {
                stats.seen.entry(id.clone()).or_insert(false);
                stats.compiling.insert(id.clone(), Instant::now());
            }
            Some(LoadedModule::Compiled { id, .. }) => {
                stats.seen.entry(id.clone()).or_insert(true);
            }
            _ => {}
        }
        Ok(loaded)
    }

    fn on_compiled(&self, id: &str, module: &CompiledModule, has_tla: bool) {
        if is_ext_id(id) {
            let mut cache = self.ext_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(key) = cache.pending_keys.remove(id) {
                cache.compiled.insert(key, (module.clone(), has_tla));
            }
        } else if let Some(files) = &self.files {
            files.on_compiled(id, module, has_tla);
        }
        let mut stats = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(started) = stats.compiling.remove(id) {
            stats.compile_ms += started.elapsed().as_secs_f64() * 1000.0;
        }
    }
}

/// The module system of runs with these module paths, extension project, program file, source
/// limit and builtins: one per process for each, so compiled modules outlive the run.
pub fn modules(
    roots: &Roots,
    entry: Option<&Path>,
    max_source_bytes: usize,
    builtins: &'static [(&'static str, CompiledModule)],
    ext_project: Option<&Path>,
    unbound_lockfile: Option<&Path>,
) -> (Modules, Arc<Loader>) {
    /// Module paths, extension project, unbound hint, program file's dir, source limit, builtins' addr.
    type Key = (
        Vec<PathBuf>,
        Option<PathBuf>,
        Option<PathBuf>,
        Option<PathBuf>,
        usize,
        usize,
    );
    type Systems = HashMap<Key, (Modules, Arc<Loader>)>;
    static CACHE: OnceLock<Mutex<Systems>> = OnceLock::new();
    let entry_dir = entry.and_then(Path::parent).map(Path::to_path_buf);
    let ext_dir = ext_project.map(Path::to_path_buf);
    let unbound_dir = unbound_lockfile.map(Path::to_path_buf);
    let key: Key = (
        roots.0.clone(),
        ext_dir.clone(),
        unbound_dir.clone(),
        entry_dir,
        max_source_bytes,
        builtins.as_ptr() as usize,
    );
    let mut cache = CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    cache
        .entry(key)
        .or_insert_with(|| {
            let builtins = builtins
                .iter()
                .map(|(id, module)| (id.to_string(), module.clone()))
                .collect();
            let loader = Arc::new(Loader::with_extensions_and_unbound(
                roots,
                entry,
                builtins,
                ext_dir,
                unbound_dir,
            ));
            let modules = Modules::from_arc(loader.clone()).with_limits(Limits {
                max_source_bytes: Some(max_source_bytes),
                ..Limits::default()
            });
            (modules, loader)
        })
        .clone()
}
