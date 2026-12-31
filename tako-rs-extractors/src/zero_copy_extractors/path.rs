use std::convert::Infallible;

/// The request path, borrowed and not percent-decoded.
pub struct PathBorrowed<'a>(pub &'a str);

tako_rs_core::head_extractor! {
  impl<'a> PathBorrowed<'a> {
    type Error = Infallible;
    |head| Ok(Self(head.uri.path()))
  }
}
