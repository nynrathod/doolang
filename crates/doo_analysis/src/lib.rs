//! # Doo Analysis
//!
//! Semantic analysis passes for the Doo compiler.
//!
//! ## Modules
//!
//! - `semantic` - Type checking, scope management, name resolution, import cycle detection
//! - `ownership` - The ownership engine: Copy → Borrow → Move → Drop on THIR
//! - `borrow` - Borrow checking for concurrent mutable access
//! - `types` - Type inference and compatibility

pub mod borrow;
pub mod conversions;
pub mod loader;
pub mod ownership;
pub mod semantic;
pub mod types;

pub use borrow::{BorrowChecker, BorrowError, BorrowErrorKind};
pub use ownership::{
    is_copy, needs_drop, Decision, DropInserter, OwnershipError, OwnershipResults,
    ThirOwnershipAnalyzer, ThirOwnershipResults, UseLocation,
};
pub use semantic::{
    check_field_visibility, CircularImportDetector, CircularImportError, CrossModuleResolver,
    ErrorFlowChecker, ErrorFlowError, ErrorFlowErrorKind, ExhaustivenessChecker,
    ExhaustivenessError, ExhaustivenessErrorKind, FieldVisibilityChecker, FieldVisibilityError,
    ImportGraph, ImportItemKind, ImportKind, ImportStack, ImportedModule, NameResolver,
    ResolveError, ResolvedSymbol, ScopeError, ScopeManager, SymbolTable, TypeChecker, TypeError,
    TypeErrorKind, VisibilityChecker, VisibilityError,
};
pub use types::{
    infer_method_return_type, ClosureContext, InferenceError, TypeCompat, TypeInference,
};
