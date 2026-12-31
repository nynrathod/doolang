//! Item lowering: functions, structs, enums, imports, decorators, consts.

use super::Lower;
use crate::types::*;
use doo_core::symbol::Symbol;
use doo_core::types::composite::{
    EnumDef, FieldDef, InterfaceDef, MethodSig, StructDef, VariantDef,
};
use doo_core::types::{builtin, TypeKind, TypeRegistry};
use doo_frontend::ast::{
    self, Decorator, EnumDecl, FunctionDecl, ImportDecl, InterfaceDecl, Item, StaticDecl,
    StructDecl,
};

impl Lower {
    pub(crate) fn lower_item(&mut self, item: &Item) -> Option<HirItem> {
        match item {
            Item::Const(c) => Some(HirItem::Const(self.lower_const(c))),
            Item::Static(s) => Some(HirItem::Static(self.lower_static(s))),
            Item::Function(f) => Some(HirItem::Function(self.lower_function(f))),
            Item::Struct(s) => Some(HirItem::Struct(self.lower_struct(s))),
            Item::Enum(e) => Some(HirItem::Enum(self.lower_enum(e))),
            Item::Interface(i) => Some(HirItem::Interface(self.lower_interface(i))),
            Item::Import(i) => Some(HirItem::Import(self.lower_import(i))),
            Item::Impl(impl_decl) => {
                for method in &impl_decl.methods {
                    let mut m = method.clone();
                    for tp in &impl_decl.type_params {
                        if !m.type_params.iter().any(|x| x.name == tp.name) {
                            m.type_params.push(tp.clone());
                        }
                    }
                    let hir_func = self.lower_function(&m);
                    self.hoisted_items.push(HirItem::Function(hir_func));
                }
                None
            }
            Item::Statement(_stmt) => None,
        }
    }

    pub(crate) fn lower_item_typed(
        &mut self,
        item: &Item,
        registry: &mut TypeRegistry,
    ) -> Option<HirItem> {
        match item {
            Item::Const(c) => Some(HirItem::Const(self.lower_const_typed(c, registry))),
            Item::Static(s) => Some(HirItem::Static(self.lower_static_typed(s, registry))),
            Item::Function(f) => Some(HirItem::Function(self.lower_function_typed(f, registry))),
            Item::Struct(s) => Some(HirItem::Struct(self.lower_struct_typed(s, registry))),
            Item::Enum(e) => Some(HirItem::Enum(self.lower_enum_typed(e, registry))),
            Item::Interface(i) => Some(HirItem::Interface(self.lower_interface_typed(i, registry))),
            Item::Import(i) => Some(HirItem::Import(self.lower_import(i))),
            Item::Impl(impl_decl) => {
                for method in &impl_decl.methods {
                    let mut m = method.clone();
                    for tp in &impl_decl.type_params {
                        if !m.type_params.iter().any(|x| x.name == tp.name) {
                            m.type_params.push(tp.clone());
                        }
                    }
                    let hir_func = self.lower_function_typed(&m, registry);
                    self.hoisted_items.push(HirItem::Function(hir_func));
                }
                None
            }
            Item::Statement(_stmt) => None,
        }
    }

    /// Lower a const declaration without type resolution.
    pub(crate) fn lower_const(&mut self, c: &ast::ConstDecl) -> HirConst {
        let value_expr = self.lower_expr(&c.value);
        let prim = extract_const_value(&value_expr);
        let type_id = prim.as_ref().map(|v| v.type_id()).unwrap_or(builtin::ANY);
        HirConst {
            name: c.name.clone(),
            is_public: c.is_public,
            value: prim,
            value_expr,
            type_id,
            span: c.span,
        }
    }

    /// Lower a const declaration with full type resolution.
    pub(crate) fn lower_const_typed(
        &mut self,
        c: &ast::ConstDecl,
        registry: &mut TypeRegistry,
    ) -> HirConst {
        let value_expr = self.lower_expr_typed(&c.value, registry);
        let prim = extract_const_value(&value_expr);
        let type_id = value_expr
            .type_id
            .unwrap_or_else(|| prim.as_ref().map(|v| v.type_id()).unwrap_or(builtin::ANY));
        HirConst {
            name: c.name.clone(),
            is_public: c.is_public,
            value: prim,
            value_expr,
            type_id,
            span: c.span,
        }
    }

