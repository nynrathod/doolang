//! Module Loader
//!
//! Handles loading and parsing of imported modules.
//! This is the single source of truth for module file I/O in the new compiler.
//!
//! ## Architecture
//!
//! ```text
//! doo_driver/loader.rs          doo_analysis/resolve.rs
//! ─────────────────────         ──────────────────────────
//! ModuleLoader                   SymbolTable
//!   - find files                   - track symbols
//!   - read source                  - visibility rules
//!   - parse AST                  CrossModuleResolver
//!   - cache modules                - resolve lookups
//!                                ImportGraph
//!                                  - detect cycles
//! ```
//!
//! ## Responsibilities
//! - **File I/O**: Finding module files (stdlib, project-relative)
//! - **Parsing**: Reading and parsing module source code  
//! - **Caching**: Caching parsed modules to avoid re-parsing
//! - **Extraction**: Extracting requested symbols based on import declarations
//!
//! ## Design Principles
//! - File I/O is isolated here (not in analysis crate)
//! - Symbol resolution types from `doo_analysis::resolve` are reused
//! - Returns AST items ready for merging into the main program
//! - Shared types (`ImportResolution`, `merge_imports`) from `doo_analysis::loader`

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use doo_core::doo_debug;
use doo_core::errors::codes::{CompilerError, ErrorCode};
use doo_core::Span;
use doo_frontend::ast::{FunctionDecl, ImportDecl, ImportItem, Item, Program};
use doo_frontend::{Lexer, Parser};

/// Claim a flat-namespace name for `module` (see `imported_names`).
/// `Ok(true)` — first sight of the name: merge the item.
/// `Ok(false)` — the same module already claimed it (duplicate import
/// of one module): skip the copy.
/// `Err` — a DIFFERENT module already declared this name: the merged
/// program cannot hold both without resolving references to whichever
/// copy merged first, so it is a hard error.
fn claim_name(
    imported_names: &mut HashMap<String, String>,
    key: &str,
    what: &str,
    module: &str,
    span: Span,
) -> Result<bool, CompilerError> {
    match imported_names.get(key) {
        Some(prev) if prev != module => Err(CompilerError::new(
            ErrorCode::ImportCollision,
            format!(
                "{} `{}` is declared by both '{}' and '{}': the merged program cannot hold both",
                what, key, prev, module
            ),
            span,
        )
        .with_suggestion(format!(
            "rename one of them, or keep the name in only one of the two modules"
        ))),
        Some(_) => Ok(false),
        None => {
            imported_names.insert(key.to_string(), module.to_string());
            Ok(true)
        }
    }
}

// Re-export analysis types for consistency (single source of truth for symbol resolution)
pub use doo_analysis::{
    CrossModuleResolver, ImportItemKind, ImportKind, ImportedModule, ResolvedSymbol, SymbolTable,
};
// SymbolKindDef is in semantic submodule
pub use doo_analysis::semantic::SymbolKindDef;

/// Module loader for the Doo compiler.
///
/// Handles discovery, loading, and parsing of imported modules.
/// Caches parsed modules to avoid redundant work.
#[derive(Debug, Default)]
pub struct ModuleLoader {
    /// Cached parsed modules: module_key (e.g., "std::Math") -> Program
    cache: HashMap<String, Program>,
    /// Standard library path
    stdlib_path: Option<PathBuf>,
    /// Project root hint (directory of the entry point), also searched for std/
    project_root: Option<PathBuf>,
    /// Debug mode
    debug: bool,
    /// Next file_id to assign (main.doo is 0, imports start at 1)
    next_file_id: u32,
    /// Next global span base: file N's spans start at the total length
    /// of the main file plus every previously parsed module. This puts
    /// every module's spans in one program-wide offset space, so any
    /// span identifies its file unambiguously (see
    /// `Lexer::new_with_span_offset`).
    next_span_base: u32,
    /// Registered source files: (file_id, display_name, source_content, span_base)
    /// These must be added to SourceMap after import resolution.
    imported_sources: Vec<(u32, String, String, u32)>,
}

#[derive(Debug, Default, Clone)]
pub struct ImportResolution {
    pub items: Vec<doo_frontend::ast::Item>,
    pub errors: Vec<doo_core::errors::codes::CompilerError>,
    /// Declaring module of every imported item as half-open index ranges
    /// into `items`: `[start, end)` came from `module`. The lowering
    /// pass uses it to enforce `pub` visibility across modules.
    pub origins: Vec<(usize, usize, String)>,
}

/// Check if a candidate std/ directory is valid (contains .doo source files, not
/// just compiled FFI artifacts like .rs/.dll/.so).
fn is_valid_stdlib(path: &Path) -> bool {
    // Check for at least one known stdlib .doo file
    path.join("array.doo").exists()
}

impl ModuleLoader {
    /// Create a new module loader.
    pub fn new() -> Self {
        Self {
            cache: HashMap::new(),
            stdlib_path: None,
            project_root: None,
            debug: env::var("DOO_DEBUG").is_ok(),
            next_file_id: 1, // 0 is reserved for main.doo
            next_span_base: 0,
            imported_sources: Vec::new(),
        }
    }

    /// Set a project root hint for stdlib discovery.
    /// When the entry point is in a subdirectory (e.g. src/main.doo), this
    /// directs the loader to also search upward from that directory.
    /// Pin the standard-library directory (skips discovery).
    pub fn set_stdlib_path(&mut self, dir: PathBuf) {
        self.stdlib_path = Some(dir);
    }

    /// The configured standard-library directory (set by the driver).
    pub fn stdlib_dir(&self) -> Result<&Path, String> {
        self.stdlib_path
            .as_deref()
            .ok_or_else(|| "stdlib path not set".to_string())
    }

    pub fn set_project_root(&mut self, root: PathBuf) {
        self.project_root = Some(root);
    }

    /// Set the starting file_id for imported modules. The main-file
    /// registration may reserve ids (0 = implicit prelude, 1 = the
    /// user's main file), so imports continue from there.
    pub fn set_next_file_id(&mut self, next: u32) {
        self.next_file_id = next;
    }

    /// Set the starting global span base: the main file's length.
    /// Imported module spans then continue past the main file's span
    /// space (see `Lexer::new_with_span_offset`).
    pub fn set_span_base(&mut self, base: u32) {
        self.next_span_base = base;
    }

    /// Create a module loader with debug enabled.
    pub fn with_debug(mut self, debug: bool) -> Self {
        self.debug = debug;
        self
    }

