use proc_macro::TokenStream;
use quote::quote;
use syn::{
    parse::{Parse, ParseStream},
    parse_macro_input, parse_quote,
    visit_mut::{self, VisitMut},
    Error, FnArg, Ident, ItemFn, LitStr, Pat, Result, ReturnType, Token, Type,
};

enum Ability {
    Gate(LitStr),
    Policy(Ident),
}

struct Authorization {
    ability: Ability,
    proof: Ident,
}

impl Parse for Authorization {
    fn parse(input: ParseStream) -> Result<Self> {
        let kind: Ident = input.parse()?;
        input.parse::<Token![=]>()?;
        let ability = if kind == "gate" {
            let name: LitStr = input.parse()?;
            if name.value().trim().is_empty() {
                return Err(Error::new_spanned(
                    name,
                    "the gate ability must not be empty",
                ));
            }
            Ability::Gate(name)
        } else if kind == "policy" {
            let action: Ident = input.parse()?;
            if action == "Create" || action == "ViewAny" {
                return Err(Error::new_spanned(
                    action,
                    "a model authorization requires an instance policy action",
                ));
            }
            Ability::Policy(action)
        } else {
            return Err(Error::new_spanned(kind, "expected gate or policy"));
        };
        input.parse::<Token![,]>()?;
        let using: Ident = input.parse()?;
        if using != "using" {
            return Err(Error::new_spanned(
                using,
                "expected using = handler_argument",
            ));
        }
        input.parse::<Token![=]>()?;
        let proof = input.parse()?;
        if input.peek(Token![,]) {
            input.parse::<Token![,]>()?;
        }
        Ok(Self { ability, proof })
    }
}

// Keep concrete parts of the original return type so that expressions such as
// Ok(value) and the ? operator retain their error type inside the async block.
struct InferOpaque;

impl VisitMut for InferOpaque {
    fn visit_type_mut(&mut self, ty: &mut Type) {
        if matches!(ty, Type::ImplTrait(_)) {
            *ty = parse_quote!(_);
        } else {
            visit_mut::visit_type_mut(self, ty);
        }
    }
}

fn expand(authorization: Authorization, mut function: ItemFn) -> Result<ItemFn> {
    if function.sig.asyncness.is_none() {
        return Err(Error::new_spanned(
            &function.sig.ident,
            "authorize requires an async handler",
        ));
    }
    let proof = authorization.proof;
    let bound = function.sig.inputs.iter().any(|argument| {
        let FnArg::Typed(argument) = argument else { return false };
        matches!(argument.pat.as_ref(), Pat::Ident(binding) if binding.ident == proof && binding.subpat.is_none())
    });
    if !bound {
        return Err(Error::new_spanned(
            proof,
            "using must name a handler argument",
        ));
    }
    let check = match authorization.ability {
        Ability::Gate(ability) => {
            quote!(::rf_authorization::axum::__authorize::gate(&#proof, #ability))
        }
        Ability::Policy(ability) => quote!(::rf_authorization::axum::__authorize::policy(
            &#proof, ::rf_authorization::policies::PolicyAbility::#ability,
        )),
    };

    let mut body_type = match &function.sig.output {
        ReturnType::Default => parse_quote!(()),
        ReturnType::Type(_, ty) => (**ty).clone(),
    };
    InferOpaque.visit_type_mut(&mut body_type);
    let body = function.block;
    function.sig.output = parse_quote!(-> ::rf_authorization::axum::__authorize::Response);
    function.block = parse_quote!({
        if let ::core::result::Result::Err(status) = #check {
            return ::rf_authorization::axum::__authorize::IntoResponse::into_response(status);
        }
        let response: #body_type = (async move #body).await;
        ::rf_authorization::axum::__authorize::IntoResponse::into_response(response)
    });
    Ok(function)
}

pub fn authorize_impl(attr: TokenStream, item: TokenStream) -> TokenStream {
    let authorization = parse_macro_input!(attr as Authorization);
    let function = parse_macro_input!(item as ItemFn);
    match expand(authorization, function) {
        Ok(function) => quote!(#function).into(),
        Err(error) => error.to_compile_error().into(),
    }
}
