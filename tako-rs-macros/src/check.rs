//! Assertions that name the part of a function that keeps it from being a handler.

use proc_macro2::TokenStream;
use proc_macro2::TokenTree;
use quote::format_ident;
use quote::quote;
use quote::quote_spanned;
use syn::FnArg;
use syn::Ident;
use syn::ItemFn;
use syn::ReturnType;
use syn::Type;
use syn::parse::Parse;
use syn::parse::ParseStream;
use syn::spanned::Spanned;

/// The number of arguments that `Handler` is implemented for.
const MAX_ARGUMENTS: usize = 12;

#[derive(Default)]
pub(crate) struct Options {
  /// The future need not be `Send`.
  local: bool,
}

impl Parse for Options {
  fn parse(input: ParseStream) -> syn::Result<Self> {
    if input.is_empty() {
      return Ok(Self::default());
    }
    let word = input.parse::<Ident>()?;
    if word != "local" {
      return Err(syn::Error::new(word.span(), "expected `local`"));
    }
    Ok(Self { local: true })
  }
}

pub(crate) fn expand(func: &ItemFn, options: Options) -> TokenStream {
  let signature = &func.sig;
  if let Some(argument) = signature.inputs.iter().nth(MAX_ARGUMENTS) {
    let message = format!("a handler has at most {MAX_ARGUMENTS} arguments");
    return syn::Error::new(argument.span(), message).to_compile_error();
  }
  // Which types a generic function gets is known only where it is used.
  if !signature.generics.params.is_empty() {
    return TokenStream::new();
  }
  let types = (signature.inputs.iter())
    .filter_map(|argument| match argument {
      FnArg::Typed(argument) => Some(&*argument.ty),
      FnArg::Receiver(_) => None,
    })
    .collect::<Vec<_>>();
  let last = types.len().saturating_sub(1);
  let arguments = types.iter().enumerate().map(|(at, ty)| {
    let check = if at == last {
      quote!(last_argument)
    } else {
      quote!(argument)
    };
    assert(&check, ty)
  });
  let is_async = signature.asyncness.is_some();
  let result = match &signature.output {
    ReturnType::Type(_, ty) if is_async => assert(&quote!(result), ty),
    ReturnType::Type(_, ty) if options.local => assert(&quote!(future), ty),
    ReturnType::Type(_, ty) => assert(&quote!(sendable_future), ty),
    ReturnType::Default if is_async => TokenStream::new(),
    ReturnType::Default => {
      let message = "a handler is an `async fn`, or returns a future";
      return syn::Error::new(signature.fn_token.span, message).to_compile_error();
    }
  };
  let send = (is_async && !options.local).then(|| {
    let name = &signature.ident;
    let values = (0..types.len())
      .map(|at| format_ident!("argument_{at}"))
      .collect::<Vec<_>>();
    let call =
      quote_spanned!(name.span()=> ::tako::__private::check::sendable(#name(#(#values),*)));
    quote! {
      fn sendable(#(#values: #types),*) {
        #call;
      }
    }
  });
  quote! {
    #[allow(unused, clippy::all, clippy::nursery, clippy::pedantic)]
    const _: () = {
      fn check() {
        #(#arguments)*
        #result
      }
      #send
    };
  }
}

/// Nothing for a type with an `impl Trait`, which only a function's signature may name.
fn assert(check: &TokenStream, ty: &Type) -> TokenStream {
  if names_impl(quote!(#ty)) {
    return TokenStream::new();
  }
  quote_spanned!(ty.span()=> ::tako::__private::check::#check::<#ty>();)
}

fn names_impl(tokens: TokenStream) -> bool {
  tokens.into_iter().any(|token| match token {
    TokenTree::Ident(word) => word == "impl",
    TokenTree::Group(group) => names_impl(group.stream()),
    _ => false,
  })
}
