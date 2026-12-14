#![allow(dead_code)] // internal macro-expansion helpers reserved for in-progress macro variants
//! Auto-await insertion for async function calls

use quote::ToTokens;
use std::collections::HashSet;
use syn::{
    parse::Parser,
    punctuated::Punctuated,
    visit_mut::{self, VisitMut},
    Arm, Block, Expr, ExprAsync, ExprAwait, ExprCall, ExprClosure, ExprConst, ExprForLoop, ExprIf,
    ExprLet, ExprMethodCall, ExprRepeat, ExprWhile, Ident, Item, Lit, Local, Macro, Pat, Stmt,
    Token, Type,
};

use crate::storage_calls;

/// Visitor that wraps known framework calls so they resolve transparently,
/// whether the underlying call is synchronous or asynchronous.
///
/// Autoref selects the future implementation for futures and the ready
/// fallback for synchronous values. Only the zero-sized marker is borrowed,
/// so resolution introduces no shared reference to the user's value.
pub struct AwaitTransformer {
    /// List of known framework call names that should be resolved.
    async_functions: Vec<String>,
    /// Extra call names supplied per use via `#[auto_await(also("a", "b"))]`,
    /// so a developer can cover their own async methods without editing the
    /// framework. Wrapping is name-scoped (not "everything") on purpose: blindly
    /// wrapping every call injects `.await` into synchronous closures (e.g. the
    /// `|x| ...` of `.map`) and breaks inference on calls like `.collect()`.
    extra: Vec<String>,
    /// Set to `true` once at least one call has been wrapped, so the caller
    /// knows whether the adapter prelude needs to be injected.
    pub wrapped: bool,
    /// An await at function-body level requires an async signature.
    pub needs_async: bool,
    inside_async_expr: bool,
    storage_handles: HashSet<Ident>,
}

impl AwaitTransformer {
    pub fn new() -> Self {
        Self {
            // Common async functions in the framework
            async_functions: vec![
                // Model methods (rf-db-facade) - snake_case
                "find".to_string(),
                "find_typed".to_string(),
                "find_or_fail".to_string(),
                "all".to_string(),
                "all_typed".to_string(),
                "first".to_string(),
                "first_or_fail".to_string(),
                "create".to_string(),
                "create_guarded".to_string(),
                "with_relations".to_string(),
                "update".to_string(),
                "update_by_id".to_string(),
                "delete".to_string(),
                "destroy".to_string(),
                "save".to_string(),
                "insert".to_string(),
                "insert_many".to_string(),
                "get".to_string(),
                "exists".to_string(),
                "count".to_string(),
                "paginate".to_string(),
                "first_or_create".to_string(),
                "update_or_create".to_string(),
                "pluck".to_string(),
                "value".to_string(),
                // Model methods - Laravel camelCase aliases
                "findOrFail".to_string(),
                "firstOrFail".to_string(),
                "firstOrCreate".to_string(),
                "updateOrCreate".to_string(),
                "updateById".to_string(),
                "insertMany".to_string(),
                // QueryBuilder terminal operations
                "firstOr".to_string(),
                "firstOrNew".to_string(),
                "first_or_new".to_string(),
                "sole".to_string(),
                "chunk".to_string(),
                "each".to_string(),
                "lazy".to_string(),
                "try_next".to_string(),
                "try_collect".to_string(),
                "updateOrInsert".to_string(),
                "upsert".to_string(),
                "touch".to_string(),
                "truncate".to_string(),
                // Cache methods (rf-cache-facade)
                "redis".to_string(),
                "set".to_string(),
                "put".to_string(),
                "forget".to_string(),
                "flush".to_string(),
                "has".to_string(),
                "pull".to_string(),
                "add".to_string(),
                "forever".to_string(),
                "remember".to_string(),
                "remember_forever".to_string(),
                "increment".to_string(),
                "decrement".to_string(),
                "tags".to_string(),
                // Auth methods (rf-auth-facade)
                "attempt".to_string(),
                "login".to_string(),
                "logout".to_string(),
                "check".to_string(),
                "guest".to_string(),
                "user".to_string(),
                "id".to_string(),
                // Request methods
                "validate".to_string(),
                // Database
                "execute".to_string(),
                "fetch".to_string(),
                "fetch_one".to_string(),
                "fetch_all".to_string(),
                "fetch_optional".to_string(),
                "begin_transaction".to_string(),
                "run_checked".to_string(),
                "commit".to_string(),
                "rollback".to_string(),
                // Storage
                "store".to_string(),
                "download".to_string(),
                // Mail
                "send".to_string(),
                // Queue
                "push".to_string(),
                "dispatch".to_string(),
                "dispatch_later".to_string(),
                "configure_sqs".to_string(),
                "dispatch_async".to_string(),
                "dispatch_later_async".to_string(),
                "work_once".to_string(),
                // Scoped time in asynchronous handlers and tests
                "with_now_async".to_string(),
                // Broadcasting / WebSockets / Notifications
                "broadcast".to_string(),
                "publish".to_string(),
                "subscribe".to_string(),
                "notify".to_string(),
                // AI (rf-ai)
                "chat".to_string(),
                "embed".to_string(),
                "complete".to_string(),
                "generate".to_string(),
            ],
            extra: Vec::new(),
            wrapped: false,
            needs_async: false,
            inside_async_expr: false,
            storage_handles: HashSet::new(),
        }
    }

