//! Naming policy — the single source of truth for identifier conventions.
//!
//! | Declaration                                   | Convention            | Example            |
//! |-----------------------------------------------|-----------------------|--------------------|
//! | structs, enums, interfaces, type parameters   | PascalCase            | `HashMap`, `T`     |
//! | enum variants                                 | PascalCase            | `Some`, `NotFound` |
//! | functions, methods, variables, parameters     | snake_case            | `insert_if_absent`|
//! | consts, statics                               | SCREAMING_SNAKE_CASE  | `MAX_RETRIES`      |
//! | modules, file names, directories              | snake_case            | `std::ptr`         |
//!
//! Compiler-generated names (leading `$`, `__`, `_method_`, a lone `_`,
//! `self`, `Self`) are exempt. The policy is enforced by `doo check
//! --naming` and by the migration tool (`doo migrate`), which renames
//! declarations and every reference through the compiler's own lexer
//! and symbol tables.

/// What a name declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameKind {
    Type,
    TypeParam,
    Variant,
    Function,
    Variable,
    Const,
    Static,
    Module,
}

impl NameKind {
    /// Convention name for diagnostics.
    pub fn convention(self) -> &'static str {
        match self {
            NameKind::Type | NameKind::TypeParam | NameKind::Variant => "PascalCase",
            NameKind::Function | NameKind::Variable => "snake_case",
            NameKind::Const | NameKind::Static => "SCREAMING_SNAKE_CASE",
            NameKind::Module => "snake_case",
        }
    }

    /// What the declaration is called in diagnostics.
    pub fn describe(self) -> &'static str {
        match self {
            NameKind::Type => "type",
            NameKind::TypeParam => "type parameter",
            NameKind::Variant => "enum variant",
            NameKind::Function => "function",
            NameKind::Variable => "variable",
            NameKind::Const => "const",
            NameKind::Static => "static",
            NameKind::Module => "module",
        }
    }
}

/// Names the compiler invents or that the language reserves; never
/// subject to the policy.
pub fn is_compiler_internal(name: &str) -> bool {
    if name.is_empty() {
        return true;
    }
    name == "_" || name == "self" || name == "Self" || name.starts_with('$')
        || name.starts_with("__")
        || name.starts_with(doo_core_constants_method_prefix())
}

fn doo_core_constants_method_prefix() -> &'static str {
    crate::constants::METHOD_NAME_PREFIX
}

fn is_upper(c: char) -> bool {
    c.is_uppercase()
}

/// `snake_case`: lowercase words separated by single underscores; may
/// not start or end with an underscore (a leading `_` marks unused, and
/// is accepted for variables/parameters only).
pub fn is_snake_case(name: &str) -> bool {
    if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return false;
    }
    let body = name.trim_start_matches('_');
    if body.is_empty() {
        return true; // `_`, `__` — unused markers
    }
    if body.starts_with('_') || body.ends_with('_') || body.contains("__") {
        return false;
    }
    // Every letter lowercase: `myFunc` is camelCase, not snake_case.
    body.chars().all(|c| c.is_lowercase() || c.is_ascii_digit() || c == '_')
}

/// `PascalCase`: starts uppercase, no underscores between words
/// (`HashMap`, `T`). Digits are allowed; `_` only as a prefix marker.
pub fn is_pascal_case(name: &str) -> bool {
    if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return false;
    }
    if name.starts_with("__") || name.starts_with('$') {
        return true;
    }
    match name.chars().next() {
        Some(c) if c.is_uppercase() => !name.contains("__") && !name.ends_with('_'),
        _ => false,
    }
}

/// `SCREAMING_SNAKE_CASE`: uppercase words separated by underscores.
pub fn is_screaming_snake_case(name: &str) -> bool {
    if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return false;
    }
    if name == "_" {
        return true;
    }
    let body = name.trim_start_matches('_');
    if body.is_empty() || body.ends_with('_') || body.contains("__") {
        return false;
    }
    body.chars().all(|c| c.is_uppercase() || c.is_ascii_digit() || c == '_')
        && body.chars().next().map_or(false, is_upper)
}

/// Does `name` follow the convention of `kind`?
pub fn conforms(kind: NameKind, name: &str) -> bool {
    if is_compiler_internal(name) {
        return true;
    }
    match kind {
        NameKind::Type | NameKind::TypeParam | NameKind::Variant => is_pascal_case(name),
        NameKind::Function | NameKind::Module => is_snake_case(name),
        NameKind::Variable => is_snake_case(name),
        NameKind::Const | NameKind::Static => is_screaming_snake_case(name),
    }
}

