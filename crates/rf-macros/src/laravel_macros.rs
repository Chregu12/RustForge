//! High-priority Laravel-style macros for RustForge framework
//!
//! This module implements:
//! - routes! macro - Solves German keyboard || problem with clean routing syntax
//! - resource! macro - RESTful resource routing
//! - migration! macro - Database migration DSL
//! - model! macro - Enhanced model with relationships
//! - request! macro - Form validation

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{
    parse::{Parse, ParseStream},
    parse_macro_input, Expr, Ident, LitStr, Token,
};

// =============================================================================
// ROUTES! MACRO - HIGHEST PRIORITY (solves || keyboard problem)
// =============================================================================

/// Implements the routes! macro for Laravel-style routing
///
/// This macro solves the German keyboard || problem by providing clean syntax
/// without pipes.
///
/// # Example
///
/// ```rust,ignore
/// routes! {
///     get "/posts" => post_controller::index,
///     post "/posts" => post_controller::store,
///
///     middleware ["auth"] {
///         get "/profile" => profile_controller::show,
///         put "/profile" => profile_controller::update,
///     }
///
///     prefix "/api/v1" {
///         get "/users" => api::users::index,
///         post "/users" => api::users::store,
///     }
/// }
/// ```
pub fn routes_impl(input: TokenStream) -> TokenStream {
    let routes_input = parse_macro_input!(input as RoutesInput);

    let route_codes: Vec<TokenStream2> = routes_input
        .routes
        .iter()
        .map(|r| generate_route_code(r, "", &[]))
        .collect();

    let expanded = quote! {
        {
            #(#route_codes)*
        }
    };

    TokenStream::from(expanded)
}

struct RoutesInput {
    routes: Vec<RouteDefinition>,
}

enum RouteDefinition {
    Route {
        method: Ident,
        path: LitStr,
        handler: syn::Path,
    },
    Middleware {
        middlewares: Vec<Expr>,
        nested: Vec<RouteDefinition>,
    },
    Prefix {
        prefix: LitStr,
        nested: Vec<RouteDefinition>,
    },
}

impl Parse for RoutesInput {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut routes = Vec::new();

        while !input.is_empty() {
            routes.push(parse_route_item(input)?);

            if input.peek(Token![,]) {
                input.parse::<Token![,]>()?;
            }
        }

        Ok(RoutesInput { routes })
    }
}

fn parse_route_item(input: ParseStream) -> syn::Result<RouteDefinition> {
    // Check for middleware or prefix block
    if input.peek(Ident) {
        let fork = input.fork();
        if let Ok(ident) = fork.parse::<Ident>() {
            let ident_str = ident.to_string();

            if ident_str == "middleware" {
                input.parse::<Ident>()?; // consume "middleware"

                let middlewares_content;
                syn::bracketed!(middlewares_content in input);
                let list = syn::punctuated::Punctuated::<Expr, Token![,]>::parse_terminated(
                    &middlewares_content,
                )?;
                if list.is_empty() {
                    return Err(middlewares_content.error("expected a middleware function"));
                }
                let middlewares = list
                    .into_iter()
                    .map(|expr| match &expr {
                        Expr::Lit(syn::ExprLit {
                            lit: syn::Lit::Str(name),
                            ..
                        }) => {
                            if name.value() == "auth" {
                                Ok(syn::parse_quote!(rf_auth::require_auth))
                            } else {
                                Err(syn::Error::new_spanned(
                                    name,
                                    "unknown middleware label, pass a middleware function",
                                ))
                            }
                        }
                        _ => Ok(expr),
                    })
                    .collect::<syn::Result<Vec<_>>>()?;

                let nested_content;
                syn::braced!(nested_content in input);
                let mut nested = Vec::new();
                while !nested_content.is_empty() {
                    nested.push(parse_route_item(&nested_content)?);
                    if nested_content.peek(Token![,]) {
                        nested_content.parse::<Token![,]>()?;
                    }
                }

                return Ok(RouteDefinition::Middleware {
                    middlewares,
                    nested,
                });
            } else if ident_str == "prefix" {
                input.parse::<Ident>()?; // consume "prefix"
                let prefix: LitStr = input.parse()?;

                let nested_content;
                syn::braced!(nested_content in input);
                let mut nested = Vec::new();
                while !nested_content.is_empty() {
                    nested.push(parse_route_item(&nested_content)?);
                    if nested_content.peek(Token![,]) {
                        nested_content.parse::<Token![,]>()?;
                    }
                }

                return Ok(RouteDefinition::Prefix { prefix, nested });
            }
        }
    }

    // Parse regular route: method "path" => handler
    let method: Ident = input.parse()?;
    if !matches!(
        method.to_string().as_str(),
        "get" | "post" | "put" | "delete" | "patch" | "head" | "options" | "any"
    ) {
        return Err(syn::Error::new_spanned(method, "unknown HTTP method"));
    }
    let path: LitStr = input.parse()?;
    input.parse::<Token![=>]>()?;
    let handler: syn::Path = input.parse()?;

    Ok(RouteDefinition::Route {
        method,
        path,
        handler,
    })
}

