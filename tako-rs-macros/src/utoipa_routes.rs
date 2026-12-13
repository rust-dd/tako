use proc_macro2::TokenStream;
use quote::format_ident;
use quote::quote;
use syn::Expr;
use syn::Path;
use syn::PathArguments;
use syn::Token;
use syn::parse::Parse;
use syn::parse::ParseStream;
use syn::punctuated::Punctuated;

pub(crate) struct RoutesInput {
  router: Expr,
  handlers: Punctuated<Path, Token![,]>,
}

impl Parse for RoutesInput {
  fn parse(input: ParseStream) -> syn::Result<Self> {
    let router = input.parse()?;
    input.parse::<Token![,]>()?;
    let handlers = Punctuated::parse_terminated(input)?;
    if handlers.is_empty() {
      return Err(input.error("expected at least one `#[utoipa::path]` handler"));
    }
    Ok(Self { router, handlers })
  }
}

pub(crate) fn expand(input: RoutesInput) -> TokenStream {
  let RoutesInput { router, handlers } = input;
  let routes = handlers.iter().map(|handler| {
    let mut doc = handler.clone();
    let last = doc.segments.last_mut().expect("parsed paths are non-empty");
    last.ident = format_ident!("__path_{}", last.ident);
    last.arguments = PathArguments::None;
    quote! {
      ::tako::openapi::utoipa::__route::<#doc, _, _>(
        &mut *__tako_router,
        &mut __tako_openapi,
        #handler,
      );
    }
  });
  quote! {{
    let __tako_router: &mut ::tako::router::Router = #router;
    let mut __tako_openapi = ::tako::openapi::utoipa::openapi::OpenApi::default();
    #(#routes)*
    __tako_openapi
  }}
}
