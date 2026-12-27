//! Laravel-style helper macros
//!
//! Provides familiar Laravel helper functions and macros:
//!
//! ```rust,ignore
//! // Collection helper
//! let collection = collect![1, 2, 3, 4, 5];
//! let doubled = collection.map(|x| x * 2);
//!
//! // Config helper
//! let db_host = config!("database.host");
//!
//! // Environment helper
//! let app_env = env!("APP_ENV", "production");
//!
//! // Route helper
//! let url = route!("users.show", id = 123);
//!
//! // Response helpers
//! return response!(json: data);
//! return response!(redirect: "/home");
//! ```

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{
    parse::{Parse, ParseStream},
    parse_macro_input,
    punctuated::Punctuated,
    Expr, Ident, LitStr, Token,
};

/// Parse collect! arguments: collect![1, 2, 3]
struct CollectArgs {
    items: Punctuated<Expr, Token![,]>,
}

impl Parse for CollectArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let items = Punctuated::parse_terminated(input)?;
        Ok(CollectArgs { items })
    }
}

/// Implements the collect! macro for creating Laravel-style collections
pub fn collect_impl(input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(input as CollectArgs);
    let items = args.items.iter();
    let (collection, _) = facade_paths("Collection", syn::parse_quote!(rf_collections::Collection));

    let expanded = quote! {
        {
            let items = vec![#(#items),*];
            #collection::new(items)
        }
    };

    TokenStream::from(expanded)
}

/// Parse config! arguments: config!("key") or config!("key", default)
struct ConfigArgs {
    key: LitStr,
    default: Option<Expr>,
}

impl Parse for ConfigArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let key: LitStr = input.parse()?;
        let default = if input.peek(Token![,]) {
            input.parse::<Token![,]>()?;
            Some(input.parse()?)
        } else {
            None
        };
        Ok(ConfigArgs { key, default })
    }
}

/// Implements the config! macro for accessing configuration values
pub fn config_impl(input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(input as ConfigArgs);
    let (config, _) = facade_paths("Config", syn::parse_quote!(rf_config::Config));
    let key = &args.key;

    let expanded = if let Some(default) = args.default {
        quote! {
            #config::get(#key).unwrap_or_else(|| ::core::convert::Into::into(#default))
        }
    } else {
        quote! {
            #config::get(#key)
        }
    };

    TokenStream::from(expanded)
}

/// Parse env_helper! arguments: env_helper!("KEY") or env_helper!("KEY", "default")
struct EnvArgs {
    key: LitStr,
    default: Option<LitStr>,
}

impl Parse for EnvArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let key: LitStr = input.parse()?;
        let default = if input.peek(Token![,]) {
            input.parse::<Token![,]>()?;
            Some(input.parse()?)
        } else {
            None
        };
        Ok(EnvArgs { key, default })
    }
}

/// Implements the env_helper! macro for environment variables
pub fn env_helper_impl(input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(input as EnvArgs);
    let key = &args.key;

    let expanded = if let Some(default) = args.default {
        quote! {
            std::env::var(#key).unwrap_or_else(|_| #default.to_string())
        }
    } else {
        quote! {
            std::env::var(#key).ok()
        }
    };

    TokenStream::from(expanded)
}

/// Parse route! arguments: route!("name") or route!("name", param = value)
struct RouteArgs {
    name: LitStr,
    params: Vec<(Ident, Expr)>,
}

impl Parse for RouteArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let name: LitStr = input.parse()?;
        let mut params = Vec::new();

        while input.peek(Token![,]) {
            input.parse::<Token![,]>()?;
            if input.is_empty() {
                break;
            }
            let param_name: Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            let param_value: Expr = input.parse()?;
            params.push((param_name, param_value));
        }

        Ok(RouteArgs { name, params })
    }
}

/// Implements the route! macro for generating named route URLs
pub fn route_impl(input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(input as RouteArgs);
    let name = &args.name;
    let params = args.params.iter().map(|(key, value)| {
        let key = key.to_string();
        quote!((#key.to_owned(), ::std::string::ToString::to_string(&(#value))))
    });
    let (route, _) = facade_paths("Route", syn::parse_quote!(rf_route_facade::Route));
    quote! {
        #route::registry().url(#name, &::std::collections::HashMap::from([#(#params),*]))
            .filter(|path| !path.contains(['{', '}']))
    }
    .into()
}

/// Parse response! arguments
enum ResponseType {
    Json(Expr),
    Text(Expr),
    Redirect(Expr),
    View(LitStr, Option<Expr>),
    Status(Expr),
    Download(Expr),
    File(Expr),
}

struct ResponseArgs {
    response_type: ResponseType,
}

impl Parse for ResponseArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let type_name: Ident = input.parse()?;
        input.parse::<Token![:]>()?;

        let response_type = match type_name.to_string().as_str() {
            "json" => ResponseType::Json(input.parse()?),
            "text" => ResponseType::Text(input.parse()?),
            "redirect" => ResponseType::Redirect(input.parse()?),
            "view" => {
                let name: LitStr = input.parse()?;
                let data = if input.peek(Token![,]) {
                    input.parse::<Token![,]>()?;
                    Some(input.parse()?)
                } else {
                    None
                };
                ResponseType::View(name, data)
            }
            "status" => ResponseType::Status(input.parse()?),
            "download" => ResponseType::Download(input.parse()?),
            "file" => ResponseType::File(input.parse()?),
            other => return Err(syn::Error::new(
                type_name.span(),
                format!("Unknown response type: {}. Use json, text, redirect, view, status, download, or file", other)
            )),
        };

        Ok(ResponseArgs { response_type })
    }
}

