//! The main parser implementation.
//!
//! Uses recursive descent for statements/declarations and Pratt parsing
//! (precedence climbing) for expressions.

use crate::ParseError;
use agam_ast::decl::*;
use agam_ast::expr::*;
use agam_ast::pattern::*;
use agam_ast::stmt::*;
use agam_ast::types::*;
use agam_ast::*;
use agam_errors::span::{SourceId, Span};
use agam_lexer::{Token, TokenKind, tokenize};

pub struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    next_node_id: u32,
    errors: Vec<ParseError>,
    syntax_profile: SyntaxProfile,
}

impl Parser {
    pub fn new(tokens: Vec<Token>) -> Self {
        Self {
            tokens,
            pos: 0,
            next_node_id: 0,
            errors: Vec::new(),
            syntax_profile: SyntaxProfile::BaseStatic,
        }
    }

    pub fn new_with_mode(tokens: Vec<Token>, mode: agam_lexer::SyntaxMode) -> Self {
        let syntax_profile = match mode {
            agam_lexer::SyntaxMode::BaseStatic => SyntaxProfile::BaseStatic,
            agam_lexer::SyntaxMode::BaseDynamic => SyntaxProfile::BaseDynamic,
            agam_lexer::SyntaxMode::Advance => SyntaxProfile::Advance,
        };
        Self {
            tokens,
            pos: 0,
            next_node_id: 0,
            errors: Vec::new(),
            syntax_profile,
        }
    }

    fn node_id(&mut self) -> NodeId {
        let id = NodeId(self.next_node_id);
        self.next_node_id += 1;
        id
    }

    // ── Token navigation ──

    fn peek(&self) -> &Token {
        self.tokens
            .get(self.pos)
            .unwrap_or(&self.tokens[self.tokens.len() - 1])
    }

    fn peek_kind(&self) -> TokenKind {
        self.peek().kind
    }

    /// Peek at a token at `offset` positions ahead (0 = current).
    fn peek_at(&self, offset: usize) -> TokenKind {
        self.tokens
            .get(self.pos + offset)
            .map(|t| t.kind)
            .unwrap_or(TokenKind::Eof)
    }

    /// Check if the next token `{` is followed by struct field initializers, skipping newlines, comments, and layout tokens.
    fn looks_like_struct_literal(&self) -> bool {
        if self.peek_kind() != TokenKind::LBrace {
            return false;
        }
        let mut offset = 1;
        while matches!(
            self.peek_at(offset),
            TokenKind::Newline
                | TokenKind::LineComment
                | TokenKind::BlockComment
                | TokenKind::Indent
                | TokenKind::Dedent
        ) {
            offset += 1;
        }
        match self.peek_at(offset) {
            TokenKind::RBrace => true,
            TokenKind::Identifier | TokenKind::StringLiteral => {
                let mut next_offset = offset + 1;
                while matches!(
                    self.peek_at(next_offset),
                    TokenKind::Newline
                        | TokenKind::LineComment
                        | TokenKind::BlockComment
                        | TokenKind::Indent
                        | TokenKind::Dedent
                ) {
                    next_offset += 1;
                }
                matches!(
                    self.peek_at(next_offset),
                    TokenKind::Colon | TokenKind::Comma | TokenKind::RBrace
                )
            }
            _ => false,
        }
    }

