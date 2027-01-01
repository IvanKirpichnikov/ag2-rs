//! Generate a typed Tool implementation for an ordinary Rust function.
#![forbid(unsafe_code)]
use proc_macro::TokenStream;
use proc_macro_crate::{FoundCrate, crate_name};
use quote::{format_ident, quote};
use syn::{
    FnArg, GenericArgument, ItemFn, Pat, PathArguments, ReturnType, Type, parse_macro_input,
    spanned::Spanned,
};

#[proc_macro_attribute]
pub fn tool(attr: TokenStream, item: TokenStream) -> TokenStream {
    let fun = parse_macro_input!(item as ItemFn);
    if !attr.is_empty() {
        return syn::Error::new(fun.span(), "use #[tool] without arguments")
            .to_compile_error()
            .into();
    }
    expand(fun)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}
fn expand(fun: ItemFn) -> syn::Result<proc_macro2::TokenStream> {
    let krate = match crate_name("ag2") {
        Ok(FoundCrate::Name(name)) => name,
        _ => "ag2".into(),
    };
    let ag2 = format_ident!("{}", krate);
    let serde_path = format!("{krate}::__private::serde");
    let schema_path = format!("{krate}::__private::schemars");
    let name = &fun.sig.ident;
    let vis = &fun.vis;
    if !fun.sig.generics.params.is_empty() || fun.sig.unsafety.is_some() {
        return Err(syn::Error::new(
            fun.sig.span(),
            "a tool must be a safe, non-generic function",
        ));
    }
    let docs: Vec<_> = fun
        .attrs
        .iter()
        .filter(|a| a.path().is_ident("doc"))
        .collect();
    let description = docs
        .iter()
        .filter_map(|a| {
            if let syn::Meta::NameValue(n) = &a.meta
                && let syn::Expr::Lit(l) = &n.value
                && let syn::Lit::Str(s) = &l.lit
            {
                return Some(s.value().trim().to_owned());
            }
            None
        })
        .collect::<Vec<_>>()
        .join("\n");
    let input = format_ident!("__Ag2Input_{}", name);
    let mut fields = Vec::new();
    let mut args = Vec::new();
    for arg in &fun.sig.inputs {
        let FnArg::Typed(arg) = arg else {
            return Err(syn::Error::new(
                arg.span(),
                "methods must implement Tool explicitly",
            ));
        };
        let ty = &arg.ty;
        if let Type::Path(path) = ty.as_ref()
            && let Some(seg) = path.path.segments.last()
        {
            if seg.ident == "Context" {
                args.push(quote! {__context.clone()});
                continue;
            }
            if seg.ident == "Task" {
                args.push(quote!{ __context.task.clone().ok_or_else(||::#ag2::Error::Config("tool needs a running task".into()))? });
                continue;
            }
            if seg.ident == "Inject" || seg.ident == "InjectTransient" {
                let PathArguments::AngleBracketed(types) = &seg.arguments else {
                    return Err(syn::Error::new(ty.span(), "expected an injected type"));
                };
                let Some(GenericArgument::Type(dep)) = types.args.first() else {
                    return Err(syn::Error::new(ty.span(), "expected an injected type"));
                };
                args.push(if seg.ident == "Inject" {
                    quote! {::#ag2::froodi::Inject(__context.get::<#dep>().await?)}
                } else {
                    quote! {::#ag2::froodi::InjectTransient(__context.transient::<#dep>().await?)}
                });
                continue;
            }
        }
        let Pat::Ident(pat) = arg.pat.as_ref() else {
            return Err(syn::Error::new(arg.pat.span(), "use a named parameter"));
        };
        let field = &pat.ident;
        fields.push(quote! {pub #field:#ty});
        args.push(quote! {__input.#field});
    }
    let mut returns_result = false;
    let output = match &fun.sig.output {
        ReturnType::Default => quote! {()},
        ReturnType::Type(_, ty) => {
            if let Type::Path(p) = ty.as_ref()
                && let Some(seg) = p.path.segments.last()
                && seg.ident == "Result"
                && let PathArguments::AngleBracketed(params) = &seg.arguments
                && let Some(GenericArgument::Type(ok)) = params.args.first()
            {
                returns_result = true;
                quote! {#ok}
            } else {
                quote! {#ty}
            }
        }
    };
    let mut inner = fun.clone();
    inner.vis = syn::Visibility::Inherited;
    inner.sig.ident = format_ident!("__ag2_call_{}", name);
    let f = &inner.sig.ident;
    let awaited = fun.sig.asyncness.map(|_| quote! {.await});
    let invocation = quote! {#f(#(#args),*)#awaited};
    let body = if returns_result {
        quote! {#invocation.map_err(|e|::#ag2::Error::Tool{name:stringify!(#name).into(),source:e.into()})}
    } else {
        quote! {Ok(#invocation)}
    };
    Ok(quote! {
        #[allow(non_camel_case_types)]
        #[derive(::#ag2::__private::serde::Deserialize, ::#ag2::__private::schemars::JsonSchema)]
        #[serde(crate=#serde_path, deny_unknown_fields)]
        #[schemars(crate=#schema_path)]
        #vis struct #input { #(#fields),* }
        #(#docs)*
        #[allow(non_camel_case_types)]
        #[derive(Clone,Copy,Debug)]
        #vis struct #name;
        #[::#ag2::__private::async_trait]
        impl ::#ag2::Tool for #name{
            type Input=#input;
            type Output=#output;
            type Error=::#ag2::Error;
            fn name(&self)->&str{stringify!(#name)}
            fn description(&self)->&str{#description}
            async fn call(&self,__input:Self::Input,__context: ::#ag2::Context)->Result<Self::Output,Self::Error>{
                #inner
                #body
            }
        }
    })
}
