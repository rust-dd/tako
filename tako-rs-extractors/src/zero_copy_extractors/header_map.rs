use std::convert::Infallible;

pub struct HeaderMapBorrowed<'a>(pub &'a http::HeaderMap);

tako_rs_core::head_extractor! {
  impl<'a> HeaderMapBorrowed<'a> {
    type Error = Infallible;
    |head| Ok(Self(head.headers))
  }
}
