//! Tests for AGAM-SYNTAX-008: explicit rejection of `TypeExprKind::Refined` in HIR lowering.

use agam_ast::decl::{
    Decl, DeclKind, FieldDecl, FunctionDecl, FunctionParam, StructDecl, Visibility,
};
use agam_ast::expr::{Block, Expr, ExprKind};
use agam_ast::pattern::{Pattern, PatternKind};
use agam_ast::stmt::{Stmt, StmtKind};
use agam_ast::types::{TypeExpr, TypeExprKind, TypeMode};
use agam_ast::{Ident, Module, NodeId, Path, SyntaxProfile};
use agam_errors::Span;
use agam_errors::span::SourceId;
use agam_hir::lower::HirLowering;

fn sp(start: u32, end: u32) -> Span {
    Span::new(SourceId(0), start, end)
}

fn ident(name: &str, span: Span) -> Ident {
    Ident {
        name: name.to_string(),
        span,
    }
}

fn refined_type(pred_span: Span, outer_span: Span) -> TypeExpr {
    let base = TypeExpr {
        id: NodeId(10),
        span: outer_span,
        kind: TypeExprKind::Named(Path {
            segments: vec![ident("i32", outer_span)],
            span: outer_span,
        }),
        mode: TypeMode::Static,
    };
    let predicate = Expr {
        id: NodeId(11),
        span: pred_span,
        kind: ExprKind::BoolLiteral(true),
    };
    TypeExpr {
        id: NodeId(12),
        span: outer_span,
        kind: TypeExprKind::Refined {
            base: Box::new(base),
            predicate: Box::new(predicate),
        },
        mode: TypeMode::Static,
    }
}

fn lower_module_with_decl(decl: Decl) -> Vec<String> {
    let module = Module {
        id: NodeId(0),
        doc_comments: Vec::new(),
        syntax_profile: SyntaxProfile::Advance,
        declarations: vec![decl],
        span: sp(0, 10),
    };
    let mut lowering = HirLowering::new();
    let _ = lowering.lower_module(&module);
    lowering.diagnostics
}

fn fn_decl_with_param_type(ty: TypeExpr) -> Decl {
    Decl {
        id: NodeId(1),
        kind: DeclKind::Function(FunctionDecl {
            name: ident("f", sp(0, 1)),
            generics: Vec::new(),
            params: vec![FunctionParam {
                pattern: Pattern {
                    id: NodeId(2),
                    kind: PatternKind::Identifier {
                        name: ident("p", sp(2, 3)),
                        mutable: false,
                    },
                    span: sp(2, 3),
                },
                ty,
                default: None,
                span: sp(2, 8),
            }],
            return_type: None,
            body: Some(Block {
                stmts: Vec::new(),
                expr: None,
                span: sp(9, 10),
            }),
            visibility: Visibility::Private,
            is_async: false,
            annotations: Vec::new(),
            span: sp(0, 10),
        }),
        span: sp(0, 10),
        attributes: Vec::new(),
        doc_comments: Vec::new(),
    }
}

#[test]
fn refined_param_type_emits_e0180_with_predicate_span() {
    let diags =
        lower_module_with_decl(fn_decl_with_param_type(refined_type(sp(15, 22), sp(5, 23))));
    assert_eq!(
        diags.len(),
        1,
        "expected exactly 1 diagnostic, got: {diags:?}"
    );
    assert!(
        diags[0].contains("E0180"),
        "expected E0180, got: {}",
        diags[0]
    );
    assert!(
        diags[0].contains("15..22"),
        "expected predicate span 15..22, got: {}",
        diags[0]
    );
}

#[test]
fn refined_return_type_emits_e0180() {
    let decl = Decl {
        id: NodeId(1),
        kind: DeclKind::Function(FunctionDecl {
            name: ident("f", sp(0, 1)),
            generics: Vec::new(),
            params: Vec::new(),
            return_type: Some(refined_type(sp(20, 26), sp(10, 27))),
            body: Some(Block {
                stmts: Vec::new(),
                expr: None,
                span: sp(28, 30),
            }),
            visibility: Visibility::Private,
            is_async: false,
            annotations: Vec::new(),
            span: sp(0, 30),
        }),
        span: sp(0, 30),
        attributes: Vec::new(),
        doc_comments: Vec::new(),
    };
    let diags = lower_module_with_decl(decl);
    assert_eq!(diags.len(), 1, "got: {diags:?}");
    assert!(diags[0].contains("E0180"));
    assert!(diags[0].contains("20..26"));
}

#[test]
fn refined_let_annotation_emits_e0180() {
    let decl = Decl {
        id: NodeId(1),
        kind: DeclKind::Function(FunctionDecl {
            name: ident("f", sp(0, 1)),
            generics: Vec::new(),
            params: Vec::new(),
            return_type: None,
            body: Some(Block {
                stmts: vec![Stmt {
                    id: NodeId(2),
                    kind: StmtKind::Let {
                        pattern: Pattern {
                            id: NodeId(3),
                            kind: PatternKind::Identifier {
                                name: ident("x", sp(5, 6)),
                                mutable: false,
                            },
                            span: sp(5, 6),
                        },
                        ty: Some(refined_type(sp(12, 18), sp(8, 19))),
                        value: Some(Expr {
                            id: NodeId(4),
                            span: sp(22, 23),
                            kind: ExprKind::IntLiteral(5),
                        }),
                        mutable: false,
                    },
                    span: sp(2, 24),
                }],
                expr: None,
                span: sp(1, 25),
            }),
            visibility: Visibility::Private,
            is_async: false,
            annotations: Vec::new(),
            span: sp(0, 25),
        }),
        span: sp(0, 25),
        attributes: Vec::new(),
        doc_comments: Vec::new(),
    };
    let diags = lower_module_with_decl(decl);
    assert_eq!(diags.len(), 1, "got: {diags:?}");
    assert!(diags[0].contains("E0180"));
}

#[test]
fn refined_struct_field_emits_e0180() {
    let struct_decl = Decl {
        id: NodeId(1),
        kind: DeclKind::Struct(StructDecl {
            name: ident("Bounded", sp(0, 7)),
            generics: Vec::new(),
            fields: vec![FieldDecl {
                name: ident("value", sp(10, 15)),
                ty: refined_type(sp(20, 27), sp(17, 28)),
                default: None,
                visibility: Visibility::Private,
                span: sp(10, 28),
            }],
            visibility: Visibility::Private,
            annotations: Vec::new(),
            span: sp(0, 30),
        }),
        span: sp(0, 30),
        attributes: Vec::new(),
        doc_comments: Vec::new(),
    };
    let diags = lower_module_with_decl(struct_decl);
    assert_eq!(diags.len(), 1, "got: {diags:?}");
    assert!(diags[0].contains("E0180"));
}

#[test]
fn nested_refined_type_emits_exactly_one_e0180() {
    let inner = refined_type(sp(12, 18), sp(6, 19));
    let nested = TypeExpr {
        id: NodeId(20),
        span: sp(5, 23),
        kind: TypeExprKind::Array {
            element: Box::new(inner),
            size: Some(Box::new(Expr {
                id: NodeId(21),
                span: sp(21, 22),
                kind: ExprKind::IntLiteral(4),
            })),
        },
        mode: TypeMode::Static,
    };
    let diags = lower_module_with_decl(fn_decl_with_param_type(nested));
    assert_eq!(
        diags.iter().filter(|d| d.contains("E0180")).count(),
        1,
        "expected exactly one E0180, got: {diags:?}"
    );
}
