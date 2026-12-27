//! [`Hook`], middleware split around the rest of the chain, which runs without a future of its
//! own.

use std::future::Future;
use std::mem::MaybeUninit;
use std::pin::Pin;
use std::sync::Arc;

use super::Next;
use crate::extractors::Entries;
use crate::router::Mode;
use crate::router::Shared;
use crate::server_support::guard;
use crate::types::Request;
use crate::types::Response;

/// Middleware that sees the request before the rest of the chain and the response after it,
/// inside the router's own future: up to four hooks in a row allocate nothing.
///
/// # Examples
///
/// ```rust
/// use tako::middleware::{After, Hook};
/// use tako::router::{Mode, Router};
/// use tako::types::{Request, Response};
///
/// struct Tag(&'static str);
///
/// impl<M: Mode> Hook<M> for Tag {
///     type Carry = bool;
///
///     fn before(&self, req: &mut Request) -> Result<bool, Response> {
///         Ok(req.headers().contains_key("x-debug"))
///     }
///
///     fn after(&self, debug: bool, mut response: Response) -> After<M> {
///         if debug {
///             response.headers_mut().insert("x-tag", self.0.parse().unwrap());
///         }
///         After::Ready(response)
///     }
/// }
///
/// let router = Router::new();
/// router.hook(Tag("v1"));
/// ```
pub trait Hook<M: Mode = Shared>: Send + Sync + 'static {
  /// What `before` hands to `after`; up to two words are kept without an allocation.
  type Carry: Send + 'static;

  /// The request entries `before` reads beyond the request's own fields; the route attaches
  /// these and its handler's. The default, every entry, is always correct.
  const ENTRIES: Entries = Entries::ALL;

  /// Runs before the rest of the chain; `Err` answers the request instead, without `after`.
  #[allow(
    clippy::result_large_err,
    reason = "the early answer is moved once, as a handler's is"
  )]
  fn before(&self, req: &mut Request) -> Result<Self::Carry, Response>;

  /// Finishes the response the rest of the chain gave.
  fn after(&self, carry: Self::Carry, response: Response) -> After<M>;

  /// Runs instead of `after` when the rest of the chain gives no response: the request was
  /// dropped, as when its client leaves, or, if [`std::thread::panicking`], its handler panicked.
  fn abandoned(&self, carry: Self::Carry) {
    drop(carry);
  }
}

/// Calls [`Hook::abandoned`] if it is dropped with the carry.
struct Unanswered<'a, M: Mode, H: Hook<M>>(&'a H, Option<H::Carry>);

impl<M: Mode, H: Hook<M>> Drop for Unanswered<'_, M, H> {
  fn drop(&mut self) {
    if let Some(carry) = self.1.take() {
      abandon(self.0, carry);
    }
  }
}

fn abandon<M: Mode, H: Hook<M>>(hook: &H, carry: H::Carry) {
  // A second panic while the first one unwinds would end the process.
  let _ = guard::catch("a middleware", || hook.abandoned(carry));
}

/// `hook` as the closure its [`IntoMiddleware`](super::IntoMiddleware) impl returns.
#[doc(hidden)]
pub fn from_hook<H: Hook>(
  hook: H,
) -> impl Fn(Request, Next) -> Pin<Box<dyn Future<Output = Response> + Send + 'static>>
+ Clone
+ Send
+ Sync
+ 'static {
  let hook = Arc::new(hook);
  move |mut req, next| -> Pin<Box<dyn Future<Output = Response> + Send>> {
    let hook = Arc::clone(&hook);
    Box::pin(async move {
      let mut waiting = match hook.before(&mut req) {
        Ok(carry) => Unanswered(&*hook, Some(carry)),
        Err(response) => return response,
      };
      let response = next.run(req).await;
      let after = match waiting.1.take() {
        Some(carry) => hook.after(carry, response),
        None => After::Ready(response),
      };
      match after {
        After::Ready(response) => response,
        After::Pending(future) => future.await,
      }
    })
  }
}

/// What [`Hook::after`] returns.
pub enum After<M: Mode = Shared> {
  /// The finished response.
  Ready(Response),
  /// Work that finishes the response, such as compressing its body; see [`After::later`].
  Pending(M::BoxFuture),
}

impl<M: Mode> After<M> {
  /// Finishes the response with `future`, boxed.
  pub fn later<F>(future: F) -> Self
  where
    F: Future<Output = Response> + Send + 'static,
  {
    Self::Pending(M::box_send(future))
  }
}

/// A [`Hook`] of any type, as a chain stores it.
pub(crate) trait ErasedHook<M: Mode>: Send + Sync {
  fn entries(&self) -> Entries;
  #[allow(clippy::result_large_err, reason = "as for `Hook::before`")]
  fn before(&self, req: &mut Request) -> Result<Carry, Response>;
  /// # Safety
  ///
  /// `carry` must come from this hook's `before` and not have been used since.
  unsafe fn after(&self, carry: Carry, response: Response) -> After<M>;
  /// Gives a carry whose `after` will not run to [`Hook::abandoned`].
  ///
  /// # Safety
  ///
  /// As for `after`.
  unsafe fn discard(&self, carry: Carry);
}

impl<M: Mode, H: Hook<M>> ErasedHook<M> for H {
  fn entries(&self) -> Entries {
    H::ENTRIES
  }

  #[inline]
  fn before(&self, req: &mut Request) -> Result<Carry, Response> {
    Hook::before(self, req).map(pack)
  }

  #[inline]
  unsafe fn after(&self, carry: Carry, response: Response) -> After<M> {
    // SAFETY: the caller hands back, once, what `before` packed from an `H::Carry`.
    Hook::after(self, unsafe { unpack::<H::Carry>(carry) }, response)
  }

  unsafe fn discard(&self, carry: Carry) {
    // SAFETY: as for `after`.
    abandon(self, unsafe { unpack::<H::Carry>(carry) });
  }
}

/// A hook's carry of any type: the value when it fits in two words, else a `Box` of it. Its
/// hook knows which, so the slot needs no tag and no drop of its own.
pub(crate) type Carry = MaybeUninit<[usize; 2]>;

const fn fits<T>() -> bool {
  size_of::<T>() <= size_of::<Carry>() && align_of::<T>() <= align_of::<Carry>()
}

#[inline]
fn pack<T>(value: T) -> Carry {
  let mut carry = Carry::uninit();
  if fits::<T>() {
    // SAFETY: the slot is large and aligned enough for `T`.
    unsafe { carry.as_mut_ptr().cast::<T>().write(value) };
  } else {
    // SAFETY: a `Box` of a sized type is one pointer, which the slot holds.
    unsafe { carry.as_mut_ptr().cast::<Box<T>>().write(Box::new(value)) };
  }
  carry
}

/// # Safety
///
/// `carry` must come from `pack::<T>` and not have been unpacked before.
#[inline]
unsafe fn unpack<T>(carry: Carry) -> T {
  if fits::<T>() {
    // SAFETY: the slot holds a `T`, by the caller.
    unsafe { carry.as_ptr().cast::<T>().read() }
  } else {
    // SAFETY: the slot holds a `Box<T>`, by the caller.
    *unsafe { carry.as_ptr().cast::<Box<T>>().read() }
  }
}
