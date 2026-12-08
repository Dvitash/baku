//! script.run's module imports: `import`s whose specifier is relative (`./x.js`) or names a file
//! under the module roots (`kit/rig.js`) load that file as a module. psychoscript imports only
//! host globals and has no `export`, so the source is rewritten first (oxc), keeping every line
//! where it was: imports become calls of the `__ba_import` host function, exports a returned
//! object, and each file compiles once into a named [`CompiledModule`] (its errors and stack
//! frames name the file), cached by path, size and modification time. A dynamic `import(x)`
//! becomes a promise of the same host call, its `from` naming the file it runs in. Files are only
//! read, and only inside the roots: absolute specifiers, `..` and symlinks that leave them are
//! refused.

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Declaration, ExportDefaultDeclarationKind, Expression, ImportDeclarationSpecifier,
    ImportExpression, Statement,
};
use oxc_ast_visit::{Visit, walk::walk_import_expression};
use oxc_parser::{ParseOptions, Parser};
use oxc_span::{GetSpan, SourceType};
use psychoscript::{CompiledModule, Limits, Runtime};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime};

/// The host function the rewritten imports call.
pub const IMPORT_FN: &str = "__ba_import";
/// The global object holding each loaded module's exports for the run.
pub const MODULES_GLOBAL: &str = "__ba_modules";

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

    /// The file's name relative to the root that holds it, for errors and stack traces.
    pub fn display(&self, path: &Path) -> String {
        self.0
            .iter()
            .find_map(|root| path.strip_prefix(root).ok())
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|| path.to_string_lossy().into_owned())
    }

    /// Verify `path` names an existing file inside one of these module roots, returning its
    /// canonical path. Refuses when no roots are configured or the path escapes all of them.
    pub fn confine(&self, path: &Path) -> Result<PathBuf, String> {
        if self.0.is_empty() {
            return Err(
                "no module paths are configured (script.run module_paths or config.script_module_paths)"
                    .to_string(),
            );
        }
        let canonical = std::fs::canonicalize(path)
            .map_err(|_| "module resolves outside the module paths and is refused".to_string())?;
        if !self.0.iter().any(|root| canonical.starts_with(root)) {
            return Err("module resolves outside the module paths and is refused".to_string());
        }
        Ok(canonical)
    }
}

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

