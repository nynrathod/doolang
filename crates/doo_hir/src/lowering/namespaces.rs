//! Namespace and visibility rules of the lowering pass.
//!
//! Two language-wide rules are enforced here, each from one place:
//!
//! 1. **`::` is the only namespace separator.** `.` is instance member
//!    access; writing `Type.method` or `module.function` with a dot is
//!    rejected with a diagnostic that names the `::` form.
//! 2. **Default-private visibility.** Every item knows the module it was
//!    declared in (`set_item_modules`, fed by the import resolver) and
//!    whether it is `pub`. A reference from a *different* module to a
//!    non-`pub` function, method, struct, enum, const or field is
//!    rejected. Within the declaring module every item is reachable.

use super::Lower;
use doo_core::TypeRegistry;
use doo_core::constants::is_std_module;
use doo_frontend::ast;

/// `(is_public, declaring module)`. The module is `""` for the entry file.
type Vis = (bool, String);

/// Diagnostic prefix shared by every visibility error (the test harness
/// matches on it).
pub const PRIVATE_ITEM: &str = "PRIVATE ITEM:";

impl Lower {
    /// Record, per top-level item (parallel to `program.items`), the
    /// module it was declared in. Called by the driver after import
    /// resolution; the default (no call) treats every item as local.
    pub fn set_item_modules(&mut self, modules: Vec<String>) {
        self.item_modules = modules;
    }

    /// Is `name` (a source identifier) a local binding in the function
    /// being lowered — a parameter, a `let`, a loop variable or a
    /// closure parameter?
    pub(crate) fn is_binding_name(&self, name: &str) -> bool {
        if name == "self" || name == "Self" {
            return true;
        }
        let hir = self.resolve_name(name);
        self.bound_names.contains(name)
            || self.binding_muts.contains_key(&hir)
            || self.var_types.contains_key(&hir)
    }

    /// Does `name` denote a namespace (a declared type or a module)
    /// rather than a value?
    pub(crate) fn is_namespace_name(&self, name: &str) -> bool {
        self.known_type_names.contains(name)
            || self.known_qualified_methods.contains_key(name)
            || is_std_module(name)
            || self.known_modules.contains(name)
    }

    /// `object.field` with `.`: reject when `object` names a type or a
    /// module (`Map.new()`, `Ptr.Read(..)`): the separator is `::`.
    pub(crate) fn reject_dot_on_namespace(
        &mut self,
        object: &ast::Expr,
        field: &str,
        span: doo_core::Span,
        _registry: &TypeRegistry,
    ) {
        let ast::ExprKind::Ident(name) = &object.kind else { return };
        if self.is_binding_name(name) || !self.is_namespace_name(name) {
            return;
        }
        self.emit_error(
            format!(
                "`{name}.{field}` is not valid: `.` is for instance members; write `{name}::{field}` for a type or module path"
            ),
            span,
        );
    }

    /// `module::item` / `Type::member` path: the item must be `pub`
    /// when the path is written outside the declaring module.
    pub(crate) fn check_path_visible(&mut self, object: &ast::Expr, name: &str, span: doo_core::Span) {
        let ast::ExprKind::Ident(base) = &object.kind else { return };
        if self.is_binding_name(base) {
            return;
        }
        // `Type::method` — an associated function or a method.
        if let Some(vis) = self.method_vis.get(&(base.clone(), name.to_string())) {
            let (msg, bad) = self.visibility_error(vis, &format!("{base}::{name}"), span);
            if bad {
                self.emit_error(msg, span);
            }
            return;
        }
        // `module::function`
        if let Some(vis) = self.fn_vis.get(name) {
            let (msg, bad) = self.visibility_error(vis, &format!("{base}::{name}"), span);
            if bad {
                self.emit_error(msg, span);
            }
            return;
        }
        // `Enum::Variant` / a type namespace itself.
        if let Some(vis) = self.type_vis.get(base) {
            let (msg, bad) = self.visibility_error(vis, base, span);
            if bad {
                self.emit_error(msg, span);
            }
        }
    }

    /// A direct call `f(...)` of a module-level function.
    pub(crate) fn check_function_visible(&mut self, name: &str, span: doo_core::Span) {
        if let Some(vis) = self.fn_vis.get(name).cloned() {
            self.check_visible(vis, name, span);
        }
    }

    /// `obj.method(...)`: `type_name` is the receiver's source-level type.
    pub(crate) fn check_method_visible(&mut self, type_name: &str, method: &str, span: doo_core::Span) {
        if let Some(vis) = self.method_vis.get(&(type_name.to_string(), method.to_string())).cloned() {
            let full = format!("{type_name}::{method}");
            self.check_visible(vis, &full, span);
        }
    }

    /// `obj.field` and `Type { field: .. }`: private fields are
    /// reachable only inside the declaring module.
    pub(crate) fn check_field_visible(&mut self, type_name: &str, field: &str, span: doo_core::Span) {
        if let Some(vis) = self.field_vis.get(&(type_name.to_string(), field.to_string())).cloned() {
            let full = format!("{type_name}.{field}");
            self.check_visible(vis, &full, span);
        }
    }

    /// Is a struct/enum with `type_name` usable from the current module?
    pub(crate) fn check_type_visible(&mut self, type_name: &str, span: doo_core::Span) {
        if let Some(vis) = self.type_vis.get(type_name).cloned() {
            self.check_visible(vis, type_name, span);
        }
    }

    fn check_visible(&mut self, vis: Vis, what: &str, span: doo_core::Span) {
        let (msg, bad) = self.visibility_error(&vis, what, span);
        if bad {
            self.emit_error(msg, span);
        }
    }

    /// `(message, is_violation)` for referencing `what` with visibility
    /// `vis` from the current function's module.
    fn visibility_error(&self, vis: &Vis, what: &str, _span: doo_core::Span) -> (String, bool) {
        let (is_public, module) = vis;
        if *is_public || module == &self.current_module {
            return (String::new(), false);
        }
        (
            format!(
                "{PRIVATE_ITEM} `{what}` is private to module `{module}` and cannot be used here; declare it `pub` to export it"
            ),
            true,
        )
    }
}
