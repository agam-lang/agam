//! Name resolution pass.
//!
//! Walks the AST and:
//! 1. Declares all names (functions, variables, structs, etc.) in the symbol table.
//! 2. Resolves all name references to their declarations.
//! 3. Reports errors for undeclared names and illegal redeclarations.
//!
//! This is the first semantic pass and runs before type inference.

use agam_ast::decl::*;
use agam_ast::expr::*;
use agam_ast::stmt::*;
use agam_ast::types::{TypeExpr, TypeExprKind};
use agam_ast::*;
use agam_errors::Span;

use crate::consteval::ConstEvaluator;
use crate::scope::ScopeStack;
use crate::symbol::{EnumVariantInfo, SymbolKind, TypeId, VariantFieldKind};
use crate::types::TypeStore;

/// Errors produced during name resolution.
#[derive(Debug, Clone)]
pub struct ResolveError {
    pub message: String,
    pub span: Span,
}

/// The name resolver walks the AST and populates the scope stack.
pub struct Resolver {
    pub scopes: ScopeStack,
    pub types: TypeStore,
    pub errors: Vec<ResolveError>,
    /// Whether the module being resolved uses `@lang.base` / `@lang.base.dynamic`.
    pub is_base_mode: bool,
}

impl Resolver {
    pub fn new() -> Self {
        let mut resolver = Self {
            scopes: ScopeStack::new(),
            types: TypeStore::new(),
            errors: Vec::new(),
            is_base_mode: true,
        };
        resolver.declare_builtin_functions();
        resolver
    }

    /// Run name resolution on a parsed module.
    pub fn resolve_module(&mut self, module: &Module) {
        self.is_base_mode = module.syntax_profile != SyntaxProfile::Advance;
        // First pass: declare all top-level names (so functions can call each other).
        for decl in &module.declarations {
            self.declare_top_level(decl);
        }
        // Second pass: resolve bodies (expressions, statements).
        for decl in &module.declarations {
            self.resolve_decl(decl);
        }
    }

    // ── Top-level declaration (forward-declare names) ──

