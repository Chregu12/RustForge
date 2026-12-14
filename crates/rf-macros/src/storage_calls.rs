use std::collections::HashSet;

use syn::{
    visit_mut::{self, VisitMut},
    Expr, ExprCall, Ident, Pat, PatIdent,
};

const FACADES: &[&[&str]] = &[
    &["Storage"],
    &["rf", "Storage"],
    &["rf", "prelude", "Storage"],
    &["rf", "facades", "Storage"],
    &["rf", "services", "storage", "StorageFacade"],
    &["rf_storage", "StorageFacade"],
];

pub(crate) fn facade_method(call: &ExprCall) -> Option<&Ident> {
    let Expr::Path(callee) = ungroup(&call.func) else {
        return None;
    };
    if callee.qself.is_some() {
        return None;
    }
    let path = &callee.path;
    FACADES
        .iter()
        .any(|facade| {
            path.segments.len() == facade.len() + 1
                && (facade.len() > 1 || path.leading_colon.is_none())
                && path
                    .segments
                    .iter()
                    .zip(*facade)
                    .all(|(segment, name)| segment.ident == *name && segment.arguments.is_empty())
        })
        .then(|| &path.segments.last().unwrap().ident)
}

pub(crate) fn creates_disk(expr: &Expr) -> bool {
    match ungroup(expr) {
        Expr::Call(call) => facade_method(call).is_some_and(|method| method == "disk"),
        Expr::Macro(expr) if expr.mac.path.is_ident("storage") => {
            // Only storage!(disk: "name") returns a disk. The other forms
            // produce synchronous values such as bytes or public URLs.
            expr.mac.parse_body::<syn::FieldValue>().is_ok_and(|field| {
                matches!(field.member, syn::Member::Named(name) if name == "disk")
                    && field.colon_token.is_some()
            })
        }
        _ => false,
    }
}

pub(crate) fn disk_receiver(expr: &Expr, handles: &HashSet<Ident>) -> bool {
    creates_disk(expr)
        || matches!(ungroup(expr), Expr::Path(path)
        if path.qself.is_none() && path.path.get_ident().is_some_and(|ident| handles.contains(ident)))
}

pub(crate) fn async_name(method: &Ident) -> Option<&'static str> {
    match method.to_string().as_str() {
        "check_async" => Some("check_async"),
        "put" | "put_async" => Some("put_async"),
        "get" | "get_async" => Some("get_async"),
        "exists" | "exists_async" => Some("exists_async"),
        "delete" | "delete_async" => Some("delete_async"),
        "size" | "size_async" => Some("size_async"),
        "files" | "files_async" => Some("files_async"),
        "files_in" | "files_in_async" => Some("files_in_async"),
        "temporary_url" | "temporary_url_async" => Some("temporary_url_async"),
        "get_bounded_async" => Some("get_bounded_async"),
        _ => None,
    }
}

fn ungroup(mut expr: &Expr) -> &Expr {
    loop {
        expr = match expr {
            Expr::Paren(paren) => &paren.expr,
            Expr::Group(group) => &group.expr,
            _ => return expr,
        };
    }
}

pub(crate) fn disk_binding(pat: &Pat) -> Option<&Ident> {
    let pat = match pat {
        Pat::Type(typed) => &*typed.pat,
        pat => pat,
    };
    match pat {
        Pat::Ident(binding) if binding.subpat.is_none() => Some(&binding.ident),
        _ => None,
    }
}

pub(crate) fn shadow_bindings(handles: &mut HashSet<Ident>, pattern: &mut Pat) {
    struct Shadow<'a>(&'a mut HashSet<Ident>);

    impl VisitMut for Shadow<'_> {
        fn visit_pat_ident_mut(&mut self, binding: &mut PatIdent) {
            self.0.remove(&binding.ident);
            visit_mut::visit_pat_ident_mut(self, binding);
        }
    }

    Shadow(handles).visit_pat_mut(pattern);
}