fn join_route_path(prefix: &str, path: &str) -> String {
    let prefix = prefix.trim_end_matches('/');
    let child = path.trim_start_matches('/');
    if !prefix.is_empty() && child.is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix}/{child}")
    }
}

fn generate_route_code(
    route: &RouteDefinition,
    prefix: &str,
    middlewares: &[Ident],
) -> TokenStream2 {
    match route {
        RouteDefinition::Route {
            method,
            path,
            handler,
        } => {
            let full_path = join_route_path(prefix, &path.value());
            quote! {
                let _: rf_routing::facade::route::RegisteredRoute =
                    rf_routing::RouteFacade::#method(#full_path, #handler)
                        #(.middleware(#middlewares.clone()))*;
            }
        }
        RouteDefinition::Middleware {
            middlewares: mw,
            nested,
        } => {
            // Construct each guard once for the group. A guard can capture
            // application state and appear on more than one child route.
            let names: Vec<_> = (middlewares.len()..middlewares.len() + mw.len())
                .map(|i| {
                    quote::format_ident!("__rf_guard_{}", i, span = proc_macro2::Span::mixed_site())
                })
                .collect();
            let mut combined = middlewares.to_vec();
            combined.extend_from_slice(&names);
            let children = nested
                .iter()
                .map(|r| generate_route_code(r, prefix, &combined));
            quote! {{
                #(let #names = (#mw).clone();)*
                #(#children)*
            }}
        }
        RouteDefinition::Prefix {
            prefix: pfx,
            nested,
        } => {
            let new_prefix = if prefix.is_empty() {
                pfx.value()
            } else {
                format!("{}{}", prefix, pfx.value())
            };

            let nested_code: Vec<TokenStream2> = nested
                .iter()
                .map(|r| generate_route_code(r, &new_prefix, middlewares))
                .collect();

            quote! {
                #(#nested_code)*
            }
        }
    }
}

#[cfg(test)]
mod route_tests {
    use super::*;

    #[test]
    fn reject_invalid_methods_and_unknown_guards() {
        for input in [
            r#"psot "/posts" => store"#,
            r#"middleware ["aut"] { get "/me" => me }"#,
            r#"middleware [] { get "/me" => me }"#,
        ] {
            assert!(syn::parse_str::<RoutesInput>(input).is_err(), "{input}");
        }
    }

    #[test]
    fn group_prefix_has_one_separator() {
        assert_eq!(join_route_path("", "/"), "/");
        assert_eq!(join_route_path("/api/", "/posts"), "/api/posts");
        assert_eq!(join_route_path("/api", "posts"), "/api/posts");
        assert_eq!(join_route_path("/api", "/"), "/api");
    }
}

// =============================================================================
// RESOURCE! MACRO
// =============================================================================

