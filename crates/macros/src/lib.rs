//! 仅生成静态参数和注册代码。解析和分发由 pie-core 负责。
use proc_macro::TokenStream;
use proc_macro_crate::{FoundCrate, crate_name};
use quote::quote;
use syn::{Error, FnArg, ItemFn, LitStr, Pat, Type, parse_macro_input};

fn core_path() -> syn::Path {
    for name in ["pie-core", "pie"] {
        match crate_name(name) {
            Ok(FoundCrate::Itself) => return syn::parse_quote!(crate),
            Ok(FoundCrate::Name(name)) => return syn::parse_str(&format!("::{name}")).unwrap(),
            Err(_) => {}
        }
    }
    syn::parse_quote!(::pie_core)
}

/// Declare a synchronous or asynchronous operation. Its first parameter may be a Ctx.
#[proc_macro_attribute]
pub fn op(attr: TokenStream, item: TokenStream) -> TokenStream {
    let mut f = parse_macro_input!(item as ItemFn);
    let id = &f.sig.ident;
    let vis = &f.vis;
    let core = core_path();
    let mut name = None;
    let mut note = None;
    let mut exports = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let options = syn::meta::parser(|meta| {
        let key = meta
            .path
            .get_ident()
            .ok_or_else(|| meta.error("expected option"))?
            .to_string();
        if !seen.insert(key.clone()) {
            return Err(meta.error("duplicate option"));
        }
        match key.as_str() {
            "name" => name = Some(meta.value()?.parse::<LitStr>()?),
            "system_note" => note = Some(meta.value()?.parse::<LitStr>()?),
            "tool" | "command" | "mcp" => {
                let value = if meta.input.peek(syn::Token![=]) {
                    let alias: LitStr = meta.value()?.parse()?;
                    quote!(#core::tools::Export::Alias(#alias.into()))
                } else {
                    quote!(#core::tools::Export::Default)
                };
                exports.push(quote!((#key.into(), #value)));
            }
            _ => return Err(meta.error("unknown operation option")),
        }
        Ok(())
    });
    parse_macro_input!(attr with options);
    let name = name.unwrap_or_else(|| LitStr::new(&id.to_string(), id.span()));
    let note = note.map(|s|quote!{
        fn system_note(_: &#core::tools::SystemNoteContext<'_>) -> Option<String> { Some(#s.into()) }
    });
    let mut args = Vec::new();
    let mut fields = Vec::new();
    for (i, input) in f.sig.inputs.iter_mut().enumerate() {
        let FnArg::Typed(arg) = input else {
            return Error::new_spanned(input, "expected free function")
                .into_compile_error()
                .into();
        };
        let Pat::Ident(p) = &*arg.pat else {
            return Error::new_spanned(arg, "expected parameter name")
                .into_compile_error()
                .into();
        };
        let ty = &arg.ty;
        if matches!(&**ty,Type::Path(t) if t.path.segments.last().is_some_and(|s|s.ident=="Ctx")) {
            if i != 0 {
                return Error::new_spanned(arg, "Ctx must be first")
                    .into_compile_error()
                    .into();
            }
            args.push(quote!(ctx));
        } else {
            let field = &p.ident;
            let mut attrs = std::mem::take(&mut arg.attrs);
            if field.to_string().starts_with('_')
                && !attrs.iter().any(|a| a.path().is_ident("schemars"))
            {
                attrs.push(syn::parse_quote!(#[schemars(skip)]));
            }
            fields.push(quote!(#(#attrs)* pub #field: #ty));
            args.push(quote!(self.#field));
        }
    }
    let docs: Vec<_> = f
        .attrs
        .iter()
        .filter(|a| a.path().is_ident("doc"))
        .collect();
    let wait = f.sig.asyncness.map(|_| quote!(.await));
    let serde = quote!(#core::__private::serde).to_string();
    let schema = quote!(#core::__private::schemars).to_string();
    let mut sig = f.sig.clone();
    sig.ident = syn::parse_quote!(call);
    let body = &f.block;
    quote! {
        #(#docs)*
        #vis fn #id(registry: &mut #core::tools::Registry) -> Result<(),String> {
            registry.typed::<#id::Args>(#name, [#(#exports),*].into())
        }
        #vis mod #id {
            #[allow(unused_imports)]
            use super::*;
            #(#docs)*
            #[derive(#core::__private::serde::Deserialize, #core::__private::schemars::JsonSchema)]
            #[serde(crate = #serde)]
            #[schemars(crate = #schema)]
            pub struct Args { #(#fields,)* }
            pub #sig #body
            impl #core::tools::Operation for Args {
                #note
                async fn call(self, ctx: #core::Ctx) -> #core::tools::OpResult {
                    call(#(#args),*) #wait
                }
            }
        }
    }
    .into()
}

/// Export one explicit registry factory as a WASI component.
#[proc_macro_attribute]
pub fn export(attr: TokenStream, item: TokenStream) -> TokenStream {
    let f = parse_macro_input!(item as ItemFn);
    if !attr.is_empty() || !f.sig.inputs.is_empty() || f.sig.asyncness.is_some() {
        return Error::new_spanned(f.sig, "expected fn extension() -> Result<Registry, String>")
            .into_compile_error()
            .into();
    }
    let id = &f.sig.ident;
    let core = core_path();
    quote! {
        #f
        struct PieExtension;
        impl #core::bindings::Guest for PieExtension {
            fn manifest()->Result<String,String>{ #core::install(#id) }
            async fn invoke(input:String)->Result<String,String>{
                #core::invoke(#id,input).await
            }
        }
        #core::bindings::export!(PieExtension with_types_in #core::bindings);
    }
    .into()
}
