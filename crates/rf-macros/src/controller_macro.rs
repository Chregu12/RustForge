//! Controller transformation and declarative RouteFacade registration.

use crate::await_transformer::AwaitTransformer;
use proc_macro::TokenStream;
use proc_macro2::TokenStream as Tokens;
use quote::{format_ident, quote};
use std::collections::HashSet;
use syn::{
    parenthesized,
    parse::{Parse, ParseStream},
    parse_macro_input,
    punctuated::Punctuated,
    visit_mut::VisitMut,
    Attribute, Error, FnArg, Ident, ImplItem, ImplItemFn, ItemImpl, LitStr, Meta, Path, Result,
    Token, Visibility,
};

pub fn controller_impl(attr: TokenStream, item: TokenStream) -> TokenStream {
    let options = parse_macro_input!(attr as ControllerOptions);
    let controller = parse_macro_input!(item as ItemImpl);
    expand(options, controller)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

#[derive(Default)]
struct ControllerOptions {
    prefix: Option<LitStr>,
    name_prefix: Option<LitStr>,
    routing: Option<Path>,
}

impl Parse for ControllerOptions {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let mut options = Self::default();
        while !input.is_empty() {
            let key: Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            let duplicate = match key.to_string().as_str() {
                "prefix" => options.prefix.replace(input.parse()?).is_some(),
                "name_prefix" => options.name_prefix.replace(input.parse()?).is_some(),
                "routing" => options.routing.replace(input.parse()?).is_some(),
                _ => {
                    return Err(Error::new_spanned(
                        key,
                        "unknown controller option; expected prefix, name_prefix, or routing",
                    ));
                }
            };
            if duplicate {
                return Err(Error::new_spanned(key, "duplicate controller option"));
            }
            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }
        if let Some(prefix) = &options.prefix {
            validate_path(prefix)?;
        }
        Ok(options)
    }
}

struct Route {
    method: Ident,
    path: LitStr,
    name: Option<LitStr>,
}

impl Parse for Route {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let verb: Ident = input.parse()?;
        let method = match verb.to_string().as_str() {
            "GET" => "Get",
            "POST" => "Post",
            "PUT" => "Put",
            "PATCH" => "Patch",
            "DELETE" => "Delete",
            "HEAD" => "Head",
            "OPTIONS" => "Options",
            _ => return Err(Error::new_spanned(verb, "unsupported HTTP method")),
        };
        input.parse::<Token![,]>()?;
        let path = input.parse()?;
        validate_path(&path)?;
        let mut name: Option<LitStr> = None;
        while !input.is_empty() {
            input.parse::<Token![,]>()?;
            if input.is_empty() {
                break;
            }
            let option: Ident = input.parse()?;
            if option != "name" || name.is_some() {
                return Err(Error::new_spanned(option, "expected one route name option"));
            }
            input.parse::<Token![=]>()?;
            let value: LitStr = input.parse()?;
            if value.value().trim().is_empty() {
                return Err(Error::new_spanned(value, "route name must not be empty"));
            }
            name = Some(value);
        }
        Ok(Self {
            method: Ident::new(method, verb.span()),
            path,
            name,
        })
    }
}

fn validate_path(path: &LitStr) -> Result<()> {
    let value = path.value();
    if !value.starts_with('/') || value.contains(['?', '#']) {
        return Err(Error::new_spanned(path, "expected an absolute route path"));
    }
    Ok(())
}

struct Middleware {
    name: LitStr,
    scope: Option<Scope>,
}

enum Scope {
    Only(Vec<Ident>),
    Except(Vec<Ident>),
}

impl Parse for Middleware {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let name: LitStr = input.parse()?;
        if name.value().trim().is_empty() {
            return Err(Error::new_spanned(
                name,
                "middleware alias must not be empty",
            ));
        }
        let scope = if input.is_empty() {
            None
        } else {
            input.parse::<Token![,]>()?;
            if input.is_empty() {
                return Ok(Self { name, scope: None });
            }
            let selector: Ident = input.parse()?;
            let args;
            parenthesized!(args in input);
            let actions = Punctuated::<Ident, Token![,]>::parse_terminated(&args)?;
            if actions.is_empty() {
                return Err(Error::new_spanned(selector, "expected at least one action"));
            }
            if input.peek(Token![,]) {
                input.parse::<Token![,]>()?;
            }
            let actions = actions.into_iter().collect();
            match selector.to_string().as_str() {
                "only" => Some(Scope::Only(actions)),
                "except" => Some(Scope::Except(actions)),
                _ => {
                    return Err(Error::new_spanned(
                        selector,
                        "expected only(...) or except(...)",
                    ))
                }
            }
        };
        Ok(Self { name, scope })
    }
}

