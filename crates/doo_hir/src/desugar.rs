/// Surface-syntax → library-call desugaring (rustc lowers for/index in
/// AST→HIR; this is the same placement — NOT a macro, NOT codegen).
/// Emits ORDINARY call nodes; nothing downstream knows syntax happened.
pub fn desugar_expr(ctx: &mut LoweringContext, e: &Expr) -> Expr {
    match &e.kind {
        ExprKind::ArrayLit(elems) => {
            // []  -> Array.new()
            // [a,b,c] -> { let mut t = Array.withCapacity(3);
            //              t.push(a); t.push(b); t.push(c); t }
            // via ctx.fresh_name("__arr") — hygienic temporaries.
        }
        ExprKind::Index { object, index } => {
            // index_get(object, index)  — resolved through the lang-item
            // registry; if std didn't declare it: "missing lang item: index_get"
        }
        // Index-assign handled in desugar_stmt -> index_set(target, idx, value)
        _ => /* recurse, preserve spans */,
    }
}
