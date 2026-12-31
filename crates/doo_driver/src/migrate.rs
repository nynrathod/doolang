//! `doo migrate` — AST- and token-aware source migration for the
//! language-wide naming and namespace rules.
//!
//! The tool never edits text blindly. It lexes the file with the real
//! lexer (strings, comments and interpolated templates are therefore
//! never touched), parses it with the real parser to build the file's
//! symbol table (every declared type, function, method, field, const,
//! static, variant, parameter and local), and rewrites *identifier
//! tokens* only, classified by their syntactic position:
//!
//! | position | table |
//! |---|---|
//! | after `.` | methods, then fields |
//! | after `::` | namespace members (functions, variants, consts, methods) |
//! | after `fn` / `struct` / `enum` / `impl` / `interface` | declared types/functions |
//! | after `const` / `static` | consts/statics |
//! | after `:` / `->` / `<` (type positions) | types and type parameters |
//! | everywhere else | variables, parameters, then functions |
//!
//! It also rewrites `Type.method(...)` / `Module.func(...)` /
//! `Enum.Variant` written with a dot — when the first identifier names a
//! declared or imported type/module and is not a local — into `::`
//! paths, turns `import` into `use`, lowercases std module names in
//! `use` paths, and (with `--pub` / `--private-fields`) adds visibility
//! markers. `--report` writes every rename as JSON; `--dry-run` prints
//! the summary and writes nothing.

use crate::loader::ModuleLoader;
use clap::Args;
use doo_core::naming;
use doo_frontend::ast::{ElseBranch, Expr, ExprKind, Item, PatternKind, Stmt, StmtKind};
use doo_frontend::lexer::{Lexer, Token, TokenKind};
use doo_frontend::Parser;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Std modules whose types are namespaces for every file (prelude).
const PRELUDE_MODULES: &[&str] = &["core", "array", "ptr", "mem", "map", "hash", "set"];

#[derive(Debug, Args)]
pub struct MigrateArgs {
    /// Files or directories (recursively) to migrate.
    pub paths: Vec<String>,
    /// Report the renames without writing anything.
    #[arg(long)]
    pub dry_run: bool,
    /// Write the JSON rename report to this file.
    #[arg(long)]
    pub report: Option<String>,
    /// Mark every top-level declaration and impl method `pub`.
    #[arg(long)]
    pub r#pub: bool,
    /// Comma-separated declarations (`name` or `Type.name`) that stay private with `--pub`.
    #[arg(long, value_delimiter = ',')]
    pub private: Vec<String>,
    /// Mark every struct field private (`#name`).
    #[arg(long)]
    pub private_fields: bool,
    /// Extra namespace names (types/modules) for the dot-to-`::` rewrite.
    #[arg(long, value_delimiter = ',')]
    pub namespaces: Vec<String>,
    /// A report written by an earlier `doo migrate --report` run (e.g. the
    /// standard library's): its renames apply here too, so code using
    /// those declarations is renamed consistently.
    #[arg(long)]
    pub rename_map: Option<String>,
}

/// One rename: `(kind, old, new)`.
pub type Rename = (String, String, String);

/// A report entry (see `--rename-map`).
#[derive(serde::Deserialize)]
struct RenameEntry {
    kind: String,
    from: String,
    to: String,
}

/// Rename tables of one file, by syntactic class.
#[derive(Debug, Default, Clone)]
struct Tables {
    functions: BTreeMap<String, String>,
    methods: BTreeMap<String, String>,
    members: BTreeMap<String, String>,
    types: BTreeMap<String, String>,
    consts: BTreeMap<String, String>,
    values: BTreeMap<String, String>,
    namespaces: BTreeSet<String>,
    /// Every variable/parameter name, renamed or not (a local never
    /// names a namespace).
    locals: BTreeSet<String>,
}

impl Tables {
    fn record(
        &mut self,
        renames: &mut Vec<Rename>,
        kind: &str,
        old: &str,
        new: String,
        which: fn(&mut Tables) -> &mut BTreeMap<String, String>,
    ) {
        if old == new {
            return;
        }
        which(self).insert(old.to_string(), new.clone());
        renames.push((kind.to_string(), old.to_string(), new));
    }
}