    /// Resolve the stdlib path.
    ///
    /// Resolution is structural — no directory scanning, no hardcoded
    /// paths (the same model rustc uses for sysroot):
    ///
    /// 1. `DOO_STDLIB_PATH` environment variable — the explicit
    ///    override (the `--sysroot` equivalent).
    /// 2. Toolchain layout: `<compiler binary>/../lib/std` — the
    ///    installed toolchain shape (bin/doo + lib/std, ADR-005). The
    ///    binary locates its own std, like rustc locates libstd
    ///    relative to itself.
    /// 3. Repository layout: `library/std` upward from the project
    ///    root — the source-checkout shape (rust-lang/rust's
    ///    library/std). Development builds resolve here.
    pub fn resolve_stdlib_path(&mut self) -> Result<&Path, String> {
        if self.stdlib_path.is_some() {
            return Ok(self.stdlib_path.as_ref().unwrap());
        }

        // 1. Explicit override (the `--sysroot` equivalent).
        if let Ok(stdlib_env) = env::var("DOO_STDLIB_PATH") {
            let path = PathBuf::from(&stdlib_env);
            if path.exists() && is_valid_stdlib(&path) {
                self.stdlib_path = Some(path);
                return Ok(self.stdlib_path.as_ref().unwrap());
            }
        }

        // 2. Toolchain layout: bin/doo + lib/std (ADR-005). Structural —
        // the compiler binary finds its own std, wherever it is invoked
        // from.
        if let Ok(exe_path) = env::current_exe() {
            if let Some(exe_dir) = exe_path.parent() {
                if let Some(toolchain_root) = exe_dir.parent() {
                    let lib_std = toolchain_root.join("lib").join("std");
                    if lib_std.exists() && is_valid_stdlib(&lib_std) {
                        self.stdlib_path = Some(lib_std);
                        return Ok(self.stdlib_path.as_ref().unwrap());
                    }
                }
                // 2b. Repository build: the binary lives at
                // `<repo>/target/{debug,release}/doo`; its std is at
                // `<repo>/library/std`. Walk the executable's ancestors
                // so a repo-built compiler resolves its own checkout
                // from ANY working directory (a build in /tmp, a test
                // harness temp dir, an editor scratch buffer) — the
                // same "the binary locates its own std" contract as
                // the toolchain layout above. Without this, only the
                // project-root walk (3) could find it, and that walk
                // is anchored at the ENTRY FILE, not the binary.
                let mut current = exe_dir.to_path_buf();
                for _ in 0..10 {
                    let lib_std = current.join("library").join("std");
                    if lib_std.exists() && is_valid_stdlib(&lib_std) {
                        self.stdlib_path = Some(lib_std);
                        return Ok(self.stdlib_path.as_ref().unwrap());
                    }
                    if !current.pop() {
                        break;
                    }
                }
            }
        }

        // 3. Repository layout: <root>/library/std. Search upward from
        // the entry point's directory tree so entry points in
        // subdirectories resolve the repository root.
        if let Some(project_root) = self.project_root.clone() {
            // Anchor relative roots to the process cwd — a relative
            // entry point yields an empty root and the walk would die
            // on the first pop.
            let mut current = if project_root.is_absolute() {
                project_root
            } else {
                env::current_dir().unwrap_or(project_root)
            };
            for _ in 0..20 {
                let lib_std = current.join("library").join("std");
                if lib_std.exists() && is_valid_stdlib(&lib_std) {
                    self.stdlib_path = Some(lib_std);
                    return Ok(self.stdlib_path.as_ref().unwrap());
                }
                if !current.pop() {
                    break;
                }
            }
        }

        Err(
            "Could not find the std library. Looked for: DOO_STDLIB_PATH, \
             lib/std relative to the compiler binary (toolchain layout), and \
             library/std upward from the project root (repository layout)."
                .to_string(),
        )
    }

    /// Resolve a module from the packages/ directory.
    ///
    /// Searches `packages/*/` (sibling of std/) for `{module_name}.doo`.
    /// This is entirely discovery-based — no hardcoded package names.
    fn resolve_package_module(&self, stdlib: &Path, module_name: &str) -> Result<PathBuf, String> {
        if let Some(parent) = stdlib.parent() {
            let packages_dir = parent.join("packages");
            if packages_dir.exists() {
                // Scan all subdirectories for {module_name}.doo
                if let Ok(entries) = fs::read_dir(&packages_dir) {
                    for entry in entries.flatten() {
                        if entry.path().is_dir() {
                            let candidate = entry.path().join(format!("{}.doo", module_name));
                            if candidate.exists() {
                                return Ok(candidate);
                            }
                        }
                    }
                }
            }
        }

        Err(format!(
            "Module '{}' not found in std/ or packages/",
            module_name
        ))
    }

    /// Load and parse a module file.
    ///
    /// Returns the cached version if already loaded.
    pub fn load_module(&mut self, module_key: &str) -> Result<&Program, String> {
        // Return cached if available
        if self.cache.contains_key(module_key) {
            return Ok(self.cache.get(module_key).unwrap());
        }

        // Parse module key: "std::math" -> ("std", "math")
        let parts: Vec<&str> = module_key.split("::").collect();
        if parts.len() < 2 {
            return Err(format!("Invalid module key: {}", module_key));
        }

        let namespace = parts[0];
        let module_name = parts[1];

        // Resolve file path
        let module_file = match namespace {
            "std" => {
                // Clone to release the mutable borrow on self
                let stdlib = self.resolve_stdlib_path()?.to_path_buf();
                let std_file = stdlib.join(format!("{}.doo", module_name));
                if std_file.exists() {
                    std_file
                } else {
                    // Fallback: search packages/ directory (sibling of std/)
                    self.resolve_package_module(&stdlib, module_name)?
                }
            }
            _ => {
                // TODO: Support project-relative imports
                return Err(format!("Unsupported namespace: {}", namespace));
            }
        };

        if self.debug {}

        // Read and parse
        let source = fs::read_to_string(&module_file)
            .map_err(|e| format!("Failed to read {}: {}", module_file.display(), e))?;

        let (file_id, span_base) = self.allocate_file_id(
            module_file
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(module_key),
            &source,
        );
        let mut parser = Parser::new_with_span_offset(&source, file_id, span_base);
        let program = parser.parse_program().map_err(|e| {
            let msg = e
                .first()
                .map(|err| err.message.clone())
                .unwrap_or_else(|| "unknown parse error".to_string());
            format!("Failed to parse {}: {}", module_key, msg)
        })?;

        // Cache and return
        self.cache.insert(module_key.to_string(), program);
        Ok(self.cache.get(module_key).unwrap())
    }

    /// Get a cached module (doesn't load if not cached).
    pub fn get_cached(&self, module_key: &str) -> Option<&Program> {
        self.cache.get(module_key)
    }

    /// Check if a module is cached.
    pub fn is_cached(&self, module_key: &str) -> bool {
        self.cache.contains_key(module_key)
    }

    /// Clear the module cache.
    pub fn clear_cache(&mut self) {
        self.cache.clear();
    }

    /// Allocate a unique file_id and global span base for an imported
    /// module and register its source. Returns (file_id, span_base).
    fn allocate_file_id(&mut self, display_name: &str, source: &str) -> (u32, u32) {
        let file_id = self.next_file_id;
        self.next_file_id += 1;
        let span_base = self.next_span_base;
        self.next_span_base = self.next_span_base.saturating_add(source.len() as u32);
        self.imported_sources.push((
            file_id,
            display_name.to_string(),
            source.to_string(),
            span_base,
        ));
        (file_id, span_base)
    }

    /// Get all imported source files for registration in the SourceMap.
    /// Returns (file_id, display_name, source, span_base) tuples sorted by file_id.
    pub fn imported_sources(&self) -> &[(u32, String, String, u32)] {
        &self.imported_sources
    }
}