impl Middleware {
    fn applies_to(&self, action: &Ident) -> bool {
        match &self.scope {
            Some(Scope::Only(actions)) => actions.contains(action),
            Some(Scope::Except(actions)) => !actions.contains(action),
            None => true,
        }
    }
}

fn take_attributes<T: Parse>(attrs: &mut Vec<Attribute>, name: &str) -> Result<Vec<T>> {
    let mut selected = Vec::new();
    for attr in std::mem::take(attrs) {
        if attr.path().is_ident(name) {
            selected.push(attr.parse_args()?);
        } else {
            attrs.push(attr);
        }
    }
    Ok(selected)
}

struct Action {
    method: Ident,
    routes: Vec<Route>,
    middleware: Vec<Middleware>,
    condition: Vec<Tokens>,
    receiver_args: Option<Vec<syn::Type>>,
}

fn expand(options: ControllerOptions, mut controller: ItemImpl) -> Result<Tokens> {
    let global_middleware = take_attributes::<Middleware>(&mut controller.attrs, "middleware")?;
    for attribute in &controller.attrs {
        presence(&attribute.meta)?;
    }
    let mut actions = Vec::new();
    for item in &mut controller.items {
        let ImplItem::Fn(method) = item else {
            continue;
        };
        let routes = take_attributes(&mut method.attrs, "route")?;
        let middleware = take_attributes::<Middleware>(&mut method.attrs, "middleware")?;
        let condition = method
            .attrs
            .iter()
            .map(|attribute| presence(&attribute.meta))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .map(|meta| quote!(#[#meta]))
            .collect();
        if routes.is_empty() {
            if let Some(first) = middleware.first() {
                return Err(Error::new_spanned(
                    &first.name,
                    "method middleware requires a route",
                ));
            }
            process_controller_method(method);
            continue;
        }
        if method.sig.asyncness.is_none() {
            return Err(Error::new_spanned(
                &method.sig.ident,
                "route action must be async",
            ));
        }
        if let Some(middleware) = middleware.iter().find(|item| item.scope.is_some()) {
            return Err(Error::new_spanned(
                &middleware.name,
                "only/except selectors belong on controller middleware",
            ));
        }
        let receiver_args = method
            .sig
            .receiver()
            .map(|receiver| {
                if receiver.reference.is_none()
                    || receiver.mutability.is_some()
                    || receiver.colon_token.is_some()
                {
                    return Err(Error::new_spanned(
                        receiver,
                        "route action receiver must be &self",
                    ));
                }
                Ok(method
                    .sig
                    .inputs
                    .iter()
                    .filter_map(|argument| match argument {
                        FnArg::Typed(argument) => Some((*argument.ty).clone()),
                        FnArg::Receiver(_) => None,
                    })
                    .collect())
            })
            .transpose()?;
        actions.push(Action {
            method: method.sig.ident.clone(),
            routes,
            middleware,
            condition,
            receiver_args,
        });
    }

    if actions.is_empty() {
        if !global_middleware.is_empty()
            || options.prefix.is_some()
            || options.name_prefix.is_some()
            || options.routing.is_some()
        {
            return Err(Error::new_spanned(
                controller.self_ty,
                "controller configuration requires a #[route(...)] action",
            ));
        }
        return Ok(quote!(#controller));
    }
    if controller.trait_.is_some() {
        return Err(Error::new_spanned(
            controller.self_ty,
            "controller routes require an inherent impl",
        ));
    }
    let action_names: HashSet<_> = actions.iter().map(|action| &action.method).collect();
    for middleware in &global_middleware {
        if let Some(Scope::Only(names) | Scope::Except(names)) = &middleware.scope {
            for name in names {
                if !action_names.contains(name) {
                    return Err(Error::new_spanned(
                        name,
                        "middleware selector names an unknown route action",
                    ));
                }
            }
        }
    }

    let routing: Path = options
        .routing
        .unwrap_or_else(|| syn::parse_quote!(::rf_routing));
    let prefix = &options.prefix;
    let name_prefix = &options.name_prefix;
    let needs_instance = actions.iter().any(|action| action.receiver_args.is_some());
    let receiver = needs_instance.then(|| quote!(self: ::std::sync::Arc<Self>));
    let registrations = actions.iter().map(|action| {
        let Action { method, routes, middleware, condition, receiver_args } = action;
        let handler = if let Some(types) = receiver_args {
            let arguments: Vec<_> = (0..types.len()).map(|i| format_ident!("arg{i}")).collect();
            quote! {{
                let controller = ::std::sync::Arc::clone(&self);
                move |#(#arguments: #types),*| {
                    let controller = ::std::sync::Arc::clone(&controller);
                    async move { controller.#method(#(#arguments),*).await }
                }
            }}
        } else {
            quote!(Self::#method)
        };
        let mut aliases = HashSet::new();
        let middleware: Vec<_> = global_middleware
            .iter()
            .filter(|layer| layer.applies_to(method))
            .chain(middleware)
            .map(|layer| &layer.name)
            .filter(|name| aliases.insert(name.value()))
            .collect();
        let declarations = routes.iter().map(|route| {
            let Route { method, path, name } = route;
            let prefix = prefix.as_ref().map(|prefix| quote!(.with_prefix(#prefix)));
            let name = name.as_ref().map(|name| {
                if let Some(name_prefix) = name_prefix {
                    quote!(.name(::std::concat!(#name_prefix, #name)))
                } else {
                    quote!(.name(#name))
                }
            });
            quote! {
                #routing::RouteFacade::match_methods(
                    ::std::vec![#routing::HttpMethod::#method], #path, key.clone()
                )
                #prefix #name
                #(.middleware(#middleware))*
                .register();
            }
        });
        quote! {
            #(#condition)*
            {
                let registry = #routing::RouteFacade::registry();
                let key = ::std::format!("{}@{}", ::std::any::type_name::<Self>(), ::std::stringify!(#method));
                registry.bind(key.clone(), #handler);
                #(#declarations)*
            }
        }
    });
    controller.items.push(syn::parse_quote! {
        /// Bind this controller's typed actions and register its declared routes.
        pub fn register_routes(#receiver) {
            #(#registrations)*
        }
    });
    Ok(quote!(#controller))
}

fn presence(meta: &Meta) -> Result<Option<Tokens>> {
    if meta.path().is_ident("route") || meta.path().is_ident("middleware") {
        return Err(Error::new_spanned(
            meta,
            "declare route or middleware directly; use #[cfg] on the action",
        ));
    }
    if meta.path().is_ident("cfg") {
        return Ok(Some(quote!(#meta)));
    }
    let Meta::List(list) = meta else {
        return Ok(None);
    };
    if !list.path.is_ident("cfg_attr") {
        return Ok(None);
    }
    let args = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?;
    let mut parts = args.iter();
    let Some(predicate) = parts.next() else {
        return Ok(None);
    };
    let inner = parts.map(presence).collect::<Result<Vec<_>>>()?;
    let inner: Vec<_> = inner.into_iter().flatten().collect();
    Ok((!inner.is_empty()).then(|| quote!(cfg_attr(#predicate, #(#inner),*))))
}

fn process_controller_method(method: &mut ImplItemFn) {
    if !matches!(method.vis, Visibility::Public(_)) {
        return;
    }
    if method.sig.asyncness.is_none() {
        method.sig.asyncness = Some(syn::token::Async::default());
    }

    let mut transformer = AwaitTransformer::new();
    for stmt in &mut method.block.stmts {
        if let syn::Stmt::Expr(expr, _) = stmt {
            transformer.visit_expr_mut(expr);
        } else if let syn::Stmt::Local(local) = stmt {
            if let Some(init) = &mut local.init {
                transformer.visit_expr_mut(&mut init.expr);
            }
        }
    }
    if transformer.wrapped {
        let mut stmts = AwaitTransformer::adapter_prelude();
        stmts.append(&mut method.block.stmts);
        method.block.stmts = stmts;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse_quote;

    #[test]
    fn controller_options_are_validated() {
        for (tokens, message) in [
            (quote!(middleware = "auth"), "unknown controller option"),
            (quote!(prefix = "api"), "expected an absolute route path"),
            (
                quote!(prefix = "/api", prefix = "/other"),
                "duplicate controller option",
            ),
        ] {
            assert!(syn::parse2::<ControllerOptions>(tokens)
                .err()
                .unwrap()
                .to_string()
                .contains(message));
        }

        let error = expand(
            parse_quote!(prefix = "/api"),
            parse_quote!(impl Controller { pub fn helper() {} }),
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("requires a #[route(...)] action"));
    }

    #[test]
    fn middleware_selectors_cannot_silently_miss_actions() {
        let error = expand(
            ControllerOptions::default(),
            parse_quote! {
                #[middleware("auth", except(shwo))]
                impl Controller {
                    #[route(GET, "/show")]
                    async fn show() {}
                }
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("unknown route action"));

        let error = expand(
            ControllerOptions::default(),
            parse_quote! {
                impl Controller {
                    #[middleware("auth")]
                    async fn missed() {}
                }
            },
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("method middleware requires a route"));
    }

    #[test]
    fn routes_require_a_supported_async_handler() {
        let error = expand(
            ControllerOptions::default(),
            parse_quote! {
                impl Controller {
                    #[route(GET, "/show")]
                    async fn show(&mut self) {}
                }
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("receiver must be &self"));

        let error = expand(
            ControllerOptions::default(),
            parse_quote! {
                impl Controller {
                    #[route(GET, "/show")]
                    fn show() {}
                }
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("route action must be async"));
    }
}
