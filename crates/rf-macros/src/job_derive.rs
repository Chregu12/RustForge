//! `#[derive(Job)]` — ergonomic background job definitions.
//!
//! The `rf_queue::Job` trait requires a user body (`handle`) plus a lot of
//! mechanical wiring: `job_type()` (the type name) and the
//! `queue`/`max_retries`/`timeout`/`priority` accessors. A plain `#[derive]`
//! cannot supply the `handle` body, so this derive splits it out: the user
//! writes only `impl JobHandler` (one method, the body that actually matters),
//! and `#[derive(Job)]` generates the entire `Job` impl, delegating `handle`
//! to the `JobHandler` impl.
//!
//! ```ignore
//! #[derive(Serialize, Deserialize, Job)]
//! #[job(queue = "emails", retries = 5, timeout = 120, priority = 3)]
//! struct SendEmail { to: String }
//!
//! #[async_trait]
//! impl JobHandler for SendEmail {
//!     async fn handle(&self) -> Result<(), QueueError> { Ok(()) }
//! }
//! ```
//!
//! expands to a full `#[async_trait] impl rf_queue::Job for SendEmail` whose
//! `job_type()` returns `"SendEmail"`, `queue()` returns `"emails"`, etc., and
//! whose `handle()` calls `<Self as JobHandler>::handle`.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as Tokens;
use quote::quote;
use syn::{
    parse_macro_input, punctuated::Punctuated, DeriveInput, Error, Expr, MetaNameValue, Path,
    Result, Token,
};

