//! Annotation registry — the single source of truth for `@name` /
//! `@name(args)` annotations.
//!
//! Every annotation the language accepts is registered here with the
//! declaration kinds it may decorate and its argument shape. The parser
//! validates every annotation it sees against this table and rejects
//! unknown names, misplaced annotations and malformed argument lists
//! with a hard error — nothing is silently dropped, and an annotation
//! never bypasses a compiler check. `@derive(...)` and friends are
//! therefore rejected until a real mechanism exists for them.

/// The declaration kinds an annotation can decorate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnotationTarget {
    /// `fn name(...)` at module level.
    Function,
    /// A method inside `impl Type { ... }` (or `fn Type.method`).
    Method,
    /// `struct Name { ... }`
    Struct,
    /// A struct field.
    Field,
    /// `enum Name { ... }`
    Enum,
    /// An enum variant.
    Variant,
    /// `interface Name { ... }`
    Interface,
    /// `const NAME = ...`
    Const,
    /// `static NAME: T`
    Static,
    /// `impl Type { ... }` block itself.
    Impl,
    /// `use` / `import` declarations.
    Import,
}

impl AnnotationTarget {
    /// The name used in diagnostics.
    pub fn describe(self) -> &'static str {
        match self {
            AnnotationTarget::Function => "function",
            AnnotationTarget::Method => "method",
            AnnotationTarget::Struct => "struct",
            AnnotationTarget::Field => "field",
            AnnotationTarget::Enum => "enum",
            AnnotationTarget::Variant => "enum variant",
            AnnotationTarget::Interface => "interface",
            AnnotationTarget::Const => "const",
            AnnotationTarget::Static => "static",
            AnnotationTarget::Impl => "impl block",
            AnnotationTarget::Import => "import",
        }
    }
}

/// One registered annotation.
#[derive(Debug, Clone, Copy)]
pub struct AnnotationSpec {
    /// Name without the `@`.
    pub name: &'static str,
    /// Declaration kinds this annotation may decorate.
    pub targets: &'static [AnnotationTarget],
    /// Minimum number of arguments.
    pub min_args: usize,
    /// Maximum number of arguments (`None` = unbounded).
    pub max_args: Option<usize>,
    /// Every argument must be a string literal.
    pub string_args: bool,
}

impl AnnotationSpec {
    /// Human-readable argument shape for diagnostics.
    fn arity_text(&self) -> String {
        match (self.min_args, self.max_args) {
            (0, Some(0)) => "no arguments".to_string(),
            (min, Some(max)) if min == max => format!("exactly {} argument(s)", min),
            (min, Some(max)) => format!("{}..={} arguments", min, max),
            (min, None) => format!("at least {} argument(s)", min),
        }
    }
}

const FN: &[AnnotationTarget] = &[AnnotationTarget::Function, AnnotationTarget::Method];

/// The registry. Add a new annotation here — nowhere else.
pub const ANNOTATIONS: &[AnnotationSpec] = &[
    // The method's result is a borrowed view of its receiver.
    AnnotationSpec { name: "borrow", targets: FN, min_args: 0, max_args: Some(0), string_args: false },
    // The method consumes (moves) its receiver.
    AnnotationSpec { name: "consume", targets: FN, min_args: 0, max_args: Some(0), string_args: false },
    // Language item: names the compiler-recognised operation this function implements.
    AnnotationSpec { name: "lang", targets: FN, min_args: 1, max_args: Some(1), string_args: true },
    // Foreign function: (abi/library, symbol) — the symbol may be omitted for a declaration body.
    AnnotationSpec { name: "extern", targets: FN, min_args: 1, max_args: Some(2), string_args: true },
    // Compiler-lowered intrinsic (no body).
    AnnotationSpec { name: "intrinsic", targets: FN, min_args: 0, max_args: Some(0), string_args: false },
    // Inline hint.
    AnnotationSpec { name: "inline", targets: FN, min_args: 0, max_args: Some(0), string_args: false },
];

/// Look up an annotation by name.
pub fn lookup(name: &str) -> Option<&'static AnnotationSpec> {
    ANNOTATIONS.iter().find(|a| a.name == name)
}