    /// Lower a static declaration without type resolution.
    pub(crate) fn lower_static(&mut self, s: &StaticDecl) -> HirStatic {
        HirStatic {
            name: s.name.clone(),
            is_public: s.is_public,
            type_id: None, // Resolved later
            span: s.span,
        }
    }

    /// Lower a static declaration with full type resolution.
    pub(crate) fn lower_static_typed(
        &mut self,
        s: &StaticDecl,
        registry: &mut TypeRegistry,
    ) -> HirStatic {
        let type_id = self.resolve_type_expr(&s.type_expr, registry);
        HirStatic {
            name: s.name.clone(),
            is_public: s.is_public,
            type_id: Some(type_id),
            span: s.span,
        }
    }

    pub(crate) fn lower_function(&mut self, f: &FunctionDecl) -> HirFunction {
        self.enter_function_module(f);
        self.begin_function_scope(&f.params.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>());
        let params = f
            .params
            .iter()
            .map(|(name, _type_ann)| {
                HirParam {
                    name: name.clone(),
                    type_id: None, // Type resolution in later phase
                    span: f.span,
                }
            })
            .collect();

        let body = f.body.iter().map(|stmt| self.lower_stmt(stmt)).collect();
        self.end_function_scope();

        let decorators = f
            .decorators
            .iter()
            .map(|d| self.lower_decorator(d))
            .collect();

        let func_name = if let Some(type_name) = &f.associated_type {
            doo_core::constants::mangle_method(type_name, &f.name)
        } else {
            f.name.clone()
        };

        HirFunction {
            name: func_name,
            type_params: f.type_params.iter().map(|tp| tp.name.clone()).collect(),
            params,
            return_type: None,
            error_type: None,
            body,
            decorators,
            is_async: f.is_async,
            span: f.span,
        }
    }

    /// Set the module context of the function being lowered.
    pub(crate) fn enter_function_module(&mut self, f: &FunctionDecl) {
        let hir_name = match &f.associated_type {
            Some(t) => doo_core::constants::mangle_method(t, &f.name),
            None => f.name.clone(),
        };
        self.current_module = self.fn_module.get(&hir_name).cloned().unwrap_or_default();
    }

    pub(crate) fn lower_function_typed(
        &mut self,
        f: &FunctionDecl,
        registry: &mut TypeRegistry,
    ) -> HirFunction {
        self.enter_function_module(f);
        for (_i, _stmt) in f.body.iter().enumerate() {}
        // Clear variable types for new function scope
        self.var_types.clear();
        self.begin_function_scope(&f.params.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>());
        self.register_param_muts(&f.params, &f.param_muts);
        // The owned-return contract applies when the function's
        // annotated return type is Str.
        self.current_fn_returns_str = f
            .return_type
            .as_ref()
            .map(|t| {
                matches!(&t.kind, ast::TypeExprKind::Named(n) if n == "Str")
            })
            .unwrap_or(false);

        // Register type parameters as placeholders in the registry
        for tp in &f.type_params {
            registry.register_type_param(&tp.name);
        }
        let type_param_names: Vec<String> =
            f.type_params.iter().map(|tp| tp.name.clone()).collect();

        // For method functions (fn Type.method), resolve the receiver type
        let receiver_type_id = f
            .associated_type
            .as_ref()
            .and_then(|type_name| registry.lookup(type_name));

        // If this is a method, track 'self' parameter type
        if let Some(type_id) = receiver_type_id {
            self.var_types.insert("self".to_string(), type_id);
        }

        let params: Vec<HirParam> = f
            .params
            .iter()
            .map(|(name, type_ann)| {
                // Special handling for 'self' parameter in methods
                let type_id = if name == "self" {
                    // Use the receiver type for 'self'
                    receiver_type_id
                } else {
                    type_ann
                        .as_ref()
                        .map(|t| self.resolve_type_expr(t, registry))
                };
                // Track parameter types
                if let Some(tid) = type_id {
                    self.var_types.insert(name.clone(), tid);
                }
                HirParam {
                    name: name.clone(),
                    type_id,
                    span: f.span,
                }
            })
            .collect();

        // Str reassignment analysis runs BEFORE the body is lowered:
        // the Let arm needs the complete set of ever-reassigned Str
        // bindings to give their initializers uniform heap provenance.
        self.reassigned_str_bindings = collect_reassigned_str_bindings(&f.body);
        let body: Vec<HirStmt> = f
            .body
            .iter()
            .map(|stmt| self.lower_stmt_typed(stmt, registry))
            .collect();
        // Compile-time borrow checking over the lowered body (the
        // inferred-borrow model: borrowed_bindings marks the views).
        // `@borrow` methods and the index-get lang items return views
        // by contract.
        let is_borrow_fn = f
            .decorators
            .iter()
            .any(|d| d.name == "borrow" || d.name == "lang");
        for (msg, span) in crate::lowering::borrow_check::check_function_borrows_in(
            self,
            &body,
            registry,
            is_borrow_fn,
        ) {
            self.emit_error(msg, span);
        }
        self.borrowed_bindings.clear();
        self.end_function_scope();

        let decorators = f
            .decorators
            .iter()
            .map(|d| self.lower_decorator(d))
            .collect();

        let func_name = if let Some(type_name) = &f.associated_type {
            doo_core::constants::mangle_method(type_name, &f.name)
        } else {
            f.name.clone()
        };

        HirFunction {
            name: func_name,
            type_params: type_param_names,
            params,
            return_type: f
                .return_type
                .as_ref()
                .map(|t| self.resolve_type_expr(t, registry)),
            error_type: f
                .error_type
                .as_ref()
                .map(|t| self.resolve_type_expr(t, registry)),
            body,
            decorators,
            is_async: f.is_async,
            span: f.span,
        }
    }