/// Implements the resource! macro for RESTful resource routing
///
/// # Example
///
/// ```rust,ignore
/// resource!(posts, PostController);
/// resource!(users, UserController, only: [index, show]);
/// resource!(comments, CommentController, except: [destroy]);
/// ```
pub fn resource_impl(input: TokenStream) -> TokenStream {
    let resource = parse_macro_input!(input as ResourceInput);

    let name_str = resource.name.to_string();
    let controller = &resource.controller;

    // Standard RESTful routes
    let all_routes = vec![
        ("index", "get", format!("/{}", name_str)),
        ("create", "get", format!("/{}/create", name_str)),
        ("store", "post", format!("/{}", name_str)),
        ("show", "get", format!("/{}/{{id}}", name_str)),
        ("edit", "get", format!("/{}/{{id}}/edit", name_str)),
        ("update", "put", format!("/{}/{{id}}", name_str)),
        ("destroy", "delete", format!("/{}/{{id}}", name_str)),
    ];

    let routes_to_generate: Vec<_> = match &resource.filter {
        Some(ResourceFilter::Only(methods)) => {
            let method_names: Vec<String> = methods.iter().map(|m| m.to_string()).collect();
            all_routes
                .into_iter()
                .filter(|(name, _, _)| method_names.contains(&name.to_string()))
                .collect()
        }
        Some(ResourceFilter::Except(methods)) => {
            let method_names: Vec<String> = methods.iter().map(|m| m.to_string()).collect();
            all_routes
                .into_iter()
                .filter(|(name, _, _)| !method_names.contains(&name.to_string()))
                .collect()
        }
        None => all_routes,
    };

    let route_calls: Vec<TokenStream2> = routes_to_generate
        .iter()
        .map(|(method_name, http_method, path)| {
            let method_ident = Ident::new(method_name, proc_macro2::Span::call_site());
            let route_fn = match *http_method {
                "get" => quote! { rf_route_facade::Route::get },
                "post" => quote! { rf_route_facade::Route::post },
                "put" => quote! { rf_route_facade::Route::put },
                "delete" => quote! { rf_route_facade::Route::delete },
                _ => quote! { rf_route_facade::Route::get },
            };

            quote! {
                #route_fn(#path, #controller::#method_ident);
            }
        })
        .collect();

    let expanded = quote! {
        {
            #(#route_calls)*
        }
    };

    TokenStream::from(expanded)
}

struct ResourceInput {
    name: Ident,
    controller: syn::Path,
    filter: Option<ResourceFilter>,
}

enum ResourceFilter {
    Only(Vec<Ident>),
    Except(Vec<Ident>),
}

impl Parse for ResourceInput {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let name: Ident = input.parse()?;
        input.parse::<Token![,]>()?;
        let controller: syn::Path = input.parse()?;

        let filter = if input.peek(Token![,]) {
            input.parse::<Token![,]>()?;
            let filter_type: Ident = input.parse()?;
            input.parse::<Token![:]>()?;

            let content;
            syn::bracketed!(content in input);
            let methods = content.parse_terminated(Ident::parse, Token![,])?;
            let methods_vec: Vec<Ident> = methods.into_iter().collect();

            match filter_type.to_string().as_str() {
                "only" => Some(ResourceFilter::Only(methods_vec)),
                "except" => Some(ResourceFilter::Except(methods_vec)),
                _ => {
                    return Err(syn::Error::new(
                        filter_type.span(),
                        "Expected 'only' or 'except'",
                    ))
                }
            }
        } else {
            None
        };

        Ok(ResourceInput {
            name,
            controller,
            filter,
        })
    }
}

// =============================================================================
// MIGRATION! MACRO
// =============================================================================