    /// Construct with extra method names to resolve, from `#[auto_await(also(..))]`.
    pub fn with_extra(extra: Vec<String>) -> Self {
        let mut t = Self::new();
        t.extra = extra;
        t
    }

    /// Evaluate the call once and pass its value straight to the resolver.
    /// A temporary tuple containing a future can outlive a borrowed local in
    /// the tail expression of a Rust 2021 block. The callback moves the
    /// future directly into the await without shortening argument lifetimes.
    fn wrap_resolve(&mut self, expr: &mut Expr) {
        let orig = expr.clone();
        *expr = syn::parse_quote! {
            __rf_w(#orig, |__rf_marker, __rf_value| {
                (&__rf_marker).__rf_resolve(__rf_value)
            }).await
        };
        self.wrapped = true;
        self.needs_async |= !self.inside_async_expr;
    }

    fn await_storage(&mut self, expr: &mut Expr) {
        let call = &*expr;
        *expr = syn::parse_quote!(#call.await);
        self.needs_async |= !self.inside_async_expr;
    }

    fn with_storage_scope(&mut self, visit: impl FnOnce(&mut Self)) {
        let enclosing_handles = self.storage_handles.clone();
        visit(self);
        self.storage_handles = enclosing_handles;
    }

    pub fn transform_block(&mut self, block: &mut Block) {
        self.visit_block_mut(block);
        if self.wrapped {
            let mut stmts = Self::adapter_prelude();
            stmts.append(&mut block.stmts);
            block.stmts = stmts;
        }
    }

    /// The adapter definitions to inject at the top of a transformed function
    /// body. Self-contained (std only) so generated code needs no extra crate.
    pub fn adapter_prelude() -> Vec<Stmt> {
        let block: syn::Block = syn::parse_quote! {{
            #[allow(non_camel_case_types, non_snake_case, dead_code)]
            struct __RfW<T>(::std::marker::PhantomData<fn() -> T>);
            fn __rf_w<T, R>(value: T, resolve: impl ::std::ops::FnOnce(__RfW<T>, T) -> R) -> R {
                resolve(__RfW(::std::marker::PhantomData), value)
            }
            trait __RfResolve<T> {
                type Fut: ::std::future::Future;
                fn __rf_resolve(self, value: T) -> Self::Fut;
            }
            impl<F: ::std::future::Future> __RfResolve<F> for &__RfW<F> {
                type Fut = F;
                fn __rf_resolve(self, value: F) -> F {
                    value
                }
            }
            impl<T> __RfResolve<T> for &&__RfW<T> {
                type Fut = ::std::future::Ready<T>;
                fn __rf_resolve(self, value: T) -> Self::Fut {
                    ::std::future::ready(value)
                }
            }
        }};
        block.stmts
    }

    /// Add a custom async function name to the list
    pub fn add_async_function(&mut self, name: String) {
        self.async_functions.push(name);
    }

    /// Check if a method call should be resolved (framework list or user `also`).
    fn should_await_method(&self, method_name: &Ident) -> bool {
        self.async_functions.iter().any(|f| method_name == f)
            || self.extra.iter().any(|f| method_name == f)
    }

    /// Transform an expression by adding .await where necessary
    pub fn transform_expr(&mut self, expr: &mut Expr) {
        self.visit_expr_mut(expr);
    }

    /// Walk the parts of an explicit await operand that produce its future.
    /// Ordinary arguments and statements may still contain implicit awaits.
    fn visit_await_operand(&mut self, expr: &mut Expr) {
        match expr {
            Expr::Paren(paren) => self.visit_await_operand(&mut paren.expr),
            Expr::Group(group) => self.visit_await_operand(&mut group.expr),
            Expr::Block(block) if block.label.is_none() => {
                self.with_storage_scope(|visitor| {
                    if let Some((last, preceding)) = block.block.stmts.split_last_mut() {
                        for stmt in preceding {
                            visitor.visit_stmt_mut(stmt);
                        }
                        match last {
                            Stmt::Expr(tail, None) => visitor.visit_await_operand(tail),
                            stmt => visitor.visit_stmt_mut(stmt),
                        }
                    }
                });
            }
            _ => visit_mut::visit_expr_mut(self, expr),
        }
    }

    fn visit_standard_arguments(&mut self, invocation: &mut Macro, operands: usize) {
        let Ok(mut arguments) =
            Punctuated::<Expr, Token![,]>::parse_terminated.parse2(invocation.tokens.clone())
        else {
            return;
        };

        // Assertions take one or two operands before an optional format string.
        // Keep literal strings and their implicit captures untouched.
        for argument in arguments.iter_mut().take(operands) {
            self.visit_expr_mut(argument);
        }
        if matches!(arguments.iter().nth(operands), Some(Expr::Lit(lit)) if matches!(lit.lit, Lit::Str(_)))
        {
            for argument in arguments.iter_mut().skip(operands + 1) {
                self.visit_expr_mut(argument);
            }
        } else if operands == 0 {
            return;
        }
        invocation.tokens = arguments.into_token_stream();
    }
}