/// Resolve `spec` imported from `from` (None: the program). `Ok(None)`: not a module file (a
/// global such as `url`, left to psychoscript).
fn resolve(spec: &str, from: Option<&Path>, roots: &Roots) -> Result<Option<PathBuf>, String> {
    if Path::new(spec).is_absolute() || spec.starts_with('/') || spec.starts_with('\\') {
        return Err(format!(
            "import '{spec}': absolute paths are refused; import relative to a module path"
        ));
    }
    let relative = spec.starts_with("./") || spec.starts_with("../");
    let bases: Vec<PathBuf> = if relative {
        match from {
            Some(file) => vec![file.parent().unwrap_or(Path::new("")).to_path_buf()],
            // The program has no file of its own: a relative import from it resolves
            // against each module path in order, as a bare specifier does.
            None if roots.0.is_empty() => {
                return Err(format!(
                    "import '{spec}': no module paths are configured (script.run module_paths or config.script_module_paths)"
                ));
            }
            None => roots.0.clone(),
        }
    } else {
        roots.0.clone()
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

/// Resolve a dynamic `import(spec)` made from `from` (None: the program) to the module file it
/// loads. Unlike [`resolve`], a specifier that names no module file is an error here: a dynamic
/// import reaches module paths only.
pub fn resolve_dynamic(spec: &str, from: Option<&Path>, roots: &Roots) -> Result<PathBuf, String> {
    if roots.0.is_empty() {
        return Err(format!(
            "cannot import '{spec}': no module paths are configured (module_paths or config.script_module_paths)"
        ));
    }
    resolve(spec, from, roots)?
        .ok_or_else(|| format!("cannot import '{spec}': not found under module_paths"))
}

/// Every `import()` in a program: its span, its specifier's span, whether it carries options
/// (the second argument), and the specifier when it is a string literal.
#[derive(Default)]
struct ImportCalls(Vec<ImportCall>);

struct ImportCall {
    span: (u32, u32),
    source: (u32, u32),
    spec: Option<String>,
    options: bool,
}

impl<'a> Visit<'a> for ImportCalls {
    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        let source = it.source.span();
        self.0.push(ImportCall {
            span: (it.span.start, it.span.end),
            source: (source.start, source.end),
            spec: match &it.source {
                Expression::StringLiteral(s) => Some(s.value.as_str().unwrap_or("").to_string()),
                _ => None,
            },
            options: it.options.is_some(),
        });
        // Nested calls, inside the specifier or the options.
        walk_import_expression(self, it);
    }
}

/// Rewrite imports (and, for a module, exports) of `source`; every line stays where it was.
/// A source oxc cannot parse is returned unchanged, so psychoscript reports its error.
pub fn rewrite(
    source: &str,
    from: Option<&Path>,
    roots: &Roots,
    module: bool,
) -> Result<String, String> {
    rewrite_with_deps(source, from, roots, module).map(|(code, _)| code)
}

fn rewrite_with_deps(
    source: &str,
    from: Option<&Path>,
    roots: &Roots,
    module: bool,
) -> Result<(String, Vec<(String, PathBuf)>), String> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::mjs())
        .with_options(ParseOptions {
            allow_return_outside_function: true,
            ..ParseOptions::default()
        })
        .parse();
    if !parsed.diagnostics.is_empty() {
        return Ok((source.to_string(), Vec::new()));
    }
    let mut edits: Vec<(u32, u32, String)> = Vec::new();
    let mut deps: Vec<(String, PathBuf)> = Vec::new();
    let mut exports: Vec<(String, String)> = Vec::new();
    let mut spreads: Vec<String> = Vec::new();
    let mut temp = 0;
    let mut next_temp = || {
        temp += 1;
        format!("__ba_m{temp}")
    };
    let call = |path: &Path| format!("{IMPORT_FN}({:?})", path.to_string_lossy());
    for statement in &parsed.program.body {
        match statement {
            Statement::ImportDeclaration(decl) => {
                let spec = decl.source.value.as_str().unwrap_or("");
                let Some(path) = resolve(spec, from, roots)? else {
                    continue;
                };
                deps.push((spec.to_string(), path.clone()));
                let specifiers: &[ImportDeclarationSpecifier] = match &decl.specifiers {
                    Some(list) => list,
                    None => &[],
                };
                let module_ref = call(&path);
                let mut out = String::new();
                if specifiers.is_empty() {
                    out = format!("{module_ref};");
                } else {
                    let m = next_temp();
                    out.push_str(&format!("const {m} = {module_ref};"));
                    let mut named = Vec::new();
                    for s in specifiers {
                        match s {
                            ImportDeclarationSpecifier::ImportDefaultSpecifier(d) => {
                                out.push_str(&format!(" const {} = {m}.default;", d.local.name))
                            }
                            ImportDeclarationSpecifier::ImportNamespaceSpecifier(n) => {
                                out.push_str(&format!(" const {} = {m};", n.local.name))
                            }
                            ImportDeclarationSpecifier::ImportSpecifier(n) => named.push(format!(
                                "{:?}: {}",
                                n.imported.name().as_str(),
                                n.local.name
                            )),
                        }
                    }
                    if !named.is_empty() {
                        out.push_str(&format!(" const {{{}}} = {m};", named.join(", ")));
                    }
                }
                edits.push((decl.span.start, decl.span.end, out));
            }
            Statement::ExportDeclaration(decl) if module => {
                edits.push((
                    decl.span.start,
                    decl.declaration.span().start,
                    String::new(),
                ));
                match &decl.declaration {
                    Declaration::VariableDeclaration(v) => {
                        for d in &v.declarations {
                            for id in d.id.get_binding_identifiers() {
                                exports.push((id.name.to_string(), id.name.to_string()));
                            }
                        }
                    }
                    Declaration::FunctionDeclaration(f) => {
                        if let Some(id) = &f.id {
                            exports.push((id.name.to_string(), id.name.to_string()));
                        }
                    }
                    Declaration::ClassDeclaration(c) => {
                        if let Some(id) = &c.id {
                            exports.push((id.name.to_string(), id.name.to_string()));
                        }
                    }
                    _ => return Err("unsupported export declaration".into()),
                }
            }
            Statement::ExportDefaultDeclaration(decl) if module => {
                let named = match &decl.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                        f.id.as_ref().map(|id| id.name.to_string())
                    }
                    ExportDefaultDeclarationKind::ClassDeclaration(c) => {
                        c.id.as_ref().map(|id| id.name.to_string())
                    }
                    _ => None,
                };
                let start = decl.declaration.span().start;
                match named {
                    Some(name) => {
                        edits.push((decl.span.start, start, String::new()));
                        exports.push(("default".into(), name));
                    }
                    None => {
                        edits.push((decl.span.start, start, "const __ba_default = ".into()));
                        exports.push(("default".into(), "__ba_default".into()));
                    }
                }
            }
            Statement::ExportNamedDeclaration(decl) if module => {
                edits.push((decl.span.start, decl.span.end, String::new()));
                for s in &decl.specifiers {
                    exports.push((s.exported.name().to_string(), s.local.name().to_string()));
                }
            }
            Statement::ExportFromDeclaration(decl) if module => {
                let spec = decl.source.value.as_str().unwrap_or("");
                let path = resolve(spec, from, roots)?
                    .ok_or_else(|| format!("export from '{spec}': not a module file"))?;
                deps.push((spec.to_string(), path.clone()));
                let m = next_temp();
                edits.push((
                    decl.span.start,
                    decl.span.end,
                    format!("const {m} = {};", call(&path)),
                ));
                for s in &decl.specifiers {
                    exports.push((
                        s.exported.name().to_string(),
                        format!("{m}[{:?}]", s.local.name().as_str()),
                    ));
                }
            }
            Statement::ExportAllDeclaration(decl) if module => {
                let spec = decl.source.value.as_str().unwrap_or("");
                let path = resolve(spec, from, roots)?
                    .ok_or_else(|| format!("export * from '{spec}': not a module file"))?;
                deps.push((spec.to_string(), path.clone()));
                let m = next_temp();
                edits.push((
                    decl.span.start,
                    decl.span.end,
                    format!("const {m} = {};", call(&path)),
                ));
                match &decl.exported {
                    Some(name) => exports.push((name.name().to_string(), m)),
                    None => spreads.push(m),
                }
            }
            _ => {}
        }
    }
    // Dynamic import(): wrap the specifier in place, so nesting and line numbers stay as they
    // were: import(x) -> (Promise.resolve().then(() => __ba_import(x, from))). The caller path
    // is what the specifier resolves against; null is the program.
    let from_lit = match from {
        Some(path) => serde_json::to_string(&path.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "null".to_string()),
        None => "null".to_string(),
    };
    let mut calls = ImportCalls::default();
    calls.visit_program(&parsed.program);
    for call in calls.0 {
        if call.options {
            return Err(
                "import(): the second argument (import attributes) is not supported".to_string(),
            );
        }
        if let Some(spec) = &call.spec {
            match resolve(spec, from, roots) {
                // A dependency too: changing that module invalidates this file's cache.
                Ok(Some(path)) => deps.push((spec.clone(), path)),
                // A bare name that is no module file stays with psychoscript, which provides
                // globals such as 'url' and refuses packages, as for a static import of one.
                Ok(None) => continue,
                // Missing or refused: reported when it runs, so try/catch sees it.
                Err(_) => {}
            }
        }
        edits.push((
            call.span.0,
            call.source.0,
            format!("(Promise.resolve().then(async () => {IMPORT_FN}("),
        ));
        edits.push((call.source.1, call.span.1, format!(", {from_lit})))")));
    }
    let mut out = String::with_capacity(source.len() + 64);
    let mut at = 0usize;
    edits.sort_by_key(|e| e.0);
    for (start, end, text) in edits {
        let (start, end) = (start as usize, end as usize);
        out.push_str(&source[at..start]);
        // The same number of lines, so later lines keep their numbers.
        let lines = source[start..end].matches('\n').count();
        out.push_str(&text);
        let pad = lines.saturating_sub(text.matches('\n').count());
        out.push_str(&"\n".repeat(pad));
        at = end;
    }
    out.push_str(&source[at..]);
    if module {
        let mut fields: Vec<String> = spreads.iter().map(|m| format!("...{m}")).collect();
        fields.extend(
            exports
                .iter()
                .map(|(name, value)| format!("{name:?}: {value}")),
        );
        out.push_str(&format!("\nreturn {{{}}};", fields.join(", ")));
    }
    Ok((out, deps))
}

