//! Generate the script API alongside the original impl so argument types,
//! bounds and feature gates cannot drift between the two surfaces.
use quote::{format_ident, quote};
use syn::{
    parse_quote, FnArg, GenericArgument, ImplItem, ItemImpl, Pat, Path, PathArguments, ReturnType,
    Type, Visibility,
};

pub fn expand(mut source: ItemImpl, builders: Vec<Path>) -> syn::Result<proc_macro2::TokenStream> {
    let Type::Path(owner) = source.self_ty.as_ref() else {
        return Err(syn::Error::new_spanned(
            &source.self_ty,
            "expected a facade type",
        ));
    };
    let name = &owner.path.segments.last().unwrap().ident;
    let wrapper = format_ident!("Script{}", name);
    let mut methods = Vec::new();
    let mut instance = false;
    for item in &mut source.items {
        let ImplItem::Fn(method) = item else { continue };
        if !matches!(method.vis, Visibility::Public(_)) {
            continue;
        }
        let mut sig = method.sig.clone();
        // Keep a callback-based entry point under an explicit name when
        // the script facade provides a synchronous convenience overload.
        let original = sig.ident.clone();
        if let Some(index) = method
            .attrs
            .iter()
            .position(|a| a.path().is_ident("script_name"))
        {
            sig.ident = method.attrs.remove(index).parse_args()?;
        }
        let mut args = Vec::new();
        for arg in &mut sig.inputs {
            match arg {
                FnArg::Receiver(receiver) => {
                    instance = true;
                    if receiver.reference.is_none() {
                        receiver.mutability = None;
                    }
                }
                FnArg::Typed(arg) => {
                    let Pat::Ident(pat) = arg.pat.as_mut() else {
                        return Err(syn::Error::new_spanned(arg, "expected a named parameter"));
                    };
                    pat.mutability = None;
                    args.push(pat.ident.clone());
                }
            }
        }
        let ident = &sig.ident;
        let types = sig.generics.type_params().map(|p| &p.ident);
        let target = if sig.receiver().is_some() {
            quote!(self.0.#original)
        } else {
            quote!(#name::#original)
        };
        let mut call = quote!(#target::<#(#types),*>(#(#args),*));
        if sig.asyncness.take().is_some() {
            call = quote!(::rf_async_bridge::run_script(#call));
        }

        if let ReturnType::Type(_, output) = &mut sig.output {
            if let Some(inner) = success_type(output) {
                **output = inner;
                let label = format!("{name}::{ident} failed");
                call = quote!(#call.expect(#label));
            }
            match output.as_ref() {
                Type::Path(path) if path.path.is_ident("Self") => call = quote!(Self(#call)),
                Type::Reference(reference) if matches!(reference.elem.as_ref(), Type::Path(p) if p.path.is_ident("Self")) =>
                {
                    call = quote!({ #call; self });
                }
                Type::Path(path) => {
                    // A returned builder must keep the script behavior through chains.
                    let ty = &path.path.segments.last().unwrap().ident;
                    if let Some(builder) = builders
                        .iter()
                        .find(|b| b.segments.last().unwrap().ident == format!("Script{ty}"))
                    {
                        **output = parse_quote!(#builder);
                        call = quote!(#builder(#call));
                    }
                }
                _ => {}
            }
        }
        let cfg = method
            .attrs
            .iter()
            .filter(|a| a.path().is_ident("cfg") || a.path().is_ident("deprecated"));
        methods.push(quote!(#(#cfg)* #[track_caller] pub #sig { #call }));
    }
    let fields = instance.then(|| quote!((pub(crate) #name)));
    Ok(quote! {
        #source
        #[doc = "Script facade. Operations returning an error panic at the call site."]
        pub struct #wrapper #fields;
        #[allow(non_snake_case, deprecated)]
        impl #wrapper { #(#methods)* }
    })
}

fn success_type(ty: &Type) -> Option<Type> {
    let Type::Path(path) = ty else { return None };
    let segment = path.path.segments.last()?;
    if !matches!(
        segment.ident.to_string().as_str(),
        "Result"
            | "CacheResult"
            | "MailResult"
            | "AppResult"
            | "AuthResult"
            | "ViewResult"
            | "BroadcastResult"
            | "MigrationResult"
            | "QueueResult"
    ) {
        return None;
    }
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return None;
    };
    let GenericArgument::Type(inner) = args.args.first()? else {
        return None;
    };
    Some(inner.clone())
}
