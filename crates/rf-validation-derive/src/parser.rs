//! Parser for struct and field attributes
//!
//! This module extracts validation information from derive input.

use crate::rules::ValidationRule;
use syn::{Data, DeriveInput, Field, Fields, GenericArgument, Meta, PathArguments, Type};

/// Information about a struct to be validated
#[derive(Debug)]
pub struct StructInfo {
    pub name: syn::Ident,
    pub fields: Vec<FieldInfo>,
    pub generics: syn::Generics,
}

/// Information about a field to be validated
#[derive(Debug)]
pub struct FieldInfo {
    pub name: syn::Ident,
    pub ty: Type,
    pub rules: Vec<(ValidationRule, Option<String>)>,
    pub is_optional: bool,
}

impl StructInfo {
    /// Parse struct information from DeriveInput
    pub fn from_derive_input(input: &DeriveInput) -> Result<Self, syn::Error> {
        let name = input.ident.clone();

        // Only support structs with named fields
        let fields = match &input.data {
            Data::Struct(data) => match &data.fields {
                Fields::Named(fields) => fields
                    .named
                    .iter()
                    .filter_map(|f| FieldInfo::from_field(f).transpose())
                    .collect::<Result<Vec<_>, _>>()?,
                _ => {
                    return Err(syn::Error::new_spanned(
                        input,
                        "Validate can only be derived for structs with named fields",
                    ))
                }
            },
            _ => {
                return Err(syn::Error::new_spanned(
                    input,
                    "Validate can only be derived for structs",
                ))
            }
        };

        Ok(Self {
            name,
            fields,
            generics: input.generics.clone(),
        })
    }
}

impl FieldInfo {
    /// Parse field information from Field
    /// Returns None if field has no validation attributes
    pub fn from_field(field: &Field) -> Result<Option<Self>, syn::Error> {
        let name = field
            .ident
            .as_ref()
            .ok_or_else(|| {
                syn::Error::new_spanned(
                    field,
                    "Validate derive only supports named struct fields, not tuple fields",
                )
            })?
            .clone();
        let ty = field.ty.clone();

        // Check if field type is Option<T>
        let is_optional = Self::is_option_type(&ty);

        let mut rules = Vec::new();
        for attr in field
            .attrs
            .iter()
            .filter(|attr| attr.path().is_ident("validate"))
        {
            match &attr.meta {
                Meta::Path(_) => rules.push((ValidationRule::Nested, None)),
                Meta::List(list) => {
                    let items = list.parse_args_with(
                        syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated,
                    )?;
                    let mut attribute_rules = Vec::new();
                    let mut message = None;
                    for item in items {
                        if let Meta::NameValue(pair) = &item {
                            if pair.path.is_ident("message") {
                                if message.is_some() {
                                    return Err(syn::Error::new_spanned(
                                        item,
                                        "Duplicate validation message",
                                    ));
                                }
                                message = Some(ValidationRule::extract_string(&pair.value)?);
                                continue;
                            }
                        }
                        attribute_rules.push(ValidationRule::from_meta(&item)?);
                    }
                    if attribute_rules.is_empty() {
                        return Err(syn::Error::new_spanned(list, "Expected a validation rule"));
                    }
                    if message.is_some() && attribute_rules.iter().all(ValidationRule::is_marker) {
                        return Err(syn::Error::new_spanned(
                            list,
                            "A validation message requires a field-level rule",
                        ));
                    }
                    rules.extend(
                        attribute_rules
                            .into_iter()
                            .map(|rule| (rule, message.clone())),
                    );
                }
                _ => {
                    return Err(syn::Error::new_spanned(
                        attr,
                        "Expected #[validate] or #[validate(...)]",
                    ))
                }
            }
        }

        if rules
            .iter()
            .filter(|(rule, _)| matches!(rule, ValidationRule::Nested))
            .count()
            > 1
        {
            return Err(syn::Error::new_spanned(
                field,
                "Duplicate nested validation rule",
            ));
        }
        if rules.is_empty() {
            return Ok(None);
        }
        if !is_optional
            && rules
                .iter()
                .any(|(rule, _)| matches!(rule, ValidationRule::Nullable))
        {
            return Err(syn::Error::new_spanned(
                field,
                "Nullable validation requires Option<T>",
            ));
        }
        Ok(Some(Self {
            name,
            ty,
            rules,
            is_optional,
        }))
    }

    fn is_option_type(ty: &Type) -> bool {
        type_name(ty).is_some_and(|name| name == "Option")
    }

    pub fn value_type(&self) -> &Type {
        if self.is_optional {
            if let Type::Path(path) = &self.ty {
                if let Some(segment) = path.path.segments.last() {
                    if let PathArguments::AngleBracketed(args) = &segment.arguments {
                        if let Some(GenericArgument::Type(inner)) = args.args.first() {
                            return inner;
                        }
                    }
                }
            }
        }
        &self.ty
    }
}

pub fn type_name(ty: &Type) -> Option<&syn::Ident> {
    match ty {
        Type::Path(path) => path.path.segments.last().map(|segment| &segment.ident),
        Type::Reference(reference) => type_name(&reference.elem),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::{parse::Parser, parse_quote, Attribute};

    #[test]
    fn test_parse_simple_struct() {
        let input: DeriveInput = parse_quote! {
            struct CreateUser {
                #[validate(required, email)]
                email: String,

                #[validate(required, min = 8)]
                password: String,
            }
        };

        let info = StructInfo::from_derive_input(&input).unwrap();
        assert_eq!(info.name, "CreateUser");
        assert_eq!(info.fields.len(), 2);
    }

    #[test]
    fn test_optional_field() {
        let input: DeriveInput = parse_quote! {
            struct User {
                #[validate(url)]
                website: Option<String>,
            }
        };

        let info = StructInfo::from_derive_input(&input).unwrap();
        assert_eq!(info.fields.len(), 1);
        assert!(info.fields[0].is_optional);
    }

    #[test]
    fn test_nested_validation() {
        let input: DeriveInput = parse_quote! {
            struct Post {
                #[validate]
                tags: Vec<Tag>,
            }
        };

        let info = StructInfo::from_derive_input(&input).unwrap();
        assert_eq!(info.fields.len(), 1);
        assert!(matches!(
            info.fields[0].rules.first(),
            Some((ValidationRule::Nested, _))
        ));
    }

    #[test]
    fn unsupported_and_malformed_rules_are_errors() {
        let attributes: [Attribute; 9] = [
            parse_quote!(#[validate(unrecognized(required))]),
            parse_quote!(#[validate(unknown::required)]),
            parse_quote!(#[validate(required_if = ["mode"])]),
            parse_quote!(#[validate(required_with = "not-a-field")]),
            parse_quote!(#[validate(digits_between = [5, 3])]),
            parse_quote!(#[validate(required, message = 2)]),
            parse_quote!(#[validate(message = "unused")]),
            parse_quote!(#[validate(nested, message = "unused")]),
            parse_quote!(#[validate(nullable)]),
        ];
        for attribute in attributes {
            let field = Field::parse_named
                .parse2(quote::quote!(#attribute value: String))
                .unwrap();
            assert!(FieldInfo::from_field(&field).is_err(), "{attribute:?}");
        }
    }
}
