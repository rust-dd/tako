use proc_macro::TokenStream;
use proc_macro2::Span;
use proc_macro2::TokenStream as TokenStream2;
use quote::format_ident;
use quote::quote;
use syn::Ident;
use syn::ItemFn;
use syn::LitStr;
use syn::parse_macro_input;

use crate::check;
use crate::parse::PathParam;
use crate::parse::ShortcutArgs;
use crate::parse::parse_path;

fn pascal_case(s: &str) -> String {
  let mut out = String::with_capacity(s.len());
  let mut next_upper = true;
  for ch in s.chars() {
    if ch == '_' {
      next_upper = true;
    } else if next_upper {
      out.extend(ch.to_uppercase());
      next_upper = false;
    } else {
      out.push(ch);
    }
  }
  out
}

/// Emits the params struct only for typed placeholders or an explicit `name`.
pub(crate) fn expand_route(
  method: Ident,
  path: LitStr,
  name_override: Option<Ident>,
  func: ItemFn,
) -> TokenStream {
  let span = path.span();
  let path_str = path.value();
  let (stripped, params) = match parse_path(&path_str, span) {
    Ok(v) => v,
    Err(e) => {
      let error = e.to_compile_error();
      return quote!(#error #func).into();
    }
  };

  let fn_name = &func.sig.ident;
  // A method and path hash keeps registrars distinct when modules reuse a handler name.
  let registrar_suffix = {
    let key = format!("{method}_{path_str}");
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325; // FNV-1a 64-bit offset basis
    for byte in key.as_bytes() {
      hash ^= u64::from(*byte);
      hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016X}")
  };
  let registrar_ident = format_ident!(
    "__TAKO_REGISTER_{}_{}",
    fn_name.to_string().to_uppercase(),
    registrar_suffix,
    span = fn_name.span()
  );

  let checks = check::expand(&func, check::Options::default());
  let struct_name = name_override.or_else(|| {
    (!params.is_empty()).then(|| {
      format_ident!(
        "{}Params",
        pascal_case(&fn_name.to_string()),
        span = fn_name.span()
      )
    })
  });
  let params_struct = struct_name.map(|name| expand_params(&name, &method, &stripped, &params));

  quote! {
    #checks

    #params_struct

    #[::tako::__private::linkme::distributed_slice(::tako::router::TAKO_ROUTES)]
    #[linkme(crate = ::tako::__private::linkme)]
    static #registrar_ident: fn(&mut ::tako::router::Router) = |__router| {
      __router.route(::tako::Method::#method, #stripped, #fn_name);
    };

    #func
  }
  .into()
}

/// The struct of a route, with its `METHOD` and `PATH`; without placeholders it has no fields.
fn expand_params(name: &Ident, method: &Ident, path: &str, params: &[PathParam]) -> TokenStream2 {
  let route = quote! {
    impl #name {
      pub const METHOD: ::tako::Method = ::tako::Method::#method;
      pub const PATH: &'static str = #path;
    }
  };
  if params.is_empty() {
    return quote! {
      pub struct #name;

      #route
    };
  }

  let field_idents = params.iter().map(|p| &p.name).collect::<Vec<_>>();
  let field_names = params
    .iter()
    .map(|p| p.name.to_string())
    .collect::<Vec<_>>();
  let field_types = params.iter().map(|p| &p.ty).collect::<Vec<_>>();
  quote! {
    pub struct #name {
      #(pub #field_idents: #field_types,)*
    }

    #route

    impl ::tako::extractors::typed_params::TypedParamsStruct for #name {
      // `FromStr::Err` is uninhabited for `String`, making the `map_err` closure unreachable.
      #[allow(unreachable_code)]
      fn from_path_params(
        __pp: &::tako::extractors::params::PathParams,
      ) -> ::core::result::Result<Self, ::tako::extractors::typed_params::TypedParamsError> {
        ::core::result::Result::Ok(Self {
          #(
            #field_idents: {
              let __raw = __pp
                .0
                .iter()
                .find(|(__k, _)| __k.as_ref() == #field_names)
                .map(|(_, __v)| __v.as_str())
                .ok_or(::tako::extractors::typed_params::TypedParamsError::MissingField(
                  #field_names,
                ))?;
              <#field_types as ::core::str::FromStr>::from_str(__raw).map_err(|__e| {
                ::tako::extractors::typed_params::TypedParamsError::Parse(
                  #field_names,
                  __e.to_string(),
                )
              })?
            },
          )*
        })
      }
    }
  }
}

pub(crate) fn shortcut(
  method_name: &'static str,
  attr: TokenStream,
  item: TokenStream,
) -> TokenStream {
  let ShortcutArgs {
    path,
    name_override,
  } = parse_macro_input!(attr as ShortcutArgs);
  let func = parse_macro_input!(item as ItemFn);
  let method = Ident::new(method_name, Span::call_site());
  expand_route(method, path, name_override, func)
}
