//! Language-rule tests for the lexer and parser: `pub`, `use`, `::` paths,
//! `#field`, `while`, annotations and semicolons.

use doo_frontend::ast::{ExprKind, Item, StmtKind, UnaryOp};
use doo_frontend::lexer::{Lexer, TokenKind};
use doo_frontend::Parser;

fn parse(src: &str) -> Result<doo_frontend::ast::Program, Vec<doo_core::CompilerError>> {
    Parser::new(src, 0).parse_program()
}

fn err_of(src: &str) -> String {
    parse(src).err().expect("must be rejected")[0].message.clone()
}

#[test]
fn lexes_pub_while_and_path_separator() {
    let toks = Lexer::new("pub while a::b ptr.x", 0).tokenize();
    let kinds: Vec<TokenKind> = toks.iter().map(|t| t.kind).collect();
    assert_eq!(
        kinds,
        vec![
            TokenKind::Pub,
            TokenKind::While,
            TokenKind::Ident,
            TokenKind::ColonColon,
            TokenKind::Ident,
            TokenKind::Ident,
            TokenKind::Dot,
            TokenKind::Ident,
            TokenKind::Eof
        ]
    );
    // `pub` is a keyword, never an identifier.
    assert!(doo_core::symbol::keywords::is_keyword_str("pub"));
}

#[test]
fn pub_sets_visibility_and_nothing_else_does() {
    let p = parse("pub fn f() -> Int { return 1; } fn g() -> Int { return 2; }").unwrap();
    let f = match &p.items[0] {
        Item::Function(f) => f,
        _ => panic!("fn"),
    };
    let g = match &p.items[1] {
        Item::Function(g) => g,
        _ => panic!("fn"),
    };
    assert!(f.is_public);
    assert!(!g.is_public);
}

#[test]
fn struct_fields_follow_the_struct_and_hash_marker() {
    let p = parse("pub struct S { #a: Int, b: Int } struct T { c: Int }").unwrap();
    let (s, t) = match (&p.items[0], &p.items[1]) {
        (Item::Struct(s), Item::Struct(t)) => (s, t),
        _ => panic!("structs"),
    };
    assert!(s.is_public);
    // `pub struct` exposes its fields unless marked `#`.
    assert!(!s.fields[0].is_public, "`#a` is private");
    assert!(s.fields[1].is_public, "`b` is exposed by `pub struct`");
    // A private struct keeps every field private.
    assert!(!t.is_public);
    assert!(!t.fields[0].is_public);
}

#[test]
fn pub_on_const_enum_interface_static() {
    let p = parse("pub const K = 1 pub enum E { A } pub interface I { fn m(); } pub static S: Int")
        .unwrap();
    assert!(matches!(&p.items[0], Item::Const(c) if c.is_public));
    assert!(matches!(&p.items[1], Item::Enum(e) if e.is_public));
    assert!(matches!(&p.items[2], Item::Interface(i) if i.is_public));
    assert!(matches!(&p.items[3], Item::Static(s) if s.is_public));
    let q = parse("const K = 1 enum E { A }").unwrap();
    assert!(matches!(&q.items[0], Item::Const(c) if !c.is_public));
    assert!(matches!(&q.items[1], Item::Enum(e) if !e.is_public));
}

#[test]
fn pub_is_rejected_on_impl_blocks() {
    assert!(err_of("pub impl S { fn m(self) {} }").contains("`pub` is not allowed on an impl block"));
    // ...but `pub fn` inside an impl block marks the method.
    let p = parse("impl S { pub fn m(self) -> Int { return 1; } fn n(self) -> Int { return 2; } }").unwrap();
    match &p.items[0] {
        Item::Impl(i) => {
            assert!(i.methods[0].is_public);
            assert!(!i.methods[1].is_public);
        }
        _ => panic!("impl"),
    }
}

