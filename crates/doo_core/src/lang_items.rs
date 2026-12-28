//! Lang items — the declared contract between compiler and std.
//! rustc-identical model: the compiler inserts CALLS to these; it never
//! implements them. Missing item in std ⇒ "missing lang item" error.
//!
//! Phase 1 scope: the registry exists and compiles. Phase 2 consumes it.

pub enum LangItem {
    IndexGet, // @lang("index_get") — a[i] read desugar target
    IndexSet, // @lang("index_set") — a[i] = v desugar target
}

impl LangItem {
    pub fn from_attr(name: &str) -> Option<Self> {
        match name {
            "index_get" => Some(Self::IndexGet),
            "index_set" => Some(Self::IndexSet),
            _ => None,
        }
    }

    pub fn attr_name(&self) -> &'static str {
        match self {
            Self::IndexGet => "index_get",
            Self::IndexSet => "index_set",
        }
    }
}