    fn declare_top_level(&mut self, decl: &Decl) {
        match &decl.kind {
            DeclKind::Function(f) => {
                let ret_ty = self.types.fresh_var();
                let param_tys: Vec<TypeId> =
                    f.params.iter().map(|_| self.types.fresh_var()).collect();
                let generics: Vec<String> =
                    f.generics.iter().map(|g| g.name.name.clone()).collect();
                if let Err(prev) = self.scopes.declare(
                    f.name.name.clone(),
                    SymbolKind::Function {
                        params: param_tys,
                        variadic: None,
                        return_ty: ret_ty,
                        is_async: f.is_async,
                        generics,
                    },
                    f.span,
                ) {
                    let prev_sym = self.scopes.get(prev);
                    self.errors.push(ResolveError {
                        message: format!(
                            "'{}' is already declared (previously at {:?})",
                            f.name.name, prev_sym.span
                        ),
                        span: f.span,
                    });
                }
            }
            DeclKind::Struct(s) => {
                let fields: Vec<(String, TypeId)> = s
                    .fields
                    .iter()
                    .map(|f| (f.name.name.clone(), self.types.fresh_var()))
                    .collect();
                let _ =
                    self.scopes
                        .declare(s.name.name.clone(), SymbolKind::Struct { fields }, s.span);
            }
            DeclKind::Enum(e) => {
                let variants: Vec<EnumVariantInfo> = e
                    .variants
                    .iter()
                    .map(|v| {
                        let fields = match &v.fields {
                            VariantFields::Unit => VariantFieldKind::Unit,
                            VariantFields::Tuple(tys) => VariantFieldKind::Tuple(
                                tys.iter()
                                    .map(|t| self.resolve_type_expr_to_id(t))
                                    .collect(),
                            ),
                            VariantFields::Struct(fields) => VariantFieldKind::Struct(
                                fields
                                    .iter()
                                    .map(|f| {
                                        (f.name.name.clone(), self.resolve_type_expr_to_id(&f.ty))
                                    })
                                    .collect(),
                            ),
                        };
                        EnumVariantInfo {
                            name: v.name.name.clone(),
                            fields,
                        }
                    })
                    .collect();
                let generics = e.generics.iter().map(|g| g.name.name.clone()).collect();
                let _ = self.scopes.declare(
                    e.name.name.clone(),
                    SymbolKind::Enum { variants, generics },
                    e.span,
                );
            }
            DeclKind::Trait(t) => {
                let methods = t
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        TraitItem::Method(f) => Some(f.name.name.clone()),
                        _ => None,
                    })
                    .collect();
                let _ =
                    self.scopes
                        .declare(t.name.name.clone(), SymbolKind::Trait { methods }, t.span);
            }
            DeclKind::Module(m) => {
                let _ = self
                    .scopes
                    .declare(m.name.name.clone(), SymbolKind::Module, m.span);
            }
            DeclKind::TypeAlias { name, ty, .. } => {
                let target = self.types.fresh_var();
                let _ = self.scopes.declare(
                    name.name.clone(),
                    SymbolKind::TypeAlias { target },
                    ty.span,
                );
            }
            DeclKind::Constraint(c) => {
                let bounds: Vec<TypeId> = c
                    .bounds
                    .iter()
                    .map(|b| self.resolve_type_expr_to_id(b))
                    .collect();
                let _ = self.scopes.declare(
                    c.name.name.clone(),
                    SymbolKind::Constraint { bounds },
                    c.span,
                );
            }
            DeclKind::Use(u) => {
                if let Some(items) = &u.items {
                    for item in items {
                        let name = item.alias.as_ref().unwrap_or(&item.name).name.clone();
                        let ty = self.types.fresh_var();
                        let _ = self.scopes.declare(
                            name,
                            SymbolKind::Variable { mutable: false, ty },
                            item.span,
                        );
                    }
                } else {
                    let name = u.alias.as_ref().map(|a| a.name.clone()).unwrap_or_else(|| {
                        u.path
                            .segments
                            .last()
                            .map(|s| s.name.clone())
                            .unwrap_or_default()
                    });
                    if !name.is_empty() {
                        let _ = self.scopes.declare(name, SymbolKind::Module, u.span);
                    }
                }
            }
            // Impl handled elsewhere
            _ => {}
        }
    }

    // ── Resolve declarations (walk bodies) ──

    fn resolve_decl(&mut self, decl: &Decl) {
        match &decl.kind {
            DeclKind::Function(f) => self.resolve_function(f),
            DeclKind::Struct(s) => self.resolve_struct(s),
            DeclKind::Impl(imp) => self.resolve_impl(imp),
            _ => {}
        }
    }

    fn resolve_function(&mut self, f: &FunctionDecl) {
        self.scopes.push_scope();

        // Declare generic type parameters
        for gp in &f.generics {
            let bounds: Vec<TypeId> = gp
                .bounds
                .iter()
                .map(|b| self.resolve_type_expr_to_id(b))
                .collect();
            let _ = self.scopes.declare(
                gp.name.name.clone(),
                SymbolKind::TypeParam { bounds },
                gp.span,
            );
        }

        // Declare parameters
        for param in &f.params {
            let ty = self.resolve_type_expr_to_id(&param.ty);
            self.declare_pattern_bindings(&param.pattern, true, ty, param.span, false);
        }

        // Resolve body
        if let Some(body) = &f.body {
            self.resolve_block(body);
        }

        self.scopes.pop_scope();
    }

    fn resolve_struct(&mut self, s: &StructDecl) {
        // Resolve field default expressions
        for field in &s.fields {
            if let Some(default) = &field.default {
                self.resolve_expr(default);
            }
        }
    }

    fn resolve_impl(&mut self, imp: &ImplDecl) {
        for item in &imp.items {
            self.resolve_decl(item);
        }
    }

    // ── Statements ──

    fn resolve_block(&mut self, block: &Block) {
        for stmt in &block.stmts {
            self.resolve_stmt(stmt);
        }
        if let Some(expr) = &block.expr {
            self.resolve_expr(expr);
        }
    }

    fn resolve_stmt(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Let {
                pattern,
                ty,
                value,
                mutable,
            } => {
                // Resolve initializer first (before declaring the name).
                if let Some(val) = value {
                    self.resolve_expr(val);
                }
                let resolved_ty = if let Some(t) = ty {
                    self.resolve_type_expr_to_id(t)
                } else {
                    self.types.fresh_var()
                };
                self.declare_pattern_bindings(pattern, *mutable, resolved_ty, stmt.span, true);
            }
            StmtKind::Const { name, ty, value } => {
                self.resolve_expr(value);
                let resolved_ty = if let Some(t) = ty {
                    self.resolve_type_expr_to_id(t)
                } else {
                    self.types.fresh_var()
                };
                let _ = self.scopes.declare(
                    name.name.clone(),
                    SymbolKind::Constant { ty: resolved_ty },
                    stmt.span,
                );
            }
            StmtKind::Expression(expr) => {
                self.resolve_expr(expr);
            }
            StmtKind::Return(val) | StmtKind::Break(val) | StmtKind::Yield(val) => {
                if let Some(e) = val {
                    self.resolve_expr(e);
                }
            }
            StmtKind::Continue => {}
            StmtKind::While { condition, body } => {
                self.resolve_expr(condition);
                self.scopes.push_scope();
                self.resolve_block(body);
                self.scopes.pop_scope();
            }
            StmtKind::Loop { body } => {
                self.scopes.push_scope();
                self.resolve_block(body);
                self.scopes.pop_scope();
            }
            StmtKind::For {
                pattern,
                iterable,
                body,
            } => {
                self.resolve_expr(iterable);
                self.scopes.push_scope();
                let elem_ty = self.types.fresh_var();
                self.declare_pattern_bindings(pattern, true, elem_ty, stmt.span, false);
                self.resolve_block(body);
                self.scopes.pop_scope();
            }
            StmtKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.resolve_expr(condition);
                self.scopes.push_scope();
                self.resolve_block(then_branch);
                self.scopes.pop_scope();
                if let Some(eb) = else_branch {
                    match eb {
                        ElseBranch::Else(block) => {
                            self.scopes.push_scope();
                            self.resolve_block(block);
                            self.scopes.pop_scope();
                        }
                        ElseBranch::ElseIf(stmt) => {
                            self.resolve_stmt(stmt);
                        }
                    }
                }
            }
            StmtKind::Match { scrutinee, arms } => {
                self.resolve_expr(scrutinee);
                for arm in arms {
                    self.scopes.push_scope();
                    // Declare pattern bindings
                    let arm_ty = self.types.fresh_var();
                    self.declare_pattern_bindings(&arm.pattern, false, arm_ty, arm.span, false);
                    if let Some(guard) = &arm.guard {
                        self.resolve_expr(guard);
                    }
                    self.resolve_expr(&arm.body);
                    self.scopes.pop_scope();
                }
            }
            StmtKind::TryCatch { body, catches } => {
                self.scopes.push_scope();
                self.resolve_block(body);
                self.scopes.pop_scope();
                for catch in catches {
                    self.scopes.push_scope();
                    if let Some(binding) = &catch.binding {
                        let _ = self.scopes.declare(
                            binding.name.clone(),
                            SymbolKind::Variable {
                                mutable: false,
                                ty: self.types.fresh_var(),
                            },
                            catch.span,
                        );
                    }
                    self.resolve_block(&catch.body);
                    self.scopes.pop_scope();
                }
            }
            StmtKind::Throw(expr) => {
                self.resolve_expr(expr);
            }
            StmtKind::Declaration(decl) => {
                self.declare_top_level(decl);
                self.resolve_decl(decl);
            }
        }
    }

    // ── Expressions ──

    fn resolve_expr(&mut self, expr: &Expr) {
        match &expr.kind {
            ExprKind::Identifier(ident) => {
                if let Some(id) = self.scopes.lookup(&ident.name) {
                    self.scopes.mark_used(id);
                } else {
                    self.errors.push(ResolveError {
                        message: format!("undeclared identifier '{}'", ident.name),
                        span: expr.span,
                    });
                }
            }
            ExprKind::PathExpr(path) => {
                if let Some(first) = path.segments.first()
                    && let Some(id) = self.scopes.lookup(&first.name)
                {
                    self.scopes.mark_used(id);
                    // Multi-segment paths resolved in later passes (module system)
                }
            }
            ExprKind::Binary { left, right, .. } => {
                self.resolve_expr(left);
                self.resolve_expr(right);
            }
            ExprKind::Unary { operand, .. } => {
                self.resolve_expr(operand);
            }
            ExprKind::Call { callee, args } => {
                self.resolve_expr(callee);
                for arg in args {
                    self.resolve_expr(arg);
                }
                if let ExprKind::Identifier(ident) = &callee.kind
                    && let Some(sym_id) = self.scopes.lookup(&ident.name)
                    && let SymbolKind::Function {
                        params, variadic, ..
                    } = self.scopes.get(sym_id).kind.clone()
                {
                    let expected = params.len();
                    let supplied = args.len();
                    let verb = if supplied == 1 { "was" } else { "were" };
                    if variadic.is_some() {
                        if supplied < expected {
                            self.errors.push(ResolveError {
                                message: format!(
                                    "[E0061] this function takes at least {expected} argument{} but {supplied} {verb} supplied",
                                    if expected == 1 { "" } else { "s" }
                                ),
                                span: expr.span,
                            });
                        }
                    } else if supplied != expected {
                        self.errors.push(ResolveError {
                            message: format!(
                                "[E0061] this function takes {expected} argument{} but {supplied} {verb} supplied",
                                if expected == 1 { "" } else { "s" }
                            ),
                            span: expr.span,
                        });
                    }
                }
            }
            ExprKind::MethodCall { object, args, .. } => {
                self.resolve_expr(object);
                for arg in args {
                    self.resolve_expr(arg);
                }
            }
            ExprKind::FieldAccess { object, .. } => {
                self.resolve_expr(object);
            }
            ExprKind::Index { object, index } => {
                self.resolve_expr(object);
                self.resolve_expr(index);
            }
            ExprKind::Assign { target, value } => {
                self.resolve_expr(value);
                if let ExprKind::Identifier(ident) = &target.kind {
                    if let Some(id) = self.scopes.lookup(&ident.name) {
                        self.scopes.mark_used(id);
                    } else if self.is_base_mode {
                        let ty = self.types.fresh_var();
                        let _ = self.scopes.declare(
                            ident.name.clone(),
                            SymbolKind::Variable { mutable: true, ty },
                            ident.span,
                        );
                    } else {
                        self.errors.push(ResolveError {
                            message: format!("undeclared identifier '{}'", ident.name),
                            span: target.span,
                        });
                    }
                } else {
                    self.resolve_expr(target);
                }
            }
            ExprKind::CompoundAssign { target, value, .. } => {
                self.resolve_expr(target);
                self.resolve_expr(value);
            }
            ExprKind::ArrayLiteral(elems) | ExprKind::TupleLiteral(elems) => {
                for e in elems {
                    self.resolve_expr(e);
                }
            }
            ExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.resolve_expr(condition);
                self.resolve_expr(then_branch);
                if let Some(eb) = else_branch {
                    self.resolve_expr(eb);
                }
            }
            ExprKind::Block(block) => {
                self.scopes.push_scope();
                self.resolve_block(block);
                self.scopes.pop_scope();
            }
            ExprKind::Lambda { params, body, .. } => {
                self.scopes.push_scope();
                for p in params {
                    let _ = self.scopes.declare(
                        p.name.name.clone(),
                        SymbolKind::Variable {
                            mutable: false,
                            ty: self.types.fresh_var(),
                        },
                        p.span,
                    );
                }
                self.resolve_expr(body);
                self.scopes.pop_scope();
            }
            ExprKind::Await(inner) | ExprKind::Spawn(inner) | ExprKind::Try(inner) => {
                self.resolve_expr(inner);
            }
            ExprKind::Cast { expr: inner, .. } => {
                self.resolve_expr(inner);
            }
            ExprKind::Range { start, end, .. } => {
                if let Some(s) = start {
                    self.resolve_expr(s);
                }
                if let Some(e) = end {
                    self.resolve_expr(e);
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                self.resolve_expr(scrutinee);
                for arm in arms {
                    self.scopes.push_scope();
                    let arm_ty = self.types.fresh_var();
                    self.declare_pattern_bindings(&arm.pattern, false, arm_ty, arm.span, false);
                    if let Some(guard) = &arm.guard {
                        self.resolve_expr(guard);
                    }
                    self.resolve_expr(&arm.body);
                    self.scopes.pop_scope();
                }
            }
            ExprKind::StructLiteral { fields, .. } => {
                for f in fields {
                    self.resolve_expr(&f.value);
                }
            }
            ExprKind::FStringLiteral { parts } => {
                for part in parts {
                    if let FStringPart::Expr(e) = part {
                        self.resolve_expr(e);
                    }
                }
            }
            // Differentiable programming
            ExprKind::Grad { func, .. } => {
                self.resolve_expr(func);
            }
            ExprKind::Backward(inner) => {
                self.resolve_expr(inner);
            }
            ExprKind::Resume(inner) => {
                self.resolve_expr(inner);
            }
            ExprKind::Perform { args, .. } => {
                // Effect and operation names are resolved in the effects pass,
                // but we resolve argument expressions here.
                for arg in args {
                    self.resolve_expr(arg);
                }
            }
            ExprKind::HandleWith { body, .. } => {
                // Handler name resolved in the effects pass.
                self.resolve_expr(body);
            }
            ExprKind::Error => {}
            ExprKind::BlockExpr(block) => {
                for stmt in &block.stmts {
                    self.resolve_stmt(stmt);
                }
            }
            // Literals don't need resolution
            ExprKind::IntLiteral(_)
            | ExprKind::FloatLiteral(_)
            | ExprKind::StringLiteral(_)
            | ExprKind::BoolLiteral(_) => {}
        }
    }

    // ── Helpers ──

    /// Map an AST `TypeExpr` → an internal `TypeId`.
    fn resolve_type_expr_to_id(&mut self, te: &TypeExpr) -> TypeId {
        use crate::types::{Type, builtin_type_id_for_name};

        match &te.kind {
            TypeExprKind::Named(path) => {
                if let Some(seg) = path.segments.last() {
                    if let Some(type_id) = builtin_type_id_for_name(&self.types, &seg.name) {
                        type_id
                    } else {
                        let name = seg.name.as_str();
                        // User-defined type — look it up
                        if let Some(sym_id) = self.scopes.lookup(name) {
                            self.scopes.mark_used(sym_id);
                            let sym = self.scopes.get(sym_id);
                            if let SymbolKind::TypeParam { .. } = &sym.kind {
                                self.types.insert(Type::TypeParam(name.to_string()))
                            } else {
                                self.types.insert(Type::Named(sym_id))
                            }
                        } else {
                            self.errors.push(ResolveError {
                                message: format!("unknown type '{}'", name),
                                span: te.span,
                            });
                            self.types.error()
                        }
                    }
                } else {
                    self.types.error()
                }
            }
            TypeExprKind::Inferred => self.types.fresh_var(),
            TypeExprKind::Dynamic | TypeExprKind::Any => self.types.any(),
            TypeExprKind::Never => self.types.never(),
            TypeExprKind::SelfType => self.types.fresh_var(), // resolved during trait/impl checking
            TypeExprKind::Reference { mutable, inner } => {
                let inner_id = self.resolve_type_expr_to_id(inner);
                self.types.insert(Type::Ref {
                    mutable: *mutable,
                    inner: inner_id,
                })
            }
            TypeExprKind::Pointer { mutable, inner } => {
                let inner_id = self.resolve_type_expr_to_id(inner);
                self.types.insert(Type::Ptr {
                    mutable: *mutable,
                    inner: inner_id,
                })
            }
            TypeExprKind::Optional(inner) => {
                let inner_id = self.resolve_type_expr_to_id(inner);
                self.types.insert(Type::Optional(inner_id))
            }
            TypeExprKind::Tuple(elems) => {
                let ids: Vec<TypeId> = elems
                    .iter()
                    .map(|e| self.resolve_type_expr_to_id(e))
                    .collect();
                self.types.insert(Type::Tuple(ids))
            }
            TypeExprKind::Array { element, size } => {
                let element_id = self.resolve_type_expr_to_id(element);
                let Some(size_expr) = size.as_deref() else {
                    self.errors.push(ResolveError {
                        message: "fixed-size array types require a compile-time size".into(),
                        span: te.span,
                    });
                    return self.types.error();
                };
                let Some(size) = self.resolve_array_type_size(size_expr) else {
                    return self.types.error();
                };
                self.types.insert(Type::Array {
                    element: element_id,
                    size,
                })
            }
            TypeExprKind::Slice(inner) => {
                let inner_id = self.resolve_type_expr_to_id(inner);
                self.types.insert(Type::Slice(inner_id))
            }
            TypeExprKind::Function {
                params,
                return_type,
            } => {
                let param_ids: Vec<TypeId> = params
                    .iter()
                    .map(|p| self.resolve_type_expr_to_id(p))
                    .collect();
                let ret_id = self.resolve_type_expr_to_id(return_type);
                self.types.insert(Type::Function {
                    params: param_ids,
                    ret: ret_id,
                })
            }
            TypeExprKind::Refined { base, .. } => {
                // Return the base type ID while type system learns refinement predicates
                self.resolve_type_expr_to_id(base)
            }
            TypeExprKind::Result { ok, err } => {
                let ok_id = self.resolve_type_expr_to_id(ok);
                let err_id = self.resolve_type_expr_to_id(err);
                self.types.insert(crate::types::Type::Result {
                    ok: ok_id,
                    err: err_id,
                })
            }
            TypeExprKind::DynTrait(inner) => {
                let inner_id = self.resolve_type_expr_to_id(inner);
                // In reality, this requires a symbol ID for the trait,
                // but for now we might map it to a fresh var or generic representation
                // if it's not a direct named trait.
                if let crate::types::Type::Named(sym) = self.types.get(inner_id).clone() {
                    self.types.insert(crate::types::Type::DynTrait(sym))
                } else {
                    self.types.error()
                }
            }
            TypeExprKind::Generic { base, args } => {
                let base_id = self.resolve_type_expr_to_id(&TypeExpr {
                    id: te.id,
                    span: te.span,
                    kind: TypeExprKind::Named(base.clone()),
                    mode: te.mode,
                });
                let arg_ids: Vec<TypeId> = args
                    .iter()
                    .map(|a| self.resolve_type_expr_to_id(a))
                    .collect();
                self.types.insert(crate::types::Type::Generic {
                    base: base_id,
                    args: arg_ids,
                })
            }
        }
    }

    fn resolve_array_type_size(&mut self, size_expr: &Expr) -> Option<usize> {
        let mut evaluator = ConstEvaluator::new();
        match evaluator.eval_expect_int(size_expr) {
            Some(size) if size >= 0 => Some(size as usize),
            Some(_) => {
                self.errors.push(ResolveError {
                    message: "array size must be non-negative".into(),
                    span: size_expr.span,
                });
                None
            }
            None => {
                let message = evaluator
                    .errors
                    .into_iter()
                    .next()
                    .map(|err| err.message)
                    .unwrap_or_else(|| {
                        "array size must be a compile-time integer expression".into()
                    });
                self.errors.push(ResolveError {
                    message,
                    span: size_expr.span,
                });
                None
            }
        }
    }

    /// Recursively declare all variable bindings introduced by a pattern
    /// (identifiers, tuples, arrays, structs, enum variants, `name @ pat`, and typed patterns).
    fn declare_pattern_bindings(
        &mut self,
        pattern: &agam_ast::pattern::Pattern,
        mutable: bool,
        ty: TypeId,
        span: Span,
        report_redeclare: bool,
    ) {
        use agam_ast::pattern::PatternKind;
        match &pattern.kind {
            PatternKind::Identifier {
                name,
                mutable: pat_mut,
            } => {
                if let Err(prev) = self.scopes.declare(
                    name.name.clone(),
                    SymbolKind::Variable {
                        mutable: mutable || *pat_mut,
                        ty,
                    },
                    span,
                ) && report_redeclare
                {
                    let prev_sym = self.scopes.get(prev);
                    self.errors.push(ResolveError {
                        message: format!(
                            "'{}' is already declared in this scope (previously at {:?})",
                            name.name, prev_sym.span
                        ),
                        span,
                    });
                }
            }
            PatternKind::Tuple(elems) | PatternKind::Array(elems) => {
                for elem in elems {
                    let elem_ty = self.types.fresh_var();
                    self.declare_pattern_bindings(elem, mutable, elem_ty, elem.span, report_redeclare);
                }
            }
            PatternKind::Struct { fields, .. } => {
                for field in fields {
                    let field_ty = self.types.fresh_var();
                    if let Some(sub) = &field.pattern {
                        self.declare_pattern_bindings(sub, mutable, field_ty, sub.span, report_redeclare);
                    } else if let Err(prev) = self.scopes.declare(
                        field.name.name.clone(),
                        SymbolKind::Variable {
                            mutable,
                            ty: field_ty,
                        },
                        field.span,
                    ) && report_redeclare
                    {
                        let prev_sym = self.scopes.get(prev);
                        self.errors.push(ResolveError {
                            message: format!(
                                "'{}' is already declared in this scope (previously at {:?})",
                                field.name.name, prev_sym.span
                            ),
                            span: field.span,
                        });
                    }
                }
            }
            PatternKind::Variant { fields, .. } => {
                for field in fields {
                    let field_ty = self.types.fresh_var();
                    self.declare_pattern_bindings(field, mutable, field_ty, field.span, report_redeclare);
                }
            }
            PatternKind::Binding { name, pattern: sub } => {
                if let Err(prev) = self.scopes.declare(
                    name.name.clone(),
                    SymbolKind::Variable { mutable, ty },
                    name.span,
                ) && report_redeclare
                {
                    let prev_sym = self.scopes.get(prev);
                    self.errors.push(ResolveError {
                        message: format!(
                            "'{}' is already declared in this scope (previously at {:?})",
                            name.name, prev_sym.span
                        ),
                        span: name.span,
                    });
                }
                self.declare_pattern_bindings(sub, mutable, ty, sub.span, report_redeclare);
            }
            PatternKind::Typed {
                pattern: sub,
                ty: pat_ty,
            } => {
                let resolved = self.resolve_type_expr_to_id(pat_ty);
                self.declare_pattern_bindings(sub, mutable, resolved, sub.span, report_redeclare);
            }
            PatternKind::Or(alts) => {
                if let Some(first) = alts.first() {
                    self.declare_pattern_bindings(first, mutable, ty, first.span, report_redeclare);
                }
            }
            PatternKind::Wildcard
            | PatternKind::Literal(_)
            | PatternKind::Range { .. }
            | PatternKind::Rest => {}
        }
    }

    fn declare_builtin_functions(&mut self) {
        for (name, params, variadic, return_ty) in self.builtin_function_signatures() {
            let _ = self.scopes.declare(
                name.to_string(),
                SymbolKind::Function {
                    params,
                    variadic,
                    return_ty,
                    is_async: false,
                    generics: Vec::new(),
                },
                Span::dummy(),
            );
        }
    }

    fn builtin_function_signatures(
        &self,
    ) -> Vec<(&'static str, Vec<TypeId>, Option<TypeId>, TypeId)> {
        let any = self.types.any();
        let bool_ty = self.types.bool();
        let float_ty = self.types.f64();
        let int_ty = self.types.i64();
        let str_ty = self.types.str();
        let unit_ty = self.types.unit();

        vec![
            ("print", Vec::new(), Some(any), unit_ty),
            ("println", Vec::new(), Some(any), unit_ty),
            ("print_int", vec![int_ty], None, unit_ty),
            ("print_str", vec![str_ty], None, unit_ty),
            ("argc", Vec::new(), None, int_ty),
            ("argv", vec![int_ty], None, str_ty),
            ("parse_int", vec![str_ty], None, int_ty),
            ("clock", Vec::new(), None, float_ty),
            ("adam", vec![any], None, float_ty),
            ("dataframe_mean", vec![any], None, float_ty),
            ("tensor_checksum", vec![any], None, float_ty),
            ("dataframe_build_sin", vec![any], None, any),
            ("dataframe_filter_gt", vec![any], None, any),
            ("dataframe_sort", vec![any], None, any),
            ("dataframe_group_by", vec![any], None, any),
            ("tensor_fill_rand", vec![any], None, any),
            ("dense_layer", vec![any], None, any),
            ("conv2d", vec![any], None, any),
            ("dataframe_free", vec![any], None, unit_ty),
            ("tensor_free", vec![any], None, unit_ty),
            ("gpu_malloc", vec![int_ty], None, any),
            ("gpu_free", vec![any], None, int_ty),
            ("gpu_memcpy_to_device", vec![any, any, int_ty], None, int_ty),
            ("gpu_memcpy_to_host", vec![any, any, int_ty], None, int_ty),
            ("len", vec![any], None, int_ty),
            ("has_next", vec![any], None, bool_ty),
            ("next", vec![any], None, any),
        ]
    }
}

