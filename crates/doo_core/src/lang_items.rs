//! Lang items — the declared contract between compiler and std.
//! rustc-identical model: the compiler inserts CALLS to these; it never
//! implements them. Missing item in std ⇒ "missing lang item" error.
//!
//! Every compiler site that names a lang-item function goes through the
//! constants below (`INDEX_GET`, ...), so the std names live in one place.

pub enum LangItem {
    IndexGet, // @lang("index_get") — a[i] read desugar target
    IndexSet, // @lang("index_set") — a[i] = v desugar target
    MapIndexGet, // @lang("map_index_get") — m[k] read desugar target
    MapIndexSet, // @lang("map_index_set") — m[k] = v desugar target
}

/// The std function names the compiler calls for each lang item — the
/// ONLY place these names are written down.
pub const INDEX_GET: &str = "index_get";
pub const INDEX_SET: &str = "index_set";
pub const MAP_INDEX_GET: &str = "map_index_get";
pub const MAP_INDEX_SET: &str = "map_index_set";

impl LangItem {
    pub fn from_attr(name: &str) -> Option<Self> {
        match name {
            "index_get" => Some(Self::IndexGet),
            "index_set" => Some(Self::IndexSet),
            "map_index_get" => Some(Self::MapIndexGet),
            "map_index_set" => Some(Self::MapIndexSet),
            _ => None,
        }
    }

    pub fn attr_name(&self) -> &'static str {
        match self {
            Self::IndexGet => "index_get",
            Self::IndexSet => "index_set",
            Self::MapIndexGet => "map_index_get",
            Self::MapIndexSet => "map_index_set",
        }
    }

    /// The std function that carries this lang item.
    pub fn fn_name(&self) -> &'static str {
        match self {
            Self::IndexGet => INDEX_GET,
            Self::IndexSet => INDEX_SET,
            Self::MapIndexGet => MAP_INDEX_GET,
            Self::MapIndexSet => MAP_INDEX_SET,
        }
    }

    /// Every registered lang item.
    pub const ALL: &'static [LangItem] = &[
        LangItem::IndexGet,
        LangItem::IndexSet,
        LangItem::MapIndexGet,
        LangItem::MapIndexSet,
    ];
}