pub fn derive_job(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand(input)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

pub(crate) fn expand_backoff(value: &Expr) -> Result<Tokens> {
    let seconds = match value {
        Expr::Array(array) if array.elems.is_empty() => {
            return Err(Error::new_spanned(
                array,
                "job backoff must have at least one delay",
            ));
        }
        Expr::Array(array) => {
            let delays = &array.elems;
            quote! { ::std::vec![#delays] }
        }
        value => quote! { ::std::vec![#value] },
    };
    Ok(quote! {
        fn backoff(&self) -> ::std::vec::Vec<u64> { #seconds }
    })
}

fn expand(input: DeriveInput) -> Result<Tokens> {
    let name = &input.ident;

    // Optional `#[job(..)]` configuration.
    let mut job_type_val: Option<Expr> = None;
    let mut queue_val: Option<Expr> = None;
    let mut retries_val: Option<Expr> = None;
    let mut tries_val: Option<Expr> = None;
    let mut connection_val: Option<Expr> = None;
    let mut max_exceptions_val: Option<Expr> = None;
    let mut count_crashes_val: Option<Expr> = None;
    let mut retry_for_val: Option<Expr> = None;
    let mut unique_id_val: Option<Expr> = None;
    let mut debounce_id_val: Option<Expr> = None;
    let mut unique_for_val: Option<Expr> = None;
    let mut unique_until_processing_val: Option<Expr> = None;
    let mut debounce_for_val: Option<Expr> = None;
    let mut delay_val: Option<Expr> = None;
    let mut message_group_val: Option<Expr> = None;
    let mut delete_missing_val: Option<Expr> = None;
    let mut without_relations_val: Option<Expr> = None;
    let mut fail_on_timeout_val: Option<Expr> = None;
    let mut timeout_val: Option<Expr> = None;
    let mut backoff_val: Option<Expr> = None;
    let mut priority_val: Option<Expr> = None;
    let mut groups_val: Option<Expr> = None;
    let mut runtime_val: Option<Expr> = None;

    for attr in &input.attrs {
        if !attr.path().is_ident("job") {
            continue;
        }
        let nested =
            attr.parse_args_with(Punctuated::<MetaNameValue, Token![,]>::parse_terminated)?;
        for nv in nested {
            let key = nv
                .path
                .get_ident()
                .map(ToString::to_string)
                .unwrap_or_default();
            let slot = match key.as_str() {
                "job_type" | "name" => &mut job_type_val,
                "queue" => &mut queue_val,
                "connection" => &mut connection_val,
                "tries" => &mut tries_val,
                "max_exceptions" => &mut max_exceptions_val,
                "count_crashes_as_exceptions" => &mut count_crashes_val,
                "retry_for" => &mut retry_for_val,
                "unique_id" => &mut unique_id_val,
                "debounce_id" => &mut debounce_id_val,
                "unique_for" => &mut unique_for_val,
                "unique_until_processing" => &mut unique_until_processing_val,
                "debounce_for" => &mut debounce_for_val,
                "delay" => &mut delay_val,
                "message_group" => &mut message_group_val,
                "delete_when_missing_models" => &mut delete_missing_val,
                "without_relations" => &mut without_relations_val,
                "fail_on_timeout" => &mut fail_on_timeout_val,
                "retries" | "max_retries" => &mut retries_val,
                "timeout" => &mut timeout_val,
                "backoff" => &mut backoff_val,
                "priority" => &mut priority_val,
                "groups" => &mut groups_val,
                "runtime" => &mut runtime_val,
                other => {
                    return Err(Error::new_spanned(
                        nv.path,
                        format!(
                            "unknown #[job] option `{other}`; expected one of: \
                             job_type, queue, connection, message_group, retries, tries, max_exceptions, count_crashes_as_exceptions, retry_for, delay, unique_for, unique_id, unique_until_processing, debounce_for, debounce_id, timeout, fail_on_timeout, delete_when_missing_models, without_relations, backoff, priority, groups, runtime"
                        ),
                    ));
                }
            };
            if slot.replace(nv.value).is_some() {
                return Err(Error::new_spanned(nv.path, "duplicate #[job] option"));
            }
        }
    }
    let runtime: Path = match runtime_val {
        Some(Expr::Path(expr)) if expr.qself.is_none() => expr.path,
        Some(expr) => {
            return Err(Error::new_spanned(
                expr,
                "expected a queue runtime module path",
            ))
        }
        None => match crate::helpers::facade_path() {
            Some(root) => syn::parse_quote!(#root::__macro_support::rf_queue),
            None => syn::parse_quote!(::rf_queue),
        },
    };

    // `job_type()` defaults to the struct name; overridable via `#[job(job_type = ..)]`.
    let name_str = name.to_string();
    let job_type_impl = match job_type_val {
        Some(v) => quote! { fn job_type(&self) -> &'static str { #v } },
        None => quote! { fn job_type(&self) -> &'static str { #name_str } },
    };

    let queue_impl = queue_val
        .map(|v| quote! { fn queue(&self) -> &str { #v } })
        .unwrap_or_default();
    let retries_impl = match (retries_val, tries_val) {
        (Some(_), Some(tries)) => {
            return Err(Error::new_spanned(tries, "choose either tries or retries"))
        }
        (Some(retries), None) => quote! { fn max_retries(&self) -> u32 { #retries } },
        (None, Some(tries)) => quote! {
            fn tries(&self) -> Option<u32> { Some(#tries) }
        },
        (None, None) => quote! {},
    };
    let connection_impl = connection_val
        .map(|name| quote! { fn connection(&self) -> Option<&str> { Some(#name) } })
        .unwrap_or_default();
    let max_exceptions_impl = max_exceptions_val
        .map(|limit| quote! { fn max_exceptions(&self) -> Option<u32> { Some(#limit) } })
        .unwrap_or_default();
    let count_crashes_impl = count_crashes_val
        .map(|flag| quote! { fn count_crashes_as_exceptions(&self) -> bool { #flag } })
        .unwrap_or_default();
    let message_group_impl = message_group_val
        .map(|name| quote! { fn message_group(&self) -> Option<&str> { Some(#name) } })
        .unwrap_or_default();
    let retry_for_impl = retry_for_val
        .map(|seconds| {
            quote! {
                fn retry_for(&self) -> Option<::std::time::Duration> {
                    Some(::std::time::Duration::from_secs(#seconds))
                }
            }
        })
        .unwrap_or_default();
    if unique_for_val.is_some() {
        if let Some(debounce) = &debounce_for_val {
            return Err(Error::new_spanned(
                debounce,
                "choose either unique_for or debounce_for",
            ));
        }
    }
    let unique_id_impl = unique_id_val
        .map(|value| quote! { fn unique_id(&self) -> Option<::std::string::String> { Some((#value).to_string()) } })
        .unwrap_or_default();
    let debounce_id_impl = debounce_id_val
        .map(|value| quote! { fn debounce_id(&self) -> Option<::std::string::String> { Some((#value).to_string()) } })
        .unwrap_or_default();
    let unique_impl = unique_for_val
        .map(|seconds| {
            quote! {
                fn unique_for(&self) -> Option<::std::time::Duration> {
                    Some(::std::time::Duration::from_secs(#seconds))
                }
            }
        })
        .unwrap_or_default();
    let unique_until_processing_impl = unique_until_processing_val
        .map(|flag| quote! { fn unique_until_processing(&self) -> bool { #flag } })
        .unwrap_or_default();
    let debounce_impl = debounce_for_val
        .map(|seconds| {
            quote! {
                fn debounce_for(&self) -> Option<::std::time::Duration> {
                    Some(::std::time::Duration::from_secs(#seconds))
                }
            }
        })
        .unwrap_or_default();
    let delay_impl = delay_val
        .map(|seconds| {
            quote! {
                fn dispatch_delay(&self) -> ::std::time::Duration {
                    ::std::time::Duration::from_secs(#seconds)
                }
            }
        })
        .unwrap_or_default();
    let fail_on_timeout_impl = fail_on_timeout_val
        .map(|flag| quote! { fn fail_on_timeout(&self) -> bool { #flag } })
        .unwrap_or_default();
    let timeout_impl = timeout_val
        .map(|v| {
            quote! {
                fn timeout(&self) -> ::std::time::Duration {
                    ::std::time::Duration::from_secs(#v)
                }
            }
        })
        .unwrap_or_default();
    let backoff_impl = backoff_val.as_ref().map(expand_backoff).transpose()?;
    let priority_impl = priority_val
        .map(|v| quote! { fn priority(&self) -> i32 { #v } })
        .unwrap_or_default();

    let groups_impl = groups_val
        .map(|groups| {
            quote! {
                fn routing_groups(&self) -> &'static [&'static str] {
                    const GROUPS: &[&str] = &#groups;
                    GROUPS
                }
            }
        })
        .unwrap_or_default();

    let delete_missing_impl = delete_missing_val
        .map(|flag| quote! { fn delete_when_missing_models(&self) -> bool { #flag } })
        .unwrap_or_default();
    let mut bounds = input.generics.clone();
    let payload_impl = if let Some(list) = without_relations_val {
        let Expr::Array(array) = list else {
            return Err(Error::new_spanned(
                list,
                "without_relations takes a list of model reference fields",
            ));
        };
        let fields = array
            .elems
            .iter()
            .map(|expression| {
                match expression {
                    Expr::Path(path) if path.qself.is_none() => path.path.get_ident(),
                    _ => None,
                }
                .ok_or_else(|| {
                    Error::new_spanned(expression, "expected a named model reference field")
                })
            })
            .collect::<Result<Vec<_>>>()?;
        if fields.is_empty() {
            return Err(Error::new_spanned(
                array,
                "without_relations requires at least one field",
            ));
        }
        bounds
            .make_where_clause()
            .predicates
            .push(syn::parse_quote!(Self: ::std::clone::Clone));
        quote! {
            fn serialize_payload(&self) -> ::std::result::Result<::std::vec::Vec<u8>, #runtime::QueueError> {
                let mut payload = <Self as ::std::clone::Clone>::clone(self);
                #(payload.#fields = payload.#fields.without_relations();)*
                #runtime::serialize_job_payload(&payload)
            }
        }
    } else {
        quote! {}
    };
    let (impl_generics, ty_generics, where_clause) = bounds.split_for_impl();
    Ok(quote! {
        #[#runtime::async_trait::async_trait]
        impl #impl_generics #runtime::Job for #name #ty_generics #where_clause {
            async fn handle(&self) -> ::std::result::Result<(), #runtime::QueueError> {
                <Self as #runtime::JobHandler>::handle(self).await
            }

            #job_type_impl
            #queue_impl
            #connection_impl
            #retries_impl
            #max_exceptions_impl
            #count_crashes_impl
            #message_group_impl
            #retry_for_impl
            #delay_impl
            #unique_impl
            #unique_id_impl
            #unique_until_processing_impl
            #debounce_impl
            #debounce_id_impl
            #fail_on_timeout_impl
            #delete_missing_impl
            #payload_impl
            #timeout_impl
            #backoff_impl
            #priority_impl
            #groups_impl
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse_quote;

    #[test]
    fn duplicate_options_and_aliases_are_rejected() {
        let error = expand(parse_quote! {
            #[job(retries = 2)]
            #[job(max_retries = 3)]
            struct Task;
        })
        .unwrap_err();
        assert!(error.to_string().contains("duplicate #[job] option"));
    }

    #[test]
    fn configured_retry_sequence_expands_and_empty_sequence_errors() {
        let expanded = expand(parse_quote! {
            #[job(backoff = [1, 5, 10])]
            struct Task;
        })
        .unwrap()
        .to_string();
        assert!(expanded.contains("fn backoff"));
        assert!(expanded.contains("1 , 5 , 10"));
        assert!(expand(parse_quote! {
            #[job(backoff = [])]
            struct Task;
        })
        .unwrap_err()
        .to_string()
        .contains("at least one delay"));
    }

    #[test]
    fn ambiguous_retry_configuration_is_rejected() {
        let error = expand(parse_quote! {
            #[job(retries = 2, tries = 3)]
            struct Task;
        })
        .unwrap_err();
        assert!(error.to_string().contains("either tries or retries"));
    }
}
