//! Code generation for field and nested validation.

use crate::parser::{type_name, FieldInfo, StructInfo};
use crate::rules::ValidationRule;
use proc_macro2::TokenStream;
use quote::quote;
use syn::Type;

pub fn generate_validate_impl(info: &StructInfo) -> TokenStream {
    let name = &info.name;
    let (impl_generics, type_generics, where_clause) = info.generics.split_for_impl();
    let fields = info.fields.iter().map(generate_field_validation);

    quote! {
        #[automatically_derived]
        impl #impl_generics rf_validation::ext_validator::Validate for #name #type_generics #where_clause {
            fn validate(&self) -> ::std::result::Result<(), rf_validation::ext_validator::ValidationErrors> {
                let mut errors = rf_validation::ext_validator::ValidationErrors::new();
                #(#fields)*
                if errors.is_empty() { Ok(()) } else { Err(errors) }
            }
        }
    }
}

fn generate_field_validation(field: &FieldInfo) -> TokenStream {
    let name = &field.name;
    let key = name.to_string();
    let value = quote! { __rf_value };
    let checks = field
        .rules
        .iter()
        .filter(|(rule, _)| rule.is_presence_check())
        .map(|(rule, message)| {
            let empty = empty_value(field.value_type(), &value);
            let missing = if field.is_optional {
                quote! { self.#name.as_ref().map_or(true, |#value| #empty) }
            } else {
                quote! {{ let #value = &self.#name; #empty }}
            };
            let invalid = presence_failure(rule, missing);
            let error = field_error(rule, &key, message.as_deref());
            quote! { if #invalid { #error } }
        });
    let validators = field
        .rules
        .iter()
        .filter(|(rule, _)| {
            !rule.is_presence_check()
                && !matches!(rule, ValidationRule::Nested | ValidationRule::Nullable)
        })
        .map(|(rule, message)| generate_rule(field, rule, message.as_deref(), &value));
    let nested = field
        .rules
        .iter()
        .any(|(rule, _)| matches!(rule, ValidationRule::Nested))
        .then(|| {
            let check = nested_validation(field.value_type(), &key, &value);
            quote! { if !errors.errors().contains_key(#key) { #check } }
        });
    let checks_for_value = quote! { #(#validators)* #nested };
    let validations = if field.is_optional {
        quote! { if let Some(#value) = self.#name.as_ref() { #checks_for_value } }
    } else {
        quote! {{ let #value = &self.#name; #checks_for_value }}
    };
    quote! { #(#checks)* #validations }
}

fn field_error(rule: &ValidationRule, key: &str, custom: Option<&str>) -> TokenStream {
    let code = rule.error_code();
    let message = custom
        .map(str::to_owned)
        .unwrap_or_else(|| rule.error_message(key));
    quote! {
        let mut error = rf_validation::ext_validator::ValidationError::new(#code);
        error.message = Some(::std::borrow::Cow::Borrowed(#message));
        errors.add(#key, error);
    }
}

fn empty_value(ty: &Type, value: &TokenStream) -> TokenStream {
    match type_name(ty).map(ToString::to_string).as_deref() {
        Some("String" | "str") => quote! { #value.trim().is_empty() },
        Some("Vec" | "VecDeque" | "HashMap" | "HashSet" | "BTreeMap" | "BTreeSet") => {
            quote! { #value.is_empty() }
        }
        _ if matches!(ty, Type::Array(_) | Type::Slice(_)) => quote! { #value.is_empty() },
        _ => quote! { false },
    }
}

fn presence_failure(rule: &ValidationRule, missing: TokenStream) -> TokenStream {
    match rule {
        ValidationRule::Required => missing,
        ValidationRule::RequiredIf { field, value }
        | ValidationRule::RequiredUnless { field, value } => {
            let field: syn::Ident =
                syn::parse_str(field).expect("field identifier checked by parser");
            let when_equal = matches!(rule, ValidationRule::RequiredIf { .. });
            quote! {
                match rf_validation::serde_json::to_value(&self.#field) {
                    Ok(other) => {
                        let equal = match other {
                            rf_validation::serde_json::Value::String(other) => other == #value,
                            rf_validation::serde_json::Value::Bool(other) => {
                                #value == if other { "true" } else { "false" }
                            }
                            rf_validation::serde_json::Value::Number(other) => {
                                rf_validation::serde_json::from_str::<rf_validation::serde_json::Number>(#value)
                                    .is_ok_and(|expected| expected == other)
                            }
                            _ => false,
                        };
                        equal == #when_equal && (#missing)
                    }
                    Err(_) => true,
                }
            }
        }
        ValidationRule::RequiredWith(field) => {
            let field: syn::Ident =
                syn::parse_str(field).expect("field identifier checked by parser");
            quote! {
                match rf_validation::serde_json::to_value(&self.#field) {
                    Ok(other) => {
                        let present = match other {
                            rf_validation::serde_json::Value::Null => false,
                            rf_validation::serde_json::Value::String(other) => !other.trim().is_empty(),
                            rf_validation::serde_json::Value::Array(other) => !other.is_empty(),
                            rf_validation::serde_json::Value::Object(other) => !other.is_empty(),
                            _ => true,
                        };
                        present && (#missing)
                    }
                    Err(_) => true,
                }
            }
        }
        _ => unreachable!("only presence rules enter this generator"),
    }
}

fn nested_validation(ty: &Type, key: &str, value: &TokenStream) -> TokenStream {
    if type_name(ty).is_some_and(|name| name == "Vec")
        || matches!(ty, Type::Array(_) | Type::Slice(_))
    {
        quote! {
            let nested_errors = #value.iter().enumerate().filter_map(|(index, child)| {
                rf_validation::ext_validator::Validate::validate(child)
                    .err().map(|error| (index, Box::new(error)))
            }).collect::<::std::collections::BTreeMap<_, _>>();
            if !nested_errors.is_empty() {
                errors.errors_mut().insert(
                    ::std::borrow::Cow::Borrowed(#key),
                    rf_validation::ext_validator::ValidationErrorsKind::List(nested_errors),
                );
            }
        }
    } else {
        quote! {
            if let Err(child) = rf_validation::ext_validator::Validate::validate(#value) {
                errors.errors_mut().insert(
                    ::std::borrow::Cow::Borrowed(#key),
                    rf_validation::ext_validator::ValidationErrorsKind::Struct(Box::new(child)),
                );
            }
        }
    }
}

fn generate_rule(
    field: &FieldInfo,
    rule: &ValidationRule,
    message: Option<&str>,
    value: &TokenStream,
) -> TokenStream {
    use ValidationRule::*;

    let key = field.name.to_string();
    let error = field_error(rule, &key, message);
    let length = if matches!(
        type_name(field.value_type())
            .map(ToString::to_string)
            .as_deref(),
        Some("str" | "String")
    ) {
        quote! { #value.chars().count() }
    } else {
        quote! { #value.len() }
    };
    let json_value = quote! { rf_validation::serde_json::to_value(#value) };
    let numeric = quote! {
        match #json_value {
            Ok(rf_validation::serde_json::Value::Number(number)) => number.as_f64(),
            Ok(rf_validation::serde_json::Value::String(text)) => text.parse::<f64>().ok(),
            _ => None,
        }.filter(|number| number.is_finite())
    };
    let parse_date = quote! { rf_validation::rules::date::parse_calendar_date };
    let invalid = match rule {
        String => return quote! { let _: &str = #value; },
        Email => quote! { !rf_validation::validators::email::validate_email(#value) },
        Url => quote! { !rf_validation::validators::url::validate_url(#value) },
        Ip => quote! { !rf_validation::validators::ip::validate_ip(#value) },
        Uuid => quote! { !rf_validation::validators::uuid::validate_uuid(#value) },
        Min(min) => quote! { #length < #min },
        Max(max) => quote! { #length > #max },
        Between { min, max } => quote! { !(#min..=#max).contains(&#length) },
        StartsWith(prefix) => quote! { !#value.starts_with(#prefix) },
        EndsWith(suffix) => quote! { !#value.ends_with(#suffix) },
        Regex(pattern) => {
            quote! { !rf_validation::validators::regex::validate_regex(#value, #pattern) }
        }
        Alpha => quote! { !#value.chars().all(char::is_alphabetic) },
        AlphaNumeric => quote! { !#value.chars().all(char::is_alphanumeric) },
        Lowercase => quote! { #value.chars().any(char::is_uppercase) },
        Uppercase => quote! { #value.chars().any(char::is_lowercase) },
        Integer => quote! {
            !match #json_value {
                Ok(rf_validation::serde_json::Value::Number(number)) => number.is_i64() || number.is_u64(),
                Ok(rf_validation::serde_json::Value::String(text)) => {
                    text.parse::<i128>().is_ok() || text.parse::<u128>().is_ok()
                }
                _ => false,
            }
        },
        Numeric => quote! { (#numeric).is_none() },
        Positive => quote! { !(#numeric).is_some_and(|number| number > 0.0) },
        Negative => quote! { !(#numeric).is_some_and(|number| number < 0.0) },
        Digits(_) | DigitsBetween { .. } => {
            let valid_length = match rule {
                Digits(count) => quote! { text.len() == #count },
                DigitsBetween { min, max } => quote! { (#min..=#max).contains(&text.len()) },
                _ => unreachable!(),
            };
            quote! {{
                let text = match #json_value {
                    Ok(rf_validation::serde_json::Value::String(text)) => Some(text),
                    Ok(rf_validation::serde_json::Value::Number(number)) if number.is_u64() => Some(number.to_string()),
                    _ => None,
                };
                !text.is_some_and(|text| !text.is_empty() && text.bytes().all(|digit| digit.is_ascii_digit()) && #valid_length)
            }}
        }
        Date => quote! { #parse_date(#value, "%Y-%m-%d").is_none() },
        DateFormat(format) => quote! { #parse_date(#value, #format).is_none() },
        Before(limit) | After(limit) => {
            let comparison = if matches!(rule, Before(_)) {
                quote! { date < limit }
            } else {
                quote! { date > limit }
            };
            quote! {
                !matches!(
                    (#parse_date(#value, "%Y-%m-%d"), #parse_date(#limit, "%Y-%m-%d")),
                    (Some(date), Some(limit)) if #comparison
                )
            }
        }
        BetweenDates { start, end } => quote! {
            !matches!(
                (#parse_date(#value, "%Y-%m-%d"), #parse_date(#start, "%Y-%m-%d"), #parse_date(#end, "%Y-%m-%d")),
                (Some(date), Some(start), Some(end)) if (start..=end).contains(&date)
            )
        },
        Exists { .. } | Unique { .. } | UniqueIgnore { .. } => {
            return database_validation(rule, &key, message, &json_value);
        }
        Required
        | RequiredIf { .. }
        | RequiredUnless { .. }
        | RequiredWith(_)
        | Nested
        | Nullable => {
            unreachable!("presence checks, nesting and markers are generated separately")
        }
    };
    quote! { if #invalid { #error } }
}

fn database_validation(
    rule: &ValidationRule,
    key: &str,
    message: Option<&str>,
    json_value: &TokenStream,
) -> TokenStream {
    let check = match rule {
        ValidationRule::Exists { table, column } => {
            let column = column.as_deref().unwrap_or(key);
            quote! { rf_validation::rules::DbExistsRule::new(#table, #column).check(&value) }
        }
        ValidationRule::Unique { table, column } => {
            let column = column.as_deref().unwrap_or(key);
            quote! { rf_validation::rules::DbUniqueRule::new(#table, #column).check(&value) }
        }
        ValidationRule::UniqueIgnore { table, column, id } => {
            let id_field: syn::Ident =
                syn::parse_str(id).expect("field identifier checked by parser");
            quote! {
                rf_validation::serde_json::to_value(&self.#id_field)
                    .map_err(|_| "Could not serialize the ignored record ID".to_owned())
                    .and_then(|id| rf_validation::rules::DbUniqueRule::new(#table, #column)
                        .ignoring(#id, id).check(&value))
            }
        }
        _ => unreachable!(),
    };
    let code = rule.error_code();
    let error_message = match message {
        Some(message) => quote! { ::std::borrow::Cow::Borrowed(#message) },
        None => quote! { ::std::borrow::Cow::Owned(message) },
    };
    quote! {
        if let Err(message) = #json_value
            .map_err(|_| "Could not serialize field for database validation".to_owned())
            .and_then(|value| #check)
        {
            let mut error = rf_validation::ext_validator::ValidationError::new(#code);
            error.message = Some(#error_message);
            errors.add(#key, error);
        }
    }
}
