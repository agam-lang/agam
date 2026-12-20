//! Tests for AGAM-SYNTAX-002: call arity checking and variadic print/println builtins.

use agam_errors::span::SourceId;
use agam_lexer::{Lexer, TokenKind};
use agam_parser::Parser;
use agam_sema::checker::{TypeChecker, TypeError};
use agam_sema::resolver::{ResolveError, Resolver};

fn check_source(src: &str) -> (Vec<ResolveError>, Vec<TypeError>) {
    let mut lexer = Lexer::new(src, SourceId(0));
    let mut tokens = Vec::new();
    loop {
        let tok = lexer.next_token();
        let is_eof = tok.kind == TokenKind::Eof;
        tokens.push(tok);
        if is_eof {
            break;
        }
    }
    let mut parser = Parser::new_with_mode(tokens, lexer.mode);
    let module = parser
        .parse_module(SourceId(0))
        .unwrap_or_else(|errs| panic!("parse errors: {errs:?}\nsrc:\n{src}"));
    let mut resolver = Resolver::new();
    resolver.resolve_module(&module);
    let resolve_errors = resolver.errors.clone();
    let mut checker = TypeChecker::from_resolver(resolver);
    checker.check_module(&module);
    (resolve_errors, checker.errors)
}

fn resolve_source(src: &str) -> Vec<ResolveError> {
    let mut lexer = Lexer::new(src, SourceId(0));
    let mut tokens = Vec::new();
    loop {
        let tok = lexer.next_token();
        let is_eof = tok.kind == TokenKind::Eof;
        tokens.push(tok);
        if is_eof {
            break;
        }
    }
    let mut parser = Parser::new_with_mode(tokens, lexer.mode);
    let module = parser
        .parse_module(SourceId(0))
        .unwrap_or_else(|errs| panic!("parse errors: {errs:?}\nsrc:\n{src}"));
    let mut resolver = Resolver::new();
    resolver.resolve_module(&module);
    resolver.errors
}

fn program(declared: usize, supplied: usize) -> String {
    let params: Vec<String> = (0..declared).map(|i| format!("p{i}: i32")).collect();
    let args: Vec<String> = (0..supplied).map(|i| i.to_string()).collect();
    format!(
        "@lang.advance\nfn target({}) -> i32 {{ return 0; }}\n\
         fn main() -> i32 {{ return target({}); }}\n",
        params.join(", "),
        args.join(", ")
    )
}

#[test]
fn arity_check_scales_across_the_whole_matrix() {
    for declared in 0..=6 {
        for supplied in 0..=6 {
            let errs = resolve_source(&program(declared, supplied));
            if declared == supplied {
                assert!(
                    errs.is_empty(),
                    "declared={declared} supplied={supplied} must be accepted, got: {errs:?}"
                );
            } else {
                assert_eq!(
                    errs.len(),
                    1,
                    "declared={declared} supplied={supplied} expected 1 error, got: {errs:?}"
                );
                let msg = &errs[0].message;
                assert!(msg.contains("E0061"), "expected E0061, got: {msg}");
                assert!(msg.contains(&declared.to_string()), "got: {msg}");
                assert!(msg.contains(&supplied.to_string()), "got: {msg}");
                if supplied == 1 {
                    assert!(msg.contains("1 was supplied"), "got: {msg}");
                } else {
                    assert!(
                        msg.contains(&format!("{supplied} were supplied")),
                        "got: {msg}"
                    );
                }
            }
        }
    }
}

#[test]
fn renaming_the_function_does_not_change_the_verdict() {
    for name in ["target", "zzz", "print_int_lookalike", "println_x", "add"] {
        let src = program(2, 3).replace("target", name);
        let errs = resolve_source(&src);
        assert_eq!(errs.len(), 1, "{name} must be rejected, got: {errs:?}");
        assert!(errs[0].message.contains("E0061"));
    }
}