impl VisitMut for AwaitTransformer {
    fn visit_expr_mut(&mut self, expr: &mut Expr) {
        // First, visit children
        visit_mut::visit_expr_mut(self, expr);

        // Then, check if we need to add .await
        match expr {
            Expr::MethodCall(call)
                if storage_calls::disk_receiver(&call.receiver, &self.storage_handles) =>
            {
                if storage_calls::async_name(&call.method).is_some() {
                    self.await_storage(expr);
                }
            }
            // Handle method calls: object.method()
            Expr::MethodCall(method_call) => {
                if self.should_await_method(&method_call.method) {
                    self.wrap_resolve(expr);
                }
            }
            // Handle function calls: function()
            Expr::Call(call) => {
                if let Some(method) = storage_calls::facade_method(call) {
                    if method == "configure_s3_disk" {
                        self.await_storage(expr);
                    }
                    return;
                }
                let matched = if let Expr::Path(path) = &*call.func {
                    path.path
                        .segments
                        .last()
                        .map(|seg| self.should_await_method(&seg.ident))
                        .unwrap_or(false)
                } else {
                    false
                };
                if matched {
                    self.wrap_resolve(expr);
                }
            }
            _ => {}
        }
    }

    fn visit_expr_await_mut(&mut self, awaited: &mut ExprAwait) {
        self.needs_async |= !self.inside_async_expr;
        self.visit_await_operand(&mut awaited.base);
    }