/// Implements the response! macro for creating various response types
pub fn response_impl(input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(input as ResponseArgs);
    let (response, json) = facade_paths("Response", syn::parse_quote!(rf_response::Response));
    match args.response_type {
        ResponseType::Json(data) => quote!(#response::json(&(#data))),
        ResponseType::Text(text) => quote!(#response::text(#text)),
        ResponseType::Redirect(url) => {
            if let Some(path) = facade_path() {
                // External locations are permitted for explicit literals only,
                // the same rule as the redirect! helper.
                if matches!(&url, Expr::Lit(lit) if matches!(lit.lit, syn::Lit::Str(_))) {
                    quote!(#path::__macro_support::literal_redirect(#url))
                } else {
                    quote!(#path::__macro_support::local_redirect(#url))
                }
            } else {
                quote!(#response::redirect(#url))
            }
        }
        ResponseType::View(name, data) => {
            let data = data.unwrap_or_else(|| syn::parse_quote!(#json::json!({})));
            quote!(#response::view(#name, #data))
        }
        ResponseType::Status(code) => quote!(#response::status(#code)),
        ResponseType::Download(path) => match facade_path() {
            Some(root) => quote!(#root::web::download(#path)),
            None => quote!(rf_response::download(#path)),
        },
        ResponseType::File(path) => quote!(#response::file(#path)),
    }
    .into()
}

/// Parse abort! arguments: abort!(404) or abort!(404, "Not found")
struct AbortArgs {
    code: Expr,
    message: Option<Expr>,
}

impl Parse for AbortArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let code: Expr = input.parse()?;
        let message = if input.peek(Token![,]) {
            input.parse::<Token![,]>()?;
            Some(input.parse()?)
        } else {
            None
        };
        Ok(AbortArgs { code, message })
    }
}

/// Implements the abort! macro for HTTP error responses
pub fn abort_impl(input: TokenStream) -> TokenStream {
    let AbortArgs { code, message } = parse_macro_input!(input as AbortArgs);
    let (response, _) = facade_paths("Response", syn::parse_quote!(rf_response::Response));
    if let Some(message) = message {
        quote!(return #response::status(#code).text(#message)).into()
    } else {
        quote!(return #response::status(#code)).into()
    }
}

/// Parse dd! (dump and die) arguments
struct DdArgs {
    values: Punctuated<Expr, Token![,]>,
}

impl Parse for DdArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let values = Punctuated::parse_terminated(input)?;
        Ok(DdArgs { values })
    }
}

/// Implements the dd! macro (dump and die) for debugging
pub fn dd_impl(input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(input as DdArgs);
    let _values = args.values.iter();

    let debug_stmts: Vec<TokenStream2> = args
        .values
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let v_str = quote!(#v).to_string();
            quote! {
                eprintln!("[{}] {} = {:#?}", #i, #v_str, #v);
            }
        })
        .collect();

    let expanded = quote! {
        {
            eprintln!("=== DD (Dump & Die) ===");
            #(#debug_stmts)*
            eprintln!("=======================");
            std::process::exit(1);
        }
    };

    TokenStream::from(expanded)
}

/// Implements the dump! macro for debugging without stopping
pub fn dump_impl(input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(input as DdArgs);

    let debug_stmts: Vec<TokenStream2> = args
        .values
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let v_str = quote!(#v).to_string();
            quote! {
                eprintln!("[{}] {} = {:#?}", #i, #v_str, #v);
            }
        })
        .collect();

    let expanded = quote! {
        {
            eprintln!("=== DUMP ===");
            #(#debug_stmts)*
            eprintln!("============");
        }
    };

    TokenStream::from(expanded)
}

/// Parse old! arguments for form data: old!("field") or old!("field", "default")
struct OldArgs {
    field: LitStr,
    default: Option<Expr>,
}

impl Parse for OldArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let field: LitStr = input.parse()?;
        let default = if input.peek(Token![,]) {
            input.parse::<Token![,]>()?;
            Some(input.parse()?)
        } else {
            None
        };
        Ok(OldArgs { field, default })
    }
}

/// Implements the old! macro for retrieving old form input
pub fn old_impl(input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(input as OldArgs);
    let field = &args.field;

    let expanded = if let Some(default) = args.default {
        quote! {
            rf_session::Session::get_old(#field).unwrap_or_else(|| #default.to_string())
        }
    } else {
        quote! {
            rf_session::Session::get_old(#field).unwrap_or_default()
        }
    };

    TokenStream::from(expanded)
}

/// Implements the asset! macro for asset URLs
pub fn asset_impl(input: TokenStream) -> TokenStream {
    let path = parse_macro_input!(input as LitStr);

    let expanded = quote! {
        format!("/assets/{}", #path.trim_start_matches('/'))
    };

    TokenStream::from(expanded)
}

/// Implements the url! macro for full URLs
pub fn url_impl(input: TokenStream) -> TokenStream {
    let path = parse_macro_input!(input as LitStr);

    let expanded = quote! {
        rf_config::Config::get("app.url")
            .map(|base: String| format!("{}/{}", base.trim_end_matches('/'), #path.trim_start_matches('/')))
            .unwrap_or_else(|| format!("/{}", #path.trim_start_matches('/')))
    };

    TokenStream::from(expanded)
}

// =============================================================================
// Additional Laravel Helper Macros
// =============================================================================

/// Implements the now! macro for current datetime
///
/// ```rust,ignore
/// let current = now!();                    // Current datetime
/// let formatted = now!("%Y-%m-%d");        // Formatted string
/// let with_tz = now!("America/New_York")?; // Named time zone
/// ```
pub fn now_impl(input: TokenStream) -> TokenStream {
    let expanded = if input.is_empty() {
        quote! {
            jiff::Timestamp::now()
        }
    } else {
        let format = parse_macro_input!(input as LitStr);
        let format_str = format.value();

        // Check if it's a timezone or format string
        if format_str.contains('%') {
            quote! {
                jiff::Timestamp::now().strftime(#format).to_string()
            }
        } else {
            // A named zone is fallible. Never fall back to UTC on a typo.
            quote! {
                jiff::Timestamp::now().in_tz(#format)
            }
        }
    };

    TokenStream::from(expanded)
}

/// Implements the bcrypt! macro for password hashing
///
/// ```rust,ignore
/// let hashed = bcrypt!(password);           // Hash with default cost
/// let hashed = bcrypt!(password, 12);       // Hash with custom cost
/// let valid = bcrypt!(verify: password, hash);  // Verify password
/// ```
pub fn bcrypt_impl(input: TokenStream) -> TokenStream {
    let input2: TokenStream2 = input.clone().into();

    // Check for verify: prefix
    let input_str = input2.to_string();
    if input_str.starts_with("verify") {
        // Parse verify: password, hash
        struct VerifyArgs {
            _verify: Ident,
            _colon: Token![:],
            password: Expr,
            _comma: Token![,],
            hash: Expr,
        }

        impl Parse for VerifyArgs {
            fn parse(input: ParseStream) -> syn::Result<Self> {
                Ok(VerifyArgs {
                    _verify: input.parse()?,
                    _colon: input.parse()?,
                    password: input.parse()?,
                    _comma: input.parse()?,
                    hash: input.parse()?,
                })
            }
        }

        let args = parse_macro_input!(input as VerifyArgs);
        let password = &args.password;
        let hash = &args.hash;

        let expanded = quote! {
            bcrypt::verify(#password, #hash).unwrap_or(false)
        };
        return TokenStream::from(expanded);
    }

    // Parse: bcrypt!(password) or bcrypt!(password, cost)
    struct HashArgs {
        password: Expr,
        cost: Option<(Token![,], Expr)>,
    }

    impl Parse for HashArgs {
        fn parse(input: ParseStream) -> syn::Result<Self> {
            let password = input.parse()?;
            let cost = if input.peek(Token![,]) {
                Some((input.parse()?, input.parse()?))
            } else {
                None
            };
            Ok(HashArgs { password, cost })
        }
    }

    let args = parse_macro_input!(input as HashArgs);
    let password = &args.password;

    let expanded = if let Some((_, cost)) = args.cost {
        quote! {
            bcrypt::hash(#password, #cost).expect("Failed to hash password")
        }
    } else {
        quote! {
            bcrypt::hash(#password, bcrypt::DEFAULT_COST).expect("Failed to hash password")
        }
    };

    TokenStream::from(expanded)
}

pub(crate) fn facade_path() -> Option<syn::Path> {
    for package in ["rf", "rf-full"] {
        match proc_macro_crate::crate_name(package) {
            Ok(proc_macro_crate::FoundCrate::Itself) => {
                return Some(if package == "rf" {
                    syn::parse_quote!(::rf)
                } else {
                    syn::parse_quote!(::rf_full)
                });
            }
            Ok(proc_macro_crate::FoundCrate::Name(name)) => {
                let name = Ident::new(&name, proc_macro2::Span::call_site());
                return Some(syn::parse_quote!(::#name));
            }
            Err(_) => continue,
        }
    }
    None
}

/// Resolve a public facade and the matching JSON re-export together. Applications
/// may rename either umbrella. Direct rf-macros users retain the legacy paths.
fn facade_paths(item: &str, fallback: syn::Path) -> (syn::Path, syn::Path) {
    match facade_path() {
        Some(path) => {
            let item = Ident::new(item, proc_macro2::Span::call_site());
            (
                syn::parse_quote!(#path::#item),
                syn::parse_quote!(#path::__macro_support::serde_json),
            )
        }
        None => (fallback, syn::parse_quote!(serde_json)),
    }
}

/// Implements the back! macro for redirect back
///
/// ```rust,ignore
/// return back!();                    // Redirect to previous URL
/// return back!("/fallback");         // With fallback URL
/// return back!().with("message", "Success!");  // With flash data
/// ```
pub fn back_impl(input: TokenStream) -> TokenStream {
    let fallback = if input.is_empty() {
        LitStr::new("/", proc_macro2::Span::call_site())
    } else {
        parse_macro_input!(input as LitStr)
    };
    let expanded = if let Some(facade) = facade_path() {
        quote!(#facade::__macro_support::back_redirect(#fallback))
    } else {
        quote!(rf_response::Response::back_or(#fallback))
    };

    TokenStream::from(expanded)
}

/// Implements the view! macro for rendering views
///
/// ```rust,ignore
/// return view!("welcome");                    // Simple view
/// return view!("users.index", users);         // View with data
/// return view!("posts.show", post);           // Serialize the supplied data
/// ```
pub fn view_impl(input: TokenStream) -> TokenStream {
    struct ViewArgs {
        name: LitStr,
        data: Option<Expr>,
    }

    impl Parse for ViewArgs {
        fn parse(input: ParseStream) -> syn::Result<Self> {
            let name: LitStr = input.parse()?;
            let data = if input.peek(Token![,]) {
                input.parse::<Token![,]>()?;
                Some(input.parse()?)
            } else {
                None
            };
            Ok(ViewArgs { name, data })
        }
    }

    let ViewArgs { name, data } = parse_macro_input!(input as ViewArgs);
    let (response, json) = facade_paths("Response", syn::parse_quote!(rf_response::Response));
    let data = data.unwrap_or_else(|| syn::parse_quote!(#json::json!({})));
    quote!(#response::view(#name, #data)).into()
}

/// Implements the redirect! macro for redirects
///
/// ```rust,ignore
/// return redirect!("/home");
/// return redirect!("/users/{}", user_id);
/// return redirect!(route: "users.show", id = 1);
/// ```
pub fn redirect_impl(input: TokenStream) -> TokenStream {
    struct RedirectArgs {
        target: RedirectTarget,
    }

    enum RedirectTarget {
        Url(LitStr),
        Formatted(LitStr, Punctuated<Expr, Token![,]>),
        Route(LitStr, Vec<(Ident, Expr)>),
    }

    impl Parse for RedirectArgs {
        fn parse(input: ParseStream) -> syn::Result<Self> {
            // Check for route: prefix
            if input.peek(Ident) {
                let lookahead: Ident = input.fork().parse()?;
                if lookahead == "route" {
                    input.parse::<Ident>()?; // consume "route"
                    input.parse::<Token![:]>()?;
                    let name: LitStr = input.parse()?;
                    let mut params = Vec::new();
                    while input.peek(Token![,]) {
                        input.parse::<Token![,]>()?;
                        if input.is_empty() {
                            break;
                        }
                        let param_name: Ident = input.parse()?;
                        input.parse::<Token![=]>()?;
                        let param_value: Expr = input.parse()?;
                        params.push((param_name, param_value));
                    }
                    return Ok(RedirectArgs {
                        target: RedirectTarget::Route(name, params),
                    });
                }
            }

            let url: LitStr = input.parse()?;

            // Check for format arguments
            if input.peek(Token![,]) {
                input.parse::<Token![,]>()?;
                let args = Punctuated::parse_terminated(input)?;
                let target = if args.is_empty() {
                    RedirectTarget::Url(url)
                } else {
                    RedirectTarget::Formatted(url, args)
                };
                Ok(RedirectArgs { target })
            } else {
                Ok(RedirectArgs {
                    target: RedirectTarget::Url(url),
                })
            }
        }
    }

    let args = parse_macro_input!(input as RedirectArgs);

    let facade = facade_path();
    let expanded = match args.target {
        RedirectTarget::Url(url) => match &facade {
            Some(facade) => quote!(#facade::__macro_support::literal_redirect(#url)),
            None => quote!(rf_response::Response::redirect(#url)),
        },
        RedirectTarget::Formatted(format_str, args) => {
            let target = quote!(::std::format!(#format_str, #args));
            match &facade {
                Some(facade) => quote!(#facade::__macro_support::local_redirect(#target)),
                None => quote!(rf_response::Response::redirect(#target)),
            }
        }
        RedirectTarget::Route(name, params) => {
            let params = params.iter().map(|(key, value)| {
                let key = key.to_string();
                quote!((#key, ::std::string::ToString::to_string(&(#value))))
            });
            match &facade {
                Some(facade) => {
                    quote!(#facade::__macro_support::named_redirect(#name, &[#(#params),*]))
                }
                None => quote!({
                    let params: ::std::collections::HashMap<_, _> =
                        ::std::iter::IntoIterator::into_iter([#(#params),*])
                            .map(|(key, value): (&str, ::std::string::String)| (key.to_owned(), value))
                            .collect();
                    rf_route_facade::Route::registry().url(#name, &params)
                        .map(rf_response::Response::redirect)
                }),
            }
        }
    };

    TokenStream::from(expanded)
}

/// Implements the session! macro for session access
///
/// ```rust,ignore
/// let value = session!("key");             // Get value
/// session!(set: "key", value)?;            // Serialize and store
/// session!(forget: "key");                 // Remove value
/// session!(flash: "message", "Success!")?; // Serialize and flash
/// ```
pub fn session_impl(input: TokenStream) -> TokenStream {
    struct SessionArgs {
        action: SessionAction,
    }

    enum SessionAction {
        Get(LitStr, Option<Expr>),
        Set(LitStr, Expr),
        Forget(LitStr),
        Flash(LitStr, Expr),
        Has(LitStr),
        All,
        Flush,
    }

    impl Parse for SessionArgs {
        fn parse(input: ParseStream) -> syn::Result<Self> {
            // Check for action prefix
            if input.peek(Ident) {
                let lookahead: Ident = input.fork().parse()?;
                let action_str = lookahead.to_string();

                match action_str.as_str() {
                    "set" => {
                        input.parse::<Ident>()?;
                        input.parse::<Token![:]>()?;
                        let key: LitStr = input.parse()?;
                        input.parse::<Token![,]>()?;
                        let value: Expr = input.parse()?;
                        return Ok(SessionArgs {
                            action: SessionAction::Set(key, value),
                        });
                    }
                    "forget" => {
                        input.parse::<Ident>()?;
                        input.parse::<Token![:]>()?;
                        let key: LitStr = input.parse()?;
                        return Ok(SessionArgs {
                            action: SessionAction::Forget(key),
                        });
                    }
                    "flash" => {
                        input.parse::<Ident>()?;
                        input.parse::<Token![:]>()?;
                        let key: LitStr = input.parse()?;
                        input.parse::<Token![,]>()?;
                        let value: Expr = input.parse()?;
                        return Ok(SessionArgs {
                            action: SessionAction::Flash(key, value),
                        });
                    }
                    "has" => {
                        input.parse::<Ident>()?;
                        input.parse::<Token![:]>()?;
                        let key: LitStr = input.parse()?;
                        return Ok(SessionArgs {
                            action: SessionAction::Has(key),
                        });
                    }
                    "all" => {
                        input.parse::<Ident>()?;
                        return Ok(SessionArgs {
                            action: SessionAction::All,
                        });
                    }
                    "flush" => {
                        input.parse::<Ident>()?;
                        return Ok(SessionArgs {
                            action: SessionAction::Flush,
                        });
                    }
                    _ => {}
                }
            }

            // Default: get with optional default
            let key: LitStr = input.parse()?;
            let default = if input.peek(Token![,]) {
                input.parse::<Token![,]>()?;
                Some(input.parse()?)
            } else {
                None
            };
            Ok(SessionArgs {
                action: SessionAction::Get(key, default),
            })
        }
    }

    let args = parse_macro_input!(input as SessionArgs);

    let (session, json) = match facade_path() {
        Some(facade) => (
            quote!(#facade::__macro_support::Session),
            quote!(#facade::__macro_support::serde_json),
        ),
        None => (quote!(rf_web::SessionFacade), quote!(serde_json)),
    };

    let expanded = match args.action {
        SessionAction::Get(key, Some(default)) => {
            quote!(#session::get(#key).unwrap_or_else(|| ::core::convert::Into::into(#default)))
        }
        SessionAction::Get(key, None) => quote!(#session::get(#key)),
        SessionAction::Set(key, value) => {
            quote!(#json::to_value(#value).map(|value| #session::put(#key, value)))
        }
        SessionAction::Flash(key, value) => {
            quote!(#json::to_value(#value).map(|value| #session::flash(#key, value)))
        }
        SessionAction::Forget(key) => quote!(#session::forget(#key)),
        SessionAction::Has(key) => quote!(#session::has(#key)),
        SessionAction::All => quote!(#session::all()),
        SessionAction::Flush => quote!(#session::flush()),
    };

    TokenStream::from(expanded)
}

/// Implements the auth! macro for authentication helpers
///
/// ```rust,ignore
/// let user = auth!();              // Get current user
/// let id = auth!(id);              // Get user ID
/// if auth!(check) { ... }          // Check if logged in
/// if auth!(guest) { ... }          // Check if guest
/// auth!(login: user);              // Log in user
/// auth!(logout);                   // Log out
/// ```
pub fn auth_impl(input: TokenStream) -> TokenStream {
    struct AuthArgs {
        action: Ident,
        argument: Option<Expr>,
    }
    impl Parse for AuthArgs {
        fn parse(input: ParseStream) -> syn::Result<Self> {
            let action: Ident = input.parse()?;
            let argument = if action == "login" || action == "attempt" {
                input.parse::<Token![:]>()?;
                Some(input.parse()?)
            } else {
                None
            };
            Ok(Self { action, argument })
        }
    }
    let (auth, json) = facade_paths("Auth", syn::parse_quote!(rf_auth_facade::Auth));
    if input.is_empty() {
        return quote!(#auth::user::<#json::Value>()).into();
    }
    let AuthArgs { action, argument } = parse_macro_input!(input as AuthArgs);
    match action.to_string().as_str() {
        "user" => quote!(#auth::user::<#json::Value>()),
        "id" | "check" | "logout" => quote!(#auth::#action()),
        "guest" => quote!(!#auth::check()),
        "login" | "attempt" => quote!(#auth::#action(#argument)),
        _ => syn::Error::new(
            action.span(),
            "expected user, id, check, guest, login, logout or attempt",
        )
        .into_compile_error(),
    }
    .into()
}

/// Implements the csrf! macro for CSRF token
///
/// ```rust,ignore
/// let token = csrf!();           // Get token
/// csrf!(field);                  // Hidden input field HTML
/// csrf!(meta);                   // Meta tag HTML
/// ```
pub fn csrf_impl(input: TokenStream) -> TokenStream {
    let action = if input.is_empty() {
        Ident::new("token", proc_macro2::Span::call_site())
    } else {
        parse_macro_input!(input as Ident)
    };
    let facade = facade_path();
    match (action.to_string().as_str(), facade) {
        ("token", Some(root)) => quote!(#root::csrf_token()),
        ("field", Some(root)) => quote!(#root::csrf_field()),
        ("meta", Some(root)) => quote!(#root::csrf_meta()),
        ("token", None) => quote!(rf_session::Session::csrf_token()),
        ("field", None) => quote!(::std::format!(
            r#"<input type="hidden" name="_token" value="{}">"#,
            rf_session::Session::csrf_token()
        )),
        ("meta", None) => quote!(::std::format!(
            r#"<meta name="csrf-token" content="{}">"#,
            rf_session::Session::csrf_token()
        )),
        _ => syn::Error::new(action.span(), "expected token, field or meta").into_compile_error(),
    }
    .into()
}

/// An optional `action:` followed by expressions. A path like `keys::current()`
/// is an ordinary key, not an action. Never pass unchecked method names through.
struct KeyedArgs {
    action: Ident,
    operands: Vec<Expr>,
}

impl Parse for KeyedArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let action = if input.peek(Ident) && input.peek2(Token![:]) && !input.peek2(Token![::]) {
            let action = input.parse()?;
            input.parse::<Token![:]>()?;
            action
        } else {
            Ident::new("get", input.span())
        };
        let operands = Punctuated::<Expr, Token![,]>::parse_terminated(input)?
            .into_iter()
            .collect();
        Ok(Self { action, operands })
    }
}

fn borrowed_key(key: &Expr) -> TokenStream2 {
    quote!(::core::convert::AsRef::<str>::as_ref(&(#key)))
}

/// `cache!(key)` returns `CacheResult<Option<T>>`. With a default expression,
/// evaluate it only for a cache miss and preserve backend errors.
pub fn cache_impl(input: TokenStream) -> TokenStream {
    let (cache, _) = facade_paths("Cache", syn::parse_quote!(rf_cache_facade::Cache));
    if syn::parse::<Ident>(input.clone()).is_ok_and(|name| name == "flush") {
        return quote!(#cache::flush()).into();
    }
    let KeyedArgs { action, operands } = parse_macro_input!(input as KeyedArgs);
    let Some((key, rest)) = operands.split_first() else {
        return syn::Error::new(action.span(), "expected cache key")
            .into_compile_error()
            .into();
    };
    let key = borrowed_key(key);
    match (action.to_string().as_str(), rest) {
        ("get", [default]) => quote!(#cache::get(#key).map(|hit| hit.unwrap_or_else(|| #default))),
        ("get" | "forget" | "has" | "pull", [])
        | ("forever" | "remember_forever", [_])
        | ("put" | "remember", [_, _]) => quote!(#cache::#action(#key #(, #rest)*)),
        _ => syn::Error::new(
            action.span(),
            "unknown cache action or wrong number of arguments",
        )
        .into_compile_error(),
    }
    .into()
}

/// Implements the logger! macro for logging
///
/// ```rust,ignore
/// logger!(info: "User logged in");
/// logger!(error: "Failed to connect: {}", error);
/// logger!(debug: user);
/// logger!(warn: "Rate limit exceeded for {}", ip);
/// ```
pub fn logger_impl(input: TokenStream) -> TokenStream {
    struct LogArgs {
        level: Ident,
        message: Expr,
        args: Punctuated<Expr, Token![,]>,
    }

    impl Parse for LogArgs {
        fn parse(input: ParseStream) -> syn::Result<Self> {
            let level: Ident = input.parse()?;
            input.parse::<Token![:]>()?;
            let message: Expr = input.parse()?;

            let args = if input.peek(Token![,]) {
                input.parse::<Token![,]>()?;
                Punctuated::parse_terminated(input)?
            } else {
                Punctuated::new()
            };

            Ok(LogArgs {
                level,
                message,
                args,
            })
        }
    }

    let args = parse_macro_input!(input as LogArgs);
    let level = &args.level;
    let message = &args.message;
    let level_str = level.to_string();

    let log_macro = match level_str.as_str() {
        "info" => quote! { tracing::info! },
        "error" => quote! { tracing::error! },
        "warn" | "warning" => quote! { tracing::warn! },
        "debug" => quote! { tracing::debug! },
        "trace" => quote! { tracing::trace! },
        _ => quote! { tracing::info! },
    };

    let expanded = if args.args.is_empty() {
        quote! {
            #log_macro!(#message)
        }
    } else {
        let extra_args = args.args.iter();
        quote! {
            #log_macro!(#message, #(#extra_args),*)
        }
    };

    TokenStream::from(expanded)
}

fn event_paths() -> (syn::Path, syn::Path) {
    facade_paths("Event", syn::parse_quote!(rf_event_facade::Event))
}

/// Implements the event! macro for dispatching events
///
/// ```rust,ignore
/// event!(UserCreated { user_id: 123 });
/// event!(OrderShipped { order_id: 456 });
/// ```
pub fn event_impl(input: TokenStream) -> TokenStream {
    let event: Expr = parse_macro_input!(input as Expr);

    // Type-keyed synchronous dispatch: `event!(UserCreated { .. })` fires every
    // listener registered for that concrete event type. Returns the listener
    // count. This is the vision's `event(payload)` surface, not the string-keyed
    // `Event::dispatch("name", data)` facade.
    let (bus, _) = event_paths();
    let expanded = quote! { #bus::fire(#event) };

    TokenStream::from(expanded)
}

/// Apply a file operation to the active storage scope. Keys can be owned,
/// borrowed or computed. `disk: name` sets the facade's disk label.
pub fn storage_impl(input: TokenStream) -> TokenStream {
    let (storage, _) = facade_paths("Storage", syn::parse_quote!(rf_storage_facade::Storage));
    let KeyedArgs { action, operands } = parse_macro_input!(input as KeyedArgs);
    let Some((path, rest)) = operands.split_first() else {
        return syn::Error::new(action.span(), "expected storage key")
            .into_compile_error()
            .into();
    };
    let path = borrowed_key(path);
    match (action.to_string().as_str(), rest) {
        ("get" | "get_string" | "exists" | "delete" | "url" | "disk" | "size" | "files_in", []) => {
            quote!(#storage::#action(#path))
        }
        ("put" | "append" | "prepend", [contents]) => quote!(#storage::#action(#path, #contents)),
        ("copy" | "move_file", [destination]) => {
            let destination = borrowed_key(destination);
            quote!(#storage::#action(#path, #destination))
        }
        _ => syn::Error::new(
            action.span(),
            "unknown storage action or wrong number of arguments",
        )
        .into_compile_error(),
    }
    .into()
}

// =============================================================================
// Laravel-style Eloquent Macros (update!, create!, find!, delete!)
// =============================================================================

// An inherent create() (for example a guarded model) must take precedence.
// Import the fallback trait only inside the expansion.
fn model_call(expression: TokenStream2) -> TokenStream {
    if let Some(root) = facade_path() {
        quote!({
            #[allow(unused_imports)]
            use #root::__macro_support::rf_db_facade::Model as _;
            #expression
        })
        .into()
    } else {
        expression.into()
    }
}

fn json_path() -> syn::Path {
    match facade_path() {
        Some(root) => syn::parse_quote!(#root::__macro_support::serde_json),
        None => syn::parse_quote!(serde_json),
    }
}

/// Parse key = value pairs for update/create macros
struct FieldAssignment {
    key: Ident,
    value: Expr,
}

impl Parse for FieldAssignment {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let key: Ident = input.parse()?;
        input.parse::<Token![=]>()?;
        let value: Expr = input.parse()?;
        Ok(FieldAssignment { key, value })
    }
}

/// Parse update! arguments: update!(Model, id, field = value, ...)
struct UpdateArgs {
    model: Ident,
    id: Expr,
    fields: Punctuated<FieldAssignment, Token![,]>,
}

impl Parse for UpdateArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let model: Ident = input.parse()?;
        input.parse::<Token![,]>()?;
        let id: Expr = input.parse()?;
        input.parse::<Token![,]>()?;
        let fields = Punctuated::parse_terminated(input)?;
        Ok(UpdateArgs { model, id, fields })
    }
}

/// Implements the update! macro for Laravel-style updates
///
/// ```rust,ignore
/// // Simple syntax - no json!, no .await needed in macro!
/// update!(User, 1, name = "John", email = "john@example.com");
///
/// // Equivalent to:
/// // User::update_by_id(1, json!({"name": "John", "email": "john@example.com"})).await
/// ```
pub fn update_impl(input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(input as UpdateArgs);
    let model = &args.model;
    let id = &args.id;

    let json = json_path();
    let field_names: Vec<_> = args.fields.iter().map(|f| f.key.to_string()).collect();
    let field_values: Vec<_> = args.fields.iter().map(|f| &f.value).collect();

    let expanded = quote! {
        #model::update_by_id(#id, #json::json!({
            #( #field_names: #field_values ),*
        })).await
    };

    model_call(expanded)
}

/// Parse create! arguments: create!(Model, field = value, ...)
struct CreateArgs {
    model: Ident,
    fields: Punctuated<FieldAssignment, Token![,]>,
}

impl Parse for CreateArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let model: Ident = input.parse()?;
        // Comma is optional: `create!(Post)` (no fields) and
        // `create!(Post, field = val, ...)` are both valid.
        if !input.is_empty() {
            input.parse::<Token![,]>()?;
        }
        let fields = Punctuated::parse_terminated(input)?;
        Ok(CreateArgs { model, fields })
    }
}

/// Implements the create! macro for Laravel-style creation
///
/// ```rust,ignore
/// // Simple syntax - no json!, no .await needed in macro!
/// create!(User, name = "John", email = "john@example.com");
///
/// // Equivalent to:
/// // User::create(json!({"name": "John", "email": "john@example.com"})).await
/// ```
pub fn create_impl(input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(input as CreateArgs);
    let model = &args.model;

    let json = json_path();
    let field_names: Vec<_> = args.fields.iter().map(|f| f.key.to_string()).collect();
    let field_values: Vec<_> = args.fields.iter().map(|f| &f.value).collect();

    let expanded = quote! {
        #model::create(#json::json!({
            #( #field_names: #field_values ),*
        })).await
    };

    model_call(expanded)
}

/// Parse find! arguments: find!(Model, id)
struct FindArgs {
    model: Ident,
    id: Expr,
}

impl Parse for FindArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let model: Ident = input.parse()?;
        input.parse::<Token![,]>()?;
        let id: Expr = input.parse()?;
        Ok(FindArgs { model, id })
    }
}

/// Implements the find! macro for Laravel-style finding
///
/// ```rust,ignore
/// // Simple syntax
/// let user = find!(User, 1);
///
/// // Equivalent to:
/// // User::find(1).await
/// ```
pub fn find_impl(input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(input as FindArgs);
    let model = &args.model;
    let id = &args.id;

    let expanded = quote! {
        #model::find(#id).await
    };

    model_call(expanded)
}

/// Implements the delete! macro for Laravel-style deletion
///
/// ```rust,ignore
/// // Simple syntax
/// delete!(User, 1);
///
/// // Equivalent to:
/// // User::destroy(1).await
/// ```
pub fn delete_impl(input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(input as FindArgs); // Same structure as find
    let model = &args.model;
    let id = &args.id;

    let expanded = quote! {
        #model::destroy(#id).await
    };

    model_call(expanded)
}

// =============================================================================
// MEDIUM PRIORITY Laravel Helper Macros
// =============================================================================

/// Build a single message through the same transport as `Mail::to`.
/// The `queue` flag returns a future. Attachment and template failures
/// short-circuit before the draft is sent or queued.
pub fn mail_impl(input: TokenStream) -> TokenStream {
    #[derive(Default)]
    struct MailArgs {
        to: Option<Expr>,
        from: Option<Expr>,
        subject: Option<Expr>,
        body: Option<Expr>,
        html: Option<Expr>,
        template: Option<Expr>,
        data: Option<Expr>,
        attachments: Vec<Expr>,
        queue: bool,
    }

    impl Parse for MailArgs {
        fn parse(input: ParseStream) -> syn::Result<Self> {
            let mut args = Self::default();
            while !input.is_empty() {
                let key: Ident = input.parse()?;
                let duplicate =
                    || syn::Error::new(key.span(), format!("duplicate mail option '{key}'"));
                if key == "queue" {
                    if args.queue {
                        return Err(duplicate());
                    }
                    args.queue = true;
                } else {
                    input.parse::<Token![=]>()?;
                    let value: Expr = input.parse()?;
                    let previous = match key.to_string().as_str() {
                        "to" => args.to.replace(value),
                        "from" => args.from.replace(value),
                        "subject" => args.subject.replace(value),
                        "body" | "text" => args.body.replace(value),
                        "html" => args.html.replace(value),
                        "template" => args.template.replace(value),
                        "data" => args.data.replace(value),
                        "attach" => {
                            args.attachments.push(value);
                            None
                        }
                        _ => return Err(syn::Error::new(key.span(), "unknown mail option")),
                    };
                    if previous.is_some() {
                        return Err(duplicate());
                    }
                }
                if !input.is_empty() {
                    input.parse::<Token![,]>()?;
                }
            }
            if args.data.is_some() && args.template.is_none() {
                return Err(input.error("data requires a template"));
            }
            if args.html.is_some() && args.template.is_some() {
                return Err(input.error("choose either html or template"));
            }
            Ok(args)
        }
    }

    let args = parse_macro_input!(input as MailArgs);
    let (mail, json) = facade_paths("Mail", syn::parse_quote!(rf_mail_facade::Mail));
    let Some(to) = args.to else {
        return syn::Error::new(
            proc_macro2::Span::call_site(),
            "missing mail recipient (to)",
        )
        .into_compile_error()
        .into();
    };
    let subject = args.subject.unwrap_or_else(|| syn::parse_quote!(""));
    let mut draft = quote!(#mail::to(#to).subject(#subject));
    if let Some(from) = args.from {
        draft = quote!(#draft.from(#from));
    }
    if let Some(text) = args.body {
        draft = quote!(#draft.text(#text));
    }
    if let Some(html) = args.html {
        draft = quote!(#draft.html(#html));
    }
    let fallible = args.template.is_some() || !args.attachments.is_empty();
    if let Some(name) = args.template {
        let name = borrowed_key(&name);
        let data = args
            .data
            .unwrap_or_else(|| syn::parse_quote!(#json::json!({})));
        draft = quote!(#draft.template(#name, #data)?);
    }
    for attachment in args.attachments {
        draft = quote!(#draft.attach(#attachment)?);
    }
    if args.queue {
        quote!(async move { #draft.queue().await }).into()
    } else if fallible {
        quote!((|| { #draft.send() })()).into()
    } else {
        quote!(#draft.send()).into()
    }
}

/// Implements the dispatch! macro for event dispatching
///
/// ```rust,ignore
/// // Dispatch event with named fields
/// dispatch!(user.registered, user_id = 1, email = "john@example.com");
///
/// // Dispatch event struct
/// dispatch!(UserRegistered { user_id: 1, email: "john@example.com".into() });
///
/// // Delayed dispatch
/// dispatch!(delay: 3600, OrderShipped { order_id: 123 });
///
/// // With explicit delay method
/// dispatch!(delay: 3600, OrderShipped { order_id: 123 });
/// ```
pub fn dispatch_impl(input: TokenStream) -> TokenStream {
    struct DispatchArgs {
        delay: Option<Expr>,
        event: DispatchEvent,
    }

    enum DispatchEvent {
        Named(LitStr, Vec<(Ident, Expr)>), // "event.name", [(field, value), ...]
        Struct(Expr),                      // EventStruct { ... }
    }

    impl Parse for DispatchArgs {
        fn parse(input: ParseStream) -> syn::Result<Self> {
            let mut delay = None;

            // Check for delay: prefix
            if input.peek(Ident) {
                let lookahead: Ident = input.fork().parse()?;
                if lookahead == "delay" {
                    input.parse::<Ident>()?; // consume "delay"
                    input.parse::<Token![:]>()?;
                    delay = Some(input.parse()?);
                    input.parse::<Token![,]>()?;
                }
            }

            // Try parsing as named event with dot notation
            if input.peek(LitStr) || (input.peek(Ident) && input.peek2(Token![.])) {
                // Try to parse identifier.identifier as a string-like event name
                let event_name = if input.peek(LitStr) {
                    input.parse::<LitStr>()?
                } else {
                    // Parse ident.ident as event name
                    let first: Ident = input.parse()?;
                    input.parse::<Token![.]>()?;
                    let second: Ident = input.parse()?;
                    let combined = format!("{}.{}", first, second);
                    LitStr::new(&combined, first.span())
                };

                let mut fields = Vec::new();
                while input.peek(Token![,]) {
                    input.parse::<Token![,]>()?;
                    if input.is_empty() {
                        break;
                    }

                    // Check if it's delay field
                    let field_name: Ident = input.parse()?;
                    if field_name == "delay" {
                        input.parse::<Token![=]>()?;
                        delay = Some(input.parse()?);
                        continue;
                    }

                    input.parse::<Token![=]>()?;
                    let field_value: Expr = input.parse()?;
                    fields.push((field_name, field_value));
                }

                return Ok(DispatchArgs {
                    delay,
                    event: DispatchEvent::Named(event_name, fields),
                });
            }

            // Otherwise parse as struct expression
            let event_expr: Expr = input.parse()?;
            Ok(DispatchArgs {
                delay,
                event: DispatchEvent::Struct(event_expr),
            })
        }
    }

    let args = parse_macro_input!(input as DispatchArgs);

    let (bus, json) = event_paths();

    // Two real backends:
    //  * Named events ("user.registered", field = value) route through the
    //    string-keyed facade `Event::dispatch(name, json_payload)`.
    //  * Struct events (`UserRegistered { .. }`) route through the type-keyed
    //    synchronous bus `event(payload)` / `Event::dispatch_later(payload, secs)`.
    let expanded = match args.event {
        DispatchEvent::Named(name, fields) => {
            let field_names: Vec<_> = fields.iter().map(|(k, _)| k.to_string()).collect();
            let field_values: Vec<_> = fields.iter().map(|(_, v)| v).collect();
            let payload = quote! {
                #json::json!({ #( #field_names: #field_values ),* })
            };
            if args.delay.is_some() {
                // The string facade has no delayed variant; a delayed dispatch
                // needs a typed struct event. Fail loudly rather than silently
                // dropping the delay.
                quote! {
                    compile_error!(
                        "dispatch!: delayed dispatch requires a struct event \
                         (e.g. dispatch!(delay: 3600, OrderShipped { .. })), \
                         not a named event"
                    )
                }
            } else {
                quote! {
                    #bus::dispatch(#name, #payload)
                }
            }
        }
        DispatchEvent::Struct(expr) => {
            if let Some(delay_expr) = args.delay {
                quote! {
                    #bus::dispatch_later(#expr, #delay_expr)
                }
            } else {
                quote! {
                    #bus::fire(#expr)
                }
            }
        }
    };

    TokenStream::from(expanded)
}

/// Implements the job! macro for defining background jobs
///
/// ```rust,ignore
/// job! {
///     SendEmail(to: String, subject: String, body: String) {
///         Mail::to(&self.to).subject(&self.subject).body(&self.body).send().await
///     }
///
///     retries = 3,
///     timeout = 300,
/// }
///
/// job! {
///     ProcessVideo(video_id: i64, resolution: String) {
///         let video = Video::find(self.video_id).await?;
///         video.process(&self.resolution).await?;
///         Ok(())
///     }
///
///     queue = "video-processing",
///     retries = 5,
/// }
/// ```
pub fn job_impl(input: TokenStream) -> TokenStream {
    use syn::{Block, Stmt, Type};

    struct JobDefinition {
        name: Ident,
        fields: Punctuated<JobField, Token![,]>,
        body: Block,
        retries: Option<Expr>,
        timeout: Option<Expr>,
        backoff: Option<Expr>,
        queue: Option<Expr>,
    }

    struct JobField {
        name: Ident,
        _colon: Token![:],
        ty: Type,
    }

    impl Parse for JobField {
        fn parse(input: ParseStream) -> syn::Result<Self> {
            Ok(Self {
                name: input.parse()?,
                _colon: input.parse()?,
                ty: input.parse()?,
            })
        }
    }

    impl Parse for JobDefinition {
        fn parse(input: ParseStream) -> syn::Result<Self> {
            let name = input.parse()?;
            let fields;
            syn::parenthesized!(fields in input);
            let mut result = Self {
                name,
                fields: Punctuated::parse_terminated(&fields)?,
                body: input.parse()?,
                retries: None,
                timeout: None,
                backoff: None,
                queue: None,
            };

            while !input.is_empty() {
                if input.peek(Token![,]) {
                    input.parse::<Token![,]>()?;
                    if input.is_empty() {
                        break;
                    }
                }
                let name: Ident = input.parse()?;
                let slot = match name.to_string().as_str() {
                    "retries" => &mut result.retries,
                    "timeout" => &mut result.timeout,
                    "queue" => &mut result.queue,
                    "backoff" => &mut result.backoff,
                    _ => {
                        return Err(syn::Error::new_spanned(
                            name,
                            "expected retries, timeout, backoff, or queue",
                        ))
                    }
                };
                input.parse::<Token![=]>()?;
                if slot.replace(input.parse()?).is_some() {
                    return Err(syn::Error::new_spanned(name, "duplicate job option"));
                }
            }

            Ok(result)
        }
    }

    let mut job = parse_macro_input!(input as JobDefinition);
    if !matches!(job.body.stmts.last(), Some(Stmt::Expr(_, None))) {
        job.body
            .stmts
            .push(syn::parse_quote!(::core::result::Result::Ok(())));
    }
    let (queue, serde) = match facade_path() {
        Some(facade) => (
            quote!(#facade::__macro_support::rf_queue),
            quote!(#facade::__macro_support::serde),
        ),
        None => (quote!(rf_queue), quote!(serde)),
    };
    let serde_path = serde.to_string().replace(' ', "");
    let name = &job.name;
    let body = &job.body;
    let field_names: Vec<_> = job.fields.iter().map(|field| &field.name).collect();
    let field_types: Vec<_> = job.fields.iter().map(|field| &field.ty).collect();

    let retries = job
        .retries
        .map(|value| quote!(fn max_retries(&self) -> u32 { #value }));
    let timeout = job.timeout.map(|value| {
        quote!(
            fn timeout(&self) -> ::std::time::Duration {
                ::std::time::Duration::from_secs(#value)
            }
        )
    });
    let backoff = match job
        .backoff
        .as_ref()
        .map(crate::job_derive::expand_backoff)
        .transpose()
    {
        Ok(backoff) => backoff,
        Err(error) => return error.into_compile_error().into(),
    };
    let queue_name = job
        .queue
        .map(|value| quote!(fn queue(&self) -> &str { #value }));

    quote! {
        #[derive(Debug, Clone, #serde::Serialize, #serde::Deserialize)]
        #[serde(crate = #serde_path)]
        pub struct #name {
            #( pub #field_names: #field_types ),*
        }

        impl #name {
            pub fn new(#( #field_names: #field_types ),*) -> Self {
                Self { #( #field_names ),* }
            }

            pub async fn dispatch(self) -> ::core::result::Result<::std::string::String, #queue::QueueError> {
                #queue::Jobs::enqueue(self, None, ::std::time::Duration::ZERO).await
            }
        }

        #[#queue::async_trait::async_trait]
        impl #queue::Job for #name {
            async fn handle(&self) -> ::core::result::Result<(), #queue::QueueError> {
                let result: ::core::result::Result<(), ::std::boxed::Box<dyn ::std::error::Error + Send + Sync>> =
                    (async #body).await;
                result.map_err(|error| match error.downcast::<#queue::QueueError>() {
                    ::core::result::Result::Ok(error) => *error,
                    ::core::result::Result::Err(error) => #queue::QueueError::JobFailed(error.to_string()),
                })
            }

            fn job_type(&self) -> &'static str { ::core::stringify!(#name) }
            #retries
            #timeout
            #backoff
            #queue_name
        }
    }.into()
}
