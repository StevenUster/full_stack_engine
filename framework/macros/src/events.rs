//! Expansion of `#[on_event]`: the function itself plus its registration as
//! a `full_stack_engine::events::Listener` of the event type its first
//! parameter takes.

use proc_macro2::TokenStream;
use quote::quote;

pub(crate) fn expand(args: TokenStream, item: &syn::ItemFn) -> syn::Result<TokenStream> {
    if !args.is_empty() {
        return Err(syn::Error::new_spanned(
            args,
            "#[on_event] takes no arguments — the event is the first parameter's type",
        ));
    }
    let sig = &item.sig;
    let shape = || {
        syn::Error::new_spanned(
            sig,
            "#[on_event] needs `async fn name(event: &Event, db: &Db) -> AppResult<()>`",
        )
    };
    if sig.asyncness.is_none() || sig.inputs.len() != 2 {
        return Err(shape());
    }
    let Some(syn::FnArg::Typed(first)) = sig.inputs.first() else {
        return Err(shape());
    };
    let syn::Type::Reference(reference) = &*first.ty else {
        return Err(shape());
    };
    let event = &reference.elem;
    let ident = &sig.ident;
    Ok(quote! {
        #item

        ::full_stack_engine::inventory::submit! {
            ::full_stack_engine::events::Listener {
                event: || ::core::any::TypeId::of::<#event>(),
                name: ::core::concat!(::core::module_path!(), "::", ::core::stringify!(#ident)),
                run: |__event, __db| ::std::boxed::Box::pin(#ident(
                    __event
                        .downcast_ref::<#event>()
                        .expect("listeners only receive their own event type"),
                    __db,
                )),
            }
        }
    })
}