impl Default for Resolver {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agam_errors::span::SourceId;
    use agam_lexer::Lexer;

    fn parse_and_resolve(source: &str) -> Resolver {
        let source_id = SourceId(0);
        let mut lexer = Lexer::new(source, source_id);
        let mut tokens = Vec::new();
        loop {
            let tok = lexer.next_token();
            let is_eof = tok.kind == agam_lexer::TokenKind::Eof;
            tokens.push(tok);
            if is_eof {
                break;
            }
        }
        let mut parser = agam_parser::Parser::new_with_mode(tokens, lexer.mode);
        let module = parser.parse_module(source_id).expect("parse failed");

        let mut resolver = Resolver::new();
        resolver.resolve_module(&module);
        resolver
    }

    #[test]
    fn test_resolve_simple_function() {
        let r = parse_and_resolve("fn main(): let x = 42");
        assert!(r.errors.is_empty(), "errors: {:?}", r.errors);
        assert!(r.scopes.lookup("main").is_some());
    }

    #[test]
    fn test_undeclared_variable() {
        let r = parse_and_resolve("fn main(): y");
        assert!(!r.errors.is_empty());
        assert!(r.errors.iter().any(|e| e.message.contains("undeclared")));
    }

    #[test]
    fn test_function_params_in_scope() {
        let r = parse_and_resolve("fn add(a: i32, b: i32): return a");
        // Should resolve `a` without error
        let undeclared: Vec<_> = r
            .errors
            .iter()
            .filter(|e| e.message.contains("undeclared"))
            .collect();
        assert!(undeclared.is_empty(), "unexpected errors: {:?}", undeclared);
    }