struct Cached {
    size: u64,
    modified: Option<SystemTime>,
    roots: Roots,
    deps: Vec<(String, PathBuf)>,
    module: CompiledModule,
}

fn cache() -> &'static Mutex<HashMap<PathBuf, Cached>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Cached>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// What a run's imports cost.
#[derive(Default, Debug, Clone)]
pub struct Stats {
    pub loaded: u64,
    pub cache_hits: u64,
    pub compile_ms: f64,
    /// Order-independent hash of every module file loaded (path, size, mtime): part of a
    /// The module's content fingerprint, reported in a run's detail block.
    pub fingerprint: u64,
}

fn file_hash(path: &Path, size: u64, modified: Option<SystemTime>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut h);
    size.hash(&mut h);
    modified.hash(&mut h);
    h.finish()
}

/// The compiled module at `path` (canonical), from the cache when the file is unchanged.
pub fn load(
    path: &Path,
    roots: &Roots,
    max_source_bytes: usize,
    stats: &Mutex<Stats>,
) -> Result<CompiledModule, String> {
    let canonical = roots.confine(path)?;
    let path = canonical.as_path();
    let name = roots.display(path);
    let meta = std::fs::metadata(path).map_err(|e| format!("{name}: {e}"))?;
    let (size, modified) = (meta.len(), meta.modified().ok());
    let cached = {
        let guard = cache().lock().unwrap_or_else(|e| e.into_inner());
        guard.get(path).and_then(|hit| {
            (hit.size == size && hit.modified == modified && &hit.roots == roots)
                .then(|| (hit.module.clone(), hit.deps.clone()))
        })
    };
    if let Some((module, deps)) = cached
        && deps.iter().all(|(spec, expected)| {
            resolve(spec, Some(path), roots).ok().flatten().as_deref() == Some(expected.as_path())
        })
    {
        let mut s = stats.lock().unwrap_or_else(|e| e.into_inner());
        s.loaded += 1;
        s.cache_hits += 1;
        s.fingerprint ^= file_hash(path, size, modified);
        return Ok(module);
    }
    if size as usize > max_source_bytes {
        return Err(format!(
            "{name} is {size} bytes, over config.script_max_source_bytes {max_source_bytes}"
        ));
    }
    let started = Instant::now();
    let source = std::fs::read_to_string(path).map_err(|e| format!("{name}: {e}"))?;
    let (code, deps) =
        rewrite_with_deps(&source, Some(path), roots, true).map_err(|e| format!("{name}: {e}"))?;
    let module = Runtime::make()
        .limits(Limits {
            max_source_bytes: Some(max_source_bytes.max(code.len())),
            ..Limits::default()
        })
        .compile_module(&code, &name)
        .map_err(|d| {
            let at = d
                .location
                .map(|(l, c)| format!(":{l}:{c}"))
                .unwrap_or_default();
            format!("{name}{at}: {}", d.message_lossy())
        })?;
    {
        let mut s = stats.lock().unwrap_or_else(|e| e.into_inner());
        s.loaded += 1;
        s.compile_ms += started.elapsed().as_secs_f64() * 1000.0;
        s.fingerprint ^= file_hash(path, size, modified);
    }
    cache().lock().unwrap_or_else(|e| e.into_inner()).insert(
        path.to_path_buf(),
        Cached {
            size,
            modified,
            roots: roots.clone(),
            deps,
            module: module.clone(),
        },
    );
    Ok(module)
}

/// Shared state of a run's `__ba_import`.
pub struct Loader {
    pub roots: Roots,
    pub max_source_bytes: usize,
    pub stats: Arc<Mutex<Stats>>,
}
