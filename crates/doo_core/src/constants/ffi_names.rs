//! FFI Function Names - Single Source of Truth
//!
//! ALL FFI function name strings are centralized here.
//! This file contains ONLY Tier A ABI symbols:
//! - C standard library functions (used by compiler internally)
//! - Doo core runtime functions (like Rust's __rust_alloc)
//! - Doo async runtime functions
//!
//! NO JSON, NO module names, NO library method names.
//! Those belong in library/std/*.doo as @extern declarations.

// ============================================================================
// Compiler Internal Names
// ============================================================================

/// Name used for anonymous object literals `{ key: value }` in HIR.
/// ObjectLit is lowered to `HirExprKind::Struct { name: OBJECT_LIT_NAME, .. }`
/// and compiled to a `HashMap<String, String>` at codegen time.
pub const OBJECT_LIT_NAME: &str = "__anon";

/// Check if a struct name is an anonymous object literal
#[inline]
pub fn is_object_lit(name: &str) -> bool {
    name == OBJECT_LIT_NAME
}

// ============================================================================
// Standard C Library Functions
// ============================================================================

pub const MALLOC: &str = "malloc";
pub const FREE: &str = "free";
pub const REALLOC: &str = "realloc";
pub const MEMCPY: &str = "memcpy";
pub const MEMSET: &str = "memset";
pub const MEMMOVE: &str = "memmove";
pub const STRLEN: &str = "strlen";
pub const STRCMP: &str = "strcmp";
pub const STRSTR: &str = "strstr";
pub const STRNCMP: &str = "strncmp";
pub const STRCPY: &str = "strcpy";
pub const STRCAT: &str = "strcat";
pub const PRINTF: &str = "printf";
pub const SNPRINTF: &str = "snprintf";
pub const PUTCHAR: &str = "putchar";
pub const PUTS: &str = "puts";
pub const SPRINTF: &str = "sprintf";
pub const EXIT: &str = "exit";
pub const FFLUSH: &str = "fflush";

// ============================================================================
// Doo Core Runtime Functions
// ============================================================================

pub const DOO_ALLOC: &str = "doo_alloc";
pub const DOO_FREE: &str = "doo_free";
pub const DOO_REALLOC: &str = "doo_realloc";

// ============================================================================
// Doo Async Runtime Functions
// ============================================================================

pub const DOO_SPAWN: &str = "doo_spawn";
pub const DOO_SPAWN_DETACH: &str = "doo_spawn_detach";
pub const DOO_SPAWN_BLOCKING: &str = "doo_spawn_blocking";
pub const DOO_SCOPE_CREATE: &str = "doo_scope_create";
pub const DOO_SCOPE_SPAWN: &str = "doo_scope_spawn";
pub const DOO_SCOPE_WAIT: &str = "doo_scope_wait";
pub const DOO_SCOPE_FREE: &str = "doo_scope_free";
pub const DOO_TASK_AWAIT: &str = "doo_task_await";
pub const DOO_TASK_CANCEL: &str = "doo_task_cancel";
pub const DOO_TASK_FREE: &str = "doo_task_free";
pub const DOO_RUNTIME_INIT: &str = "doo_runtime_init";
pub const DOO_RUNTIME_BLOCK_ON: &str = "doo_runtime_block_on";
pub const DOO_SLEEP: &str = "doo_sleep";
pub const DOO_SLEEP_ASYNC: &str = "doo_sleep_async";
pub const DOO_TIMEOUT: &str = "doo_timeout";

// ============================================================================
// Print/Debug Runtime — Tier A ABI
//
// Used by the HIR lowering to desugar the `print` statement.
// Implemented in Rust in library/ffi/doo_ffi_core/src/debug.rs.
// The codegen emits these as generic external calls via call_ffi.rs —
// no special codegen handling (no builtins/).
// ============================================================================

/// Print a null-terminated string to stdout (no newline).
pub const DOO_PRINT_STR: &str = "doo_print_str";

/// Print a newline to stdout.
pub const DOO_PRINTLN: &str = "doo_println";

/// Flush stdout.
pub const DOO_FLUSH: &str = "doo_flush";

/// Convert an integer to a heap-allocated string. Caller must free with doo_str_free.
pub const DOO_INT_TO_STR: &str = "doo_int_to_str";

/// Convert a float to a heap-allocated string. Caller must free with doo_str_free.
pub const DOO_FLOAT_TO_STR: &str = "doo_float_to_str";

/// Convert a boolean to a heap-allocated string. Caller must free with doo_str_free.
pub const DOO_BOOL_TO_STR: &str = "doo_bool_to_str";

/// Format null as "<null>". Caller must free with doo_str_free.
pub const DOO_NULL_TO_STR: &str = "doo_null_to_str";

/// Free a string allocated by doo_int_to_str / doo_float_to_str / etc.
pub const DOO_STR_FREE: &str = "doo_str_free";

// ============================================================================
// Tier A Symbol Classification
// ============================================================================

/// True when `name` is a Tier A runtime ABI symbol — the external
/// functions the HIR lowering desugars surface syntax into (print,
/// to-string conversions, allocation, panics, runtime). These are
/// program-level names, exactly like user functions and statics:
/// they are never owned local values, so the ownership analyzer
/// must never move-track them. One list, one truth — add new Tier A
/// symbols here and nowhere else.
/// Tier A runtime symbols that only READ their arguments (the
/// print family): they never free or take ownership of a passed
/// pointer. Distinct from `doo_str_free`/`doo_free`, which DO take
/// ownership. A binding passed here is a borrow, not a move — the
/// binding's own drop still runs.
pub fn is_read_only_runtime_symbol(name: &str) -> bool {
    matches!(
        name,
        DOO_PRINT_STR
            | DOO_PRINTLN
            | DOO_FLUSH
            | DOO_INT_TO_STR
            | DOO_FLOAT_TO_STR
            | DOO_BOOL_TO_STR
            | DOO_NULL_TO_STR
    )
}

/// Compiler-known print entry points (the MIR builder expands calls
/// to these names into the print runtime calls). They READ their
/// arguments and never free them.
pub fn is_print_intrinsic(name: &str) -> bool {
    matches!(name, "print" | "println" | "__print_interp")
}

pub fn is_tier_a_runtime_symbol(name: &str) -> bool {
    matches!(
        name,
        DOO_PRINT_STR
            | DOO_PRINTLN
            | DOO_FLUSH
            | DOO_INT_TO_STR
            | DOO_FLOAT_TO_STR
            | DOO_BOOL_TO_STR
            | DOO_NULL_TO_STR
            | DOO_STR_FREE
            | DOO_ALLOC
            | DOO_FREE
            | DOO_REALLOC
            | "doo_abort"
            | DOO_SPAWN
            | DOO_SPAWN_DETACH
            | DOO_SPAWN_BLOCKING
            | DOO_SCOPE_CREATE
            | DOO_SCOPE_SPAWN
            | DOO_SCOPE_WAIT
            | DOO_SCOPE_FREE
            | DOO_TASK_AWAIT
            | DOO_TASK_CANCEL
            | DOO_TASK_FREE
            | DOO_RUNTIME_INIT
            | DOO_RUNTIME_BLOCK_ON
            | DOO_SLEEP
            | DOO_SLEEP_ASYNC
            | DOO_TIMEOUT
    )
}