    #[test]
    fn test_for_loop_variable() {
        let r = parse_and_resolve(
            r#"
fn main():
    let items = [1, 2, 3]
    for item in items:
        item
"#,
        );
        let undeclared: Vec<_> = r
            .errors
            .iter()
            .filter(|e| e.message.contains("undeclared"))
            .collect();
        assert!(undeclared.is_empty(), "unexpected errors: {:?}", undeclared);
    }

    #[test]
    fn test_fixed_array_type_resolves_without_errors() {
        let r = parse_and_resolve("fn kern(input: [f32; 64]): return 0");
        assert!(r.errors.is_empty(), "errors: {:?}", r.errors);
    }

    #[test]
    fn test_wide_integer_gpu_types_resolve_without_errors() {
        let r = parse_and_resolve("fn kern(a: i256, b: *mut u512): return 0");
        assert!(r.errors.is_empty(), "errors: {:?}", r.errors);
    }

    #[test]
    fn test_generic_function_resolution() {
        let r = parse_and_resolve("fn identity<T>(x: T) -> T { return x; }");
        assert!(r.errors.is_empty(), "errors: {:?}", r.errors);
    }

    #[test]
    fn test_resolve_selective_use_decl() {
        let r = parse_and_resolve(
            "import std.math::{sin, cos as cosine};\nfn test_use(): return sin + cosine",
        );
        let undeclared: Vec<_> = r
            .errors
            .iter()
            .filter(|e| e.message.contains("undeclared"))
            .collect();
        assert!(
            undeclared.is_empty(),
            "expected imported symbols sin and cosine to resolve: {:?}",
            undeclared
        );
    }

