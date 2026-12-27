//! Read the value positions of a serde_json::json! invocation.

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::ToTokens;
use syn::{
    braced, bracketed,
    parse::{Parse, ParseStream},
    punctuated::Punctuated,
    token::{Brace, Bracket},
    visit_mut::VisitMut,
    Expr, Ident, Macro, Result, Token,
};

enum JsonValue {
    Object(Brace, Punctuated<JsonMember, Token![,]>),
    Array(Bracket, Punctuated<JsonValue, Token![,]>),
    Null(Ident),
    Rust {
        expr: Box<Expr>,
        tokens: TokenStream,
    },
}

struct JsonMember {
    key: TokenStream,
    separator: Token![:],
    value: JsonValue,
}

impl Parse for JsonValue {
    fn parse(input: ParseStream) -> Result<Self> {
        let next = input.fork();
        let head: TokenTree = next.parse()?;

        // A group followed by Rust operators, e.g. `[1, 2].len()`, is
        // eligible for serde_json's ordinary Rust expression arm.
        if next.is_empty() || next.peek(Token![,]) {
            match head {
                TokenTree::Group(group) if group.delimiter() == Delimiter::Brace => {
                    let entries;
                    let brace = braced!(entries in input);
                    let entries = entries.parse_terminated(JsonMember::parse, Token![,])?;
                    return Ok(Self::Object(brace, entries));
                }
                TokenTree::Group(group) if group.delimiter() == Delimiter::Bracket => {
                    let values;
                    let bracket = bracketed!(values in input);
                    let values = values.parse_terminated(Self::parse, Token![,])?;
                    return Ok(Self::Array(bracket, values));
                }
                TokenTree::Ident(ident) if ident == "null" => {
                    return input.parse().map(Self::Null);
                }
                _ => {}
            }
        }

        let mut cursor = input.cursor();
        let expr = input.parse()?;
        let mut tokens = TokenStream::new();
        while cursor != input.cursor() {
            let (token, rest) = cursor
                .token_tree()
                .ok_or_else(|| input.error("could not preserve a JSON value's tokens"))?;
            tokens.extend(std::iter::once(token));
            cursor = rest;
        }
        Ok(Self::Rust { expr, tokens })
    }
}

impl Parse for JsonMember {
    fn parse(input: ParseStream) -> Result<Self> {
        // Preserve key tokens. A double colon belongs to a Rust path in a key.
        let mut key = TokenStream::new();
        while !input.is_empty() && !input.peek(Token![,]) {
            if input.peek(Token![::]) {
                input.parse::<Token![::]>()?.to_tokens(&mut key);
            } else if input.peek(Token![:]) {
                break;
            } else {
                key.extend(std::iter::once(input.parse::<TokenTree>()?));
            }
        }
        if key.is_empty() {
            return Err(input.error("expected JSON object key"));
        }
        Ok(Self {
            key,
            separator: input.parse()?,
            value: input.parse()?,
        })
    }
}

impl JsonValue {
    fn visit(&mut self, visitor: &mut impl VisitMut) -> bool {
        match self {
            Self::Object(_, entries) => {
                let mut changed = false;
                for entry in entries {
                    changed |= entry.value.visit(visitor);
                }
                changed
            }
            Self::Array(_, values) => {
                let mut changed = false;
                for value in values {
                    changed |= value.visit(visitor);
                }
                changed
            }
            Self::Rust { expr, tokens } => {
                let original = expr.clone();
                visitor.visit_expr_mut(expr);
                let changed = *expr != original;
                if changed {
                    *tokens = expr.to_token_stream();
                }
                changed
            }
            Self::Null(_) => false,
        }
    }
}

impl ToTokens for JsonValue {
    fn to_tokens(&self, output: &mut TokenStream) {
        match self {
            Self::Object(brace, entries) => brace.surround(output, |ts| entries.to_tokens(ts)),
            Self::Array(bracket, values) => bracket.surround(output, |ts| values.to_tokens(ts)),
            Self::Null(ident) => ident.to_tokens(output),
            Self::Rust { tokens, .. } => tokens.to_tokens(output),
        }
    }
}

impl ToTokens for JsonMember {
    fn to_tokens(&self, output: &mut TokenStream) {
        self.key.to_tokens(output);
        self.separator.to_tokens(output);
        self.value.to_tokens(output);
    }
}

/// Unfamiliar or invalid syntax is left for the original json! to handle.
pub(crate) fn visit(invocation: &mut Macro, visitor: &mut impl VisitMut) {
    let Ok(mut value) = syn::parse2::<JsonValue>(invocation.tokens.clone()) else {
        return;
    };
    if value.visit(visitor) {
        invocation.tokens = value.into_token_stream();
    }
}