    fn visit_expr_async_mut(&mut self, expr: &mut ExprAsync) {
        let enclosing_scope = std::mem::replace(&mut self.inside_async_expr, true);
        self.visit_block_mut(&mut expr.block);
        self.inside_async_expr = enclosing_scope;
    }

    fn visit_expr_closure_mut(&mut self, expr: &mut ExprClosure) {
        if expr.asyncness.is_some() || matches!(*expr.body, Expr::Async(_)) {
            let enclosing_scope = std::mem::replace(&mut self.inside_async_expr, true);
            self.with_storage_scope(|visitor| {
                for pattern in &mut expr.inputs {
                    storage_calls::shadow_bindings(&mut visitor.storage_handles, pattern);
                }
                visitor.visit_expr_mut(&mut expr.body);
            });
            self.inside_async_expr = enclosing_scope;
        }
    }

    fn visit_block_mut(&mut self, block: &mut Block) {
        self.with_storage_scope(|visitor| visit_mut::visit_block_mut(visitor, block));
    }

    fn visit_local_mut(&mut self, local: &mut Local) {
        let creates_disk = local
            .init
            .as_ref()
            .is_some_and(|init| storage_calls::creates_disk(&init.expr));
        // The previous binding is still visible in this binding's initializer.
        visit_mut::visit_local_mut(self, local);
        storage_calls::shadow_bindings(&mut self.storage_handles, &mut local.pat);
        if creates_disk {
            if let Some(binding) = storage_calls::disk_binding(&local.pat) {
                self.storage_handles.insert(binding.clone());
            }
        }
    }

    fn visit_expr_if_mut(&mut self, expr: &mut ExprIf) {
        self.with_storage_scope(|visitor| {
            visitor.visit_expr_mut(&mut expr.cond);
            visitor.visit_block_mut(&mut expr.then_branch);
        });
        if let Some((_, else_branch)) = &mut expr.else_branch {
            self.visit_expr_mut(else_branch);
        }
    }

    fn visit_expr_while_mut(&mut self, expr: &mut ExprWhile) {
        self.with_storage_scope(|visitor| visit_mut::visit_expr_while_mut(visitor, expr));
    }

    fn visit_expr_let_mut(&mut self, expr: &mut ExprLet) {
        self.visit_expr_mut(&mut expr.expr);
        storage_calls::shadow_bindings(&mut self.storage_handles, &mut expr.pat);
    }

    fn visit_expr_for_loop_mut(&mut self, expr: &mut ExprForLoop) {
        self.visit_expr_mut(&mut expr.expr);
        self.with_storage_scope(|visitor| {
            storage_calls::shadow_bindings(&mut visitor.storage_handles, &mut expr.pat);
            visitor.visit_block_mut(&mut expr.body);
        });
    }

    fn visit_arm_mut(&mut self, arm: &mut Arm) {
        self.with_storage_scope(|visitor| {
            storage_calls::shadow_bindings(&mut visitor.storage_handles, &mut arm.pat);
            visit_mut::visit_arm_mut(visitor, arm);
        });
    }

    // Local items and compile-time expressions keep their own evaluation rules.
    fn visit_item_mut(&mut self, _: &mut Item) {}
    fn visit_expr_const_mut(&mut self, _: &mut ExprConst) {}
    fn visit_pat_mut(&mut self, _: &mut Pat) {}
    fn visit_type_mut(&mut self, _: &mut Type) {}

    fn visit_expr_repeat_mut(&mut self, expr: &mut ExprRepeat) {
        self.visit_expr_mut(&mut expr.expr);
    }