    #[test]
    fn test_base_mode_implicit_declaration_and_outer_assign() {
        let r = parse_and_resolve(
            "@lang.base\nfn main():\n    x = 1\n    if true:\n        x = 2\n    return x\n",
        );
        assert!(r.errors.is_empty(), "unexpected errors: {:?}", r.errors);
    }

    #[test]
    fn test_advance_mode_undeclared_assign_is_error() {
        let r = parse_and_resolve("@lang.advance\nfn main() {\n    x = 1;\n}\n");
        assert!(
            r.errors
                .iter()
                .any(|e| e.message.contains("undeclared identifier 'x'")),
            "expected undeclared identifier error in @lang.advance, got: {:?}",
            r.errors
        );
    }

    // Scoping rule for implicit declaration in `@lang.base` / `@lang.base.dynamic`:
    // Implicit `x = e` is **block-scoped**: it declares `x` as a mutable local in the
    // innermost active block scope if and only if `x` is unbound in every enclosing scope;
    // otherwise it resolves as an assignment to the nearest enclosing binding of `x`.

    #[test]
    fn test_base_implicit_decl_in_if_block_is_block_scoped() {
        let r = parse_and_resolve(
            "@lang.base\nfn main():\n    if true:\n        x = 1\n    return x\n",
        );
        assert!(
            r.errors
                .iter()
                .any(|e| e.message.contains("undeclared identifier 'x'")),
            "block-scoped implicit decl in `if` must not leak `x` after block: {:?}",
            r.errors
        );
    }

