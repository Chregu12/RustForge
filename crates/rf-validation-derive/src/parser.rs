//! Parse the validation metadata once, keeping messages local to each attribute.
use crate::rules::ValidationRule;
use syn::{punctuated::Punctuated, Data, DeriveInput, Field, Fields, Meta, Token, Type};

#[derive(Debug)]
pub struct StructInfo {
    pub name: syn::Ident,
    pub generics: syn::Generics,
    pub fields: Vec<FieldInfo>,
}

#[derive(Debug)]
pub struct FieldInfo {
    pub name: syn::Ident,
    pub ty: Type,
    pub rules: Vec<RuleSpec>,
    pub is_optional: bool,
}

#[derive(Debug)]
pub struct RuleSpec {
    pub rule: ValidationRule,
    pub message: Option<String>,
}

impl StructInfo {
    pub fn from_derive_input(input: &DeriveInput) -> syn::Result<Self> {
        let Data::Struct(data) = &input.data else {
            return Err(syn::Error::new_spanned(input, "Validate requires a struct"));
        };
        let Fields::Named(fields) = &data.fields else {
            return Err(syn::Error::new_spanned(
                input,
                "Validate requires named fields",
            ));
        };
        Ok(Self {
            name: input.ident.clone(),
            generics: input.generics.clone(),
            fields: fields
                .named
                .iter()
                .filter_map(|f| FieldInfo::from_field(f).transpose())
                .collect::<syn::Result<_>>()?,
        })
    }
}

impl FieldInfo {
    fn from_field(field: &Field) -> syn::Result<Option<Self>> {
        let mut rules = Vec::new();
        for attr in field.attrs.iter().filter(|a| a.path().is_ident("validate")) {
            if matches!(attr.meta, Meta::Path(_)) {
                rules.push(RuleSpec {
                    rule: ValidationRule::Nested,
                    message: None,
                });
                continue;
            }
            let items = attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?;
            let mut message = None;
            let mut group = Vec::new();
            for item in items {
                if let Meta::NameValue(nv) = &item {
                    if nv.path.is_ident("message") {
                        if message.is_some() {
                            return Err(syn::Error::new_spanned(
                                nv,
                                "duplicate validation message",
                            ));
                        }
                        message = Some(ValidationRule::extract_string(&nv.value)?);
                        continue;
                    }
                }
                group.push(ValidationRule::from_meta(&item)?);
            }
            if group.is_empty() {
                return Err(syn::Error::new_spanned(attr, "expected a validation rule"));
            }
            rules.extend(group.into_iter().map(|rule| RuleSpec {
                rule,
                message: message.clone(),
            }));
        }
        if rules.is_empty() {
            return Ok(None);
        }
        let is_optional = matches!(&field.ty, Type::Path(ty)
            if ty.path.segments.last().is_some_and(|part| part.ident == "Option"));
        Ok(Some(Self {
            name: field.ident.clone().expect("named fields only"),
            ty: field.ty.clone(),
            rules,
            is_optional,
        }))
    }

    fn value_type(&self) -> &Type {
        let mut ty = &self.ty;
        if self.is_optional {
            if let Type::Path(path) = ty {
                if let syn::PathArguments::AngleBracketed(args) =
                    &path.path.segments.last().unwrap().arguments
                {
                    if let Some(syn::GenericArgument::Type(inner)) = args.args.first() {
                        ty = inner;
                    }
                }
            }
        }
        ty
    }

    pub fn is_numeric(&self) -> bool {
        self.rules.iter().any(|spec| {
            matches!(
                spec.rule,
                ValidationRule::Integer
                    | ValidationRule::Numeric
                    | ValidationRule::Positive
                    | ValidationRule::Negative
            )
        }) || matches!(self.value_type(), Type::Path(t)
            if t.path.segments.last().is_some_and(|s| matches!(s.ident.to_string().as_str(),
                "i8"|"i16"|"i32"|"i64"|"i128"|"isize"|"u8"|"u16"|"u32"|"u64"|"u128"|"usize"|"f32"|"f64")))
    }

    pub fn is_sequence(&self) -> bool {
        let ty = self.value_type();
        matches!(ty, Type::Array(_) | Type::Slice(_))
            || matches!(ty, Type::Path(t)
            if t.path.segments.last().is_some_and(|segment| matches!(segment.ident.to_string().as_str(),
                "Vec" | "VecDeque" | "HashSet" | "BTreeSet" | "HashMap" | "BTreeMap")))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse_quote;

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
            info.fields[0].rules.first().map(|s| &s.rule),
            Some(ValidationRule::Nested)
        ));
    }

    #[test]
    fn malformed_or_ambiguous_rules_fail_at_the_attribute() {
        for bad in [
            quote::quote!(between = [5, 1]),
            quote::quote!(digits_between = [1]),
            quote::quote!(required_unless = ["field"]),
            quote::quote!(required_if = ["bad name", "true"]),
            quote::quote!(unique = ["t", "c", "bad name"]),
            quote::quote!(message = "no rule"),
            quote::quote!(email, message = "a", message = "b"),
            quote::quote!(other::required),
            quote::quote!(unknown(required)),
        ] {
            let input = parse_quote! { struct Request { #[validate(#bad)] value: String } };
            assert!(StructInfo::from_derive_input(&input).is_err(), "{bad}");
        }
    }
}
