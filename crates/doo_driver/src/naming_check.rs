//! Naming-policy check — the enforcement side of `doo_core::naming`.
//!
//! `doo check --naming <path>` (or `DOO_NAMING_CHECK=1`) runs this over
//! the parsed program and reports every identifier that violates the
//! policy as error `E0904`, each with the conforming name. The check
//! covers every declaration kind: types, type parameters, variants,
//! functions, methods, fields, parameters, variables (loop patterns
//! included), consts, statics and module names in `use` paths.

use doo_core::errors::codes::CompilerError;
use doo_core::naming::{self, NameKind};
use doo_frontend::ast::{Item, PatternKind, StmtKind};

fn check_name(errors: &mut Vec<CompilerError>, kind: NameKind, name: &str, span: doo_core::Span) {
    if let Some(suggested) = naming::suggested(kind, name) {
        let mut err = CompilerError::new(
            doo_core::ErrorCode::NamingConvention,
            format!(
                "{} `{}` does not follow the naming policy ({} conventions)",
                kind.describe(),
                name,
                kind.convention()
            ),
            span,
        );
        err = err.with_suggestion(format!("rename it to `{}` (or run `doo migrate <file>`)", suggested));
        errors.push(err);
    }
}

fn check_pattern(p: &doo_frontend::ast::Pattern, errors: &mut Vec<CompilerError>) {
    match &p.kind {
        PatternKind::Ident(n) => check_name(errors, NameKind::Variable, n, p.span),
        PatternKind::Bind { name, .. } => check_name(errors, NameKind::Variable, name, p.span),
        PatternKind::Tuple(ps) | PatternKind::Or(ps) => {
            for q in ps {
                check_pattern(q, errors);
            }
        }
        _ => {}
    }
}

fn check_stmts(stmts: &[doo_frontend::ast::Stmt], errors: &mut Vec<CompilerError>) {
    for s in stmts {
        match &s.kind {
            StmtKind::Let { pattern, .. } => check_pattern(pattern, errors),
            StmtKind::For { pattern, body, .. } => {
                check_pattern(pattern, errors);
                check_stmts(body, errors);
            }
            StmtKind::If { then_block, else_branch, .. } => {
                check_stmts(then_block, errors);
                if let Some(doo_frontend::ast::ElseBranch::Block(b)) = else_branch {
                    check_stmts(b, errors);
                } else if let Some(doo_frontend::ast::ElseBranch::ElseIf(st)) = else_branch {
                    check_stmts(std::slice::from_ref(st), errors);
                }
            }
            StmtKind::Block(b) => check_stmts(b, errors),
            StmtKind::StructDecl(d) => {
                for f in &d.fields {
                    check_name(errors, NameKind::Variable, &f.name, f.span);
                }
            }
            StmtKind::EnumDecl(d) => {
                for v in &d.variants {
                    check_name(errors, NameKind::Variant, &v.name, v.span);
                }
            }
            _ => {}
        }
    }
}

/// Check every declaration of the program; returns one error per
/// violation (empty when the program conforms).
pub fn check_program(program: &doo_frontend::ast::Program, project_root: &std::path::Path) -> Vec<CompilerError> {
    let mut errors = Vec::new();
    for item in &program.items {
        match item {
            Item::Function(f) => {
                check_name(&mut errors, NameKind::Function, &f.name, f.span);
                for tp in &f.type_params {
                    check_name(&mut errors, NameKind::TypeParam, &tp.name, tp.span);
                }
                for (p, _) in &f.params {
                    check_name(&mut errors, NameKind::Variable, p, f.span);
                }
                check_stmts(&f.body, &mut errors);
            }
            Item::Struct(s) => {
                check_name(&mut errors, NameKind::Type, &s.name, s.span);
                for tp in &s.type_params {
                    check_name(&mut errors, NameKind::TypeParam, &tp.name, tp.span);
                }
                for field in &s.fields {
                    check_name(&mut errors, NameKind::Variable, &field.name, field.span);
                }
            }
            Item::Enum(e) => {
                check_name(&mut errors, NameKind::Type, &e.name, e.span);
                for v in &e.variants {
                    check_name(&mut errors, NameKind::Variant, &v.name, v.span);
                }
            }
            Item::Interface(i) => {
                check_name(&mut errors, NameKind::Type, &i.name, i.span);
                for m in &i.methods {
                    check_name(&mut errors, NameKind::Function, &m.name, m.span);
                }
            }
            Item::Const(c) => check_name(&mut errors, NameKind::Const, &c.name, c.span),
            Item::Static(st) => check_name(&mut errors, NameKind::Static, &st.name, st.span),
            Item::Impl(im) => {
                for m in &im.methods {
                    check_name(&mut errors, NameKind::Function, &m.name, m.span);
                    for tp in &m.type_params {
                        check_name(&mut errors, NameKind::TypeParam, &tp.name, tp.span);
                    }
                    for (p, _) in &m.params {
                        check_name(&mut errors, NameKind::Variable, p, m.span);
                    }
                    check_stmts(&m.body, &mut errors);
                }
            }
            Item::Import(i) => {
                // Every path segment names a module except, possibly, the
                // last: `use models::Task` imports a SYMBOL when no
                // `models/Task.doo` exists (the import resolver's rule).
                let mut as_module = project_root.to_path_buf();
                let last = i.path.len().saturating_sub(1);
                for (idx, seg) in i.path.iter().enumerate() {
                    as_module.push(seg);
                    let is_symbol_tail = idx == last
                        && i.items.is_empty()
                        && i.alias.is_none()
                        && !i.wildcard
                        && !doo_core::constants::is_std_module(seg)
                        && idx > 0
                        && !as_module.with_extension("doo").exists();
                    if !is_symbol_tail {
                        check_name(&mut errors, NameKind::Module, seg, i.span);
                    }
                }
            }
            _ => {}
        }
    }
    errors
}