    pub(crate) fn lower_struct(&mut self, s: &StructDecl) -> HirStruct {
        let fields = s
            .fields
            .iter()
            .map(|f| HirField {
                name: f.name.clone(),
                type_id: None,
                is_public: f.is_public,
                is_optional: f.is_optional,
                default: f.default.as_ref().map(|e| self.lower_expr(e)),
                decorators: f
                    .decorators
                    .iter()
                    .map(|d| self.lower_decorator(d))
                    .collect(),
                span: f.span,
            })
            .collect();

        let decorators = s
            .decorators
            .iter()
            .map(|d| self.lower_decorator(d))
            .collect();

        HirStruct {
            name: s.name.clone(),
            type_params: s.type_params.iter().map(|tp| tp.name.clone()).collect(),
            fields,
            decorators,
            span: s.span,
        }
    }

    pub(crate) fn lower_struct_typed(
        &mut self,
        s: &StructDecl,
        registry: &mut TypeRegistry,
    ) -> HirStruct {
        // Register type parameters BEFORE resolving field types, so a
        // field declared as `T` resolves to the placeholder type instead
        // of falling back to Any.
        for tp in &s.type_params {
            registry.register_type_param(&tp.name);
        }

        let fields: Vec<HirField> = s
            .fields
            .iter()
            .map(|f| {
                let mut type_id = self.resolve_type_expr(&f.type_expr, registry);
                if f.is_optional {
                    let already_optional = registry
                        .get(type_id)
                        .map(|info| matches!(info.kind, TypeKind::Optional { .. }))
                        .unwrap_or(false);
                    if !already_optional {
                        type_id = registry.register_optional(type_id);
                    }
                }

                HirField {
                    name: f.name.clone(),
                    type_id: Some(type_id),
                    is_public: f.is_public,
                    is_optional: f.is_optional,
                    default: f
                        .default
                        .as_ref()
                        .map(|e| self.lower_expr_typed(e, registry)),
                    decorators: f
                        .decorators
                        .iter()
                        .map(|d| self.lower_decorator(d))
                        .collect(),
                    span: f.span,
                }
            })
            .collect();

        // Build field_json_names from @json("key") decorators on fields
        let mut field_json_names: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for f in &fields {
            for d in &f.decorators {
                if d.name == "json" {
                    if let Some(arg) = d.args.first() {
                        if let HirExprKind::Const(ConstValue::Str(json_name)) = &arg.kind {
                            field_json_names.insert(f.name.clone(), json_name.clone());
                        }
                    }
                }
            }
        }

        let struct_def = StructDef {
            name: Symbol::intern(&s.name),
            fields: fields
                .iter()
                .filter_map(|f| {
                    f.type_id.map(|id| FieldDef {
                        name: Symbol::intern(&f.name),
                        type_id: id,
                        is_public: f.is_public,
                        is_optional: f.is_optional,
                        default_value: None,
                        decorators: vec![],
                    })
                })
                .collect(),
            is_public: s.is_public,
            decorators: vec![],
        };
        if s.type_params.is_empty() {
            registry.define_struct(struct_def);
        } else {
            // Record the parameter order so positional type arguments
            // (Array<Int>) can specialize through the registry.
            let param_names: Vec<String> = s.type_params.iter().map(|tp| tp.name.clone()).collect();
            registry.define_generic_struct(struct_def, param_names);
        }
        let decorators = s
            .decorators
            .iter()
            .map(|d| self.lower_decorator(d))
            .collect();

        HirStruct {
            name: s.name.clone(),
            type_params: s.type_params.iter().map(|tp| tp.name.clone()).collect(),
            fields,
            decorators,
            span: s.span,
        }
    }

