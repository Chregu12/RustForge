//! Generate synchronous `validator::Validate` implementations.
use crate::parser::{FieldInfo, RuleSpec, StructInfo};
use crate::rules::ValidationRule as Rule;
use proc_macro2::TokenStream;
use proc_macro_crate::{crate_name, FoundCrate};
use quote::{format_ident, quote};

/// Resolve Cargo aliases and avoid requiring direct dependencies on validator,
/// regex, serde_json or chrono in the consumer.
fn runtime_path() -> TokenStream {
    let resolve = |package: &str| match crate_name(package).ok()? {
        FoundCrate::Name(alias) => Some(format_ident!("{alias}")),
        FoundCrate::Itself => Some(format_ident!("{}", package.replace('-', "_"))),
    };
    if let Some(module) = resolve("rf-validation") {
        quote!(::#module)
    } else if let Some(facade) = resolve("rf") {
        quote!(::#facade::data::validation)
    } else {
        quote!(::rf_validation)
    }
}

pub fn generate_validate_impl(input: &StructInfo) -> TokenStream {
    let runtime = runtime_path();
    let name = &input.name;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    let fields = input.fields.iter().map(generate_field);
    quote! {
        #[automatically_derived]
        impl #impl_generics #runtime::ext_validator::Validate for #name #ty_generics #where_clause {
            fn validate(&self) -> ::std::result::Result<(), #runtime::ext_validator::ValidationErrors> {
                use #runtime as __rf_validation;
                let mut errors = __rf_validation::ext_validator::ValidationErrors::new();
                #(#fields)*
                if errors.is_empty() { Ok(()) } else { Err(errors) }
            }
        }
    }
}