    #[test]
    fn test_base_implicit_assign_inside_loop_body() {
        let r = parse_and_resolve(
            "@lang.base\nfn main():\n    total = 0\n    for i in [1, 2, 3]:\n        local_tmp = i\n        total = total + local_tmp\n    return total\n",
        );
        assert!(r.errors.is_empty(), "unexpected errors: {:?}", r.errors);
    }

    #[test]
    fn test_base_inner_closure_assign_vs_explicit_shadow() {
        // Note: Agam's parser does not support nested `fn` inside blocks; using a closure `||:`.
        // Without `let`/`var`, `x = 2` in an inner scope finds outer `x` in enclosing scope
        // and assigns to it; explicit `let x = 2` shadows it.
        let r = parse_and_resolve(
            "@lang.base\nfn outer():\n    x = 1\n    let assign_outer = ||:\n        x = 2\n    let shadow_inner = ||:\n        let x = 3\n        return x\n    return x\n",
        );
        assert!(r.errors.is_empty(), "unexpected errors: {:?}", r.errors);
    }

    #[test]
    fn test_tuple_destructuring_bindings_resolve() {
        let r = parse_and_resolve(
            "@lang.advance\nfn main() -> i32 {\n    let (a, b) = (1, 2);\n    let (c, (d, _)) = (3, (4, 5));\n    return a + b + c + d;\n}\n",
        );
        assert!(r.errors.is_empty(), "unexpected errors: {:?}", r.errors);
    }
}