    pub(crate) fn lower_enum(&mut self, e: &EnumDecl) -> HirEnum {
        let variants = e
            .variants
            .iter()
            .map(|v| HirVariant {
                name: v.name.clone(),
                payload: None,
                decorators: v
                    .decorators
                    .iter()
                    .map(|d| self.lower_decorator(d))
                    .collect(),
                span: v.span,
            })
            .collect();

        HirEnum {
            name: e.name.clone(),
            variants,
            span: e.span,
        }
    }

    pub(crate) fn lower_enum_typed(
        &mut self,
        e: &EnumDecl,
        registry: &mut TypeRegistry,
    ) -> HirEnum {
        let variants: Vec<HirVariant> = e
            .variants
            .iter()
            .map(|v| HirVariant {
                name: v.name.clone(),
                payload: v
                    .payload
                    .as_ref()
                    .map(|t| self.resolve_type_expr(t, registry)),
                decorators: v
                    .decorators
                    .iter()
                    .map(|d| self.lower_decorator(d))
                    .collect(),
                span: v.span,
            })
            .collect();

        let enum_def = EnumDef {
            name: Symbol::intern(&e.name),
            variants: e
                .variants
                .iter()
                .map(|v| VariantDef {
                    name: Symbol::intern(&v.name),
                    payload: v
                        .payload
                        .as_ref()
                        .map(|t| self.resolve_type_expr(t, registry)),
                    decorators: vec![],
                })
                .collect(),
            is_public: e.is_public,
        };
        registry.define_enum(enum_def);

        HirEnum {
            name: e.name.clone(),
            variants,
            span: e.span,
        }
    }

    pub(crate) fn lower_interface(&mut self, i: &InterfaceDecl) -> HirInterface {
        let methods = i
            .methods
            .iter()
            .map(|m| HirInterfaceMethod {
                name: m.name.clone(),
                params: m
                    .params
                    .iter()
                    .map(|(name, _type_ann)| HirParam {
                        name: name.clone(),
                        type_id: None,
                        span: m.span,
                    })
                    .collect(),
                return_type: None,
                error_type: None,
                span: m.span,
            })
            .collect();

        HirInterface {
            name: i.name.clone(),
            methods,
            span: i.span,
        }
    }

    pub(crate) fn lower_interface_typed(
        &mut self,
        i: &InterfaceDecl,
        registry: &mut TypeRegistry,
    ) -> HirInterface {
        let hir_methods: Vec<HirInterfaceMethod> = i
            .methods
            .iter()
            .map(|m| {
                let params: Vec<HirParam> = m
                    .params
                    .iter()
                    .map(|(name, type_ann)| {
                        let type_id = type_ann
                            .as_ref()
                            .map(|t| self.resolve_type_expr(t, registry));
                        HirParam {
                            name: name.clone(),
                            type_id,
                            span: m.span,
                        }
                    })
                    .collect();

                HirInterfaceMethod {
                    name: m.name.clone(),
                    params,
                    return_type: m
                        .return_type
                        .as_ref()
                        .map(|t| self.resolve_type_expr(t, registry)),
                    error_type: m
                        .error_type
                        .as_ref()
                        .map(|t| self.resolve_type_expr(t, registry)),
                    span: m.span,
                }
            })
            .collect();

        // Register the interface type in the registry
        let registry_methods: Vec<MethodSig> = hir_methods
            .iter()
            .map(|m| MethodSig {
                name: Symbol::intern(&m.name),
                params: m.params.iter().filter_map(|p| p.type_id).collect(),
                return_type: m.return_type.unwrap_or(builtin::VOID),
                error_type: m.error_type,
            })
            .collect();

        let interface_def = InterfaceDef {
            name: Symbol::intern(&i.name),
            methods: registry_methods,
            is_public: i.is_public,
        };
        registry.define_interface(interface_def);

        HirInterface {
            name: i.name.clone(),
            methods: hir_methods,
            span: i.span,
        }
    }