#[derive(Debug, Default)]
struct Summary {
    renames: usize,
    dot_paths: usize,
    imports: usize,
    module_names: usize,
    pubs: usize,
    private_fields: usize,
}

struct Edit {
    start: u32,
    end: u32,
    text: String,
}

// ---------------------------------------------------------------------------
// Symbol collection
// ---------------------------------------------------------------------------

fn collect_pattern(p: &doo_frontend::ast::Pattern, t: &mut Tables, r: &mut Vec<Rename>) {
    match &p.kind {
        PatternKind::Ident(n) => {
            t.locals.insert(n.clone());
            t.record(r, "variable", n, naming::to_snake_case(n), |t| &mut t.values)
        }
        PatternKind::Bind { name, .. } => {
            t.locals.insert(name.clone());
            t.record(r, "variable", name, naming::to_snake_case(name), |t| &mut t.values)
        }
        PatternKind::Tuple(ps) | PatternKind::Or(ps) => {
            for q in ps {
                collect_pattern(q, t, r);
            }
        }
        _ => {}
    }
}

fn walk_expr(e: &Expr, t: &mut Tables, r: &mut Vec<Rename>) {
    match &e.kind {
        ExprKind::Closure { params, body, .. } => {
            for (p, _) in params {
                t.locals.insert(p.clone());
                t.record(r, "parameter", p, naming::to_snake_case(p), |t| &mut t.values);
            }
            walk_expr(body, t, r);
        }
        ExprKind::Binary { left, right, .. } => {
            walk_expr(left, t, r);
            walk_expr(right, t, r);
        }
        ExprKind::Unary { expr, .. } => walk_expr(expr, t, r),
        ExprKind::Call { func, args } => {
            walk_expr(func, t, r);
            for a in args {
                walk_expr(a, t, r);
            }
        }
        ExprKind::MethodCall { object, args, .. } => {
            walk_expr(object, t, r);
            for a in args {
                walk_expr(a, t, r);
            }
        }
        ExprKind::Field { object, .. } | ExprKind::Path { object, .. } => walk_expr(object, t, r),
        ExprKind::Index { object, index } => {
            walk_expr(object, t, r);
            walk_expr(index, t, r);
        }
        ExprKind::ArrayLit(xs) | ExprKind::SetLit(xs) => xs.iter().for_each(|x| walk_expr(x, t, r)),
        ExprKind::MapLit(entries) => {
            for (k, v) in entries {
                walk_expr(k, t, r);
                walk_expr(v, t, r);
            }
        }
        ExprKind::StructLit { fields, .. } => {
            for (_, v) in fields {
                walk_expr(v, t, r);
            }
        }
        ExprKind::IfExpr { condition, then_branch, else_branch } => {
            walk_expr(condition, t, r);
            walk_expr(then_branch, t, r);
            if let Some(x) = else_branch {
                walk_expr(x, t, r);
            }
        }
        ExprKind::Ternary { condition, then_expr, else_expr } => {
            walk_expr(condition, t, r);
            walk_expr(then_expr, t, r);
            walk_expr(else_expr, t, r);
        }
        _ => {}
    }
}