/// Split an identifier into lowercase words: `insertIfAbsent` →
/// [`insert`, `if`, `absent`], `HTTPServer` → [`http`, `server`],
/// `map_userkeys` → [`map`, `userkeys`].
fn words(name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut prev_was_upper = false; // case of the PREVIOUS source letter
    let chars: Vec<char> = name.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if c == '_' || c == '-' || c == ' ' {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            prev_was_upper = false;
            continue;
        }
        let next_lower = chars.get(i + 1).map_or(false, |n| n.is_lowercase());
        if c.is_uppercase() {
            // An uppercase letter starts a word unless it continues an
            // uppercase run (`HTTP`, `ANSWER`); the LAST letter of a run
            // followed by a lowercase one starts the next word instead
            // (`HTTPServer` → `HTTP|Server`).
            let starts_new_word = if cur.is_empty() {
                false
            } else if prev_was_upper {
                next_lower
            } else {
                true
            };
            if starts_new_word {
                out.push(std::mem::take(&mut cur));
            }
            cur.extend(c.to_lowercase());
            prev_was_upper = true;
        } else {
            cur.push(c);
            prev_was_upper = false;
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Convert any identifier to `snake_case` (idempotent).
pub fn to_snake_case(name: &str) -> String {
    if is_compiler_internal(name) {
        return name.to_string();
    }
    let lead = if name.starts_with('_') { "_" } else { "" };
    let ws = words(name);
    if ws.is_empty() {
        return format!("{}_", lead);
    }
    format!("{}{}", lead, ws.join("_"))
}

/// Convert any identifier to `PascalCase` (idempotent).
pub fn to_pascal_case(name: &str) -> String {
    if is_compiler_internal(name) {
        return name.to_string();
    }
    let mut out = String::new();
    for w in words(name) {
        let mut cs = w.chars();
        if let Some(f) = cs.next() {
            out.extend(f.to_uppercase());
            out.push_str(cs.as_str());
        }
    }
    if out.is_empty() {
        "_".to_string()
    } else {
        out
    }
}

/// Convert any identifier to `SCREAMING_SNAKE_CASE` (idempotent).
pub fn to_screaming_snake_case(name: &str) -> String {
    if is_compiler_internal(name) {
        return name.to_string();
    }
    to_snake_case(name).to_uppercase()
}

/// The name `name` should carry under `kind`, or `None` when it already
/// conforms.
pub fn suggested(kind: NameKind, name: &str) -> Option<String> {
    if conforms(kind, name) {
        return None;
    }
    Some(match kind {
        NameKind::Type | NameKind::TypeParam | NameKind::Variant => to_pascal_case(name),
        NameKind::Function | NameKind::Variable | NameKind::Module => to_snake_case(name),
        NameKind::Const | NameKind::Static => to_screaming_snake_case(name),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conventions() {
        assert!(is_snake_case("insert_if_absent"));
        assert!(is_snake_case("x"));
        assert!(!is_snake_case("insertIfAbsent"));
        assert!(!is_snake_case("foo__bar"));
        assert!(is_pascal_case("HashMap"));
        assert!(is_pascal_case("T"));
        assert!(!is_pascal_case("hashMap"));
        assert!(is_screaming_snake_case("MAX_RETRIES"));
        assert!(!is_screaming_snake_case("MaxRetries"));
    }

    #[test]
    fn conversions_are_idempotent() {
        for n in ["insertIfAbsent", "HTTPServer", "map_userkeys", "toLower", "RemoveAt", "withCapacity"] {
            let s = to_snake_case(n);
            assert!(is_snake_case(&s), "{} -> {}", n, s);
            assert_eq!(to_snake_case(&s), s);
            assert_eq!(to_pascal_case(&to_pascal_case(n)), to_pascal_case(n));
        }
        assert_eq!(to_snake_case("insertIfAbsent"), "insert_if_absent");
        assert_eq!(to_snake_case("HTTPServer"), "http_server");
        assert_eq!(to_screaming_snake_case("ANSWER"), "ANSWER");
        assert_eq!(to_screaming_snake_case("MaxCount"), "MAX_COUNT");
        assert_eq!(to_snake_case("indexOf"), "index_of");
        assert_eq!(to_screaming_snake_case("MaxRetries"), "MAX_RETRIES");
        assert_eq!(to_pascal_case("hash_map"), "HashMap");
    }

    #[test]
    fn internal_names_are_exempt() {
        for n in ["$own1", "__map2", "_", "self", "_method_Map_get"] {
            assert!(is_compiler_internal(n), "{}", n);
            assert!(conforms(NameKind::Function, n));
        }
    }
}