/// Resolve all imports in a program.
///
/// This function:
/// 1. Collects all import declarations
/// 2. Determines which modules need to be loaded
/// 3. Loads and parses the modules
/// 4. Extracts the requested symbols
/// 5. Returns items to be merged into the program
///
/// ## Import Patterns Supported
/// - `import std::Math::Abs;` - single symbol from path
/// - `import std::Math::{Pow, Sqrt};` - multiple symbols
/// - `import std::Math::Floor as Fl;` - aliased symbol
/// - `import std::Math::{Sqrt as Sq};` - aliased in braces
/// - `import std::Array::*;` - wildcard
/// - `import std::File;` - namespace import
/// - `import std::Array as A;` - namespace alias
/// - `import defs::types::{PublicUser};` - local module import
pub fn resolve_imports(
    program: &Program,
    loader: &mut ModuleLoader,
    project_root: &Path,
    entry_path: &Path,
) -> Result<ImportResolution, String> {
    let debug = env::var("DOO_DEBUG").is_ok();

    // Set project_root on loader so stdlib discovery can search from entry point
    loader.set_project_root(project_root.to_path_buf());

    // Collect imports
    let imports: Vec<&ImportDecl> = program
        .items
        .iter()
        .filter_map(|item| {
            if let Item::Import(i) = item {
                Some(i)
            } else {
                None
            }
        })
        .collect();

    if imports.is_empty() {
        return Ok(ImportResolution::default());
    }

    if debug {}

    // Build import requests: module_key -> set of (symbol_name, (optional_alias, span))
    // IMPORTANT: Use a separate Vec to preserve source-order for processing.
    // HashMap iteration order is non-deterministic, which would break cross-module
    // extension methods (e.g., Server.oauth from Auth.doo needs Server from Http.doo
    // to be imported first).
    let mut std_import_requests: HashMap<
        String,
        HashMap<String, (Option<String>, doo_core::Span)>,
    > = HashMap::new();
    let mut std_import_order: Vec<String> = Vec::new();
    // (import_decl, module_path, path_symbols) - path_symbols are symbols extracted
    // from the import path when the last segment is a symbol name, not a file.
    // e.g., `import Models::Task;` → module=Models.doo, path_symbols=["Task"]
    let mut local_import_requests: Vec<(&ImportDecl, PathBuf, Vec<String>)> = Vec::new();
    // Every symbol a local import asks for by name: (symbol, span, module).
    let mut local_requested: Vec<(String, doo_core::Span, String)> = Vec::new();
    // Every symbol declared by any loaded local module.
    let mut local_declared: HashSet<String> = HashSet::new();

    for import in &imports {
        if import.path.is_empty() {
            continue;
        }

        if import.path[0] == "std" {
            // Standard library import - needs at least std::ModuleName
            if import.path.len() < 2 {
                continue;
            }
            let module_name = &import.path[1];
            let module_key = format!("std::{}", module_name);
            if !std_import_requests.contains_key(&module_key) {
                std_import_order.push(module_key.clone());
            }
            let symbols = std_import_requests.entry(module_key).or_default();

            // Determine what symbols are requested
            let path_symbol = if import.path.len() >= 3 {
                Some(import.path[2].clone())
            } else {
                None
            };

            if let Some(sym) = path_symbol {
                if import.wildcard {
                    // import std::Module::*
                    symbols.insert("*".to_string(), (None, import.span));
                } else {
                    // import std::Math::Abs or import std::Math::Abs as A
                    symbols.insert(sym, (import.alias.clone(), import.span));
                }
            } else if import.alias.is_some() {
                // import std::Array as A - namespace alias, import all
                symbols.insert("*".to_string(), (import.alias.clone(), import.span));
            } else if import.wildcard {
                // import std::Array::*
                symbols.insert("*".to_string(), (None, import.span));
            } else if import.items.is_empty() {
                // import std::File - namespace import, import all
                symbols.insert("*".to_string(), (None, import.span));
            } else {
                // import std::Math::{Min, Max, Sqrt as Sq}
                for item in &import.items {
                    match item {
                        ImportItem::Symbol(name) => {
                            symbols.insert(name.clone(), (None, import.span));
                        }
                        ImportItem::Alias { name, alias } => {
                            symbols.insert(name.clone(), (Some(alias.clone()), import.span));
                        }
                        ImportItem::Wildcard => {
                            symbols.insert("*".to_string(), (None, import.span));
                        }
                    }
                }
            }
        } else {
            // Local module import
            // Supports two patterns:
            //   1. Directory-based: `import defs::types::{PublicUser}` → defs/types.doo
            //   2. Symbol-from-file: `import Models::Task;` → Models.doo, symbol=Task
            //
            // Resolution order:
            //   a) Try full path as file (all segments form the file path)
            //   b) If not found, treat last segment as symbol name, rest as module path
            let mut module_path = project_root.to_path_buf();
            let mut path_symbols: Vec<String> = Vec::new();

            // Build file path from all path segments
            for segment in &import.path {
                module_path.push(segment);
            }
            module_path.set_extension("doo");

            if module_path.exists() {
                let module_label = module_path
                    .file_stem()
                    .and_then(|f| f.to_str())
                    .unwrap_or("module")
                    .to_string();
                if import.path.len() >= 2 {
                    // `use module::Symbol` — the last segment names a symbol
                    // when the module file is the path without it.
                    let without_last = {
                        let mut p = project_root.to_path_buf();
                        for seg in &import.path[..import.path.len() - 1] {
                            p.push(seg);
                        }
                        p.set_extension("doo");
                        p
                    };
                    if without_last.exists() {
                        local_requested.push((
                            import.path.last().unwrap().clone(),
                            import.span,
                            module_label.clone(),
                        ));
                    }
                }
                for item in &import.items {
                    match item {
                        ImportItem::Symbol(name) => {
                            local_requested.push((name.clone(), import.span, module_label.clone()))
                        }
                        ImportItem::Alias { name, .. } => {
                            local_requested.push((name.clone(), import.span, module_label.clone()))
                        }
                        ImportItem::Wildcard => {}
                    }
                }
                // Full path exists as a file (e.g., defs/types.doo)
                // import ModuleName with no explicit items → import all
                if import.items.is_empty() && !import.wildcard {
                    let mut symbols_with_all: Vec<String> = path_symbols.clone();
                    symbols_with_all.push("*".to_string());
                    local_import_requests.push((import, module_path, symbols_with_all));
                } else {
                    local_import_requests.push((import, module_path, path_symbols));
                }
            } else if import.path.len() >= 2 {
                // Full path not found. Try treating last segment(s) as symbol names.
                // e.g., `import Models::Task;` → Models.doo + symbol "Task"
                let mut alt_path = project_root.to_path_buf();
                for i in 0..import.path.len() - 1 {
                    alt_path.push(&import.path[i]);
                }
                alt_path.set_extension("doo");

                if alt_path.exists() {
                    let symbol = import.path.last().unwrap().clone();
                    if debug {}
                    path_symbols.push(symbol.clone());
                    let module_label = import.path[import.path.len() - 2].clone();
                    local_requested.push((symbol, import.span, module_label));
                    local_import_requests.push((import, alt_path, path_symbols));
                } else if debug {
                }
            } else if debug {
            }
        }
    }

    // Load modules and extract symbols
    let mut result = ImportResolution::default();
    // The import model is MERGE-based: every loaded module's items are
    // placed into one flat program. Names must therefore be UNIQUE
    // ACROSS MODULES — otherwise a reference resolves to whichever copy
    // happened to be merged first (import-order dependent, silently).
    // The map records which module each merged name came from:
    //   * a name re-declared by the SAME module  → skip (already merged)
    //   * a name declared by ANOTHER module      → E0505 IMPORT COLLISION
    //   * `Type.method` keys are per-method: extension impls of one
    //     type in several modules are legitimate (hash.doo and str.doo
    //     both `impl Str`) — the impl blocks all merge, the METHODS must
    //     not collide.
    // The ENTRY FILE's own top-level names are NOT seeded here: a local
    // declaration with the same name as an imported one keeps the
    // established merge semantics (the imported copy merges too and
    // wins the flat namespace's last-write), documented as a limitation
    // of the flat model in LANGUAGE_SPEC.md §13.
    let mut imported_names: HashMap<String, String> = HashMap::new();
    // The entry file's own PLAIN function names. An imported function
    // with the same name cannot merge safely: every downstream table
    // (fn_return_types, the FFI registry, MIR call binding, codegen
    // symbols) is keyed by the flat name, so one of the two silently
    // hijacks the other's call sites (a user `grow` next to
    // std::mem's `grow` linked to an undefined symbol). Types are
    // deliberately NOT seeded: a local type shadows an imported one
    // by merge order (established semantics, see LANGUAGE_SPEC §13).
    let native_fn_names: HashSet<String> = program
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Function(f) if f.associated_type.is_none() => Some(f.name.clone()),
            _ => None,
        })
        .collect();
    // The same hazard in reverse: a project import whose plain
    // function name collides with the entry file's.
    let native_fn_collision = |f: &FunctionDecl, module: &str|
     -> Option<CompilerError> {
        native_fn_names.contains(&f.name).then(|| {
            CompilerError::new(
                ErrorCode::ImportCollision,
                format!(
                    "function `{}` is declared in this file and also in `{}`: the flat module merge cannot host both (every call site would bind to one of them silently)",
                    f.name, module
                ),
                f.span,
            )
            .with_suggestion(format!(
                "rename this function, or import `{}` with an alias",
                f.name
            ))
        })
    };
    // A std module that IS the entry file must not be imported again:
    // the entry's own items are the module's items (the prelude names
    // them too). Merging both copies would double every declaration.
    let entry_canonical = entry_path.canonicalize().unwrap_or_else(|_| entry_path.to_path_buf());
    let is_self_import = |loader: &ModuleLoader, module_key: &str| -> bool {
        let Some(name) = module_key.strip_prefix("std::") else {
            return false;
        };
        let Ok(stdlib) = loader.stdlib_dir() else {
            return false;
        };
        stdlib.join(format!("{}.doo", name)).canonicalize().map(|p| p == entry_canonical).unwrap_or(false)
    };

    // Process standard library imports (in source order — NOT HashMap order!)
    // Source order ensures that cross-module extension methods work correctly:
    // e.g., `import std::Http::{Server}` must be processed before `import std::Auth::{Jwt}`
    // so that Server.oauth from Auth.doo is found via the cross-module type check.
    for module_key in &std_import_order {
        let origin_start = result.items.len();
        let requested = match std_import_requests.get(module_key) {
            Some(r) => r,
            None => continue,
        };
        // The entry file IS this module (e.g. `doo check
        // library/std/array.doo` with the array prelude): importing it
        // again would merge a second copy of every declaration.
        if is_self_import(loader, module_key) {
            continue;
        }
        // Load the module
        let module_program = match loader.load_module(module_key) {
            Ok(p) => p,
            Err(e) => {
                let code = if e.contains("not found") {
                    ErrorCode::ModuleNotFound
                } else if e.contains("Invalid module key") {
                    ErrorCode::InvalidImportPath
                } else {
                    ErrorCode::IoError
                };
                result.errors.push(CompilerError::new(
                    code,
                    format!("failed to load '{}': {}", module_key, e),
                    doo_core::Span::dummy(),
                ));
                continue;
            }
        };

        let import_all = requested.contains_key("*");

        // Collect all available symbol names in the module for ImportNotFound check
        let mut available_names: HashSet<String> = HashSet::new();
        for item in &module_program.items {
            match item {
                Item::Function(f) => {
                    available_names.insert(f.name.clone());
                }
                Item::Struct(s) => {
                    available_names.insert(s.name.clone());
                }
                Item::Enum(e) => {
                    available_names.insert(e.name.clone());
                }
                _ => {}
            }
        }

        // Check for ImportNotFound + PrivateImport on explicitly requested
        // symbols. Runs even when the module is imported as a whole: the
        // prelude requests `*` of every core module, and that must not
        // hide a misspelled explicit symbol.
        {
            for (sym_name, (_, span)) in requested.iter() {
                if sym_name == "*" {
                    continue;
                }
                if !available_names.contains(sym_name) {
                    // Symbol not found in module
                    result.errors.push(
                        CompilerError::new(
                            ErrorCode::ImportNotFound,
                            format!("'{}' not found in module '{}'", sym_name, module_key),
                            *span,
                        )
                        .with_suggestion(format!("check available exports in {}", module_key)),
                    );
                } else {
                    // Symbol found — it must be declared `pub` (the
                    // declaration's visibility flag, never its spelling).
                    let decl_is_public = module_program.items.iter().any(|item| match item {
                        Item::Function(f) if f.name == *sym_name => f.is_public,
                        Item::Struct(s) if s.name == *sym_name => s.is_public,
                        Item::Enum(e) if e.name == *sym_name => e.is_public,
                        Item::Const(c) if c.name == *sym_name => c.is_public,
                        Item::Static(st) if st.name == *sym_name => st.is_public,
                        Item::Interface(i) if i.name == *sym_name => i.is_public,
                        _ => false,
                    });
                    if !decl_is_public {
                        result.errors.push(
                            CompilerError::new(
                                ErrorCode::PrivateImport,
                                format!("'{}' is private (not declared `pub` in module '{}')", sym_name, module_key),
                                *span,
                            )
                            .with_suggestion(format!("declare `{}` with `pub` in {}", sym_name, module_key)),
                        );
                    }
                }
            }
        }

    // First pass: collect struct/enum names that will be imported
        // so we can also import their associated functions
        let mut imported_type_names: HashSet<String> = HashSet::new();
        for item in &module_program.items {
            match item {
                Item::Struct(s) => {
                    // Auto-import the module's primary struct (name matches module key)
                    // This allows `import std::Database::{DatabaseError}` to also make
                    // Database::postgres() and Database::get() available
                    let is_primary_struct = s.name == *module_key;
                    let is_wanted =
                        import_all || requested.contains_key(&s.name) || is_primary_struct;
                    if is_wanted {
                        imported_type_names.insert(s.name.clone());
                    }
                }
                Item::Enum(e) => {
                    let is_wanted = import_all || requested.contains_key(&e.name);
                    if is_wanted {
                        imported_type_names.insert(e.name.clone());
                    }
                }
                _ => {}
            }
        }

        // Also include types from previously imported modules so that
        // cross-module extension methods get imported automatically.
        // E.g., `Server` from Http.doo should allow `Server.oauth` from Auth.doo
        // to be imported when `import std::Auth::{Jwt}` is used.
        for item in &result.items {
            match item {
                Item::Struct(s) => {
                    imported_type_names.insert(s.name.clone());
                }
                Item::Enum(e) => {
                    imported_type_names.insert(e.name.clone());
                }
                _ => {}
            }
        }

        // Second pass: extract requested items including associated functions
        for item in &module_program.items {
            match item {
                Item::Function(f) => {
                    // Public = starts with uppercase (PascalCase)
                    let is_public = f.is_public;

                    // Check if this is an associated function for an imported type
                    let is_associated_with_imported_type = f
                        .associated_type
                        .as_ref()
                        .map(|t| imported_type_names.contains(t))
                        .unwrap_or(false);

                    // Check if this function is explicitly requested by name
                    // This allows importing associated functions like `postgres` from Database
                    // even if the struct itself isn't imported
                    let is_explicitly_requested = requested.contains_key(&f.name);

                    let is_wanted =
                        import_all || is_explicitly_requested || is_associated_with_imported_type;

                    // Create a unique key for the function to avoid duplicates.
                    // Include param count so overloaded methods (same name, different arity)
                    // can coexist — e.g., Server.oauth with 2 params and Server.oauth with 3 params.
                    let func_key = if let Some(ref assoc_type) = f.associated_type {
                        format!("{}.{}:{}", assoc_type, f.name, f.params.len())
                    } else {
                        format!("{}:{}", f.name, f.params.len())
                    };
                    // Collision identity: a PLAIN function's name (the flat
                    // namespace has no cross-module overloading), but the
                    // per-type key for associated functions (overloads on
                    // one type coexist).
                    let collision_key = if f.associated_type.is_some() {
                        func_key.clone()
                    } else {
                        f.name.clone()
                    };

                    // Every item of a loaded module is merged: a public
                    // function's body may use private helpers. Visibility
                    // is enforced at the USE SITE (lowering/namespaces.rs)
                    // against the declaration's `pub` flag.
                    let _ = (is_explicitly_requested, is_public, is_associated_with_imported_type, is_wanted);
                    if let Some(e) = native_fn_collision(f, module_key) {
                        // Report, but still merge: the compile aborts on
                        // this error; skipping the merge would cascade
                        // unrelated resolution errors inside the module.
                        result.errors.push(e);
                    }
                    match claim_name(&mut imported_names, &collision_key, "function", module_key, f.span) {
                        Ok(true) => {
                            // Check if this function has an alias
                            // e.g., `import std::Math::{Sqrt as Sq}` or `import std::Math::Floor as Fl`
                            // If so, push both the original (for namespace access) and a renamed copy
                            if let Some((Some(alias), _)) = requested.get(&f.name) {
                                // The alias occupies its own name in the flat namespace.
                                if let Err(e) = claim_name(&mut imported_names, alias, "import alias", module_key, f.span) {
                                    result.errors.push(e);
                                }
                                // Push original for qualified access (e.g., Math::Sqrt)
                                result.items.push(item.clone());
                                // Push aliased copy for direct access (e.g., Sq)
                                let mut aliased_func = f.clone();
                                aliased_func.name = alias.clone();
                                result.items.push(Item::Function(aliased_func));
                            } else {
                                result.items.push(item.clone());
                            }
                        }
                        Ok(false) => {}
                        Err(e) => result.errors.push(e),
                    }
                }
                Item::Struct(s) => {
                    let is_primary_struct = s.name == *module_key;
                    let is_wanted =
                        import_all || requested.contains_key(&s.name) || is_primary_struct;
                    if is_wanted {
                        match claim_name(&mut imported_names, &s.name, "struct", module_key, s.span) {
                            Ok(true) => result.items.push(item.clone()),
                            Ok(false) => {}
                            Err(e) => result.errors.push(e),
                        }
                    }
                }
                Item::Enum(e) => {
                    let is_wanted = import_all || requested.contains_key(&e.name);
                    if is_wanted {
                        match claim_name(&mut imported_names, &e.name, "enum", module_key, e.span) {
                            Ok(true) => result.items.push(item.clone()),
                            Ok(false) => {}
                            Err(e) => result.errors.push(e),
                        }
                    }
                }
                Item::Const(c) => {
                    // Private items are merged too: a public function's body
                    // may use them. What other modules may *refer to* is
                    // enforced at the use site (lowering/namespaces.rs).
                    match claim_name(&mut imported_names, &c.name, "const", module_key, c.span) {
                        Ok(true) => result.items.push(item.clone()),
                        Ok(false) => {}
                        Err(e) => result.errors.push(e),
                    }
                }
                Item::Static(s) => {
                    match claim_name(&mut imported_names, &s.name, "static", module_key, s.span) {
                        Ok(true) => result.items.push(item.clone()),
                        Ok(false) => {}
                        Err(e) => result.errors.push(e),
                    }
                }
                Item::Import(_) | Item::Statement(_) => {
                    // Don't re-export
                }
                Item::Impl(i) => {
                    // Impl blocks define a type's methods — they must travel
                    // WITH their struct into the merged program, or std types
                    // (Array<T>) arrive as dead data with no behavior.
                    // Several modules may each `impl` the SAME type
                    // (extension impls: hash.doo and str.doo both
                    // `impl Str`) — every impl block merges; the METHODS
                    // must not collide across modules.
                    let mut method_collision = None;
                    for m in &i.methods {
                        let mkey = format!("{}.{}:{}", i.struct_name, m.name, m.params.len());
                        if let Err(e) =
                            claim_name(&mut imported_names, &mkey, "method", module_key, m.span)
                        {
                            method_collision = Some(e);
                            break;
                        }
                    }
                    result.items.push(item.clone());
                    if let Some(e) = method_collision {
                        result.errors.push(e);
                    }
                }
                Item::Interface(i) => {
                    let is_wanted = import_all || requested.contains_key(&i.name);
                    if is_wanted {
                        match claim_name(&mut imported_names, &i.name, "interface", module_key, i.span) {
                            Ok(true) => result.items.push(item.clone()),
                            Ok(false) => {}
                            Err(e) => result.errors.push(e),
                        }
                    }
                }
            }
        }
        result.origins.push((origin_start, result.items.len(), module_key.clone()));
    }

    // Process local module imports
    // Track visited modules to prevent infinite loops
    let mut visited_modules: HashSet<PathBuf> = HashSet::new();
    // Each entry: (module_path, path_symbols, import_chain_for_circular_detection, origin_span)
    let mut pending_modules: Vec<(PathBuf, Vec<String>, Vec<PathBuf>, doo_core::Span)> =
        local_import_requests
            .iter()
            .map(|(import_decl, path, symbols)| {
                (path.clone(), symbols.clone(), vec![], import_decl.span)
            })
            .collect();

    // Visibility of explicitly requested local symbols is checked when the
    // module is loaded (against the declaration's `pub` flag), because a
    // requested symbol may also arrive through a nested import.

    // Track std imports discovered in nested local modules
    // These need to be processed after the local module loop
    let mut nested_std_import_requests: HashMap<
        String,
        HashMap<String, (Option<String>, doo_core::Span)>,
    > = HashMap::new();
    let mut nested_std_import_order: Vec<String> = Vec::new();

    while let Some((module_path, path_symbols, import_chain, origin_span)) = pending_modules.pop()
    {
        // Skip if already visited
        let canonical_path = module_path
            .canonicalize()
            .unwrap_or_else(|_| module_path.clone());
        if visited_modules.contains(&canonical_path) {
            continue;
        }
        visited_modules.insert(canonical_path.clone());

        // Read and parse the local module
        let source = match fs::read_to_string(&module_path) {
            Ok(s) => s,
            Err(e) => {
                result.errors.push(CompilerError::new(
                    ErrorCode::ModuleNotFound,
                    format!("failed to read module '{}': {}", module_path.display(), e),
                    doo_core::Span::dummy(),
                ));
                continue;
            }
        };

        let module_display_name = module_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("module.doo");
        let (file_id, span_base) = loader.allocate_file_id(module_display_name, &source);
        let mut parser = Parser::new_with_span_offset(&source, file_id, span_base);
        let module_program = match parser.parse_program() {
            Ok(p) => p,
            Err(e) => {
                let msg = e
                    .first()
                    .map(|err| err.message.clone())
                    .unwrap_or_else(|| "unknown parse error".to_string());
                result.errors.push(CompilerError::new(
                    ErrorCode::IoError,
                    format!(
                        "failed to parse module '{}': {}",
                        module_path.display(),
                        msg
                    ),
                    doo_core::Span::dummy(),
                ));
                continue;
            }
        };

        // Check for parser errors even on Ok result
        if !parser.errors().is_empty() {
            for err in parser.errors() {}
        }

        // DEBUG: Show parsed functions and their bodies
        if debug {
            for item in &module_program.items {
                if let Item::Function(f) = item {
                    for (i, stmt) in f.body.iter().enumerate() {}
                }
            }
        }

        // CRITICAL: Process nested imports from this module
        // This ensures transitive dependencies (e.g., User from directory.doo importing models::user)
        // are loaded into the merged program.
        // NOTE: Nested imports are resolved relative to project_root, not the current module's parent

        // Build the import chain for circular detection: current chain + this module
        let mut nested_chain = import_chain.clone();
        nested_chain.push(canonical_path.clone());

        for item in &module_program.items {
            if let Item::Import(nested_import) = item {
                if nested_import.path.is_empty() {
                    continue;
                }

                // Collect std library imports from nested modules for deferred processing
                if nested_import.path[0] == "std" {
                    if nested_import.path.len() >= 2 {
                        let module_name = &nested_import.path[1];
                        let module_key = format!("std::{}", module_name);
                        if !nested_std_import_requests.contains_key(&module_key) {
                            nested_std_import_order.push(module_key.clone());
                        }
                        let symbols = nested_std_import_requests.entry(module_key).or_default();

                        let path_symbol = if nested_import.path.len() >= 3 {
                            Some(nested_import.path[2].clone())
                        } else {
                            None
                        };

                        if let Some(sym) = path_symbol {
                            if nested_import.wildcard {
                                symbols.insert("*".to_string(), (None, nested_import.span));
                            } else {
                                symbols
                                    .insert(sym, (nested_import.alias.clone(), nested_import.span));
                            }
                        } else if nested_import.alias.is_some() {
                            symbols.insert(
                                "*".to_string(),
                                (nested_import.alias.clone(), nested_import.span),
                            );
                        } else if nested_import.wildcard {
                            symbols.insert("*".to_string(), (None, nested_import.span));
                        } else if nested_import.items.is_empty() {
                            symbols.insert("*".to_string(), (None, nested_import.span));
                        } else {
                            for item_sym in &nested_import.items {
                                match item_sym {
                                    ImportItem::Symbol(name) => {
                                        symbols.insert(name.clone(), (None, nested_import.span));
                                    }
                                    ImportItem::Alias { name, alias } => {
                                        symbols.insert(
                                            name.clone(),
                                            (Some(alias.clone()), nested_import.span),
                                        );
                                    }
                                    ImportItem::Wildcard => {
                                        symbols.insert("*".to_string(), (None, nested_import.span));
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }

                // Build nested module path - ALWAYS from project_root
                let mut nested_module_path = project_root.to_path_buf();
                let mut nested_path_symbols: Vec<String> = Vec::new();

                for segment in &nested_import.path {
                    nested_module_path.push(segment);
                }
                nested_module_path.set_extension("doo");

                let resolved_path = if nested_module_path.exists() {
                    Some(nested_module_path)
                } else if nested_import.path.len() >= 2 {
                    // Try alternate path: treat last segment as symbol
                    let mut alt_path = project_root.to_path_buf();
                    for i in 0..nested_import.path.len() - 1 {
                        alt_path.push(&nested_import.path[i]);
                    }
                    alt_path.set_extension("doo");

                    if alt_path.exists() {
                        let symbol = nested_import.path.last().unwrap().clone();
                        nested_path_symbols.push(symbol);
                        Some(alt_path)
                    } else {
                        None
                    }
                } else {
                    None
                };

                if let Some(resolved) = resolved_path {
                    let nested_canonical =
                        resolved.canonicalize().unwrap_or_else(|_| resolved.clone());

                    // Check for circular import: if this module is in our import chain
                    if nested_chain.contains(&nested_canonical) {
                        let from_name = module_path
                            .file_stem()
                            .and_then(|f| f.to_str())
                            .unwrap_or("unknown");
                        let to_name = resolved
                            .file_stem()
                            .and_then(|f| f.to_str())
                            .unwrap_or("unknown");
                        result.errors.push(
                            CompilerError::new(
                                ErrorCode::CircularImport,
                                format!("'{}' and '{}' form a cycle", from_name, to_name),
                                origin_span,
                            )
                            .with_suggestion("extract shared types into a third module"),
                        );
                    } else if !visited_modules.contains(&nested_canonical) {
                        if debug {}
                        pending_modules.push((
                            resolved,
                            nested_path_symbols,
                            nested_chain.clone(),
                            origin_span,
                        ));
                    }
                }
            }
        }

        for item in &module_program.items {
            match item {
                Item::Function(f) => {
                    local_declared.insert(f.name.clone());
                }
                Item::Struct(s) => {
                    local_declared.insert(s.name.clone());
                }
                Item::Enum(e) => {
                    local_declared.insert(e.name.clone());
                }
                Item::Const(c) => {
                    local_declared.insert(c.name.clone());
                }
                Item::Static(st) => {
                    local_declared.insert(st.name.clone());
                }
                Item::Interface(i) => {
                    local_declared.insert(i.name.clone());
                }
                _ => {}
            }
        }
        // An explicitly requested symbol that exists here but is not
        // `pub` is a PrivateImport error (declared visibility, not spelling).
        for sym_name in path_symbols.iter().filter(|s| s.as_str() != "*") {
            let decl_is_public = module_program.items.iter().any(|item| match item {
                Item::Function(f) if f.name == *sym_name => f.is_public,
                Item::Struct(s) if s.name == *sym_name => s.is_public,
                Item::Enum(e) if e.name == *sym_name => e.is_public,
                Item::Const(c) if c.name == *sym_name => c.is_public,
                Item::Static(st) if st.name == *sym_name => st.is_public,
                _ => false,
            });
            let is_declared = module_program.items.iter().any(|item| match item {
                Item::Function(f) => f.name == *sym_name,
                Item::Struct(s) => s.name == *sym_name,
                Item::Enum(e) => e.name == *sym_name,
                Item::Const(c) => c.name == *sym_name,
                Item::Static(st) => st.name == *sym_name,
                _ => false,
            });
            if is_declared && !decl_is_public {
                result.errors.push(
                    CompilerError::new(
                        ErrorCode::PrivateImport,
                        format!("'{}' is private (not declared `pub` in module '{}')", sym_name, module_display_name),
                        origin_span,
                    )
                    .with_suggestion(format!("declare `{}` with `pub` in {}", sym_name, module_display_name)),
                );
            }
        }
        let origin_start = result.items.len();

        // Determine what symbols to import
        //
        // EVERY item of the module is merged — public and private. The Doo
        // compiler uses a merge-based import system where imported items are
        // placed into a single flat program: a public function's body calls the
        // module's private helpers and sibling types (enums, structs), so all
        // of them must be present in the merged program for codegen to work.
        //
        // The `{...}` syntax in imports documents usage intent and is checked
        // (the named symbols must exist and be `pub`, see above); what code
        // outside the module may refer to is enforced at each use site.
        let import_all = true;

        // First pass: collect the public struct/enum names, so that their
        // associated functions are recognised below.
        let mut imported_type_names: HashSet<String> = HashSet::new();
        for item in &module_program.items {
            match item {
                Item::Struct(s) => {
                    if s.is_public {
                        imported_type_names.insert(s.name.clone());
                    }
                }
                Item::Enum(e) => {
                    if e.is_public {
                        imported_type_names.insert(e.name.clone());
                    }
                }
                _ => {}
            }
        }

        // Second pass: merge every item. Same collision rules as the
        // std path: every item of the module merges (public and private
        // alike — visibility is enforced at each use site), and a name
        // declared by two different modules is a hard E0505.
        for item in &module_program.items {
            match item {
                Item::Function(f) => {
                    // Include param count so overloaded methods can coexist.
                    let func_key = if let Some(ref assoc_type) = f.associated_type {
                        format!("{}.{}:{}", assoc_type, f.name, f.params.len())
                    } else {
                        format!("{}:{}", f.name, f.params.len())
                    };
                    let collision_key = if f.associated_type.is_some() {
                        func_key.clone()
                    } else {
                        f.name.clone()
                    };
                    if let Some(e) = native_fn_collision(f, module_display_name) {
                        result.errors.push(e);
                    }
                    match claim_name(&mut imported_names, &collision_key, "function", module_display_name, f.span) {
                        Ok(true) => result.items.push(item.clone()),
                        Ok(false) => {}
                        Err(e) => result.errors.push(e),
                    }
                }
                Item::Struct(s) => {
                    match claim_name(&mut imported_names, &s.name, "struct", module_display_name, s.span) {
                        Ok(true) => result.items.push(item.clone()),
                        Ok(false) => {}
                        Err(e) => result.errors.push(e),
                    }
                }
                Item::Enum(e) => {
                    match claim_name(&mut imported_names, &e.name, "enum", module_display_name, e.span) {
                        Ok(true) => result.items.push(item.clone()),
                        Ok(false) => {}
                        Err(e) => result.errors.push(e),
                    }
                }
                Item::Const(c) => {
                    match claim_name(&mut imported_names, &c.name, "const", module_display_name, c.span) {
                        Ok(true) => result.items.push(item.clone()),
                        Ok(false) => {}
                        Err(e) => result.errors.push(e),
                    }
                }
                Item::Static(s) => {
                    match claim_name(&mut imported_names, &s.name, "static", module_display_name, s.span) {
                        Ok(true) => result.items.push(item.clone()),
                        Ok(false) => {}
                        Err(e) => result.errors.push(e),
                    }
                }
                Item::Import(_) | Item::Statement(_) => {
                    // Don't re-export
                }
                Item::Impl(i) => {
                    // Every impl block merges (extension impls across
                    // modules are legitimate); the METHODS must not
                    // collide across modules.
                    let mut method_collision = None;
                    for m in &i.methods {
                        let mkey = format!("{}.{}:{}", i.struct_name, m.name, m.params.len());
                        if let Err(e) =
                            claim_name(&mut imported_names, &mkey, "method", module_display_name, m.span)
                        {
                            method_collision = Some(e);
                            break;
                        }
                    }
                    result.items.push(item.clone());
                    if let Some(e) = method_collision {
                        result.errors.push(e);
                    }
                }
                Item::Interface(i) => {
                    match claim_name(&mut imported_names, &i.name, "interface", module_display_name, i.span) {
                        Ok(true) => result.items.push(item.clone()),
                        Ok(false) => {}
                        Err(e) => result.errors.push(e),
                    }
                }
            }
        }
        result
            .origins
            .push((origin_start, result.items.len(), module_display_name.to_string()));
    }

    // Process std imports discovered in nested local modules
    if !nested_std_import_order.is_empty() {
        if debug {}
        for module_key in &nested_std_import_order {
            let origin_start = result.items.len();
            let requested = match nested_std_import_requests.get(module_key) {
                Some(r) => r,
                None => continue,
            };
            if is_self_import(loader, module_key) {
                continue;
            }
            // Load the std module
            let module_program = match loader.load_module(module_key) {
                Ok(p) => p,
                Err(e) => {
                    let code = if e.contains("not found") {
                        ErrorCode::ModuleNotFound
                    } else if e.contains("Invalid module key") {
                        ErrorCode::InvalidImportPath
                    } else {
                        ErrorCode::IoError
                    };
                    result.errors.push(CompilerError::new(
                        code,
                        format!("failed to load '{}': {}", module_key, e),
                        doo_core::Span::dummy(),
                    ));
                    continue;
                }
            };

            let import_all = requested.contains_key("*");

            // First pass: collect struct/enum type names for associated function resolution
            let mut imported_type_names: HashSet<String> = HashSet::new();
            for item in &module_program.items {
                match item {
                    Item::Struct(s) => {
                        let is_primary_struct = s.name == *module_key;
                        let is_wanted =
                            import_all || requested.contains_key(&s.name) || is_primary_struct;
                        if is_wanted {
                            imported_type_names.insert(s.name.clone());
                        }
                    }
                    Item::Enum(e) => {
                        let is_wanted = import_all || requested.contains_key(&e.name);
                        if is_wanted {
                            imported_type_names.insert(e.name.clone());
                        }
                    }
                    _ => {}
                }
            }

            // Include types from previously imported items for cross-module methods
            for item in &result.items {
                match item {
                    Item::Struct(s) => {
                        imported_type_names.insert(s.name.clone());
                    }
                    Item::Enum(e) => {
                        imported_type_names.insert(e.name.clone());
                    }
                    _ => {}
                }
            }

            // Second pass: extract requested items (same collision rules
            // as the std path).
            for item in &module_program.items {
                match item {
                    Item::Function(f) => {
                        let is_public = f.is_public;

                        let is_associated_with_imported_type = f
                            .associated_type
                            .as_ref()
                            .map(|t| imported_type_names.contains(t))
                            .unwrap_or(false);

                        let is_explicitly_requested = requested.contains_key(&f.name);

                        let is_wanted = import_all
                            || is_explicitly_requested
                            || is_associated_with_imported_type;

                        let func_key = if let Some(ref assoc_type) = f.associated_type {
                            format!("{}.{}:{}", assoc_type, f.name, f.params.len())
                        } else {
                            format!("{}:{}", f.name, f.params.len())
                        };
                        let collision_key = if f.associated_type.is_some() {
                            func_key.clone()
                        } else {
                            f.name.clone()
                        };
                        let _ = (is_explicitly_requested, is_public, is_associated_with_imported_type, is_wanted);
                        if let Some(e) = native_fn_collision(f, module_key) {
                            result.errors.push(e);
                        }
                        match claim_name(&mut imported_names, &collision_key, "function", module_key, f.span) {
                            Ok(true) => result.items.push(item.clone()),
                            Ok(false) => {}
                            Err(e) => result.errors.push(e),
                        }
                    }
                    Item::Struct(s) => {
                        let is_wanted = import_all || requested.contains_key(&s.name);
                        if is_wanted {
                            match claim_name(&mut imported_names, &s.name, "struct", module_key, s.span) {
                                Ok(true) => result.items.push(item.clone()),
                                Ok(false) => {}
                                Err(e) => result.errors.push(e),
                            }
                        }
                    }
                    Item::Enum(e) => {
                        let is_wanted = import_all || requested.contains_key(&e.name);
                        if is_wanted {
                            match claim_name(&mut imported_names, &e.name, "enum", module_key, e.span) {
                                Ok(true) => result.items.push(item.clone()),
                                Ok(false) => {}
                                Err(e) => result.errors.push(e),
                            }
                        }
                    }
                    Item::Const(c) => {
                        let is_wanted = import_all || requested.contains_key(&c.name);
                        if is_wanted {
                            match claim_name(&mut imported_names, &c.name, "const", module_key, c.span) {
                                Ok(true) => result.items.push(item.clone()),
                                Ok(false) => {}
                                Err(e) => result.errors.push(e),
                            }
                        }
                    }
                    Item::Static(s) => {
                        let is_wanted = import_all || requested.contains_key(&s.name);
                        if is_wanted {
                            match claim_name(&mut imported_names, &s.name, "static", module_key, s.span) {
                                Ok(true) => result.items.push(item.clone()),
                                Ok(false) => {}
                                Err(e) => result.errors.push(e),
                            }
                        }
                    }
                    Item::Import(_) | Item::Statement(_) => {
                        // Don't re-export
                    }
                    Item::Impl(i) => {
                        // Every impl block merges; the METHODS must not
                        // collide across modules.
                        let mut method_collision = None;
                        for m in &i.methods {
                            let mkey = format!("{}.{}:{}", i.struct_name, m.name, m.params.len());
                            if let Err(e) =
                                claim_name(&mut imported_names, &mkey, "method", module_key, m.span)
                            {
                                method_collision = Some(e);
                                break;
                            }
                        }
                        result.items.push(item.clone());
                        if let Some(e) = method_collision {
                            result.errors.push(e);
                        }
                    }
                    Item::Interface(i) => {
                        let is_wanted = import_all || requested.contains_key(&i.name);
                        if is_wanted {
                            match claim_name(&mut imported_names, &i.name, "interface", module_key, i.span) {
                                Ok(true) => result.items.push(item.clone()),
                                Ok(false) => {}
                                Err(e) => result.errors.push(e),
                            }
                        }
                    }
                }
            }
            result.origins.push((origin_start, result.items.len(), module_key.clone()));
        }
    }

    // A local symbol that was requested by name but declared by no loaded
    // module is an ImportNotFound error (missing imports are errors).
    for (sym, span, module_label) in &local_requested {
        if !local_declared.contains(sym) {
            result.errors.push(
                CompilerError::new(
                    ErrorCode::ImportNotFound,
                    format!("'{}' not found in module '{}'", sym, module_label),
                    *span,
                )
                .with_suggestion(format!("check the declarations in {}.doo", module_label)),
            );
        }
    }

    if debug {}

    Ok(result)
}

/// Narrow a full-import span to just the symbol name at the end.
/// e.g. `import defs::types::internalState;` -> caret on `internalState` only.
fn narrow_span_to_symbol(full_span: &Span, sym_name: &str) -> Span {
    let sym_len = sym_name.len() as u32;
    let span_len = full_span.end.saturating_sub(full_span.start);
    if span_len > sym_len + 1 {
        let sym_start = full_span.end.saturating_sub(sym_len).saturating_sub(1);
        Span::new(sym_start, full_span.end.saturating_sub(1))
    } else {
        *full_span
    }
}

/// Locate the standard library directory.
/// Searches upwards from the executable to find the workspace root.
fn find_stdlib_path() -> Option<PathBuf> {
    // Walk upwards from the executable to find workspace root (dev mode)
    if let Ok(exe) = std::env::current_exe() {
        let mut current = exe.parent().map(|p| p.to_path_buf());
        while let Some(dir) = current {
            let std_path = dir.join("library/std");
            if std_path.exists() && std_path.is_dir() {
                return Some(std_path);
            }
            current = dir.parent().map(|p| p.to_path_buf());
        }
    }

    // Fallback: check relative to CWD
    let dev_path = PathBuf::from("library/std");
    if dev_path.exists() {
        return Some(dev_path);
    }

    None
}

/// Load all standard library .doo files into the AST.
pub fn load_stdlib() -> Vec<doo_frontend::ast::Item> {
    let mut items = Vec::new();

    let std_path = find_stdlib_path();
    doo_debug!("loader", "stdlib path: {:?}", std_path);

    if let Some(std_path) = std_path {
        if let Ok(entries) = std::fs::read_dir(&std_path) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("doo") {
                    doo_debug!("loader", "loading std file: {:?}", path);
                    if let Ok(source) = std::fs::read_to_string(&path) {
                        let mut parser = doo_frontend::Parser::new(&source, 9999);
                        match parser.parse_program() {
                            Ok(program) => {
                                doo_debug!(
                                    "loader",
                                    "parsed {} items from {:?}",
                                    program.items.len(),
                                    path
                                );
                                items.extend(program.items);
                            }
                            Err(e) => {
                                eprintln!(
                                    "Warning: Failed to parse std file {}: {:?}",
                                    path.display(),
                                    e
                                );
                            }
                        }
                    }
                }
            }
        } else {
            doo_debug!("loader", "failed to read directory: {}", std_path.display());
        }
    }

    items
}
