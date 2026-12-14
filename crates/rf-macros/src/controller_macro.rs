//! Controller attribute macro for automatic route registration

use crate::await_transformer::AwaitTransformer;
use proc_macro::TokenStream;
use quote::quote;
use syn::{parse_macro_input, ImplItem, ImplItemFn, ItemImpl, Visibility};

pub fn controller_impl(_attr: TokenStream, item: TokenStream) -> TokenStream {
    let item = crate::transform_where_tokens(item);
    let mut impl_block = parse_macro_input!(item as ItemImpl);

    // Process each method in the impl block
    for item in &mut impl_block.items {
        if let ImplItem::Fn(method) = item {
            process_controller_method(method);
        }
    }

    let expanded = quote! {
        #impl_block
    };

    TokenStream::from(expanded)
}

fn process_controller_method(method: &mut ImplItemFn) {
    // Check if the method is public
    if !matches!(method.vis, Visibility::Public(_))
        || method.sig.constness.is_some()
        || method.sig.abi.is_some()
    {
        return;
    }

    // Make the function async if it isn't already
    if method.sig.asyncness.is_none() {
        method.sig.asyncness = Some(syn::token::Async::default());
    }

    // Apply auto-await transformation to the body
    if !crate::has_await_attribute(&method.attrs) {
        AwaitTransformer::new().transform_block(&mut method.block);
    }
}

// Proc-macro expansion is verified by compilation; unit tests cannot call
// proc-macro functions directly.  Integration / sandbox probes cover the
// generated code paths.