fn walk_stmt(s: &Stmt, t: &mut Tables, r: &mut Vec<Rename>) {
    match &s.kind {
        StmtKind::Let { pattern, value, .. } => {
            collect_pattern(pattern, t, r);
            walk_expr(value, t, r);
        }
        StmtKind::StructDecl(d) => {
            t.record(r, "type", &d.name, naming::to_pascal_case(&d.name), |t| &mut t.types);
            for f in &d.fields {
                t.record(r, "field", &f.name, naming::to_snake_case(&f.name), |t| &mut t.values);
            }
        }
        StmtKind::EnumDecl(d) => {
            t.record(r, "type", &d.name, naming::to_pascal_case(&d.name), |t| &mut t.types);
            for v in &d.variants {
                t.record(r, "variant", &v.name, naming::to_pascal_case(&v.name), |t| &mut t.members);
            }
        }
        StmtKind::Expr(e) => walk_expr(e, t, r),
        StmtKind::Return(exprs) => exprs.iter().for_each(|e| walk_expr(e, t, r)),
        StmtKind::If { condition, then_block, else_branch } => {
            walk_expr(condition, t, r);
            then_block.iter().for_each(|s| walk_stmt(s, t, r));
            match else_branch {
                Some(ElseBranch::Block(b)) => b.iter().for_each(|s| walk_stmt(s, t, r)),
                Some(ElseBranch::ElseIf(st)) => walk_stmt(st, t, r),
                None => {}
            }
        }
        StmtKind::For { pattern, iterable, body, .. } => {
            collect_pattern(pattern, t, r);
            if let Some(it) = iterable {
                walk_expr(it, t, r);
            }
            body.iter().for_each(|s| walk_stmt(s, t, r));
        }
        StmtKind::Block(b) => b.iter().for_each(|s| walk_stmt(s, t, r)),
        StmtKind::Assign { target, value } | StmtKind::CompoundAssign { target, value, .. } => {
            collect_pattern(target, t, r);
            walk_expr(value, t, r);
        }
        _ => {}
    }
}

/// Build the symbol tables of a parsed program.
fn collect_program(program: &doo_frontend::ast::Program, extra_namespaces: &BTreeSet<String>, t: &mut Tables, r: &mut Vec<Rename>, walk_bodies: bool) {
    for item in &program.items {
        match item {
            Item::Function(f) => {
                if let Some(ty) = &f.associated_type {
                    t.namespaces.insert(ty.clone());
                    t.record(r, "method", &f.name, naming::to_snake_case(&f.name), |t| &mut t.methods);
                } else {
                    t.record(r, "function", &f.name, naming::to_snake_case(&f.name), |t| &mut t.functions);
                }
                for tp in &f.type_params {
                    t.record(r, "type parameter", &tp.name, naming::to_pascal_case(&tp.name), |t| &mut t.types);
                }
                if walk_bodies {
                    for (p, _) in &f.params {
                        t.locals.insert(p.clone());
                        t.record(r, "parameter", p, naming::to_snake_case(p), |t| &mut t.values);
                    }
                    f.body.iter().for_each(|s| walk_stmt(s, t, r));
                }
            }
            Item::Struct(s) => {
                t.namespaces.insert(naming::to_pascal_case(&s.name));
                t.record(r, "type", &s.name, naming::to_pascal_case(&s.name), |t| &mut t.types);
                for tp in &s.type_params {
                    t.record(r, "type parameter", &tp.name, naming::to_pascal_case(&tp.name), |t| &mut t.types);
                }
                for field in &s.fields {
                    t.record(r, "field", &field.name, naming::to_snake_case(&field.name), |t| &mut t.values);
                }
            }
            Item::Enum(e) => {
                t.namespaces.insert(naming::to_pascal_case(&e.name));
                t.record(r, "type", &e.name, naming::to_pascal_case(&e.name), |t| &mut t.types);
                for v in &e.variants {
                    t.record(r, "variant", &v.name, naming::to_pascal_case(&v.name), |t| &mut t.members);
                }
            }
            Item::Interface(i) => {
                t.record(r, "type", &i.name, naming::to_pascal_case(&i.name), |t| &mut t.types);
            }
            Item::Const(c) => {
                let new = naming::to_screaming_snake_case(&c.name);
                t.record(r, "const", &c.name, new.clone(), |t| &mut t.consts);
                t.record(r, "const", &c.name, new, |t| &mut t.members);
            }
            Item::Static(st) => {
                let new = naming::to_screaming_snake_case(&st.name);
                t.record(r, "static", &st.name, new.clone(), |t| &mut t.consts);
                t.record(r, "static", &st.name, new, |t| &mut t.members);
            }
            Item::Impl(im) => {
                t.namespaces.insert(im.struct_name.clone());
                for m in &im.methods {
                    let new = naming::to_snake_case(&m.name);
                    t.record(r, "method", &m.name, new.clone(), |t| &mut t.methods);
                    t.record(r, "method", &m.name, new, |t| &mut t.members);
                    for tp in &m.type_params {
                        t.record(r, "type parameter", &tp.name, naming::to_pascal_case(&tp.name), |t| &mut t.types);
                    }
                    if walk_bodies {
                        for (p, _) in &m.params {
                            t.locals.insert(p.clone());
                            t.record(r, "parameter", p, naming::to_snake_case(p), |t| &mut t.values);
                        }
                        m.body.iter().for_each(|s| walk_stmt(s, t, r));
                    }
                }
            }
            Item::Import(i) => {
                for seg in &i.path {
                    if seg != "std" {
                        t.namespaces.insert(seg.clone());
                    }
                }
            }
            _ => {}
        }
    }
    for n in extra_namespaces {
        t.namespaces.insert(n.clone());
    }
    for (old, new) in t.functions.clone() {
        t.members.insert(old, new);
    }
}