fn report(spec: &RuleSpec, field: &str) -> TokenStream {
    let code = spec.rule.error_code();
    let msg = spec
        .message
        .clone()
        .unwrap_or_else(|| spec.rule.error_message(field));
    quote! {
        let mut error = __rf_validation::ext_validator::ValidationError::new(#code);
        error.message = Some(::std::borrow::Cow::Borrowed(#msg));
        errors.add(#field, error);
    }
}

fn member(name: &str) -> syn::Ident {
    syn::parse_str(name).expect("field identifiers checked by attribute parser")
}

fn generate_field(field: &FieldInfo) -> TokenStream {
    let name = &field.name;
    let key = name.to_string();
    let numeric = field.is_numeric();
    let mut presence = Vec::new();
    let mut checks = Vec::new();
    let mut nested = false;
    for spec in &field.rules {
        let fail = report(spec, &key);
        let required = match &spec.rule {
            Rule::Required => quote!(true),
            Rule::RequiredIf { field, value } | Rule::RequiredUnless { field, value } => {
                let other = member(field);
                let unless = matches!(spec.rule, Rule::RequiredUnless { .. });
                quote!(__rf_validation::derive_support::required_when(&self.#other, #value, #unless))
            }
            Rule::RequiredWith(field) => {
                let other = member(field);
                quote!(__rf_validation::derive_support::present(&self.#other))
            }
            Rule::Nested => {
                nested = true;
                continue;
            }
            Rule::Nullable => continue,
            rule => {
                let valid = predicate(rule, &key, numeric);
                checks.push(quote! { if !(#valid) { #fail } });
                continue;
            }
        };
        presence.push(quote! { if !present && #required { #fail } });
    }

    // A missing Option must still run required_if, required_with and required_unless.
    // Nested DTOs may implement Validate without implementing Serialize.
    let required_checks = if presence.is_empty() {
        quote!()
    } else {
        let check = if field.is_sequence() {
            quote!(!value.is_empty())
        } else if nested {
            quote!({
                let _ = value;
                true
            })
        } else {
            quote!(__rf_validation::derive_support::present(value))
        };
        let present = if field.is_optional {
            quote!(self.#name.as_ref().is_some_and(|value| #check))
        } else {
            quote!({ let value = &self.#name; #check })
        };
        quote! { let present = #present; #(#presence)* }
    };
    if nested {
        // validator's nested and scalar errors occupy the same slot. A failed
        // field-level rule takes precedence, exactly as in validator's derive.
        checks.push(quote! {
            if !errors.errors().contains_key(#key) {
                errors.merge_self(#key, __rf_validation::ext_validator::Validate::validate(value));
            }
        });
    }
    let validations = if checks.is_empty() {
        quote!()
    } else if field.is_optional {
        quote! { if let ::std::option::Option::Some(value) = self.#name.as_ref() { #(#checks)* } }
    } else {
        quote! { let value = &self.#name; #(#checks)* }
    };
    quote! {{ #required_checks #validations }}
}

fn predicate(rule: &Rule, key: &str, numeric: bool) -> TokenStream {
    let support = quote!(__rf_validation::derive_support);
    match rule {
        Rule::String => quote!({
            let _: &str = value;
            true
        }),
        Rule::Email => quote!(__rf_validation::ext_validator::ValidateEmail::validate_email(value)),
        Rule::Url => quote!(
            (value.starts_with("https://") || value.starts_with("http://"))
                && __rf_validation::ext_validator::ValidateUrl::validate_url(value)
        ),
        Rule::Ip => quote!(__rf_validation::validators::ip::validate_ip(value)),
        Rule::Uuid => quote!(__rf_validation::validators::uuid::validate_uuid(value)),
        Rule::Min(n) if numeric => {
            quote!(#support::numeric_size(&value.to_string(), Some(#n), None))
        }
        Rule::Max(n) if numeric => {
            quote!(#support::numeric_size(&value.to_string(), None, Some(#n)))
        }
        Rule::Between { min, max } if numeric => {
            quote!(#support::numeric_size(&value.to_string(), Some(#min), Some(#max)))
        }
        Rule::Min(n) => {
            let min = *n as u64;
            quote!(__rf_validation::ext_validator::ValidateLength::validate_length(value, Some(#min), None, None))
        }
        Rule::Max(n) => {
            let max = *n as u64;
            quote!(__rf_validation::ext_validator::ValidateLength::validate_length(value, None, Some(#max), None))
        }
        Rule::Between { min, max } => {
            let (min, max) = (*min as u64, *max as u64);
            quote!(__rf_validation::ext_validator::ValidateLength::validate_length(value, Some(#min), Some(#max), None))
        }
        Rule::StartsWith(prefix) => quote!(value.starts_with(#prefix)),
        Rule::EndsWith(suffix) => quote!(value.ends_with(#suffix)),
        Rule::Regex(pattern) => {
            quote!(__rf_validation::validators::regex::validate_regex(value, #pattern))
        }
        Rule::Alpha => quote!(!value.is_empty() && value.chars().all(char::is_alphabetic)),
        Rule::AlphaNumeric => quote!(!value.is_empty() && value.chars().all(char::is_alphanumeric)),
        Rule::Lowercase => quote!(value.to_lowercase() == *value),
        Rule::Uppercase => quote!(value.to_uppercase() == *value),
        Rule::Integer => quote!(value.to_string().parse::<i128>().is_ok()),
        Rule::Numeric => quote!(#support::number(&value.to_string()).is_some()),
        Rule::Digits(n) => quote!(#support::digits(&value.to_string(), #n, #n)),
        Rule::DigitsBetween { min, max } => {
            quote!(#support::digits(&value.to_string(), #min, #max))
        }
        Rule::Positive => quote!(#support::number(&value.to_string()).is_some_and(|n| n > 0.0)),
        Rule::Negative => quote!(#support::number(&value.to_string()).is_some_and(|n| n < 0.0)),
        Rule::Date => quote!(#support::date(value, "%Y-%m-%d").is_some()),
        Rule::DateFormat(format) => quote!(#support::date(value, #format).is_some()),
        Rule::Before(limit) => {
            quote!(#support::dates(value, #limit) == Some(::std::cmp::Ordering::Less))
        }
        Rule::After(limit) => {
            quote!(#support::dates(value, #limit) == Some(::std::cmp::Ordering::Greater))
        }
        Rule::BetweenDates { start, end } => quote!(
            #support::dates(value, #start).is_some_and(|order| order.is_ge()) &&
            #support::dates(value, #end).is_some_and(|order| order.is_le())
        ),
        Rule::Exists { table, column } | Rule::Unique { table, column } => {
            let column = column.as_deref().unwrap_or(key);
            let rule = if matches!(rule, Rule::Exists { .. }) {
                quote!(__rf_validation::rules::DbExistsRule)
            } else {
                quote!(__rf_validation::rules::DbUniqueRule)
            };
            quote!(#support::db_value(value).is_some_and(|data| #rule::new(#table, #column).check(&data).is_ok()))
        }
        Rule::UniqueIgnore { table, column, id } => {
            let other = member(id);
            quote!(#support::db_value(value).zip(#support::db_value(&self.#other)).is_some_and(|(data, own_id)|
                __rf_validation::rules::DbUniqueRule::new(#table, #column)
                    .ignoring(#id, own_id).check(&data).is_ok()))
        }
        Rule::Nullable
        | Rule::Nested
        | Rule::Required
        | Rule::RequiredIf { .. }
        | Rule::RequiredUnless { .. }
        | Rule::RequiredWith(_) => unreachable!("handled by field generator"),
    }
}