    fn visit_macro_mut(&mut self, invocation: &mut Macro) {
        let path = &invocation.path;
        let is_serde_json = match path.segments.len() {
            2 => path.segments[0].ident == "serde_json" && path.segments[1].ident == "json",
            4 => {
                path.segments[0].ident == "rf"
                    && path.segments[1].ident == "prelude"
                    && path.segments[2].ident == "serde_json"
                    && path.segments[3].ident == "json"
            }
            _ => false,
        };
        if is_serde_json {
            crate::json_arguments::visit(invocation, self);
            return;
        }
        if path.segments.len() == 1 || (path.segments.len() == 2 && path.segments[0].ident == "std")
        {
            let last = &path.segments.last().unwrap().ident;
            let operands = match last.to_string().as_str() {
                "format" => Some(0),
                "assert" => Some(1),
                "assert_eq" | "assert_ne" => Some(2),
                _ => None,
            };
            if let Some(operands) = operands {
                self.visit_standard_arguments(invocation, operands);
                return;
            }
        }
        let mut segments = invocation.path.segments.iter();
        let Some(first) = segments.next() else { return };
        let name = match segments.next_back() {
            None => &first.ident,
            Some(last)
                if matches!(
                    first.ident.to_string().as_str(),
                    "rf" | "rf_macros" | "rustforge"
                ) =>
            {
                &last.ident
            }
            Some(_) => return,
        };
        if matches!(
            name.to_string().as_str(),
            "validate" | "create" | "find" | "update" | "delete"
        ) {
            // The framework macro itself emits an await. Keep its tokens intact.
            self.needs_async |= !self.inside_async_expr;
        }
    }

    fn visit_expr_method_call_mut(&mut self, method_call: &mut ExprMethodCall) {
        // This also runs for operands of an explicit `.await`; the caller of
        // that visitor decides whether to add a new await.
        if storage_calls::disk_receiver(&method_call.receiver, &self.storage_handles) {
            if let Some(name) = storage_calls::async_name(&method_call.method) {
                method_call.method = Ident::new(name, method_call.method.span());
            }
        }
        // Visit the receiver first
        self.visit_expr_mut(&mut method_call.receiver);

        // Visit the arguments
        for arg in &mut method_call.args {
            self.visit_expr_mut(arg);
        }

        // Don't transform the method call itself here, as it's handled in visit_expr_mut
    }

    fn visit_expr_call_mut(&mut self, call: &mut ExprCall) {
        // Visit the function
        self.visit_expr_mut(&mut call.func);

        // Visit the arguments
        for arg in &mut call.args {
            self.visit_expr_mut(arg);
        }
    }
}

impl Default for AwaitTransformer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse_quote;

    #[test]
    fn test_transform_method_call() {
        let mut transformer = AwaitTransformer::new();
        let mut expr: Expr = parse_quote! { user.save() };

        transformer.transform_expr(&mut expr);

        // Should be transformed to user.save().await
        assert!(matches!(expr, Expr::Await(_)));
    }

    #[test]
    fn test_transform_static_call() {
        let mut transformer = AwaitTransformer::new();
        let mut expr: Expr = parse_quote! { User::find(1) };

        transformer.transform_expr(&mut expr);

        // Should be transformed to User::find(1).await
        assert!(matches!(expr, Expr::Await(_)));
    }

    #[test]
    fn test_no_transform_non_async() {
        let mut transformer = AwaitTransformer::new();
        let mut expr: Expr = parse_quote! { user.name() };

        transformer.transform_expr(&mut expr);

        // Should NOT be transformed
        assert!(matches!(expr, Expr::MethodCall(_)));
    }

    #[test]
    fn test_nested_calls() {
        let mut transformer = AwaitTransformer::new();
        let mut expr: Expr = parse_quote! { User::find(1).update(data) };

        transformer.transform_expr(&mut expr);

        // Both should be awaited
        assert!(matches!(expr, Expr::Await(_)));
    }
}