/// Outcome of validating one annotation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnnotationError {
    /// `@name` is not registered.
    Unknown(String),
    /// Registered, but not allowed on this declaration kind.
    Misplaced { name: String, target: AnnotationTarget },
    /// Wrong number of arguments.
    Arity { name: String, found: usize, expected: String },
    /// Arguments must be string literals.
    NonStringArg { name: String },
}

/// Validate one annotation against the registry.
///
/// `arg_kinds` lists, per argument, whether it is a string literal.
pub fn validate(
    name: &str,
    arg_is_string: &[bool],
    target: AnnotationTarget,
) -> Result<&'static AnnotationSpec, AnnotationError> {
    let spec = match lookup(name) {
        Some(s) => s,
        None => return Err(AnnotationError::Unknown(name.to_string())),
    };
    if !spec.targets.contains(&target) {
        return Err(AnnotationError::Misplaced { name: name.to_string(), target });
    }
    let found = arg_is_string.len();
    if found < spec.min_args || spec.max_args.map_or(false, |max| found > max) {
        return Err(AnnotationError::Arity {
            name: name.to_string(),
            found,
            expected: spec.arity_text(),
        });
    }
    if spec.string_args && arg_is_string.iter().any(|s| !s) {
        return Err(AnnotationError::NonStringArg { name: name.to_string() });
    }
    Ok(spec)
}

impl AnnotationError {
    /// The diagnostic message.
    pub fn message(&self) -> String {
        match self {
            AnnotationError::Unknown(name) => format!(
                "unknown annotation `@{}` (registered annotations: {})",
                name,
                ANNOTATIONS.iter().map(|a| format!("@{}", a.name)).collect::<Vec<_>>().join(", ")
            ),
            AnnotationError::Misplaced { name, target } => {
                format!("annotation `@{}` is not supported on {} declarations", name, target.describe())
            }
            AnnotationError::Arity { name, found, expected } => {
                format!("annotation `@{}` takes {}, found {} argument(s)", name, expected, found)
            }
            AnnotationError::NonStringArg { name } => {
                format!("arguments of annotation `@{}` must be string literals", name)
            }
        }
    }

    /// A short fix hint for the diagnostic.
    pub fn suggestion(&self) -> String {
        match self {
            AnnotationError::Unknown(name) => format!(
                "remove `@{}`, or register it in doo_core::annotations if it names a real mechanism",
                name
            ),
            AnnotationError::Misplaced { name, target: _ } => {
                let valid = lookup(name)
                    .map(|s| s.targets.iter().map(|t| t.describe()).collect::<Vec<_>>().join(", "))
                    .unwrap_or_default();
                format!("`@{}` is allowed on: {}", name, valid)
            }
            _ => String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_annotations_validate() {
        assert!(validate("borrow", &[], AnnotationTarget::Method).is_ok());
        assert!(validate("lang", &[true], AnnotationTarget::Method).is_ok());
        assert!(validate("extern", &[true, true], AnnotationTarget::Function).is_ok());
        assert!(validate("inline", &[], AnnotationTarget::Function).is_ok());
    }

    #[test]
    fn unknown_and_misplaced_are_rejected() {
        assert_eq!(
            validate("derive", &[true], AnnotationTarget::Struct).unwrap_err(),
            AnnotationError::Unknown("derive".into())
        );
        assert!(matches!(
            validate("borrow", &[], AnnotationTarget::Struct),
            Err(AnnotationError::Misplaced { .. })
        ));
    }

    #[test]
    fn arity_and_arg_kinds_are_checked() {
        assert!(matches!(
            validate("lang", &[], AnnotationTarget::Method),
            Err(AnnotationError::Arity { .. })
        ));
        assert!(matches!(
            validate("lang", &[false], AnnotationTarget::Method),
            Err(AnnotationError::NonStringArg { .. })
        ));
        assert!(matches!(
            validate("inline", &[true], AnnotationTarget::Function),
            Err(AnnotationError::Arity { .. })
        ));
    }
}