/// Namespaces every file may qualify: the std types (declared by the
/// prelude modules) and both spellings of the std module names.
fn builtin_namespaces(stdlib: Option<&Path>) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut namespaces: BTreeSet<String> = BTreeSet::new();
    let mut std_types: BTreeSet<String> = BTreeSet::new();
    for m in doo_core::constants::STD_MODULES {
        namespaces.insert(m.to_string());
        namespaces.insert(naming::to_pascal_case(m));
    }
    if let Some(dir) = stdlib {
        let mut loader = ModuleLoader::new();
        loader.set_stdlib_path(dir.to_path_buf());
        for module in PRELUDE_MODULES {
            if let Ok(program) = loader.load_module(&format!("std::{}", module)) {
                for item in &program.items {
                    match item {
                        Item::Struct(s) => {
                            std_types.insert(s.name.clone());
                        }
                        Item::Enum(e) => {
                            std_types.insert(e.name.clone());
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    namespaces.extend(std_types.iter().cloned());
    (namespaces, std_types)
}

fn stdlib_dir() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("DOO_STDLIB_PATH") {
        let p = PathBuf::from(p);
        if p.join("array.doo").exists() {
            return Some(p);
        }
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(root) = exe.parent().and_then(|p| p.parent()).and_then(|p| p.parent()) {
            candidates.push(root.join("library/std"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("library/std"));
        candidates.push(cwd.join("../../library/std"));
    }
    candidates.into_iter().find(|c| c.join("array.doo").exists())
}

// ---------------------------------------------------------------------------
// Rewriting
// ---------------------------------------------------------------------------

fn collect_files(path: &Path, out: &mut Vec<PathBuf>) {
    if path.is_file() {
        out.push(path.to_path_buf());
        return;
    }
    let Ok(rd) = std::fs::read_dir(path) else { return };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for e in entries {
        if e.is_dir() {
            let name = e.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with('.') || name == "target" || name == "node_modules" {
                continue;
            }
            collect_files(&e, out);
        } else if e.extension().and_then(|x| x.to_str()) == Some("doo") {
            out.push(e);
        }
    }
}

fn is_type_position(prev: Option<&Token>, _next: Option<&Token>) -> bool {
    let Some(prev) = prev else { return false };
    match prev.kind {
        // `x: T`, `-> T`, generic arguments `Array<T>`, `#{T}`, `[T]`
        TokenKind::Colon | TokenKind::Arrow | TokenKind::Lt => true,
        _ => false,
    }
}

/// Migrate one source file; returns the new text and its summary.
fn migrate_source(source: &str, global: &Tables, namespaces: &BTreeSet<String>, std_types: &BTreeSet<String>, args: &MigrateArgs, private: &BTreeSet<String>) -> Result<(String, Vec<Rename>, Summary), String> {
    let mut parser = Parser::new(source, 0);
    let program = parser
        .parse_program()
        .map_err(|e| format!("{} parse error(s); first: {}", e.len(), e.first().map(|x| x.message.clone()).unwrap_or_default()))?;

    // Start from the program-wide tables (every declaration of every
    // migrated file), then add this file's locals.
    let mut renames = Vec::new();
    let mut tables = global.clone();
    tables.locals.clear();
    tables.values.clear();
    collect_program(&program, namespaces, &mut tables, &mut renames, true);
    for n in &args.namespaces {
        tables.namespaces.insert(n.clone());
    }

    let tokens = Lexer::new(source, 0).tokenize();
    let mut edits: Vec<Edit> = Vec::new();
    let mut summary = Summary::default();
    summary.renames = renames.len();

    for i in 0..tokens.len() {
        let tok = &tokens[i];
        match tok.kind {
            TokenKind::Import => {
                edits.push(Edit { start: tok.span.start, end: tok.span.end, text: "use".to_string() });
                summary.imports += 1;
            }
            TokenKind::Ident => {
                let name = tok.text.as_str();
                let prev = i.checked_sub(1).map(|k| &tokens[k]);
                let next = tokens.get(i + 1);
                let next2 = tokens.get(i + 2);
                let prev_kind = prev.map(|t| t.kind);
                let after_dot = prev_kind == Some(TokenKind::Dot);
                let after_path = prev_kind == Some(TokenKind::ColonColon);

                // 1. `Ident . Ident` where the left identifier names a
                //    namespace and is not a local → `Ident :: Ident`.
                let dot_ahead = next.map(|t| t.kind == TokenKind::Dot).unwrap_or(false)
                    && next2.map(|t| t.kind == TokenKind::Ident).unwrap_or(false);
                if dot_ahead && !after_dot && tables.namespaces.contains(name) && !tables.locals.contains(name) {
                    let dot = &tokens[i + 1];
                    edits.push(Edit { start: dot.span.start, end: dot.span.end, text: "::".to_string() });
                    summary.dot_paths += 1;
                }

                // 2. std module names (`Ptr` → `ptr`) in use paths and
                //    as the base of a qualified call.
                let lower = name.to_ascii_lowercase();
                let in_use_path = matches!(prev_kind, Some(TokenKind::Use) | Some(TokenKind::Import)) || (after_path && is_use_path(&tokens, i));
                // A module name is lowercased only where it names a
                // module: inside a `use` path, or as the base of a
                // qualified path. A std TYPE (`Array`, `Map`, `Str`)
                // keeps its case even though a module shares the name.
                let is_path_base = next.map(|t| matches!(t.kind, TokenKind::Dot | TokenKind::ColonColon)).unwrap_or(false);
                let is_std_type = std_types.contains(name);
                if name != lower && doo_core::constants::is_std_module(&lower) && (in_use_path || (!is_std_type && is_path_base)) && !tables.locals.contains(name) {
                    edits.push(Edit { start: tok.span.start, end: tok.span.end, text: lower });
                    summary.module_names += 1;
                    continue;
                }

                // 3. Identifier renames by syntactic position.
                let new_name: Option<String> = if after_dot {
                    // A dot rewritten to `::` above is a namespace
                    // member; otherwise a method, then a field.
                    tables
                        .methods
                        .get(name)
                        .or_else(|| tables.values.get(name))
                        .or_else(|| tables.members.get(name))
                        .cloned()
                } else if after_path {
                    tables.members.get(name).cloned()
                } else {
                    match prev_kind {
                        Some(TokenKind::Fn) => {
                            if next.map(|t| matches!(t.kind, TokenKind::Dot | TokenKind::ColonColon)).unwrap_or(false) {
                                tables.types.get(name).cloned()
                            } else {
                                tables.functions.get(name).cloned().or_else(|| tables.methods.get(name).cloned())
                            }
                        }
                        Some(TokenKind::Struct | TokenKind::Enum | TokenKind::Impl | TokenKind::Interface) => tables.types.get(name).cloned(),
                        Some(TokenKind::Const | TokenKind::Static) => tables.consts.get(name).cloned(),
                        _ => {
                            // A `:` also separates a struct-literal field
                            // from its VALUE (`seed: RandomWord(1)`), so a
                            // type position tries the type table first but
                            // falls through to the value tables.
                            let type_pos = is_type_position(prev, next);
                            let as_type = || if type_pos { tables.types.get(name).cloned() } else { None };
                            as_type()
                                .or_else(|| tables.values.get(name).cloned())
                                .or_else(|| tables.functions.get(name).cloned())
                                .or_else(|| tables.consts.get(name).cloned())
                                .or_else(|| if !type_pos { tables.types.get(name).cloned() } else { None })
                        }
                    }
                };
                if let Some(new) = new_name {
                    edits.push(Edit { start: tok.span.start, end: tok.span.end, text: new });
                }
            }
            _ => {}
        }
    }

    // 4. Visibility markers.
    if args.r#pub || args.private_fields {
        for item in &program.items {
            match item {
                Item::Function(f) if args.r#pub => {
                    let key = match &f.associated_type {
                        Some(ty) => format!("{}.{}", ty, f.name),
                        None => f.name.clone(),
                    };
                    if !private.contains(&key) && !private.contains(&f.name) {
                        insert_pub(source, &tokens, f.span.start, f.decorators.first().map(|d| d.span.start), &mut edits, &mut summary);
                    }
                }
                Item::Struct(s) => {
                    if args.r#pub && !private.contains(&s.name) {
                        insert_pub(source, &tokens, s.span.start, s.decorators.first().map(|d| d.span.start), &mut edits, &mut summary);
                    }
                    if args.private_fields {
                        for field in &s.fields {
                            if !source[field.span.start as usize..].starts_with('#') {
                                edits.push(Edit { start: field.span.start, end: field.span.start, text: "#".to_string() });
                                summary.private_fields += 1;
                            }
                        }
                    }
                }
                Item::Enum(e) if args.r#pub && !private.contains(&e.name) => {
                    insert_pub(source, &tokens, e.span.start, None, &mut edits, &mut summary);
                }
                Item::Interface(i) if args.r#pub && !private.contains(&i.name) => {
                    insert_pub(source, &tokens, i.span.start, None, &mut edits, &mut summary);
                }
                Item::Const(c) if args.r#pub && !private.contains(&c.name) => {
                    insert_pub(source, &tokens, c.span.start, None, &mut edits, &mut summary);
                }
                Item::Static(st) if args.r#pub && !private.contains(&st.name) => {
                    insert_pub(source, &tokens, st.span.start, None, &mut edits, &mut summary);
                }
                Item::Impl(im) if args.r#pub => {
                    for m in &im.methods {
                        let key = format!("{}.{}", im.struct_name, m.name);
                        if !private.contains(&key) && !private.contains(&m.name) {
                            insert_pub(source, &tokens, m.span.start, m.decorators.first().map(|d| d.span.start), &mut edits, &mut summary);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // Apply edits back to front; overlapping edits abort the file.
    edits.sort_by_key(|e| (e.start, e.end));
    let mut out = String::with_capacity(source.len() + 64);
    let mut cursor = 0usize;
    for e in &edits {
        if (e.start as usize) < cursor {
            return Err(format!("overlapping edits at byte {}", e.start));
        }
        out.push_str(&source[cursor..e.start as usize]);
        out.push_str(&e.text);
        cursor = e.end as usize;
    }
    out.push_str(&source[cursor..]);
    Ok((out, renames, summary))
}

/// Is the identifier at `i` inside a `use`/`import` path? Walks back
/// over the `std::a::b` shape to the token that introduces it.
fn is_use_path(tokens: &[Token], i: usize) -> bool {
    let mut k = i;
    while k > 0 && matches!(tokens[k - 1].kind, TokenKind::ColonColon | TokenKind::Ident) {
        k -= 1;
    }
    k > 0 && matches!(tokens[k - 1].kind, TokenKind::Use | TokenKind::Import)
}

fn insert_pub(source: &str, tokens: &[Token], decl_start: u32, decorator_start: Option<u32>, edits: &mut Vec<Edit>, summary: &mut Summary) {
    // After the annotations, directly before `fn`/`struct`/… — the
    // annotation keeps its place immediately before the declaration.
    let _ = decorator_start;
    let at = decl_start as usize;
    if tokens.iter().any(|t| t.kind == TokenKind::Pub && t.span.end as usize == at) {
        return;
    }
    let _ = source;
    edits.push(Edit { start: at as u32, end: at as u32, text: "pub ".to_string() });
    summary.pubs += 1;
}

// ---------------------------------------------------------------------------
// Driver
// ---------------------------------------------------------------------------

pub fn run(args: MigrateArgs) -> i32 {
    let mut files = Vec::new();
    for p in &args.paths {
        collect_files(Path::new(p), &mut files);
    }
    files.sort();
    files.dedup();
    if files.is_empty() {
        eprintln!("migrate: no .doo files under {:?}", args.paths);
        return 2;
    }
    let (namespaces, std_types) = builtin_namespaces(stdlib_dir().as_deref());
    let private: BTreeSet<String> = args.private.iter().cloned().collect();

    let mut report: BTreeMap<String, Vec<Rename>> = BTreeMap::new();
    let mut failed = false;
    let mut total = Summary::default();

    // Pass 1: the program-wide symbol table.
    let mut global = Tables::default();
    let mut no_renames = Vec::new();
    let mut sources: BTreeMap<PathBuf, String> = BTreeMap::new();
    for path in &files {
        let source = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("migrate: cannot read {}: {}", path.display(), e);
                failed = true;
                continue;
            }
        };
        let mut parser = Parser::new(&source, 0);
        match parser.parse_program() {
            Ok(p) => collect_program(&p, &namespaces, &mut global, &mut no_renames, false),
            Err(e) => {
                eprintln!(
                    "migrate: {} does not parse ({} error(s)); migrate syntax first",
                    path.display(),
                    e.len()
                );
                failed = true;
                continue;
            }
        }
        sources.insert(path.clone(), source);
    }
    for n in &args.namespaces {
        global.namespaces.insert(n.clone());
    }
    if let Some(map_path) = &args.rename_map {
        match std::fs::read_to_string(map_path).map_err(|e| e.to_string()).and_then(|t| {
            serde_json::from_str::<BTreeMap<String, Vec<RenameEntry>>>(&t).map_err(|e| e.to_string())
        }) {
            Ok(files) => {
                let mut dummy = Vec::new();
                for entries in files.values() {
                    for e in entries {
                        let (a, b): (fn(&mut Tables) -> &mut BTreeMap<String, String>, Option<fn(&mut Tables) -> &mut BTreeMap<String, String>>) = match e.kind.as_str() {
                            "method" => (|t| &mut t.methods, Some(|t| &mut t.members)),
                            "function" => (|t| &mut t.functions, Some(|t| &mut t.members)),
                            "variant" | "const" | "static" => (|t| &mut t.members, None),
                            "type" | "type parameter" => (|t| &mut t.types, None),
                            "field" => (|t| &mut t.values, None),
                            _ => continue,
                        };
                        a(&mut global).insert(e.from.clone(), e.to.clone());
                        if let Some(b) = b {
                            b(&mut global).insert(e.from.clone(), e.to.clone());
                        }
                        dummy.push((e.kind.clone(), e.from.clone(), e.to.clone()));
                    }
                }
            }
            Err(e) => {
                eprintln!("migrate: cannot load rename map {}: {}", map_path, e);
                return 2;
            }
        }
    }

    for (path, source) in &sources {
        let path = path.as_path();
        let (out, renames, summary) = match migrate_source(source, &global, &namespaces, &std_types, &args, &private) {
            Ok(x) => x,
            Err(e) => {
                eprintln!("migrate: {}: {}", path.display(), e);
                failed = true;
                continue;
            }
        };
        report.insert(path.display().to_string(), renames.clone());
        total.renames += summary.renames;
        total.dot_paths += summary.dot_paths;
        total.imports += summary.imports;
        total.module_names += summary.module_names;
        total.pubs += summary.pubs;
        total.private_fields += summary.private_fields;
        if args.dry_run {
            println!(
                "{}: {} rename(s), {} dot→::, {} import→use, {} module name(s), {} pub, {} private field(s)",
                path.display(),
                summary.renames,
                summary.dot_paths,
                summary.imports,
                summary.module_names,
                summary.pubs,
                summary.private_fields
            );
        } else if out != *source {
            if let Err(e) = std::fs::write(path, out) {
                eprintln!("migrate: cannot write {}: {}", path.display(), e);
                failed = true;
            }
        }
    }
    if let Some(report_path) = &args.report {
        let json: BTreeMap<&str, Vec<serde_json::Value>> = report
            .iter()
            .map(|(f, rs)| {
                (
                    f.as_str(),
                    rs.iter()
                        .map(|(kind, from, to)| serde_json::json!({"kind": kind, "from": from, "to": to}))
                        .collect(),
                )
            })
            .collect();
        match serde_json::to_string_pretty(&json) {
            Ok(text) => {
                if let Err(e) = std::fs::write(report_path, text + "\n") {
                    eprintln!("migrate: cannot write report {}: {}", report_path, e);
                    failed = true;
                }
            }
            Err(e) => {
                eprintln!("migrate: cannot serialise report: {}", e);
                failed = true;
            }
        }
    }
    println!(
        "migrate: {} file(s), {} rename(s), {} dot→::, {} import→use, {} module name(s), {} pub, {} private field(s){}",
        files.len(),
        total.renames,
        total.dot_paths,
        total.imports,
        total.module_names,
        total.pubs,
        total.private_fields,
        if args.dry_run { " (dry run)" } else { "" }
    );
    if failed {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args() -> MigrateArgs {
        MigrateArgs {
            paths: vec![],
            dry_run: true,
            report: None,
            r#pub: false,
            private: vec![],
            private_fields: false,
            namespaces: vec![],
            rename_map: None,
        }
    }

    #[test]
    fn rewrites_identifier_tokens_only() {
        let src = "fn myFn(x: Int) -> Int {\n    // Ptr.Read in a comment stays\n    let s = \"Map.new() in a string stays\";\n    let m = Map.new();\n    let v = x;\n    return myFn(v);\n}\n";
        let global = Tables::default();
        let namespaces: BTreeSet<String> = ["Map", "Ptr"].into_iter().map(String::from).collect();
        let std_types: BTreeSet<String> = ["Map"].into_iter().map(String::from).collect();
        let (out, renames, summary) =
            migrate_source(src, &global, &namespaces, &std_types, &args(), &BTreeSet::new()).unwrap();
        // Declarations and references renamed by position.
        assert!(out.starts_with("fn my_fn(x: Int) -> Int {"));
        assert!(out.contains("return my_fn(v);"));
        // A namespace written with a dot becomes a `::` path.
        assert!(out.contains("let m = Map::new();"));
        assert_eq!(summary.dot_paths, 1);
        // Strings and comments are never rewritten.
        assert!(out.contains("// Ptr.Read in a comment stays"));
        assert!(out.contains("\"Map.new() in a string stays\""));
        // `x` is a parameter, not a namespace: untouched.
        assert!(out.contains("let v = x;"));
        assert!(renames.iter().any(|(k, f, t)| k == "function" && f == "myFn" && t == "my_fn"));
    }

    #[test]
    fn std_module_names_lowercase_only_in_module_position() {
        let src = "use std::Ptr\nfn f(p: Ptr) -> Int {\n    let n = Ptr.SizeOf(p);\n    return n;\n}\n";
        let global = Tables::default();
        let namespaces: BTreeSet<String> = ["Ptr"].into_iter().map(String::from).collect();
        let (out, _, summary) =
            migrate_source(src, &global, &namespaces, &BTreeSet::new(), &args(), &BTreeSet::new()).unwrap();
        assert!(out.contains("use std::ptr"));
        assert!(out.contains("let n = ptr::SizeOf(p);"), "{out}");
        assert_eq!(summary.module_names, 2);
    }

    #[test]
    fn import_becomes_use() {
        let src = "import std::ptr\nfn f() -> Int { return 1; }\n";
        let (out, _, summary) = migrate_source(src, &Tables::default(), &BTreeSet::new(), &BTreeSet::new(), &args(), &BTreeSet::new())
            .unwrap();
        assert!(out.starts_with("use std::ptr"));
        assert_eq!(summary.imports, 1);
    }
}