#[test]
fn variadic_builtins_accept_any_count_but_fixed_ones_do_not() {
    for n in 0..=8 {
        let args: Vec<String> = (0..n).map(|i| i.to_string()).collect();
        let ok_println = format!(
            "@lang.advance\nfn main() -> i32 {{ println({}); return 0; }}\n",
            args.join(", ")
        );
        assert!(
            resolve_source(&ok_println).is_empty(),
            "println with {n} args must be accepted"
        );
        let ok_print = format!(
            "@lang.advance\nfn main() -> i32 {{ print({}); return 0; }}\n",
            args.join(", ")
        );
        assert!(
            resolve_source(&ok_print).is_empty(),
            "print with {n} args must be accepted"
        );

        let print_int_src = format!(
            "@lang.advance\nfn main() -> i32 {{ print_int({}); return 0; }}\n",
            args.join(", ")
        );
        let errs = resolve_source(&print_int_src);
        if n == 1 {
            assert!(errs.is_empty(), "print_int with 1 arg must be accepted");
        } else {
            assert_eq!(errs.len(), 1, "print_int with {n} args must be rejected");
            assert!(errs[0].message.contains("E0061"));
        }
    }
}

#[test]
fn both_dialects_produce_the_same_arity_diagnostic() {
    let adv = "@lang.advance\nfn add(a: i32, b: i32) -> i32 { return a + b; }\n\
               fn main() -> i32 { print_int(add(2, 3, 4)); return 0; }\n";
    let base = "@lang.base\nfn add(a: i32, b: i32) -> i32:\n    return a + b\n\
                fn main() -> i32:\n    print_int(add(2, 3, 4))\n    return 0\n";
    let a = resolve_source(adv);
    let b = resolve_source(base);
    assert_eq!(a.len(), 1);
    assert_eq!(b.len(), 1);
    assert_eq!(a[0].message, b[0].message);
}

#[test]
fn argument_type_mutation_is_detected_positionally() {
    for poison in 0..4 {
        let args: Vec<String> = (0..4)
            .map(|i| {
                if i == poison {
                    "\"s\"".to_string()
                } else {
                    i.to_string()
                }
            })
            .collect();
        let src = format!(
            "@lang.advance\nfn target(a: i32, b: i32, c: i32, d: i32) -> i32 {{ return 0; }}\n\
             fn main() -> i32 {{ return target({}); }}\n",
            args.join(", ")
        );
        let (resolve_errs, type_errs) = check_source(&src);
        assert!(resolve_errs.is_empty(), "unexpected resolve errs: {resolve_errs:?}");
        assert!(
            !type_errs.is_empty(),
            "poisoned arg {poison} must be rejected"
        );
        assert!(
            type_errs[0].message.contains("E0308"),
            "expected E0308, got: {}",
            type_errs[0].message
        );
        assert!(
            type_errs[0]
                .message
                .contains(&format!("argument {}", poison + 1)),
            "error must name argument {}, got: {}",
            poison + 1,
            type_errs[0].message
        );
    }
}

#[test]
fn matching_argument_types_pass_type_checking() {
    let src = "@lang.advance\nfn add(a: i32, b: i32) -> i32 { return a + b; }\n\
               fn main() -> i32 { return add(2, 3); }\n";
    let (resolve_errs, type_errs) = check_source(src);
    assert!(resolve_errs.is_empty(), "resolve errs: {resolve_errs:?}");
    assert!(type_errs.is_empty(), "type errs: {type_errs:?}");
}

#[test]
fn variadic_print_accepts_mixed_argument_types() {
    let src = "@lang.advance\nfn main() -> i32 { println(\"sum = \", 42, true); return 0; }\n";
    let (resolve_errs, type_errs) = check_source(src);
    assert!(resolve_errs.is_empty(), "resolve errs: {resolve_errs:?}");
    assert!(type_errs.is_empty(), "type errs: {type_errs:?}");
}