#[test]
fn use_and_legacy_import_share_one_grammar() {
    for kw in ["use", "import"] {
        let p = parse(&format!("{kw} std::ptr {kw} std::map::{{Map, new}} {kw} std::set::*")).unwrap();
        let paths: Vec<Vec<String>> = p
            .items
            .iter()
            .filter_map(|i| match i {
                Item::Import(i) => Some(i.path.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            paths,
            vec![
                vec!["std".to_string(), "ptr".to_string()],
                vec!["std".to_string(), "map".to_string()],
                vec!["std".to_string(), "set".to_string()],
            ],
            "{kw}"
        );
    }
}

#[test]
fn double_colon_is_a_path_and_dot_is_a_member() {
    let p = parse(
        "fn f() -> Int { let a = Map::new(); let b = Map.new(); let c = Color::Red; return a.len() + b.len(); }",
    )
    .unwrap();
    let body = match &p.items[0] {
        Item::Function(f) => &f.body,
        _ => panic!("fn"),
    };
    let value_of = |i: usize| match &body[i].kind {
        StmtKind::Let { value, .. } => value,
        _ => panic!("let"),
    };
    // `Map::new()` — a call whose callee is a Path.
    assert!(matches!(&value_of(0).kind, ExprKind::Call { func, .. }
        if matches!(&func.kind, ExprKind::Path { name, .. } if name == "new")));
    // `Map.new()` — a method call on the identifier `Map` (the lowering
    // rejects it: `.` never separates a namespace).
    assert!(matches!(&value_of(1).kind, ExprKind::MethodCall { method, .. } if method == "new"));
    // `Color::Red` — a bare Path.
    assert!(matches!(&value_of(2).kind, ExprKind::Path { name, .. } if name == "Red"));
    // `a.len()` — an instance method call inside the return expression.
    match &body[3].kind {
        StmtKind::Return(exprs) => {
            let calls = count_method_calls(&exprs[0]);
            assert_eq!(calls, 2, "a.len() and b.len()");
        }
        _ => panic!("return"),
    }
}

fn count_method_calls(e: &doo_frontend::ast::Expr) -> usize {
    match &e.kind {
        ExprKind::MethodCall { object, args, .. } => {
            1 + count_method_calls(object) + args.iter().map(count_method_calls).sum::<usize>()
        }
        ExprKind::Binary { left, right, .. } => count_method_calls(left) + count_method_calls(right),
        ExprKind::Unary { expr, .. } => count_method_calls(expr),
        _ => 0,
    }
}

#[test]
fn while_desugars_to_a_guarded_loop() {
    let p = parse("fn f() -> Int { let mut x = 0; while x < 3 { x = x + 1; }; return x; }").unwrap();
    let body = match &p.items[0] {
        Item::Function(f) => &f.body,
        _ => panic!("fn"),
    };
    match &body[1].kind {
        StmtKind::For { iterable, body, .. } => {
            assert!(iterable.is_none(), "`while` has no iterable");
            // First statement: `if !(cond) { break }`, then the loop body.
            match &body[0].kind {
                StmtKind::If { condition, then_block, .. } => {
                    assert!(matches!(&condition.kind, ExprKind::Unary { op: UnaryOp::Not, .. }));
                    assert!(matches!(&then_block[0].kind, StmtKind::Break));
                }
                other => panic!("expected a guard, got {other:?}"),
            }
            assert_eq!(body.len(), 2);
        }
        other => panic!("expected a loop, got {other:?}"),
    }
}

#[test]
fn annotations_are_validated_against_the_registry() {
    assert!(parse("@inline fn f() -> Int { return 1; }").is_ok());
    assert!(parse("@extern(\"c\", \"sqrt\") pub fn sqrt(x: Float) -> Float;").is_ok());
    assert!(err_of("@derive(Clone) struct X { a: Int }").contains("unknown annotation `@derive`"));
    assert!(err_of("@borrow struct X { a: Int }").contains("not supported on struct declarations"));
    assert!(err_of("@inline enum E { A }").contains("not supported on enum declarations"));
    assert!(err_of("@inline use std::ptr").contains("not supported on import declarations"));
    assert!(err_of("@lang fn f() -> Int { return 1; }").contains("takes exactly 1 argument(s)"));
    assert!(err_of("@lang(5) fn f() -> Int { return 1; }").contains("must be string literals"));
    assert!(err_of("@inline(1) fn f() -> Int { return 1; }").contains("takes no arguments"));
}

#[test]
fn semicolons_follow_the_statement_rule() {
    // Semicolons are NOT required: a newline separates statements just
    // as well …
    assert!(parse("fn f() -> Int { let x = 1\nlet y = 2\nreturn x + y; }").is_ok());
    assert!(parse("fn f() -> Int { let x = 1\nlet y = 2\nreturn x + y }").is_ok());
    // … a trailing `;` stays legal …
    assert!(parse("fn f() -> Int { let x = 1;\nlet y = 2;\nreturn x + y; }").is_ok());
    // … and `;` separates several statements on ONE line.
    assert!(parse("fn f() -> Int { let x = 1; let y = 2; return x + y; }").is_ok());
    // Two statements on one line without `;` is the error.
    assert!(err_of("fn f() -> Int { let x = 1 let y = 2\nreturn x; }")
        .contains("missing `;` between statements on the same line"));
    // Newlines end statements; block boundaries need nothing.
    assert!(parse("fn f(c: Bool) -> Int { if c { print(1) } else { print(2) }\nlet y = 2\nreturn y }").is_ok());
    assert!(parse("fn f() -> Int { let mut x = 0\nwhile x < 1 { x = x + 1 }\nreturn x }").is_ok());
    // An expression continues onto the next line only through an
    // operator that ends the line — not one that starts the next line.
    assert!(parse("fn f() -> Int { let x = 1 +\n2\nreturn x }").is_ok());
    assert!(err_of("fn f() -> Int { let x = 1\n+ 2\nreturn x }").contains("expected expression"));
    // `return` alone on its line is a bare return (the newline separates).
    assert!(parse("fn f(c: Bool) -> Void { if !c {\nreturn\n}\nprint(\"kept\") }").is_ok());
    // A method call does not continue onto the next line.
    assert!(err_of("fn f(a: [Int]) -> Int { let n = a.len()\n.get()\nreturn n }")
        .contains("expected expression"));
}