    fn advance(&mut self) -> &Token {
        let tok = &self.tokens[self.pos.min(self.tokens.len() - 1)];
        if self.pos < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn expect(&mut self, kind: TokenKind) -> Result<Token, ParseError> {
        if self.peek_kind() == kind {
            Ok(self.advance().clone())
        } else {
            Err(self.error(format!("expected {:?}, found {:?}", kind, self.peek_kind())))
        }
    }

    fn eat(&mut self, kind: TokenKind) -> bool {
        if self.peek_kind() == kind {
            self.advance();
            true
        } else {
            false
        }
    }

    fn skip_newlines(&mut self) {
        while self.peek_kind() == TokenKind::Newline
            || self.peek_kind() == TokenKind::LineComment
            || self.peek_kind() == TokenKind::BlockComment
        {
            self.advance();
        }
    }

    fn skip_struct_whitespace(&mut self) {
        while self.peek_kind() == TokenKind::Newline
            || self.peek_kind() == TokenKind::LineComment
            || self.peek_kind() == TokenKind::BlockComment
            || self.peek_kind() == TokenKind::Indent
            || self.peek_kind() == TokenKind::Dedent
        {
            self.advance();
        }
    }

    fn parse_doc_comments(&mut self) -> Vec<String> {
        let mut docs = Vec::new();
        while self.peek_kind() == TokenKind::Newline
            || self.peek_kind() == TokenKind::LineComment
            || self.peek_kind() == TokenKind::BlockComment
            || self.peek_kind() == TokenKind::DocComment
            || self.peek_kind() == TokenKind::ModuleDocComment
        {
            if self.peek_kind() == TokenKind::DocComment
                || self.peek_kind() == TokenKind::ModuleDocComment
            {
                let lexeme = self.peek().lexeme.clone();
                let text = if let Some(s) = lexeme.strip_prefix("///") {
                    s.trim_start()
                } else if let Some(s) = lexeme.strip_prefix("//!") {
                    s.trim_start()
                } else if let Some(s) = lexeme.strip_prefix("##") {
                    s.trim_start()
                } else if let Some(s) = lexeme.strip_prefix("#!") {
                    s.trim_start()
                } else {
                    &lexeme
                };
                docs.push(text.to_string());
            }
            self.advance();
        }
        docs
    }

    fn at_end(&self) -> bool {
        self.peek_kind() == TokenKind::Eof
    }

    fn error(&self, msg: String) -> ParseError {
        ParseError {
            message: msg,
            span: self.peek().span,
        }
    }

    /// Panic-mode synchronization to the next top-level declaration boundary.
    fn synchronize_decl(&mut self) {
        // Skip current faulty token first if not already at a sync token
        if !self.at_end() {
            self.advance();
        }
        while !self.at_end() {
            match self.peek_kind() {
                TokenKind::Fn
                | TokenKind::Struct
                | TokenKind::Enum
                | TokenKind::Trait
                | TokenKind::Impl
                | TokenKind::Mod
                | TokenKind::Use
                | TokenKind::Import
                | TokenKind::Type
                | TokenKind::Const
                | TokenKind::Pub
                | TokenKind::At => return,
                _ => {
                    self.advance();
                }
            }
        }
    }

    /// Panic-mode synchronization to the next statement boundary.
    fn synchronize_stmt(&mut self) {
        if !self.at_end() {
            self.advance();
        }
        while !self.at_end() {
            match self.peek_kind() {
                TokenKind::Let
                | TokenKind::Const
                | TokenKind::If
                | TokenKind::While
                | TokenKind::For
                | TokenKind::Return
                | TokenKind::Match
                | TokenKind::Break
                | TokenKind::Continue
                | TokenKind::RBrace
                | TokenKind::Dedent => return,
                TokenKind::Newline | TokenKind::Semicolon => {
                    self.advance();
                    return;
                }
                _ => {
                    self.advance();
                }
            }
        }
    }

    // ── Module ──

    pub fn parse_module(&mut self, source_id: SourceId) -> Result<Module, Vec<ParseError>> {
        let mut decls = Vec::new();
        let mut module_docs = Vec::new();

        while self.peek_kind() == TokenKind::Newline
            || self.peek_kind() == TokenKind::LineComment
            || self.peek_kind() == TokenKind::BlockComment
            || self.peek_kind() == TokenKind::ModuleDocComment
        {
            if self.peek_kind() == TokenKind::ModuleDocComment {
                let lexeme = self.peek().lexeme.clone();
                let text = if let Some(s) = lexeme.strip_prefix("//!") {
                    s.trim_start()
                } else if let Some(s) = lexeme.strip_prefix("#!") {
                    s.trim_start()
                } else {
                    &lexeme
                };
                module_docs.push(text.to_string());
            }
            self.advance();
        }

        self.skip_newlines();
        while !self.at_end() {
            match self.parse_declaration() {
                Ok(d) => decls.push(d),
                Err(e) => {
                    self.errors.push(e);
                    self.synchronize_decl();
                }
            }
            self.skip_newlines();
        }
        if self.errors.is_empty() {
            Ok(Module {
                id: self.node_id(),
                span: Span::new(source_id, 0, self.peek().span.end),
                doc_comments: module_docs,
                syntax_profile: self.syntax_profile,
                declarations: decls,
            })
        } else {
            Err(self.errors.clone())
        }
    }

    // ── Declarations ──

    fn parse_declaration(&mut self) -> Result<Decl, ParseError> {
        let doc_comments = self.parse_doc_comments();
        let span_start = self.peek().span.start;
        let vis = self.parse_visibility();
        let annotations = self.parse_annotations()?;

        let kind = match self.peek_kind() {
            TokenKind::Fn | TokenKind::Async => {
                DeclKind::Function(self.parse_function_decl(vis, annotations)?)
            }
            TokenKind::Struct | TokenKind::Class => {
                DeclKind::Struct(self.parse_struct_decl(vis, annotations)?)
            }
            TokenKind::Enum => DeclKind::Enum(self.parse_enum_decl(vis)?),
            TokenKind::Trait => DeclKind::Trait(self.parse_trait_decl(vis)?),
            TokenKind::Impl => DeclKind::Impl(self.parse_impl_decl()?),
            TokenKind::Mod => DeclKind::Module(self.parse_module_decl(vis)?),
            TokenKind::Use | TokenKind::Import => DeclKind::Use(self.parse_use_decl(vis)?),
            TokenKind::Type => {
                let (name, generics, ty) = self.parse_type_alias_decl()?;
                DeclKind::TypeAlias {
                    name,
                    generics,
                    ty,
                    visibility: vis,
                }
            }
            TokenKind::Effect => DeclKind::Effect(self.parse_effect_decl(vis)?),
            TokenKind::Handle => DeclKind::Handler(self.parse_handler_decl()?),
            TokenKind::Constraint => DeclKind::Constraint(self.parse_constraint_decl(vis)?),
            _ => {
                let stmt = self.parse_statement()?;
                return Ok(Decl {
                    id: self.node_id(),
                    kind: DeclKind::Function(FunctionDecl {
                        name: Ident::new("__top_level__", stmt.span),
                        generics: vec![],
                        params: vec![],
                        return_type: None,
                        body: Some(Block {
                            stmts: vec![stmt],
                            expr: None,
                            span: Span::dummy(),
                        }),
                        visibility: Visibility::Private,
                        is_async: false,
                        annotations: vec![],
                        span: Span::dummy(),
                    }),
                    span: Span::new(self.peek().span.source_id, span_start, self.peek().span.end),
                    attributes: vec![],
                    doc_comments,
                });
            }
        };

        Ok(Decl {
            id: self.node_id(),
            span: Span::new(self.peek().span.source_id, span_start, self.peek().span.end),
            kind,
            attributes: vec![],
            doc_comments,
        })
    }

    fn parse_visibility(&mut self) -> Visibility {
        if self.eat(TokenKind::Pub) {
            Visibility::Public
        } else {
            Visibility::Private
        }
    }

    fn parse_annotations(&mut self) -> Result<Vec<Annotation>, ParseError> {
        let mut anns = Vec::new();
        while self.peek_kind() == TokenKind::At {
            let start = self.peek().span.start;
            self.advance();

            let mut name_parts = Vec::new();
            let mut end_span = start;
            let mut args = Vec::new();

            while self.peek_kind() == TokenKind::Identifier {
                let t = self.advance().clone();
                name_parts.push(t.lexeme.clone());
                end_span = t.span.end;

                if self.peek_kind() == TokenKind::Dot {
                    self.advance();
                } else {
                    break;
                }
            }

            if self.eat(TokenKind::LParen) {
                while self.peek_kind() != TokenKind::RParen && !self.at_end() {
                    args.push(self.parse_expression(0)?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                end_span = self.expect(TokenKind::RParen)?.span.end;
            }

            if !name_parts.is_empty() {
                let name = Ident::new(
                    name_parts.join("."),
                    Span::new(self.peek().span.source_id, start, end_span),
                );
                anns.push(Annotation {
                    name,
                    args,
                    span: Span::new(self.peek().span.source_id, start, end_span),
                });
            }
            self.skip_newlines();
        }
        Ok(anns)
    }

    fn parse_generic_params(&mut self) -> Result<Vec<GenericParam>, ParseError> {
        let mut params = Vec::new();
        if self.eat(TokenKind::Lt) {
            while self.peek_kind() != TokenKind::Gt && !self.at_end() {
                let name_tok = self.expect(TokenKind::Identifier)?;
                let name = Ident::new(&name_tok.lexeme, name_tok.span);

                let mut bounds = Vec::new();
                if self.eat(TokenKind::Colon) {
                    bounds.push(self.parse_type_expr()?);
                    while self.eat(TokenKind::Plus) {
                        bounds.push(self.parse_type_expr()?);
                    }
                }

                let default = if self.eat(TokenKind::Eq) {
                    Some(self.parse_type_expr()?)
                } else {
                    None
                };

                params.push(GenericParam {
                    name,
                    bounds,
                    default,
                    span: Span::new(
                        name_tok.span.source_id,
                        name_tok.span.start,
                        self.peek().span.end,
                    ),
                });

                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::Gt)?;
        }
        Ok(params)
    }

    fn parse_function_decl(
        &mut self,
        vis: Visibility,
        annotations: Vec<Annotation>,
    ) -> Result<FunctionDecl, ParseError> {
        let is_async = self.eat(TokenKind::Async);
        let fn_tok = self.expect(TokenKind::Fn)?;
        let name_tok = self.expect(TokenKind::Identifier)?;
        let name = Ident::new(&name_tok.lexeme, name_tok.span);

        let generics = self.parse_generic_params()?;

        self.expect(TokenKind::LParen)?;
        let params = self.parse_param_list()?;
        self.expect(TokenKind::RParen)?;

        let return_type = if self.eat(TokenKind::Arrow) {
            Some(self.parse_type_expr()?)
        } else {
            None
        };

        let body = if self.eat(TokenKind::Colon) || self.peek_kind() == TokenKind::LBrace {
            Some(self.parse_block()?)
        } else {
            None
        };

        Ok(FunctionDecl {
            name,
            generics,
            params,
            return_type,
            body,
            visibility: vis,
            is_async,
            annotations,
            span: Span::new(
                fn_tok.span.source_id,
                fn_tok.span.start,
                self.peek().span.end,
            ),
        })
    }

    fn parse_param_list(&mut self) -> Result<Vec<FunctionParam>, ParseError> {
        let mut params = Vec::new();
        while self.peek_kind() != TokenKind::RParen && !self.at_end() {
            let pat = self.parse_pattern()?;
            let ty = if self.eat(TokenKind::Colon) {
                self.parse_type_expr()?
            } else {
                TypeExpr {
                    id: self.node_id(),
                    span: Span::dummy(),
                    kind: TypeExprKind::Inferred,
                    mode: TypeMode::Inferred,
                }
            };
            let default = if self.eat(TokenKind::Eq) {
                Some(self.parse_expression(0)?)
            } else {
                None
            };
            params.push(FunctionParam {
                pattern: pat,
                ty,
                default,
                span: Span::dummy(),
            });
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        Ok(params)
    }

    fn parse_struct_decl(
        &mut self,
        vis: Visibility,
        annotations: Vec<Annotation>,
    ) -> Result<StructDecl, ParseError> {
        self.advance(); // struct/class
        let name_tok = self.expect(TokenKind::Identifier)?;
        let name = Ident::new(&name_tok.lexeme, name_tok.span);
        let generics = self.parse_generic_params()?;
        self.eat(TokenKind::Colon);
        self.skip_newlines();
        let mut fields = Vec::new();
        let has_brace = self.eat(TokenKind::LBrace);
        let has_indent = if !has_brace {
            self.eat(TokenKind::Indent)
        } else {
            false
        };
        // Parse until we hit something that isn't a field
        self.skip_newlines();
        while self.peek_kind() == TokenKind::Identifier || self.peek_kind() == TokenKind::Pub {
            let fvis = self.parse_visibility();
            let fname_tok = self.expect(TokenKind::Identifier)?;
            let fname = Ident::new(&fname_tok.lexeme, fname_tok.span);
            self.expect(TokenKind::Colon)?;
            let fty = self.parse_type_expr()?;
            let default = if self.eat(TokenKind::Eq) {
                Some(self.parse_expression(0)?)
            } else {
                None
            };
            fields.push(FieldDecl {
                name: fname,
                ty: fty,
                default,
                visibility: fvis,
                span: fname_tok.span,
            });
            self.eat(TokenKind::Comma);
            self.eat(TokenKind::Semicolon);
            self.skip_newlines();
            if has_brace && self.peek_kind() == TokenKind::RBrace {
                break;
            }
            if has_indent && self.peek_kind() == TokenKind::Dedent {
                break;
            }
        }
        if has_brace {
            self.eat(TokenKind::RBrace);
        }
        if has_indent {
            self.eat(TokenKind::Dedent);
        }
        Ok(StructDecl {
            name,
            generics,
            fields,
            visibility: vis,
            annotations,
            span: name_tok.span,
        })
    }

    fn parse_enum_decl(&mut self, vis: Visibility) -> Result<EnumDecl, ParseError> {
        self.advance(); // enum
        let name_tok = self.expect(TokenKind::Identifier)?;
        let name = Ident::new(&name_tok.lexeme, name_tok.span);
        let generics = self.parse_generic_params()?;
        self.eat(TokenKind::Colon);
        self.skip_newlines();
        let has_brace = self.eat(TokenKind::LBrace);
        let has_indent = if !has_brace {
            self.eat(TokenKind::Indent)
        } else {
            false
        };
        self.skip_newlines();
        let mut variants = Vec::new();
        while self.peek_kind() == TokenKind::Identifier {
            let vname_tok = self.advance().clone();
            let vname = Ident::new(&vname_tok.lexeme, vname_tok.span);
            let fields = if self.eat(TokenKind::LParen) {
                let mut types = Vec::new();
                while self.peek_kind() != TokenKind::RParen && !self.at_end() {
                    types.push(self.parse_type_expr()?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(TokenKind::RParen)?;
                VariantFields::Tuple(types)
            } else if self.eat(TokenKind::LBrace) {
                let mut struct_fields = Vec::new();
                self.skip_newlines();
                while self.peek_kind() == TokenKind::Identifier
                    || self.peek_kind() == TokenKind::Pub
                {
                    let fvis = self.parse_visibility();
                    let fname_tok = self.expect(TokenKind::Identifier)?;
                    let fname = Ident::new(&fname_tok.lexeme, fname_tok.span);
                    self.expect(TokenKind::Colon)?;
                    let fty = self.parse_type_expr()?;
                    struct_fields.push(FieldDecl {
                        name: fname,
                        ty: fty,
                        default: None,
                        visibility: fvis,
                        span: fname_tok.span,
                    });
                    self.eat(TokenKind::Comma);
                    self.skip_newlines();
                    if self.peek_kind() == TokenKind::RBrace {
                        break;
                    }
                }
                self.expect(TokenKind::RBrace)?;
                VariantFields::Struct(struct_fields)
            } else {
                VariantFields::Unit
            };
            variants.push(EnumVariant {
                name: vname,
                fields,
                span: vname_tok.span,
            });
            self.eat(TokenKind::Comma);
            self.skip_newlines();
            if has_brace && self.peek_kind() == TokenKind::RBrace {
                break;
            }
            if has_indent && self.peek_kind() == TokenKind::Dedent {
                break;
            }
        }
        if has_brace {
            self.eat(TokenKind::RBrace);
        }
        if has_indent {
            self.eat(TokenKind::Dedent);
        }
        Ok(EnumDecl {
            name,
            generics,
            variants,
            visibility: vis,
            span: name_tok.span,
        })
    }

    fn parse_trait_decl(&mut self, vis: Visibility) -> Result<TraitDecl, ParseError> {
        self.advance(); // trait
        let name_tok = self.expect(TokenKind::Identifier)?;
        let name = Ident::new(&name_tok.lexeme, name_tok.span);
        let generics = self.parse_generic_params()?;
        self.eat(TokenKind::Colon);
        self.skip_newlines();
        let has_brace = self.eat(TokenKind::LBrace);
        let has_indent = if !has_brace {
            self.eat(TokenKind::Indent)
        } else {
            false
        };
        self.skip_newlines();
        let mut items = Vec::new();
        while self.peek_kind() == TokenKind::Fn || self.peek_kind() == TokenKind::Async {
            let f = self.parse_function_decl(Visibility::Public, vec![])?;
            items.push(TraitItem::Method(f));
            self.skip_newlines();
            if has_brace && self.peek_kind() == TokenKind::RBrace {
                break;
            }
            if has_indent && self.peek_kind() == TokenKind::Dedent {
                break;
            }
        }
        if has_brace {
            self.eat(TokenKind::RBrace);
        }
        if has_indent {
            self.eat(TokenKind::Dedent);
        }
        Ok(TraitDecl {
            name,
            generics,
            super_traits: vec![],
            items,
            visibility: vis,
            span: name_tok.span,
        })
    }

    fn parse_impl_decl(&mut self) -> Result<ImplDecl, ParseError> {
        let start = self.advance().span; // impl
        let generics = self.parse_generic_params()?;
        let first_type = self.parse_type_expr()?;
        let (trait_path, target) = if self.eat(TokenKind::For) {
            let target_type = self.parse_type_expr()?;
            let trait_p = match first_type.kind {
                TypeExprKind::Named(p) => Some(p),
                _ => None,
            };
            (trait_p, target_type)
        } else {
            (None, first_type)
        };
        self.eat(TokenKind::Colon);
        self.skip_newlines();
        let has_brace = self.eat(TokenKind::LBrace);
        let has_indent = if !has_brace {
            self.eat(TokenKind::Indent)
        } else {
            false
        };
        self.skip_newlines();
        let mut items = Vec::new();
        while self.peek_kind() == TokenKind::Fn
            || self.peek_kind() == TokenKind::Pub
            || self.peek_kind() == TokenKind::Async
        {
            items.push(self.parse_declaration()?);
            self.skip_newlines();
            if has_brace && self.peek_kind() == TokenKind::RBrace {
                break;
            }
            if has_indent && self.peek_kind() == TokenKind::Dedent {
                break;
            }
        }
        if has_brace {
            self.eat(TokenKind::RBrace);
        }
        if has_indent {
            self.eat(TokenKind::Dedent);
        }
        Ok(ImplDecl {
            generics,
            trait_path,
            target_type: target,
            items,
            span: start,
        })
    }

    fn parse_module_decl(&mut self, vis: Visibility) -> Result<ModuleDecl, ParseError> {
        self.advance(); // mod
        let name_tok = self.expect(TokenKind::Identifier)?;
        let name = Ident::new(&name_tok.lexeme, name_tok.span);
        Ok(ModuleDecl {
            name,
            body: None,
            visibility: vis,
            span: name_tok.span,
        })
    }

    fn parse_use_decl(&mut self, vis: Visibility) -> Result<UseDecl, ParseError> {
        let start = self.advance().span; // use/import
        let path = self.parse_path()?;
        let items = if (self.eat(TokenKind::ColonColon) || self.eat(TokenKind::Dot))
            && self.eat(TokenKind::LBrace)
            || self.eat(TokenKind::LBrace)
        {
            let mut list = Vec::new();
            while self.peek_kind() != TokenKind::RBrace && !self.at_end() {
                if self.eat(TokenKind::Star) {
                    list.push(UseItem {
                        name: Ident::new("*", self.peek().span),
                        alias: None,
                        span: self.peek().span,
                    });
                    break;
                }
                let item_tok = self.expect(TokenKind::Identifier)?;
                let name = Ident::new(&item_tok.lexeme, item_tok.span);
                let alias = if self.eat(TokenKind::As) {
                    let a = self.expect(TokenKind::Identifier)?;
                    Some(Ident::new(&a.lexeme, a.span))
                } else {
                    None
                };
                list.push(UseItem {
                    name,
                    alias,
                    span: item_tok.span,
                });
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::RBrace)?;
            Some(list)
        } else if (self.eat(TokenKind::ColonColon) || self.eat(TokenKind::Dot))
            && self.eat(TokenKind::Star)
        {
            Some(vec![UseItem {
                name: Ident::new("*", self.peek().span),
                alias: None,
                span: self.peek().span,
            }])
        } else {
            None
        };

        let alias = if self.eat(TokenKind::As) {
            let a = self.expect(TokenKind::Identifier)?;
            Some(Ident::new(&a.lexeme, a.span))
        } else {
            None
        };
        self.eat(TokenKind::Semicolon);
        self.skip_newlines();
        Ok(UseDecl {
            path,
            alias,
            items,
            visibility: vis,
            span: start,
        })
    }

    fn parse_type_alias_decl(
        &mut self,
    ) -> Result<(Ident, Vec<GenericParam>, TypeExpr), ParseError> {
        self.advance(); // type
        let name_tok = self.expect(TokenKind::Identifier)?;
        let name = Ident::new(&name_tok.lexeme, name_tok.span);
        let generics = self.parse_generic_params()?;
        self.expect(TokenKind::Eq)?;
        let ty = self.parse_type_expr()?;
        self.eat(TokenKind::Semicolon);
        self.skip_newlines();
        Ok((name, generics, ty))
    }

    /// Parse `constraint Name = Trait1 + Trait2 + ...`
    fn parse_constraint_decl(&mut self, vis: Visibility) -> Result<ConstraintDecl, ParseError> {
        let start = self.advance().span; // constraint
        let name_tok = self.expect(TokenKind::Identifier)?;
        let name = Ident::new(&name_tok.lexeme, name_tok.span);
        self.expect(TokenKind::Eq)?;

        let mut bounds = Vec::new();
        bounds.push(self.parse_type_expr()?);
        while self.eat(TokenKind::Plus) {
            bounds.push(self.parse_type_expr()?);
        }
        self.eat(TokenKind::Semicolon);
        self.skip_newlines();

        Ok(ConstraintDecl {
            name,
            bounds,
            visibility: vis,
            span: Span::new(start.source_id, start.start, self.peek().span.end),
        })
    }

    /// Parse `effect Name { fn op1(params) -> RetType; fn op2(...); }`
    fn parse_effect_decl(&mut self, vis: Visibility) -> Result<EffectDecl, ParseError> {
        let start = self.advance().span; // effect
        let name_tok = self.expect(TokenKind::Identifier)?;
        let name = Ident::new(&name_tok.lexeme, name_tok.span);
        self.eat(TokenKind::Colon);
        self.skip_newlines();
        self.expect(TokenKind::LBrace)?;
        self.skip_newlines();

        let mut operations = Vec::new();
        while self.peek_kind() == TokenKind::Fn {
            self.advance(); // fn
            let op_name_tok = self.expect(TokenKind::Identifier)?;
            let op_name = Ident::new(&op_name_tok.lexeme, op_name_tok.span);
            self.expect(TokenKind::LParen)?;
            let mut params = Vec::new();
            while self.peek_kind() != TokenKind::RParen && !self.at_end() {
                let pname_tok = self.expect(TokenKind::Identifier)?;
                let pname = Ident::new(&pname_tok.lexeme, pname_tok.span);
                self.expect(TokenKind::Colon)?;
                let pty = self.parse_type_expr()?;
                params.push((pname, pty));
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::RParen)?;
            let return_type = if self.eat(TokenKind::Arrow) {
                Some(self.parse_type_expr()?)
            } else {
                None
            };
            self.eat(TokenKind::Semicolon);
            self.skip_newlines();
            operations.push(EffectOp {
                name: op_name,
                params,
                return_type,
                span: op_name_tok.span,
            });
        }
        self.expect(TokenKind::RBrace)?;

        Ok(EffectDecl {
            name,
            operations,
            visibility: vis,
            span: start,
        })
    }

    /// Parse `handle handler_name for EffectName { fn op(params): body }`
    fn parse_handler_decl(&mut self) -> Result<HandlerDecl, ParseError> {
        let start = self.advance().span; // handle
        let name_tok = self.expect(TokenKind::Identifier)?;
        let name = Ident::new(&name_tok.lexeme, name_tok.span);

        // expect `for` keyword
        self.expect(TokenKind::For)?;

        let effect_name_tok = self.expect(TokenKind::Identifier)?;
        let effect_name = Ident::new(&effect_name_tok.lexeme, effect_name_tok.span);
        self.eat(TokenKind::Colon);
        self.skip_newlines();
        self.expect(TokenKind::LBrace)?;
        self.skip_newlines();

        let mut clauses = Vec::new();
        while self.peek_kind() == TokenKind::Fn {
            self.advance(); // fn
            let op_name_tok = self.expect(TokenKind::Identifier)?;
            let op_name = Ident::new(&op_name_tok.lexeme, op_name_tok.span);
            self.expect(TokenKind::LParen)?;
            let mut params = Vec::new();
            while self.peek_kind() != TokenKind::RParen && !self.at_end() {
                let pname_tok = self.expect(TokenKind::Identifier)?;
                params.push(Ident::new(&pname_tok.lexeme, pname_tok.span));
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::RParen)?;
            self.eat(TokenKind::Colon);
            let body = self.parse_expression(0)?;
            self.eat(TokenKind::Semicolon);
            self.skip_newlines();
            clauses.push(HandlerClause {
                op_name,
                params,
                body,
                span: op_name_tok.span,
            });
        }
        self.expect(TokenKind::RBrace)?;

        Ok(HandlerDecl {
            name,
            effect_name,
            clauses,
            span: start,
        })
    }

    // ── Statements ──

    fn parse_statement(&mut self) -> Result<Stmt, ParseError> {
        self.skip_newlines();
        let start = self.peek().span.start;

        let kind = match self.peek_kind() {
            TokenKind::Let => self.parse_let_stmt()?,
            TokenKind::Var => self.parse_var_stmt()?,
            TokenKind::Const => self.parse_const_stmt()?,
            TokenKind::Return => {
                self.advance();
                let e = if !self.at_stmt_end() {
                    Some(self.parse_expression(0)?)
                } else {
                    None
                };
                StmtKind::Return(e)
            }
            TokenKind::Break => {
                self.advance();
                StmtKind::Break(None)
            }
            TokenKind::Continue => {
                self.advance();
                StmtKind::Continue
            }
            TokenKind::While => self.parse_while_stmt()?,
            TokenKind::For => self.parse_for_stmt()?,
            TokenKind::Loop => {
                self.advance();
                StmtKind::Loop {
                    body: self.parse_block()?,
                }
            }
            TokenKind::If => self.parse_if_stmt()?,
            _ => StmtKind::Expression(self.parse_expression(0)?),
        };
        self.eat(TokenKind::Semicolon);
        self.skip_newlines();
        Ok(Stmt {
            id: self.node_id(),
            span: Span::new(self.peek().span.source_id, start, self.peek().span.end),
            kind,
        })
    }

    fn at_stmt_end(&self) -> bool {
        matches!(
            self.peek_kind(),
            TokenKind::Newline | TokenKind::Semicolon | TokenKind::Eof | TokenKind::RBrace
        )
    }

    fn parse_let_stmt(&mut self) -> Result<StmtKind, ParseError> {
        self.advance(); // let
        // Agam bindings are mutable by default. `let mut` remains accepted as
        // backwards-compatible syntax sugar.
        let _legacy_mut = self.eat(TokenKind::Mut);
        let mutable = true;
        let pattern = self.parse_pattern()?;
        let ty = if self.eat(TokenKind::Colon) {
            Some(self.parse_type_expr()?)
        } else {
            None
        };
        let value = if self.eat(TokenKind::Eq) {
            Some(self.parse_expression(0)?)
        } else {
            None
        };
        Ok(StmtKind::Let {
            pattern,
            ty,
            value,
            mutable,
        })
    }

    /// Parse a `var` statement (dynamic typing mode).
    /// `var x = 42` — type resolved at runtime, Python-like.
    /// `var x: dyn = anything` — explicitly dynamic.
    fn parse_var_stmt(&mut self) -> Result<StmtKind, ParseError> {
        self.advance(); // var
        let mutable = true; // var is always mutable
        let pattern = self.parse_pattern()?;
        let ty = if self.eat(TokenKind::Colon) {
            let mut t = self.parse_type_expr()?;
            t.mode = TypeMode::Dynamic; // var always uses dynamic mode
            Some(t)
        } else {
            Some(TypeExpr {
                id: self.node_id(),
                span: Span::dummy(),
                kind: TypeExprKind::Dynamic,
                mode: TypeMode::Dynamic,
            })
        };
        let value = if self.eat(TokenKind::Eq) {
            Some(self.parse_expression(0)?)
        } else {
            None
        };
        Ok(StmtKind::Let {
            pattern,
            ty,
            value,
            mutable,
        })
    }

    fn parse_const_stmt(&mut self) -> Result<StmtKind, ParseError> {
        self.advance(); // const
        let name_tok = self.expect(TokenKind::Identifier)?;
        let ty = if self.eat(TokenKind::Colon) {
            Some(self.parse_type_expr()?)
        } else {
            None
        };
        self.expect(TokenKind::Eq)?;
        let value = self.parse_expression(0)?;
        Ok(StmtKind::Const {
            name: Ident::new(&name_tok.lexeme, name_tok.span),
            ty,
            value,
        })
    }

    fn parse_while_stmt(&mut self) -> Result<StmtKind, ParseError> {
        self.advance(); // while
        let cond = self.parse_expression(0)?;
        let body = self.parse_block()?;
        Ok(StmtKind::While {
            condition: cond,
            body,
        })
    }

    fn parse_for_stmt(&mut self) -> Result<StmtKind, ParseError> {
        self.advance(); // for
        let pattern = self.parse_pattern()?;
        self.expect(TokenKind::In)?;
        let iterable = self.parse_expression(0)?;
        let body = self.parse_block()?;
        Ok(StmtKind::For {
            pattern,
            iterable,
            body,
        })
    }

    fn parse_if_stmt(&mut self) -> Result<StmtKind, ParseError> {
        self.advance(); // if
        let cond = self.parse_expression(0)?;
        let then = self.parse_block()?;
        let else_br = if self.eat(TokenKind::Else) {
            if self.peek_kind() == TokenKind::If {
                Some(ElseBranch::ElseIf(Box::new(self.parse_statement()?)))
            } else {
                Some(ElseBranch::Else(self.parse_block()?))
            }
        } else {
            None
        };
        Ok(StmtKind::If {
            condition: cond,
            then_branch: then,
            else_branch: else_br,
        })
    }

    // ── Block ──

    fn parse_block(&mut self) -> Result<Block, ParseError> {
        self.skip_newlines();
        let start = self.peek().span.start;
        let has_brace = self.eat(TokenKind::LBrace);
        if !has_brace {
            self.eat(TokenKind::Colon);
        }
        self.skip_newlines();

        let has_indent = if !has_brace {
            self.eat(TokenKind::Indent)
        } else {
            false
        };

        let mut stmts = Vec::new();
        while !self.at_end() {
            if has_brace {
                while self.peek_kind() == TokenKind::Indent
                    || self.peek_kind() == TokenKind::Dedent
                    || self.peek_kind() == TokenKind::Newline
                {
                    self.advance();
                }
                if self.peek_kind() == TokenKind::RBrace {
                    break;
                }
            }
            if has_indent && self.peek_kind() == TokenKind::Dedent {
                break;
            }
            // Heuristic: stop after one statement in base mode if there was no indent
            if !has_brace && !has_indent && !stmts.is_empty() {
                break;
            }
            match self.parse_statement() {
                Ok(s) => stmts.push(s),
                Err(e) => {
                    self.errors.push(e);
                    self.synchronize_stmt();
                }
            }
            self.skip_newlines();
        }
        if has_brace {
            self.eat(TokenKind::RBrace);
        }
        if has_indent {
            self.eat(TokenKind::Dedent);
        }

        Ok(Block {
            stmts,
            expr: None,
            span: Span::new(self.peek().span.source_id, start, self.peek().span.end),
        })
    }

    // ── Expressions (Pratt parser) ──

    pub fn parse_expression(&mut self, min_prec: u8) -> Result<Expr, ParseError> {
        let mut left = self.parse_prefix()?;

        while let Some((prec, assoc)) = self.infix_binding_power() {
            if prec < min_prec {
                break;
            }
            let next_min = if assoc == Assoc::Left { prec + 1 } else { prec };
            left = self.parse_infix(left, next_min)?;
        }

        // Contextual struct literal: `Type { field: value, ... }` or `module.Type { ... }`
        // Disambiguate from blocks: for plain identifiers, require `{ Ident : ...`
        // lookahead pattern (the `field:` part).  Dotted paths are unambiguous.
        if self.peek_kind() == TokenKind::LBrace {
            let is_struct_literal = match &left.kind {
                ExprKind::FieldAccess { .. } | ExprKind::Identifier(_) => {
                    self.looks_like_struct_literal()
                }
                _ => false,
            };
            if is_struct_literal {
                left = self.parse_infix(left, 14)?;
            }
        }

        Ok(left)
    }

    fn parse_prefix(&mut self) -> Result<Expr, ParseError> {
        let tok = self.peek().clone();
        let id = self.node_id();

        match tok.kind {
            TokenKind::IntLiteral => {
                self.advance();
                let val = tok.lexeme.replace('_', "");
                let n = if val.starts_with("0x") || val.starts_with("0X") {
                    i64::from_str_radix(&val[2..], 16).unwrap_or(0)
                } else if val.starts_with("0b") || val.starts_with("0B") {
                    i64::from_str_radix(&val[2..], 2).unwrap_or(0)
                } else if val.starts_with("0o") || val.starts_with("0O") {
                    i64::from_str_radix(&val[2..], 8).unwrap_or(0)
                } else {
                    val.parse().unwrap_or(0)
                };
                Ok(Expr {
                    id,
                    span: tok.span,
                    kind: ExprKind::IntLiteral(n),
                })
            }
            TokenKind::FloatLiteral => {
                self.advance();
                let n: f64 = tok.lexeme.replace('_', "").parse().unwrap_or(0.0);
                Ok(Expr {
                    id,
                    span: tok.span,
                    kind: ExprKind::FloatLiteral(n),
                })
            }
            TokenKind::StringLiteral => {
                self.advance();
                let s = tok.lexeme[1..tok.lexeme.len() - 1].to_string();
                Ok(Expr {
                    id,
                    span: tok.span,
                    kind: ExprKind::StringLiteral(s),
                })
            }
            TokenKind::FStringLiteral => {
                self.advance();
                let lexeme = &tok.lexeme;
                let inner =
                    if lexeme.starts_with("f\"") && lexeme.ends_with('"') && lexeme.len() >= 3 {
                        &lexeme[2..lexeme.len() - 1]
                    } else {
                        ""
                    };
                let mut parts = Vec::new();
                let mut current_lit = String::new();
                let mut chars = inner.chars().peekable();
                while let Some(c) = chars.next() {
                    if c == '{' {
                        if chars.peek() == Some(&'{') {
                            chars.next();
                            current_lit.push('{');
                            continue;
                        }
                        if !current_lit.is_empty() {
                            parts.push(FStringPart::Literal(std::mem::take(&mut current_lit)));
                        }
                        let mut expr_str = String::new();
                        let mut brace_depth = 1;
                        for inner_c in chars.by_ref() {
                            if inner_c == '{' {
                                brace_depth += 1;
                                expr_str.push('{');
                            } else if inner_c == '}' {
                                brace_depth -= 1;
                                if brace_depth == 0 {
                                    break;
                                }
                                expr_str.push('}');
                            } else {
                                expr_str.push(inner_c);
                            }
                        }
                        if !expr_str.trim().is_empty() {
                            let expr_tokens = tokenize(&expr_str, tok.span.source_id);
                            let mut sub_parser = Parser::new(expr_tokens);
                            if let Ok(sub_expr) = sub_parser.parse_expression(0) {
                                parts.push(FStringPart::Expr(sub_expr));
                            } else {
                                parts.push(FStringPart::Literal(format!("{{{expr_str}}}")));
                            }
                        }
                    } else if c == '}' && chars.peek() == Some(&'}') {
                        chars.next();
                        current_lit.push('}');
                    } else {
                        current_lit.push(c);
                    }
                }
                if !current_lit.is_empty() || parts.is_empty() {
                    parts.push(FStringPart::Literal(current_lit));
                }
                Ok(Expr {
                    id,
                    span: tok.span,
                    kind: ExprKind::FStringLiteral { parts },
                })
            }
            TokenKind::True => {
                self.advance();
                Ok(Expr {
                    id,
                    span: tok.span,
                    kind: ExprKind::BoolLiteral(true),
                })
            }
            TokenKind::False => {
                self.advance();
                Ok(Expr {
                    id,
                    span: tok.span,
                    kind: ExprKind::BoolLiteral(false),
                })
            }
            TokenKind::Identifier | TokenKind::Self_ => {
                self.advance();
                let mut segments = vec![Ident::new(&tok.lexeme, tok.span)];
                while self.eat(TokenKind::ColonColon) {
                    let next = self.expect(TokenKind::Identifier)?;
                    segments.push(Ident::new(&next.lexeme, next.span));
                }
                let span = Span::new(
                    tok.span.source_id,
                    tok.span.start,
                    segments.last().map(|s| s.span.end).unwrap_or(tok.span.end),
                );
                let path = Path {
                    segments: segments.clone(),
                    span,
                };

                // Struct literal: Path { field: expr, ... }
                if self.looks_like_struct_literal() {
                    self.advance(); // {
                    self.skip_struct_whitespace();
                    let mut fields = Vec::new();
                    while self.peek_kind() == TokenKind::Identifier
                        || self.peek_kind() == TokenKind::StringLiteral
                    {
                        let fname_tok = self.advance().clone();
                        let fname_str = if fname_tok.kind == TokenKind::StringLiteral {
                            fname_tok.lexeme[1..fname_tok.lexeme.len() - 1].to_string()
                        } else {
                            fname_tok.lexeme.clone()
                        };
                        let fname = Ident::new(&fname_str, fname_tok.span);
                        let value = if self.eat(TokenKind::Colon) {
                            self.parse_expression(0)?
                        } else {
                            Expr {
                                id: self.node_id(),
                                span: fname_tok.span,
                                kind: ExprKind::Identifier(fname.clone()),
                            }
                        };
                        fields.push(FieldInit {
                            name: fname,
                            value,
                            span: fname_tok.span,
                        });
                        self.eat(TokenKind::Comma);
                        self.skip_struct_whitespace();
                    }
                    self.skip_struct_whitespace();
                    let end = self.expect(TokenKind::RBrace)?.span;
                    return Ok(Expr {
                        id,
                        span: Span::new(tok.span.source_id, tok.span.start, end.end),
                        kind: ExprKind::StructLiteral { path, fields },
                    });
                }

                if segments.len() == 1
                    && let Some(ident) = segments.pop()
                {
                    Ok(Expr {
                        id,
                        span: tok.span,
                        kind: ExprKind::Identifier(ident),
                    })
                } else {
                    Ok(Expr {
                        id,
                        span,
                        kind: ExprKind::PathExpr(path),
                    })
                }
            }
            TokenKind::PipePipe => {
                self.advance();
                let params = Vec::new();
                let mut return_type = None;
                if self.eat(TokenKind::Arrow) {
                    return_type = Some(Box::new(self.parse_type_expr()?));
                }

                let body = if self.peek_kind() == TokenKind::LBrace || self.eat(TokenKind::Colon) {
                    let block = self.parse_block()?;
                    Expr {
                        id: self.node_id(),
                        span: block.span,
                        kind: ExprKind::BlockExpr(block),
                    }
                } else {
                    self.parse_expression(0)?
                };
                Ok(Expr {
                    id,
                    span: tok.span,
                    kind: ExprKind::Lambda {
                        params,
                        return_type,
                        body: Box::new(body),
                    },
                })
            }
            TokenKind::Pipe => {
                self.advance();
                let mut params = Vec::new();
                while self.peek_kind() != TokenKind::Pipe && !self.at_end() {
                    let name_tok = self.expect(TokenKind::Identifier)?;
                    let name = Ident::new(&name_tok.lexeme, name_tok.span);
                    let mut ty = None;
                    if self.eat(TokenKind::Colon) {
                        ty = Some(self.parse_type_expr()?);
                    }
                    let span = name.span;
                    params.push(LambdaParam { name, ty, span });
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(TokenKind::Pipe)?;

                let mut return_type = None;
                if self.eat(TokenKind::Arrow) {
                    return_type = Some(Box::new(self.parse_type_expr()?));
                }

                let body = if self.peek_kind() == TokenKind::LBrace || self.eat(TokenKind::Colon) {
                    let block = self.parse_block()?;
                    Expr {
                        id: self.node_id(),
                        span: block.span,
                        kind: ExprKind::BlockExpr(block),
                    }
                } else {
                    self.parse_expression(0)?
                };
                Ok(Expr {
                    id,
                    span: tok.span,
                    kind: ExprKind::Lambda {
                        params,
                        return_type,
                        body: Box::new(body),
                    },
                })
            }
            TokenKind::LParen => {
                self.advance();
                self.skip_struct_whitespace();
                if self.peek_kind() == TokenKind::RParen {
                    self.advance();
                    Ok(Expr {
                        id,
                        span: tok.span,
                        kind: ExprKind::TupleLiteral(Vec::new()),
                    })
                } else {
                    let first = self.parse_expression(0)?;
                    self.skip_struct_whitespace();
                    if self.eat(TokenKind::Comma) {
                        self.skip_struct_whitespace();
                        let mut elements = vec![first];
                        while self.peek_kind() != TokenKind::RParen && !self.at_end() {
                            elements.push(self.parse_expression(0)?);
                            self.skip_struct_whitespace();
                            if self.eat(TokenKind::Comma) {
                                self.skip_struct_whitespace();
                            } else {
                                break;
                            }
                        }
                        self.skip_struct_whitespace();
                        self.expect(TokenKind::RParen)?;
                        Ok(Expr {
                            id,
                            span: tok.span,
                            kind: ExprKind::TupleLiteral(elements),
                        })
                    } else {
                        self.skip_struct_whitespace();
                        self.expect(TokenKind::RParen)?;
                        Ok(first)
                    }
                }
            }
            TokenKind::LBracket => {
                self.advance();
                self.skip_struct_whitespace();
                let mut elements = Vec::new();
                while self.peek_kind() != TokenKind::RBracket && !self.at_end() {
                    elements.push(self.parse_expression(0)?);
                    self.skip_struct_whitespace();
                    if self.eat(TokenKind::Comma) {
                        self.skip_struct_whitespace();
                    } else {
                        break;
                    }
                }
                self.skip_struct_whitespace();
                self.expect(TokenKind::RBracket)?;
                Ok(Expr {
                    id,
                    span: tok.span,
                    kind: ExprKind::ArrayLiteral(elements),
                })
            }
            TokenKind::Minus => {
                self.advance();
                let operand = self.parse_expression(15)?; // High prec for unary
                Ok(Expr {
                    id,
                    span: tok.span,
                    kind: ExprKind::Unary {
                        op: UnaryOp::Neg,
                        operand: Box::new(operand),
                    },
                })
            }
            TokenKind::Bang => {
                self.advance();
                let operand = self.parse_expression(15)?;
                Ok(Expr {
                    id,
                    span: tok.span,
                    kind: ExprKind::Unary {
                        op: UnaryOp::Not,
                        operand: Box::new(operand),
                    },
                })
            }
            TokenKind::Star => {
                self.advance();
                let operand = self.parse_expression(15)?;
                Ok(Expr {
                    id,
                    span: tok.span,
                    kind: ExprKind::Unary {
                        op: UnaryOp::Deref,
                        operand: Box::new(operand),
                    },
                })
            }
            TokenKind::Amp => {
                self.advance();
                let operand = self.parse_expression(15)?;
                Ok(Expr {
                    id,
                    span: tok.span,
                    kind: ExprKind::Unary {
                        op: UnaryOp::Ref,
                        operand: Box::new(operand),
                    },
                })
            }
            TokenKind::Await => {
                self.advance();
                let operand = self.parse_expression(0)?;
                Ok(Expr {
                    id,
                    span: tok.span,
                    kind: ExprKind::Await(Box::new(operand)),
                })
            }
            TokenKind::Resume => {
                self.advance();
                self.expect(TokenKind::LParen)?;
                let value = self.parse_expression(0)?;
                self.expect(TokenKind::RParen)?;
                Ok(Expr {
                    id,
                    span: tok.span,
                    kind: ExprKind::Resume(Box::new(value)),
                })
            }
            TokenKind::Perform => {
                // perform Effect.operation(args)
                self.advance();
                let effect_tok = self.expect(TokenKind::Identifier)?;
                let effect = Ident::new(&effect_tok.lexeme, effect_tok.span);
                self.expect(TokenKind::Dot)?;
                let op_tok = self.expect(TokenKind::Identifier)?;
                let operation = Ident::new(&op_tok.lexeme, op_tok.span);
                self.expect(TokenKind::LParen)?;
                let mut args = Vec::new();
                while self.peek_kind() != TokenKind::RParen && !self.at_end() {
                    args.push(self.parse_expression(0)?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(TokenKind::RParen)?;
                Ok(Expr {
                    id,
                    span: tok.span,
                    kind: ExprKind::Perform {
                        effect,
                        operation,
                        args,
                    },
                })
            }
            TokenKind::Handle => {
                // handle <expr> with <handler_name>
                self.advance();
                let body = self.parse_expression(0)?;
                // expect contextual "with"
                let with_tok = self.expect(TokenKind::Identifier)?;
                if with_tok.lexeme != "with" {
                    return Err(self.error(format!(
                        "expected `with` in handle expression, found `{}`",
                        with_tok.lexeme
                    )));
                }
                let handler_tok = self.expect(TokenKind::Identifier)?;
                let handler = Ident::new(&handler_tok.lexeme, handler_tok.span);
                Ok(Expr {
                    id,
                    span: tok.span,
                    kind: ExprKind::HandleWith {
                        body: Box::new(body),
                        handler,
                    },
                })
            }
            TokenKind::DotDot | TokenKind::DotDotEq => {
                let inclusive = tok.kind == TokenKind::DotDotEq;
                self.advance();
                let end = if self.peek_kind() == TokenKind::RBrace
                    || self.peek_kind() == TokenKind::RParen
                    || self.peek_kind() == TokenKind::RBracket
                    || self.peek_kind() == TokenKind::Semicolon
                    || self.peek_kind() == TokenKind::Comma
                    || self.peek_kind() == TokenKind::LBrace
                    || self.peek_kind() == TokenKind::Colon
                {
                    None
                } else {
                    Some(Box::new(self.parse_expression(0)?))
                };
                Ok(Expr {
                    id,
                    span: tok.span,
                    kind: ExprKind::Range {
                        start: None,
                        end,
                        inclusive,
                    },
                })
            }
            TokenKind::Match => self.parse_match_expr(),
            TokenKind::If => self.parse_if_expr(),
            _ => Err(self.error(format!("expected expression, found {:?}", tok.kind))),
        }
    }

    fn parse_if_expr(&mut self) -> Result<Expr, ParseError> {
        let start = self.advance().span; // if
        let cond = self.parse_expression(0)?;
        let then_branch = if self.peek_kind() == TokenKind::LBrace {
            let block = self.parse_block()?;
            Expr {
                id: self.node_id(),
                span: block.span,
                kind: ExprKind::BlockExpr(block),
            }
        } else {
            self.eat(TokenKind::Colon);
            self.skip_newlines();
            let has_indent = self.eat(TokenKind::Indent);
            let expr = self.parse_expression(0)?;
            if has_indent {
                self.eat(TokenKind::Dedent);
            }
            expr
        };

        let else_branch = if self.eat(TokenKind::Else) {
            let else_expr = if self.peek_kind() == TokenKind::If {
                self.parse_if_expr()?
            } else if self.peek_kind() == TokenKind::LBrace {
                let block = self.parse_block()?;
                Expr {
                    id: self.node_id(),
                    span: block.span,
                    kind: ExprKind::BlockExpr(block),
                }
            } else {
                self.eat(TokenKind::Colon);
                self.skip_newlines();
                let has_indent = self.eat(TokenKind::Indent);
                let expr = self.parse_expression(0)?;
                if has_indent {
                    self.eat(TokenKind::Dedent);
                }
                expr
            };
            Some(Box::new(else_expr))
        } else {
            None
        };

        let end_span = else_branch
            .as_ref()
            .map(|b| b.span)
            .unwrap_or(then_branch.span);

        Ok(Expr {
            id: self.node_id(),
            span: Span::new(start.source_id, start.start, end_span.end),
            kind: ExprKind::If {
                condition: Box::new(cond),
                then_branch: Box::new(then_branch),
                else_branch,
            },
        })
    }

    fn parse_match_expr(&mut self) -> Result<Expr, ParseError> {
        let start = self.advance().span; // match
        let scrutinee = self.parse_expression(0)?;

        let mut arms = Vec::new();
        let end_span;

        if self.eat(TokenKind::Colon) {
            self.skip_newlines();
            // Optional indent
            let has_indent = self.eat(TokenKind::Indent);
            while self.peek_kind() != TokenKind::Dedent && !self.at_end() {
                let pat = self.parse_pattern()?;
                let guard = if self.eat(TokenKind::If) {
                    Some(self.parse_expression(0)?)
                } else {
                    None
                };
                self.expect(TokenKind::FatArrow)?;
                let body = self.parse_expression(0)?;
                arms.push(MatchArm {
                    pattern: pat,
                    guard,
                    span: body.span,
                    body,
                });
                self.eat(TokenKind::Comma);
                self.skip_newlines();
            }
            if has_indent {
                end_span = self.expect(TokenKind::Dedent)?.span;
            } else {
                end_span = arms.last().map(|a| a.span).unwrap_or(start);
            }
        } else {
            self.skip_newlines();
            self.expect(TokenKind::LBrace)?;
            self.skip_newlines();
            while self.peek_kind() != TokenKind::RBrace && !self.at_end() {
                let pat = self.parse_pattern()?;
                let guard = if self.eat(TokenKind::If) {
                    Some(self.parse_expression(0)?)
                } else {
                    None
                };
                self.expect(TokenKind::FatArrow)?;
                let body = self.parse_expression(0)?;
                arms.push(MatchArm {
                    pattern: pat,
                    guard,
                    span: body.span,
                    body,
                });
                self.eat(TokenKind::Comma);
                self.skip_newlines();
            }
            end_span = self.expect(TokenKind::RBrace)?.span;
        }

        Ok(Expr {
            id: self.node_id(),
            span: Span::new(start.source_id, start.start, end_span.end),
            kind: ExprKind::Match {
                scrutinee: Box::new(scrutinee),
                arms,
            },
        })
    }

    fn infix_binding_power(&self) -> Option<(u8, Assoc)> {
        match self.peek_kind() {
            TokenKind::Eq
            | TokenKind::PlusEq
            | TokenKind::MinusEq
            | TokenKind::StarEq
            | TokenKind::SlashEq => Some((1, Assoc::Right)),
            TokenKind::DotDot | TokenKind::DotDotEq => Some((2, Assoc::Left)),
            TokenKind::PipePipe => Some((2, Assoc::Left)),
            TokenKind::AmpAmp => Some((3, Assoc::Left)),
            TokenKind::Pipe => Some((4, Assoc::Left)),
            TokenKind::Caret => Some((5, Assoc::Left)),
            TokenKind::Amp => Some((6, Assoc::Left)),
            TokenKind::EqEq | TokenKind::BangEq => Some((7, Assoc::Left)),
            TokenKind::Lt | TokenKind::LtEq | TokenKind::Gt | TokenKind::GtEq => {
                Some((8, Assoc::Left))
            }
            TokenKind::Shl | TokenKind::Shr => Some((9, Assoc::Left)),
            TokenKind::Plus | TokenKind::Minus => Some((10, Assoc::Left)),
            TokenKind::Star | TokenKind::Slash | TokenKind::Percent => Some((11, Assoc::Left)),
            TokenKind::DoubleStar => Some((12, Assoc::Right)),
            TokenKind::As => Some((13, Assoc::Left)),
            TokenKind::Dot => Some((14, Assoc::Left)),
            TokenKind::LParen | TokenKind::LBracket => Some((14, Assoc::Left)),
            TokenKind::Question => Some((15, Assoc::Left)),
            _ => None,
        }
    }

    fn parse_infix(&mut self, left: Expr, min_prec: u8) -> Result<Expr, ParseError> {
        let op_tok = self.peek().clone();
        let id = self.node_id();

        match op_tok.kind {
            // Assignment
            TokenKind::Eq => {
                self.advance();
                let right = self.parse_expression(min_prec)?;
                Ok(Expr {
                    id,
                    span: op_tok.span,
                    kind: ExprKind::Assign {
                        target: Box::new(left),
                        value: Box::new(right),
                    },
                })
            }
            TokenKind::PlusEq | TokenKind::MinusEq | TokenKind::StarEq | TokenKind::SlashEq => {
                let op = match op_tok.kind {
                    TokenKind::PlusEq => BinOp::Add,
                    TokenKind::MinusEq => BinOp::Sub,
                    TokenKind::StarEq => BinOp::Mul,
                    _ => BinOp::Div,
                };
                self.advance();
                let right = self.parse_expression(min_prec)?;
                Ok(Expr {
                    id,
                    span: op_tok.span,
                    kind: ExprKind::CompoundAssign {
                        op,
                        target: Box::new(left),
                        value: Box::new(right),
                    },
                })
            }
            // Range ops
            TokenKind::DotDot | TokenKind::DotDotEq => {
                let inclusive = op_tok.kind == TokenKind::DotDotEq;
                self.advance();
                let end = if self.peek_kind() == TokenKind::RBrace
                    || self.peek_kind() == TokenKind::RParen
                    || self.peek_kind() == TokenKind::RBracket
                    || self.peek_kind() == TokenKind::Semicolon
                    || self.peek_kind() == TokenKind::Comma
                    || self.peek_kind() == TokenKind::LBrace
                    || self.peek_kind() == TokenKind::Colon
                {
                    None
                } else {
                    Some(Box::new(self.parse_expression(min_prec)?))
                };
                Ok(Expr {
                    id,
                    span: op_tok.span,
                    kind: ExprKind::Range {
                        start: Some(Box::new(left)),
                        end,
                        inclusive,
                    },
                })
            }
            // Binary ops
            TokenKind::Plus
            | TokenKind::Minus
            | TokenKind::Star
            | TokenKind::Slash
            | TokenKind::Percent
            | TokenKind::DoubleStar
            | TokenKind::EqEq
            | TokenKind::BangEq
            | TokenKind::Lt
            | TokenKind::LtEq
            | TokenKind::Gt
            | TokenKind::GtEq
            | TokenKind::AmpAmp
            | TokenKind::PipePipe
            | TokenKind::Amp
            | TokenKind::Pipe
            | TokenKind::Caret
            | TokenKind::Shl
            | TokenKind::Shr => {
                let op = self.token_to_binop(op_tok.kind);
                self.advance();
                let right = self.parse_expression(min_prec)?;
                Ok(Expr {
                    id,
                    span: op_tok.span,
                    kind: ExprKind::Binary {
                        op,
                        left: Box::new(left),
                        right: Box::new(right),
                    },
                })
            }
            // Field access / method call
            TokenKind::Dot => {
                self.advance();
                let field_tok = self.expect(TokenKind::Identifier)?;
                let field = Ident::new(&field_tok.lexeme, field_tok.span);
                if self.peek_kind() == TokenKind::LParen {
                    self.advance();
                    let args = self.parse_arg_list()?;
                    self.expect(TokenKind::RParen)?;
                    Ok(Expr {
                        id,
                        span: op_tok.span,
                        kind: ExprKind::MethodCall {
                            object: Box::new(left),
                            method: field,
                            args,
                        },
                    })
                } else {
                    Ok(Expr {
                        id,
                        span: op_tok.span,
                        kind: ExprKind::FieldAccess {
                            object: Box::new(left),
                            field,
                        },
                    })
                }
            }
            // Function call
            TokenKind::LParen => {
                self.advance();
                let args = self.parse_arg_list()?;
                self.expect(TokenKind::RParen)?;
                Ok(Expr {
                    id,
                    span: op_tok.span,
                    kind: ExprKind::Call {
                        callee: Box::new(left),
                        args,
                    },
                })
            }
            // Index
            TokenKind::LBracket => {
                self.advance();
                let index = self.parse_expression(0)?;
                self.expect(TokenKind::RBracket)?;
                Ok(Expr {
                    id,
                    span: op_tok.span,
                    kind: ExprKind::Index {
                        object: Box::new(left),
                        index: Box::new(index),
                    },
                })
            }
            // Struct Literal
            TokenKind::LBrace => {
                self.advance();

                // Convert the 'left' expression into a Path
                let path = match &left.kind {
                    ExprKind::Identifier(ident) => Path {
                        segments: vec![ident.clone()],
                        span: left.span,
                    },
                    ExprKind::FieldAccess { object, field } => {
                        if let ExprKind::Identifier(obj_id) = &object.kind {
                            Path {
                                segments: vec![obj_id.clone(), field.clone()],
                                span: left.span,
                            }
                        } else {
                            return Err(self.error("Invalid struct path".to_string()));
                        }
                    }
                    _ => {
                        return Err(
                            self.error("Expected identifier or path before '{'".to_string())
                        );
                    }
                };

                let mut fields = Vec::new();
                while self.peek_kind() != TokenKind::RBrace && !self.at_end() {
                    let field_name_str = if self.peek_kind() == TokenKind::StringLiteral {
                        let lit = self.peek().lexeme.clone();
                        self.advance();
                        lit[1..lit.len() - 1].to_string() // stip quotes for dict-like struct init
                    } else {
                        let id_tok = self.expect(TokenKind::Identifier)?;
                        id_tok.lexeme.clone()
                    };

                    let name = Ident::new(&field_name_str, self.peek().span);
                    let span = name.span;
                    self.expect(TokenKind::Colon)?;
                    let value = self.parse_expression(0)?;
                    fields.push(FieldInit { name, value, span });
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(TokenKind::RBrace)?;
                Ok(Expr {
                    id,
                    span: op_tok.span,
                    kind: ExprKind::StructLiteral { path, fields },
                })
            }
            // Try
            TokenKind::Question => {
                self.advance();
                Ok(Expr {
                    id,
                    span: op_tok.span,
                    kind: ExprKind::Try(Box::new(left)),
                })
            }
            // Cast
            TokenKind::As => {
                self.advance();
                let ty = self.parse_type_expr()?;
                Ok(Expr {
                    id,
                    span: op_tok.span,
                    kind: ExprKind::Cast {
                        expr: Box::new(left),
                        target_type: Box::new(ty),
                    },
                })
            }
            _ => Err(self.error(format!("unexpected infix token: {:?}", op_tok.kind))),
        }
    }

    fn parse_arg_list(&mut self) -> Result<Vec<Expr>, ParseError> {
        let mut args = Vec::new();
        while self.peek_kind() != TokenKind::RParen && !self.at_end() {
            args.push(self.parse_expression(0)?);
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        Ok(args)
    }

    fn token_to_binop(&self, kind: TokenKind) -> BinOp {
        match kind {
            TokenKind::Plus => BinOp::Add,
            TokenKind::Minus => BinOp::Sub,
            TokenKind::Star => BinOp::Mul,
            TokenKind::Slash => BinOp::Div,
            TokenKind::Percent => BinOp::Mod,
            TokenKind::DoubleStar => BinOp::Pow,
            TokenKind::EqEq => BinOp::Eq,
            TokenKind::BangEq => BinOp::NotEq,
            TokenKind::Lt => BinOp::Lt,
            TokenKind::LtEq => BinOp::LtEq,
            TokenKind::Gt => BinOp::Gt,
            TokenKind::GtEq => BinOp::GtEq,
            TokenKind::AmpAmp => BinOp::And,
            TokenKind::PipePipe => BinOp::Or,
            TokenKind::Amp => BinOp::BitAnd,
            TokenKind::Pipe => BinOp::BitOr,
            TokenKind::Caret => BinOp::BitXor,
            TokenKind::Shl => BinOp::Shl,
            TokenKind::Shr => BinOp::Shr,
            _ => BinOp::Add,
        }
    }

    // ── Types ──

    fn parse_type_expr(&mut self) -> Result<TypeExpr, ParseError> {
        let id = self.node_id();
        let tok = self.peek().clone();

        // Handle `dyn` keyword: `dyn` alone = Dynamic, `dyn Trait` = DynTrait
        if tok.kind == TokenKind::Dyn {
            self.advance();
            if self.peek_kind() == TokenKind::Identifier || self.peek_kind() == TokenKind::SelfType
            {
                let inner = self.parse_type_expr()?;
                return Ok(TypeExpr {
                    id,
                    span: tok.span,
                    kind: TypeExprKind::DynTrait(Box::new(inner)),
                    mode: TypeMode::Dynamic,
                });
            } else {
                return Ok(TypeExpr {
                    id,
                    span: tok.span,
                    kind: TypeExprKind::Dynamic,
                    mode: TypeMode::Dynamic,
                });
            }
        }

        match tok.kind {
            TokenKind::Identifier => {
                let path = self.parse_path()?;

                // Handle `Any` as the universal dynamic type
                if path.segments.len() == 1 && path.segments[0].name == "Any" {
                    return Ok(TypeExpr {
                        id,
                        span: path.span,
                        kind: TypeExprKind::Any,
                        mode: TypeMode::Dynamic,
                    });
                }

                if self.peek_kind() == TokenKind::Lt {
                    self.advance();
                    let mut args = Vec::new();
                    while self.peek_kind() != TokenKind::Gt && !self.at_end() {
                        args.push(self.parse_type_expr()?);
                        if !self.eat(TokenKind::Comma) {
                            break;
                        }
                    }
                    let gt = self.expect(TokenKind::Gt)?;
                    Ok(TypeExpr {
                        id,
                        span: Span::new(path.span.source_id, path.span.start, gt.span.end),
                        kind: TypeExprKind::Generic { base: path, args },
                        mode: TypeMode::Static,
                    })
                } else {
                    Ok(TypeExpr {
                        id,
                        span: path.span,
                        kind: TypeExprKind::Named(path),
                        mode: TypeMode::Static,
                    })
                }
            }
            TokenKind::Amp => {
                self.advance();
                let mutable = self.eat(TokenKind::Mut);
                let inner = self.parse_type_expr()?;
                Ok(TypeExpr {
                    id,
                    span: tok.span,
                    kind: TypeExprKind::Reference {
                        mutable,
                        inner: Box::new(inner),
                    },
                    mode: TypeMode::Static,
                })
            }
            TokenKind::Star => {
                self.advance();
                let mutable = self.eat(TokenKind::Mut);
                let inner = self.parse_type_expr()?;
                Ok(TypeExpr {
                    id,
                    span: tok.span,
                    kind: TypeExprKind::Pointer {
                        mutable,
                        inner: Box::new(inner),
                    },
                    mode: TypeMode::Static,
                })
            }
            TokenKind::LBracket => {
                self.advance();
                let inner = self.parse_type_expr()?;
                if self.eat(TokenKind::Semicolon) {
                    let size = self.parse_expression(0)?;
                    self.expect(TokenKind::RBracket)?;
                    Ok(TypeExpr {
                        id,
                        span: tok.span,
                        kind: TypeExprKind::Array {
                            element: Box::new(inner),
                            size: Some(Box::new(size)),
                        },
                        mode: TypeMode::Static,
                    })
                } else {
                    self.expect(TokenKind::RBracket)?;
                    Ok(TypeExpr {
                        id,
                        span: tok.span,
                        kind: TypeExprKind::Slice(Box::new(inner)),
                        mode: TypeMode::Static,
                    })
                }
            }
            TokenKind::LParen => {
                self.advance();
                let mut types = Vec::new();
                while self.peek_kind() != TokenKind::RParen && !self.at_end() {
                    types.push(self.parse_type_expr()?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(TokenKind::RParen)?;
                Ok(TypeExpr {
                    id,
                    span: tok.span,
                    kind: TypeExprKind::Tuple(types),
                    mode: TypeMode::Static,
                })
            }
            TokenKind::Fn => {
                self.advance(); // fn
                self.expect(TokenKind::LParen)?;
                let mut params = Vec::new();
                while self.peek_kind() != TokenKind::RParen && !self.at_end() {
                    params.push(self.parse_type_expr()?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(TokenKind::RParen)?;
                let return_type = if self.eat(TokenKind::Arrow) {
                    Box::new(self.parse_type_expr()?)
                } else {
                    Box::new(TypeExpr {
                        id: self.node_id(),
                        span: tok.span,
                        kind: TypeExprKind::Tuple(Vec::new()),
                        mode: TypeMode::Static,
                    })
                };
                Ok(TypeExpr {
                    id,
                    span: Span::new(tok.span.source_id, tok.span.start, return_type.span.end),
                    kind: TypeExprKind::Function {
                        params,
                        return_type,
                    },
                    mode: TypeMode::Static,
                })
            }
            TokenKind::Pipe => {
                self.advance(); // |
                let mut params = Vec::new();
                while self.peek_kind() != TokenKind::Pipe && !self.at_end() {
                    params.push(self.parse_type_expr()?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(TokenKind::Pipe)?;
                let return_type = if self.eat(TokenKind::Arrow) {
                    Box::new(self.parse_type_expr()?)
                } else {
                    Box::new(TypeExpr {
                        id: self.node_id(),
                        span: tok.span,
                        kind: TypeExprKind::Tuple(Vec::new()),
                        mode: TypeMode::Static,
                    })
                };
                Ok(TypeExpr {
                    id,
                    span: Span::new(tok.span.source_id, tok.span.start, return_type.span.end),
                    kind: TypeExprKind::Function {
                        params,
                        return_type,
                    },
                    mode: TypeMode::Static,
                })
            }
            TokenKind::SelfType => {
                self.advance();
                Ok(TypeExpr {
                    id,
                    span: tok.span,
                    kind: TypeExprKind::SelfType,
                    mode: TypeMode::Static,
                })
            }
            _ => Err(self.error(format!("expected type, found {:?}", tok.kind))),
        }
    }

    // ── Patterns ──

    fn parse_pattern(&mut self) -> Result<Pattern, ParseError> {
        let first = self.parse_single_pattern()?;
        if self.peek_kind() == TokenKind::Pipe {
            let mut pats = vec![first];
            while self.eat(TokenKind::Pipe) {
                pats.push(self.parse_single_pattern()?);
            }
            let id = self.node_id();
            let span = match (pats.first(), pats.last()) {
                (Some(first), Some(last)) => first.span.merge(last.span),
                _ => Span::dummy(),
            };
            Ok(Pattern {
                id,
                span,
                kind: PatternKind::Or(pats),
            })
        } else if self.peek_kind() == TokenKind::DotDot || self.peek_kind() == TokenKind::DotDotEq {
            let inclusive = self.eat(TokenKind::DotDotEq)
                || (self.eat(TokenKind::DotDot) && self.eat(TokenKind::Eq));
            let end = self.parse_single_pattern()?;
            let id = self.node_id();
            let span = first.span.merge(end.span);
            Ok(Pattern {
                id,
                span,
                kind: PatternKind::Range {
                    start: Box::new(first),
                    end: Box::new(end),
                    inclusive,
                },
            })
        } else {
            Ok(first)
        }
    }

    fn parse_single_pattern(&mut self) -> Result<Pattern, ParseError> {
        let id = self.node_id();
        let tok = self.peek().clone();

        match tok.kind {
            TokenKind::Identifier | TokenKind::Self_ => {
                self.advance();
                let mut segments = vec![Ident::new(&tok.lexeme, tok.span)];
                while self.eat(TokenKind::ColonColon) {
                    let next = self.expect(TokenKind::Identifier)?;
                    segments.push(Ident::new(&next.lexeme, next.span));
                }
                let span = Span::new(
                    tok.span.source_id,
                    tok.span.start,
                    segments.last().map(|s| s.span.end).unwrap_or(tok.span.end),
                );
                let path = Path {
                    segments: segments.clone(),
                    span,
                };

                if self.eat(TokenKind::LParen) {
                    let mut fields = Vec::new();
                    while self.peek_kind() != TokenKind::RParen && !self.at_end() {
                        fields.push(self.parse_pattern()?);
                        if !self.eat(TokenKind::Comma) {
                            break;
                        }
                    }
                    let end_span = self.expect(TokenKind::RParen)?.span;
                    return Ok(Pattern {
                        id,
                        span: Span::new(tok.span.source_id, tok.span.start, end_span.end),
                        kind: PatternKind::Variant { path, fields },
                    });
                }

                if segments.len() > 1 {
                    return Ok(Pattern {
                        id,
                        span,
                        kind: PatternKind::Variant {
                            path,
                            fields: Vec::new(),
                        },
                    });
                }

                let name = segments
                    .pop()
                    .unwrap_or_else(|| Ident::new(&tok.lexeme, tok.span));
                Ok(Pattern {
                    id,
                    span: tok.span,
                    kind: PatternKind::Identifier {
                        name,
                        mutable: false,
                    },
                })
            }
            TokenKind::Mut => {
                self.advance();
                let name_tok = self.expect(TokenKind::Identifier)?;
                Ok(Pattern {
                    id,
                    span: tok.span,
                    kind: PatternKind::Identifier {
                        name: Ident::new(&name_tok.lexeme, name_tok.span),
                        mutable: true,
                    },
                })
            }
            TokenKind::LParen => {
                self.advance();
                let mut pats = Vec::new();
                while self.peek_kind() != TokenKind::RParen && !self.at_end() {
                    pats.push(self.parse_pattern()?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(TokenKind::RParen)?;
                Ok(Pattern {
                    id,
                    span: tok.span,
                    kind: PatternKind::Tuple(pats),
                })
            }
            TokenKind::IntLiteral
            | TokenKind::StringLiteral
            | TokenKind::True
            | TokenKind::False => {
                let expr = self.parse_prefix()?;
                Ok(Pattern {
                    id,
                    span: tok.span,
                    kind: PatternKind::Literal(expr),
                })
            }
            _ => {
                self.advance();
                Ok(Pattern {
                    id,
                    span: tok.span,
                    kind: PatternKind::Wildcard,
                })
            }
        }
    }

    // ── Paths ──

    fn parse_path(&mut self) -> Result<Path, ParseError> {
        let first = self.expect(TokenKind::Identifier)?;
        let mut segments = vec![Ident::new(&first.lexeme, first.span)];
        while (self.peek_kind() == TokenKind::ColonColon || self.peek_kind() == TokenKind::Dot)
            && (self.peek_at(1) == TokenKind::Identifier)
        {
            self.advance();
            let seg = self.expect(TokenKind::Identifier)?;
            segments.push(Ident::new(&seg.lexeme, seg.span));
        }
        let span = Span::new(
            first.span.source_id,
            first.span.start,
            segments
                .last()
                .map(|s| s.span.end)
                .unwrap_or(first.span.end),
        );
        Ok(Path { segments, span })
    }
}

#[derive(PartialEq)]
enum Assoc {
    Left,
    Right,
}

// ── Tests ──

#[cfg(test)]
mod tests {
    use super::*;
    use agam_lexer::tokenize;

    fn parse_expr(src: &str) -> Expr {
        let tokens = tokenize(src, SourceId(0));
        let mut parser = Parser::new(tokens);
        parser.parse_expression(0).unwrap()
    }

    fn parse_src(src: &str) -> Module {
        let tokens = tokenize(src, SourceId(0));
        let mut parser = Parser::new(tokens);
        parser.parse_module(SourceId(0)).unwrap()
    }

    #[test]
    fn test_integer_literal() {
        let expr = parse_expr("42");
        assert!(matches!(expr.kind, ExprKind::IntLiteral(42)));
    }

    #[test]
    fn test_hex_literal() {
        let expr = parse_expr("0xFF");
        assert!(matches!(expr.kind, ExprKind::IntLiteral(255)));
    }

    #[test]
    fn test_float_literal() {
        let expr = parse_expr("3.125");
        if let ExprKind::FloatLiteral(n) = expr.kind {
            assert!((n - 3.125).abs() < 0.001);
        }
    }

    #[test]
    fn test_string_literal() {
        let expr = parse_expr(r#""hello""#);
        assert!(matches!(expr.kind, ExprKind::StringLiteral(ref s) if s == "hello"));
    }

    #[test]
    fn test_binary_add() {
        let expr = parse_expr("1 + 2");
        assert!(matches!(expr.kind, ExprKind::Binary { op: BinOp::Add, .. }));
    }

    #[test]
    fn test_precedence() {
        let expr = parse_expr("1 + 2 * 3");
        // Should parse as 1 + (2 * 3)
        if let ExprKind::Binary { op, right, .. } = &expr.kind {
            assert_eq!(*op, BinOp::Add);
            assert!(matches!(
                right.kind,
                ExprKind::Binary { op: BinOp::Mul, .. }
            ));
        } else {
            panic!("not binary");
        }
    }

    #[test]
    fn test_function_call() {
        let expr = parse_expr("foo(1, 2)");
        assert!(matches!(expr.kind, ExprKind::Call { .. }));
    }

    #[test]
    fn test_method_call() {
        let expr = parse_expr("x.len()");
        assert!(matches!(expr.kind, ExprKind::MethodCall { .. }));
    }

    #[test]
    fn test_field_access() {
        let expr = parse_expr("point.x");
        assert!(matches!(expr.kind, ExprKind::FieldAccess { .. }));
    }

    #[test]
    fn test_index() {
        let expr = parse_expr("arr[0]");
        assert!(matches!(expr.kind, ExprKind::Index { .. }));
    }

    #[test]
    fn test_unary_deref() {
        let expr = parse_expr("*ptr");
        assert!(matches!(
            expr.kind,
            ExprKind::Unary {
                op: UnaryOp::Deref,
                ..
            }
        ));
    }

    #[test]
    fn test_array_literal() {
        let expr = parse_expr("[1, 2, 3]");
        if let ExprKind::ArrayLiteral(elems) = &expr.kind {
            assert_eq!(elems.len(), 3);
        } else {
            panic!("not array");
        }
    }

    #[test]
    fn test_parse_fixed_array_type() {
        let module = parse_src("fn kern(input: [f32; 64]): return 0");
        let DeclKind::Function(f) = &module.declarations[0].kind else {
            panic!("expected function");
        };
        match &f.params[0].ty.kind {
            TypeExprKind::Array { element, size } => {
                assert!(matches!(&element.kind, TypeExprKind::Named(_)));
                let Some(size) = size else {
                    panic!("expected array size");
                };
                assert!(matches!(size.kind, ExprKind::IntLiteral(64)));
            }
            other => panic!("expected fixed array type, found {:?}", other),
        }
    }

    #[test]
    fn test_unary_neg() {
        let expr = parse_expr("-42");
        assert!(matches!(
            expr.kind,
            ExprKind::Unary {
                op: UnaryOp::Neg,
                ..
            }
        ));
    }

    #[test]
    fn test_boolean() {
        assert!(matches!(
            parse_expr("true").kind,
            ExprKind::BoolLiteral(true)
        ));
        assert!(matches!(
            parse_expr("false").kind,
            ExprKind::BoolLiteral(false)
        ));
    }

    #[test]
    fn test_chained_method() {
        let expr = parse_expr("a.b().c()");
        assert!(matches!(expr.kind, ExprKind::MethodCall { .. }));
    }

    #[test]
    fn test_parse_let() {
        let module = parse_src("let x = 42");
        assert!(!module.declarations.is_empty());
        let DeclKind::Function(f) = &module.declarations[0].kind else {
            panic!("expected top-level function wrapper");
        };
        let StmtKind::Let { mutable, .. } = &f.body.as_ref().expect("body").stmts[0].kind else {
            panic!("expected let statement");
        };
        assert!(*mutable, "plain `let` should be mutable by default");
    }

    #[test]
    fn test_parse_legacy_let_mut_still_works() {
        let module = parse_src("let mut counter = 0");
        let DeclKind::Function(f) = &module.declarations[0].kind else {
            panic!("expected top-level function wrapper");
        };
        let StmtKind::Let { mutable, .. } = &f.body.as_ref().expect("body").stmts[0].kind else {
            panic!("expected let statement");
        };
        assert!(*mutable, "`let mut` should remain accepted");
    }

    #[test]
    fn test_parse_function() {
        let module = parse_src("fn add(a: i32, b: i32) -> i32 { return a + b }");
        assert!(!module.declarations.is_empty());
        if let DeclKind::Function(f) = &module.declarations[0].kind {
            assert_eq!(f.name.name, "add");
            assert_eq!(f.params.len(), 2);
        } else {
            panic!("not function");
        }
    }

    #[test]
    fn test_parse_annotation_arguments() {
        let module =
            parse_src("@gpu(threads = 128, shared = 64, grid = (8, 1, 1))\nfn kern(): return 0");
        let DeclKind::Function(f) = &module.declarations[0].kind else {
            panic!("expected function");
        };
        assert_eq!(f.annotations.len(), 1);
        assert_eq!(f.annotations[0].args.len(), 3);
        let ExprKind::Assign { value, .. } = &f.annotations[0].args[2].kind else {
            panic!("expected grid assignment");
        };
        assert!(matches!(value.kind, ExprKind::TupleLiteral(_)));
    }

    #[test]
    fn test_parse_struct() {
        let module = parse_src("struct Point { x: f64, y: f64 }");
        if let DeclKind::Struct(s) = &module.declarations[0].kind {
            assert_eq!(s.name.name, "Point");
            assert_eq!(s.fields.len(), 2);
        } else {
            panic!("not struct");
        }
    }

    #[test]
    fn test_parse_enum() {
        let module = parse_src("enum Color { Red, Green, Blue }");
        if let DeclKind::Enum(e) = &module.declarations[0].kind {
            assert_eq!(e.name.name, "Color");
            assert_eq!(e.variants.len(), 3);
        } else {
            panic!("not enum");
        }
    }

    #[test]
    fn test_comparison() {
        let expr = parse_expr("a == b");
        assert!(matches!(expr.kind, ExprKind::Binary { op: BinOp::Eq, .. }));
    }

    #[test]
    fn test_try_operator() {
        let expr = parse_expr("result?");
        assert!(matches!(expr.kind, ExprKind::Try(_)));
    }

    #[test]
    fn test_parse_effect_decl() {
        let module = parse_src("effect IO { fn read() -> String; fn write(s: String); }");
        if let DeclKind::Effect(e) = &module.declarations[0].kind {
            assert_eq!(e.name.name, "IO");
            assert_eq!(e.operations.len(), 2);
            assert_eq!(e.operations[0].name.name, "read");
            assert!(e.operations[0].params.is_empty());
            assert!(e.operations[0].return_type.is_some());
            assert_eq!(e.operations[1].name.name, "write");
            assert_eq!(e.operations[1].params.len(), 1);
        } else {
            panic!("not effect");
        }
    }

    #[test]
    fn test_parse_handler_decl() {
        let module = parse_src(
            "handle console_io for IO { fn read(): resume(\"hello\"); fn write(s): resume(s); }",
        );
        if let DeclKind::Handler(h) = &module.declarations[0].kind {
            assert_eq!(h.name.name, "console_io");
            assert_eq!(h.effect_name.name, "IO");
            assert_eq!(h.clauses.len(), 2);
            assert_eq!(h.clauses[0].op_name.name, "read");
            assert_eq!(h.clauses[1].op_name.name, "write");
        } else {
            panic!("not handler");
        }
    }

    #[test]
    fn test_parse_perform_expr() {
        let expr = parse_expr("perform IO.read()");
        if let ExprKind::Perform {
            effect,
            operation,
            args,
        } = &expr.kind
        {
            assert_eq!(effect.name, "IO");
            assert_eq!(operation.name, "read");
            assert!(args.is_empty());
        } else {
            panic!("not perform");
        }
    }

    #[test]
    fn test_parse_handle_with_expr() {
        let expr = parse_expr("handle x with console_io");
        if let ExprKind::HandleWith { handler, .. } = &expr.kind {
            assert_eq!(handler.name, "console_io");
        } else {
            panic!("not handle..with");
        }
    }

    #[test]
    fn test_parse_selective_use_decl() {
        let module = parse_src("import std.math::{sin, cos as cosine};");
        assert_eq!(module.declarations.len(), 1);
        if let DeclKind::Use(u) = &module.declarations[0].kind {
            assert_eq!(u.path.segments.len(), 2);
            assert_eq!(u.path.segments[0].name, "std");
            assert_eq!(u.path.segments[1].name, "math");
            let items = u.items.as_ref().expect("expected selective items");
            assert_eq!(items.len(), 2);
            assert_eq!(items[0].name.name, "sin");
            assert_eq!(items[0].alias, None);
            assert_eq!(items[1].name.name, "cos");
            assert_eq!(
                items[1].alias.as_ref().map(|a| a.name.as_str()),
                Some("cosine")
            );
        } else {
            panic!("expected Use declaration");
        }
    }

    #[test]
    fn test_parse_fstring_interpolation() {
        let expr = parse_expr("f\"hello {name}, count is {count + 1}!\"");
        if let ExprKind::FStringLiteral { parts } = &expr.kind {
            assert_eq!(parts.len(), 5);
            assert!(matches!(&parts[0], FStringPart::Literal(s) if s == "hello "));
            assert!(matches!(&parts[1], FStringPart::Expr(_)));
            assert!(matches!(&parts[2], FStringPart::Literal(s) if s == ", count is "));
            assert!(matches!(&parts[3], FStringPart::Expr(_)));
            assert!(matches!(&parts[4], FStringPart::Literal(s) if s == "!"));
        } else {
            panic!("expected FStringLiteral");
        }
    }

    #[test]
    fn test_parse_range_expressions() {
        let expr = parse_expr("0..10");
        if let ExprKind::Range {
            start,
            end,
            inclusive,
        } = &expr.kind
        {
            assert!(start.is_some());
            assert!(end.is_some());
            assert!(!inclusive);
        } else {
            panic!("expected Range expression");
        }

        let expr_inc = parse_expr("1..=100");
        if let ExprKind::Range {
            start,
            end,
            inclusive,
        } = &expr_inc.kind
        {
            assert!(start.is_some());
            assert!(end.is_some());
            assert!(inclusive);
        } else {
            panic!("expected inclusive Range expression");
        }
    }

    #[test]
    fn test_parse_module_and_item_doc_comments() {
        let src = r#"//! Math module documentation.
//! Provides algebraic utilities.

/// Computes the square of a number.
///
/// ```agam
/// let result = square(5);
/// assert(result == 25);
/// ```
fn square(x: i32) -> i32 { return x * x }

/// Represents a 2D point.
struct Point { x: f64, y: f64 }
"#;
        let module = parse_src(src);
        assert_eq!(module.doc_comments.len(), 2);
        assert_eq!(module.doc_comments[0], "Math module documentation.");
        assert_eq!(module.doc_comments[1], "Provides algebraic utilities.");

        assert_eq!(module.declarations.len(), 2);
        let fn_decl = &module.declarations[0];
        assert!(fn_decl.doc_comments.len() >= 4);
        assert_eq!(fn_decl.doc_comments[0], "Computes the square of a number.");

        let struct_decl = &module.declarations[1];
        assert_eq!(struct_decl.doc_comments.len(), 1);
        assert_eq!(struct_decl.doc_comments[0], "Represents a 2D point.");
    }

    #[test]
    fn test_panic_mode_token_recovery_multiple_errors() {
        let src = r#"
fn good_first() -> i32:
    return 1

fn bad_syntax_one(
    // Missing closing paren and colon

fn good_middle() -> i32:
    return 2

fn bad_syntax_two(!@#$) -> void:
    return

fn good_last() -> i32:
    return 3
"#;
        let tokens = tokenize(src, SourceId(0));
        let mut parser = Parser::new(tokens);
        let res = parser.parse_module(SourceId(0));
        assert!(res.is_err(), "Must report errors for malformed functions");
        let errors = res.unwrap_err();
        assert!(
            errors.len() >= 2,
            "Must collect multiple parse errors across independent functions, got {}",
            errors.len()
        );
    }
}