/// Build a reversible table creation or a named upgrade.
pub fn migration_impl(input: TokenStream) -> TokenStream {
    let MigrationInput {
        table,
        upgrade,
        columns,
    } = parse_macro_input!(input as MigrationInput);
    let table = table.to_string();
    let orm: syn::Path = match crate::helpers::facade_path() {
        Some(root) => syn::parse_quote!(#root::__macro_support::rf_orm),
        None => syn::parse_quote!(::rf_orm),
    };
    let definitions = columns.iter().map(|column| &column.definition);
    let define = quote!(|table| { #(#definitions;)* });
    if let Some(name) = upgrade {
        let name = name.to_string();
        let names = columns.iter().flat_map(|column| &column.names);
        quote! {
            #orm::migrations::add_columns_migration(#name, #table, &[#(#names),*], #define)
        }
        .into()
    } else {
        quote! {
            #orm::migrations::create_table_migration(#table, #define)
        }
        .into()
    }
}

struct MigrationInput {
    table: Ident,
    upgrade: Option<Ident>,
    columns: Vec<MigrationColumn>,
}

struct MigrationColumn {
    definition: TokenStream2,
    names: Vec<String>,
    can_add: bool,
}

impl Parse for MigrationInput {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let operation: Ident = input.parse()?;
        let table = input.parse()?;
        let upgrade = match operation.to_string().as_str() {
            "create_table" => None,
            "add_columns" => {
                input.parse::<Token![as]>()?;
                Some(input.parse()?)
            }
            _ => {
                return Err(syn::Error::new_spanned(
                    operation,
                    "expected create_table or add_columns",
                ))
            }
        };
        let content;
        syn::braced!(content in input);
        let columns = content.parse_terminated(parse_column, Token![,])?;
        if columns.is_empty() {
            return Err(content.error("expected at least one column"));
        }
        let mut seen = std::collections::HashSet::new();
        for column in &columns {
            if upgrade.is_some() && !column.can_add {
                return Err(syn::Error::new_spanned(
                    &column.definition,
                    "add_columns requires nullable or a default and does not accept primary or unique",
                ));
            }
            for name in &column.names {
                if !seen.insert(name.to_ascii_lowercase()) {
                    return Err(syn::Error::new_spanned(
                        &column.definition,
                        format!("duplicate column {name}"),
                    ));
                }
            }
        }
        Ok(Self {
            table,
            upgrade,
            columns: columns.into_iter().collect(),
        })
    }
}

fn parse_column(input: ParseStream) -> syn::Result<MigrationColumn> {
    let name: Ident = input.parse()?;
    if name == "timestamps" && !input.peek(Token![:]) {
        return Ok(MigrationColumn {
            definition: quote!(table.timestamps()),
            names: vec!["created_at".into(), "updated_at".into()],
            can_add: true,
        });
    }
    input.parse::<Token![:]>()?;
    let kind: Ident = input.parse()?;
    let column = name.to_string();
    let mut call = match kind.to_string().as_str() {
        "primary" if name == "id" => {
            return Ok(MigrationColumn {
                definition: quote!(table.id()),
                names: vec![column],
                can_add: false,
            })
        }
        "primary" => {
            return Err(syn::Error::new_spanned(
                name,
                "use id: primary for an auto-incrementing key",
            ))
        }
        "string" => quote!(table.string(#column)),
        "text" => quote!(table.text(#column)),
        "integer" | "i32" => quote!(table.integer(#column)),
        "i64" => quote!(table.big_integer(#column)),
        "bool" | "boolean" => quote!(table.boolean(#column)),
        _ => {
            return Err(syn::Error::new_spanned(
                kind,
                "unsupported migration column type",
            ))
        }
    };
    let mut nullable = false;
    let mut unique = false;
    while input.peek(Ident) {
        let modifier: Ident = input.parse()?;
        match modifier.to_string().as_str() {
            "unique" => unique = true,
            "nullable" => nullable = true,
            _ => {
                return Err(syn::Error::new_spanned(
                    modifier,
                    "expected unique or nullable",
                ))
            }
        }
        call = quote!(#call.#modifier());
    }
    let has_default = input.peek(Token![=]);
    if has_default {
        input.parse::<Token![=]>()?;
        // Blueprint::default expects a SQL expression. Only accept typed
        // literals in this DSL and quote strings as SQL string literals.
        let value = match kind.to_string().as_str() {
            "bool" | "boolean" => input.parse::<syn::LitBool>()?.value.to_string(),
            "integer" | "i32" => input
                .parse::<syn::LitInt>()?
                .base10_parse::<i32>()?
                .to_string(),
            "i64" => input
                .parse::<syn::LitInt>()?
                .base10_parse::<i64>()?
                .to_string(),
            _ => {
                let literal: LitStr = input.parse()?;
                format!("'{}'", literal.value().replace('\'', "''"))
            }
        };
        call = quote!(#call.default(#value));
    }
    Ok(MigrationColumn {
        definition: call,
        names: vec![column],
        can_add: (nullable || has_default) && !unique,
    })
}

#[cfg(test)]
mod migration_tests {
    use super::*;

    #[test]
    fn reject_unknown_operations_types_and_modifiers() {
        for source in [
            "drop_table posts {}",
            "create_table posts {}",
            "create_table posts { timestamps, created_at: string }",
            "add_columns posts { note: text nullable }",
            "add_columns posts as extend_posts { note: text }",
            "add_columns posts as extend_posts { note: text nullable unique }",
            "add_columns posts as extend_posts { id: primary }",
            "add_columns posts as extend_posts { visits: i32 = 0, visits: i32 = 0 }",
            "create_table posts { uid: primary }",
            "create_table posts { name: strng }",
            "create_table posts { name: string unqiue }",
            "create_table posts { live: bool = 3 }",
            "create_table posts { views: integer = 2147483648 }",
        ] {
            assert!(
                syn::parse_str::<MigrationInput>(source).is_err(),
                "{source}"
            );
        }
    }
}

// =============================================================================
// MODEL! MACRO WITH RELATIONSHIPS
// =============================================================================

/// Implements the model! macro with relationships
///
/// # Example
///
/// ```rust,ignore
/// model! {
///     Post => "posts" {
///         id: i32 primary,
///         user_id: i32,
///         title: String,
///         content: String,
///         published: bool = false,
///         timestamps,
///
///         belongs_to User via user_id,
///         has_many Comment,
///     }
/// }
/// ```
pub fn model_impl(input: TokenStream) -> TokenStream {
    let model = parse_macro_input!(input as ModelInput);

    let name = &model.name;
    let table = &model.table;

    let field_defs: Vec<TokenStream2> = model
        .fields
        .iter()
        .map(|f| {
            let field_name = &f.name;
            let field_type = &f.field_type;
            quote! {
                pub #field_name: #field_type
            }
        })
        .collect();

    let relationship_methods: Vec<TokenStream2> = model
        .relationships
        .iter()
        .map(|rel| match rel {
            Relationship::BelongsTo {
                model: rel_model,
                foreign_key,
            } => {
                let method_name = Ident::new(
                    &rel_model.to_string().to_lowercase(),
                    proc_macro2::Span::call_site(),
                );
                quote! {
                    pub async fn #method_name(&self) -> Result<#rel_model, Box<dyn std::error::Error>> {
                        #rel_model::find(self.#foreign_key).await
                    }
                }
            }
            Relationship::HasMany { model: rel_model } => {
                let method_name = Ident::new(
                    &format!("{}s", rel_model.to_string().to_lowercase()),
                    proc_macro2::Span::call_site(),
                );
                let foreign_key = Ident::new(
                    &format!("{}_id", name.to_string().to_lowercase()),
                    proc_macro2::Span::call_site(),
                );
                quote! {
                    pub async fn #method_name(&self) -> Result<Vec<#rel_model>, Box<dyn std::error::Error>> {
                        #rel_model::r#where(stringify!(#foreign_key), &self.id).get().await
                    }
                }
            }
        })
        .collect();

    let expanded = quote! {
        #[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
        pub struct #name {
            #(#field_defs,)*
        }

        impl #name {
            pub fn table_name() -> &'static str {
                #table
            }

            #(#relationship_methods)*
        }
    };

    TokenStream::from(expanded)
}

struct ModelInput {
    name: Ident,
    table: LitStr,
    fields: Vec<ModelField>,
    relationships: Vec<Relationship>,
}

struct ModelField {
    name: Ident,
    field_type: syn::Type,
}

enum Relationship {
    BelongsTo { model: Ident, foreign_key: Ident },
    HasMany { model: Ident },
}

impl Parse for ModelInput {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let name: Ident = input.parse()?;
        input.parse::<Token![=>]>()?;
        let table: LitStr = input.parse()?;

        let content;
        syn::braced!(content in input);

        let mut fields = Vec::new();
        let mut relationships = Vec::new();

        while !content.is_empty() {
            let first: Ident = content.fork().parse()?;
            let first_str = first.to_string();

            if first_str == "belongs_to" {
                content.parse::<Ident>()?; // consume "belongs_to"
                let model: Ident = content.parse()?;
                content.parse::<Ident>()?; // "via"
                let foreign_key: Ident = content.parse()?;
                relationships.push(Relationship::BelongsTo { model, foreign_key });
            } else if first_str == "has_many" {
                content.parse::<Ident>()?; // consume "has_many"
                let model: Ident = content.parse()?;
                relationships.push(Relationship::HasMany { model });
            } else if first_str == "timestamps" {
                content.parse::<Ident>()?; // consume "timestamps"
                fields.push(ModelField {
                    name: Ident::new("created_at", proc_macro2::Span::call_site()),
                    field_type: syn::parse_quote!(Option<jiff::Timestamp>),
                });
                fields.push(ModelField {
                    name: Ident::new("updated_at", proc_macro2::Span::call_site()),
                    field_type: syn::parse_quote!(Option<jiff::Timestamp>),
                });
            } else {
                // Parse field: name: Type
                let field_name: Ident = content.parse()?;
                content.parse::<Token![:]>()?;
                let field_type: syn::Type = content.parse()?;

                // Skip "primary" modifier if present
                if content.peek(Ident) {
                    let _ = content.parse::<Ident>();
                }

                // Skip default value if present
                if content.peek(Token![=]) {
                    content.parse::<Token![=]>()?;
                    let _: Expr = content.parse()?;
                }

                fields.push(ModelField {
                    name: field_name,
                    field_type,
                });
            }

            if content.peek(Token![,]) {
                content.parse::<Token![,]>()?;
            }
        }

        Ok(ModelInput {
            name,
            table,
            fields,
            relationships,
        })
    }
}

// =============================================================================
// REQUEST! MACRO FOR VALIDATION
// =============================================================================

/// Implements the request! macro for form validation
///
/// # Example
///
/// ```rust,ignore
/// request! {
///     CreateUser {
///         email: email,
///         name: length(3, 50),
///         password: length(8) + uppercase + number,
///         age: range(18, 120) | optional,
///     }
/// }
/// ```
pub fn request_impl(input: TokenStream) -> TokenStream {
    let request = parse_macro_input!(input as RequestInput);

    let name = &request.name;

    let field_defs: Vec<TokenStream2> = request
        .fields
        .iter()
        .map(|f| {
            let field_name = &f.name;
            let is_optional = f
                .validations
                .iter()
                .any(|v| matches!(v, ValidationRule::Optional));

            if is_optional {
                quote! {
                    pub #field_name: Option<String>
                }
            } else {
                quote! {
                    pub #field_name: String
                }
            }
        })
        .collect();

    let validation_code: Vec<TokenStream2> = request
        .fields
        .iter()
        .map(|f| {
            let field_name = &f.name;
            let field_str = field_name.to_string();

            let rules: Vec<TokenStream2> = f
                .validations
                .iter()
                .filter_map(|rule| match rule {
                    ValidationRule::Email => Some(quote! {
                        {
                            use rf_validation::ext_validator::ValidateEmail as _;
                            if !__value.validate_email() {
                                errors.push(format!("{} must be a valid email", #field_str));
                            }
                        }
                    }),
                    ValidationRule::Length { min, max } => {
                        if let Some(min_val) = min {
                            if let Some(max_val) = max {
                                Some(quote! {
                                    let len = __value.chars().count();
                                    if !(#min_val..=#max_val).contains(&len) {
                                        errors.push(format!("{} must be between {} and {} characters", #field_str, #min_val, #max_val));
                                    }
                                })
                            } else {
                                Some(quote! {
                                    if __value.chars().count() < #min_val {
                                        errors.push(format!("{} must be at least {} characters", #field_str, #min_val));
                                    }
                                })
                            }
                        } else {
                            None
                        }
                    }
                    ValidationRule::Range { min, max } => Some(quote! {
                        if !__value.parse::<i32>().is_ok_and(|val| (#min..=#max).contains(&val)) {
                            errors.push(format!("{} must be between {} and {}", #field_str, #min, #max));
                        }
                    }),
                    ValidationRule::Uppercase => Some(quote! {
                        if !__value.chars().any(|c| c.is_uppercase()) {
                            errors.push(format!("{} must contain at least one uppercase letter", #field_str));
                        }
                    }),
                    ValidationRule::Number => Some(quote! {
                        if !__value.chars().any(|c| c.is_numeric()) {
                            errors.push(format!("{} must contain at least one number", #field_str));
                        }
                    }),
                    ValidationRule::Optional => None,
                })
                .collect();

            if rules.is_empty() {
                return quote! {};
            }
            if f.validations.iter().any(|v| matches!(v, ValidationRule::Optional)) {
                quote! {
                    if let Some(__value) = &self.#field_name {
                        #(#rules)*
                    }
                }
            } else {
                quote! {
                    {
                        let __value = &self.#field_name;
                        #(#rules)*
                    }
                }
            }
        })
        .collect();

    let expanded = quote! {
        #[derive(Clone, serde::Serialize, serde::Deserialize)]
        pub struct #name {
            #(#field_defs,)*
        }

        impl ::std::fmt::Debug for #name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.debug_struct(stringify!(#name)).finish_non_exhaustive()
            }
        }

        impl #name {
            pub fn validate(&self) -> Result<(), Vec<String>> {
                let mut errors = Vec::new();
                #(#validation_code)*
                if errors.is_empty() {
                    Ok(())
                } else {
                    Err(errors)
                }
            }
        }
    };

    TokenStream::from(expanded)
}

struct RequestInput {
    name: Ident,
    fields: Vec<RequestField>,
}

struct RequestField {
    name: Ident,
    validations: Vec<ValidationRule>,
}

enum ValidationRule {
    Email,
    Length {
        min: Option<usize>,
        max: Option<usize>,
    },
    Range {
        min: i32,
        max: i32,
    },
    Uppercase,
    Number,
    Optional,
}

impl Parse for RequestInput {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let name: Ident = input.parse()?;

        let content;
        syn::braced!(content in input);

        let mut fields = Vec::new();

        while !content.is_empty() {
            let field_name: Ident = content.parse()?;
            content.parse::<Token![:]>()?;

            let mut validations = Vec::new();

            // Parse validation rules separated by +
            loop {
                let rule_name: Ident = content.parse()?;
                let rule_str = rule_name.to_string();

                let rule = match rule_str.as_str() {
                    "email" => ValidationRule::Email,
                    "uppercase" => ValidationRule::Uppercase,
                    "number" => ValidationRule::Number,
                    "optional" => ValidationRule::Optional,
                    "length" => {
                        let args_content;
                        syn::parenthesized!(args_content in content);
                        let first: syn::LitInt = args_content.parse()?;
                        let min = Some(first.base10_parse()?);
                        let max = if args_content.peek(Token![,]) {
                            args_content.parse::<Token![,]>()?;
                            let second: syn::LitInt = args_content.parse()?;
                            Some(second.base10_parse()?)
                        } else {
                            None
                        };
                        if !args_content.is_empty() || min.zip(max).is_some_and(|(lo, hi)| lo > hi)
                        {
                            return Err(args_content.error(
                                "Expected length(min) or length(min, max) with ordered bounds",
                            ));
                        }
                        ValidationRule::Length { min, max }
                    }
                    "range" => {
                        let args_content;
                        syn::parenthesized!(args_content in content);
                        let min_lit: syn::LitInt = args_content.parse()?;
                        args_content.parse::<Token![,]>()?;
                        let max_lit: syn::LitInt = args_content.parse()?;
                        let min = min_lit.base10_parse()?;
                        let max = max_lit.base10_parse()?;
                        if min > max || !args_content.is_empty() {
                            return Err(
                                args_content.error("Expected range(min, max) with ordered bounds")
                            );
                        }
                        ValidationRule::Range { min, max }
                    }
                    _ => {
                        return Err(syn::Error::new(
                            rule_name.span(),
                            "Unknown request validation rule",
                        ))
                    }
                };

                validations.push(rule);

                // Check for + (more rules) or | (optional)
                if content.peek(Token![+]) {
                    content.parse::<Token![+]>()?;
                    continue;
                } else if content.peek(Token![|]) {
                    content.parse::<Token![|]>()?;
                    let opt: Ident = content.parse()?;
                    if opt != "optional" {
                        return Err(syn::Error::new(opt.span(), "Expected optional"));
                    }
                    validations.push(ValidationRule::Optional);
                    break;
                } else {
                    break;
                }
            }

            fields.push(RequestField {
                name: field_name,
                validations,
            });

            if !content.is_empty() {
                content.parse::<Token![,]>()?;
            }
        }

        Ok(RequestInput { name, fields })
    }
}