    pub(crate) fn lower_import(&mut self, i: &ImportDecl) -> HirImport {
        let items = i
            .items
            .iter()
            .map(|item| match item {
                ast::ImportItem::Symbol(s) => HirImportItem::Symbol(s.clone()),
                ast::ImportItem::Alias { name, alias } => HirImportItem::Alias {
                    name: name.clone(),
                    alias: alias.clone(),
                },
                ast::ImportItem::Wildcard => HirImportItem::Wildcard,
            })
            .collect();

        HirImport {
            path: i.path.clone(),
            items,
            span: i.span,
        }
    }

    pub(crate) fn lower_decorator(&mut self, d: &Decorator) -> HirDecorator {
        HirDecorator {
            name: d.name.clone(),
            args: d.args.iter().map(|e| self.lower_expr(e)).collect(),
            span: d.span,
        }
    }
}

/// Extract a primitive `ConstValue` from a lowered HIR expression, if possible.
/// Returns `None` for complex types (arrays, maps) — those are handled as inline expressions.
fn extract_const_value(expr: &HirExpr) -> Option<ConstValue> {
    match &expr.kind {
        HirExprKind::Const(cv) => Some(cv.clone()),
        HirExprKind::UnaryOp {
            op: HirUnaryOp::Neg,
            operand,
        } => match &operand.kind {
            HirExprKind::Const(ConstValue::Int(v)) => Some(ConstValue::Int(-v)),
            HirExprKind::Const(ConstValue::Float(v)) => Some(ConstValue::Float(-v)),
            _ => None,
        },
        _ => None,
    }
}

/// Str `let` bindings that this function's body ever reassigns (a
/// plain or compound `=` assignment). Recursive through statement
/// bodies; deliberately NOT through closures (a closure assigning an
/// outer Str binding is rare and stays untransformed — a leak, never
/// a rodata free).
pub(crate) fn collect_reassigned_str_bindings(body: &[ast::Stmt]) -> rustc_hash::FxHashSet<String> {
    let mut str_lets: rustc_hash::FxHashSet<String> = rustc_hash::FxHashSet::default();
    let mut assigned: rustc_hash::FxHashSet<String> = rustc_hash::FxHashSet::default();
    scan_str_assign_stmts(body, &mut str_lets, &mut assigned);
    str_lets.intersection(&assigned).cloned().collect()
}

fn scan_str_assign_stmts(
    stmts: &[ast::Stmt],
    str_lets: &mut rustc_hash::FxHashSet<String>,
    assigned: &mut rustc_hash::FxHashSet<String>,
) {
    use doo_frontend::ast::{ElseBranch, PatternKind, StmtKind, TypeExprKind};
    for s in stmts {
        match &s.kind {
            ast::StmtKind::Let {
                pattern,
                type_ann,
                value,
                ..
            } => {
                if let PatternKind::Ident(name) = &pattern.kind {
                    let ann_str = type_ann
                        .as_ref()
                        .map(|t| matches!(&t.kind, TypeExprKind::Named(n) if n == "Str"))
                        .unwrap_or(false);
                    if ann_str || matches!(&value.kind, ast::ExprKind::StrLit(_)) {
                        str_lets.insert(name.clone());
                    }
                }
            }
            ast::StmtKind::Assign { target, .. } | ast::StmtKind::CompoundAssign { target, .. } => {
                if let PatternKind::Ident(name) = &target.kind {
                    assigned.insert(name.clone());
                }
            }
            ast::StmtKind::If {
                then_block,
                else_branch,
                ..
            } => {
                scan_str_assign_stmts(then_block, str_lets, assigned);
                if let Some(eb) = else_branch {
                    match eb {
                        ElseBranch::Block(b) => {
                            scan_str_assign_stmts(b, str_lets, assigned)
                        }
                        ElseBranch::ElseIf(s) => {
                            scan_str_assign_stmts(std::slice::from_ref(s), str_lets, assigned)
                        }
                    }
                }
            }
            ast::StmtKind::For { body, .. } => scan_str_assign_stmts(body, str_lets, assigned),
            ast::StmtKind::Block(b) => scan_str_assign_stmts(b, str_lets, assigned),
            _ => {}
        }
    }
}
