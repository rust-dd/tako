//! Closures lent to requests: a request borrows what a closure captured, so nothing is cloned.

use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;

use thread_local::ThreadLocal;

/// One request's hold on a closure.
///
/// # Safety
///
/// The closure stays alive and in one place until the loan drops, also when the loan moves.
pub unsafe trait Loan: Send + Sync + 'static {
  type Closure: 'static;

  fn closure(&self) -> &Self::Closure;
}

/// Whether requests can share `F` without counting: it has no captures to keep alive.
pub(crate) const fn is_free<F>() -> bool {
  size_of::<F>() == 0 && !std::mem::needs_drop::<F>()
}

/// A loan of a closure without captures, or of an `async fn`.
pub(crate) struct Free<F>(PhantomData<fn() -> F>);

impl<F> Clone for Free<F> {
  fn clone(&self) -> Self {
    *self
  }
}

impl<F> Copy for Free<F> {}

impl<F> Free<F> {
  pub(crate) fn new(closure: F) -> Self {
    assert!(is_free::<F>());
    std::mem::forget(closure);
    Self(PhantomData)
  }
}

// SAFETY: a value without size lies in no memory that could be freed or moved.
unsafe impl<F: Send + Sync + 'static> Loan for Free<F> {
  type Closure = F;

  fn closure(&self) -> &F {
    // SAFETY: `F` has no size, checked in `new`, which was given a value of it and kept it.
    unsafe { NonNull::<F>::dangling().as_ref() }
  }
}

/// A closure and, if it has captures, each thread's handle to it, so requests on different
/// threads count in different places.
pub(crate) struct Lender<F: Send + Sync> {
  closure: Arc<F>,
  handles: ThreadLocal<Arc<Handle<F>>>,
}

impl<F: Send + Sync> Lender<F> {
  pub(crate) fn new(closure: F) -> Self {
    Self {
      closure: Arc::new(closure),
      handles: ThreadLocal::new(),
    }
  }

  pub(crate) fn lease(&self) -> Lease<F> {
    if const { is_free::<F>() } {
      return Lease(None);
    }
    let handle = Arc::clone(
      self
        .handles
        .get_or(|| Arc::new(Handle(Arc::clone(&self.closure)))),
    );
    Lease(Some(handle))
  }
}

/// The alignment keeps the counts of two threads off one cache line.
#[repr(align(128))]
struct Handle<F>(Arc<F>);

/// A loan from a [`Lender`]; `None` for a closure without captures.
pub(crate) struct Lease<F>(Option<Arc<Handle<F>>>);

// SAFETY: the lease shares ownership of the closure's allocation, or it has none as in `Free`.
unsafe impl<F: Send + Sync + 'static> Loan for Lease<F> {
  type Closure = F;

  fn closure(&self) -> &F {
    match &self.0 {
      Some(handle) => &handle.0,
      // SAFETY: only a lender of a closure without size or drop leases this.
      None => unsafe { NonNull::<F>::dangling().as_ref() },
    }
  }
}

pin_project_lite::pin_project! {
  /// A future that borrows a closure, and the loan of it.
  pub(crate) struct Held<L, Fut> {
    // Dropped before the loan, as the fields drop in this order.
    #[pin]
    future: Fut,
    loan: L,
  }
}

impl<L: Loan, Fut> Held<L, Fut> {
  /// # Safety
  ///
  /// `start` must leave the reference nowhere but in the future it returns, whose output must
  /// not contain it either.
  pub(crate) unsafe fn start(loan: L, start: impl FnOnce(&'static L::Closure) -> Fut) -> Self {
    // SAFETY: the closure outlives the loan, which is dropped after the only future that has
    // the reference.
    let closure = unsafe { &*std::ptr::from_ref(loan.closure()) };
    Self {
      future: start(closure),
      loan,
    }
  }
}

impl<L, Fut: Future> Future for Held<L, Fut> {
  type Output = Fut::Output;

  #[inline]
  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Fut::Output> {
    self.project().future.poll(cx)
  }
}

/// A function or closure that returns a `Send` future when called by value. If it is `Sync`, so
/// is the future of a call by reference, for which stable Rust has no bound of its own.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
  message = "the future of `{Self}` is not `Send`",
  note = "only a local router takes a future that is not `Send`"
)]
pub trait SendCall<Args> {}

macro_rules! impl_send_call {
  ($($Arg:ident)*) => {
    impl<F, Fut, $($Arg,)*> SendCall<($($Arg,)*)> for F
    where
      F: FnOnce($($Arg,)*) -> Fut,
      Fut: Future + Send,
    {
    }
  };
}

impl_send_call!();
impl_send_call!(T1);
impl_send_call!(T1 T2);
impl_send_call!(T1 T2 T3);
impl_send_call!(T1 T2 T3 T4);
impl_send_call!(T1 T2 T3 T4 T5);
impl_send_call!(T1 T2 T3 T4 T5 T6);
impl_send_call!(T1 T2 T3 T4 T5 T6 T7);
impl_send_call!(T1 T2 T3 T4 T5 T6 T7 T8);
impl_send_call!(T1 T2 T3 T4 T5 T6 T7 T8 T9);
impl_send_call!(T1 T2 T3 T4 T5 T6 T7 T8 T9 T10);
impl_send_call!(T1 T2 T3 T4 T5 T6 T7 T8 T9 T10 T11);
impl_send_call!(T1 T2 T3 T4 T5 T6 T7 T8 T9 T10 T11 T12);

pin_project_lite::pin_project! {
  /// A future known to be `Send` from a bound the compiler does not connect with its type.
  pub(crate) struct Sendable<Fut> {
    #[pin]
    future: Fut,
  }
}

// SAFETY: guaranteed by the caller of `new`.
unsafe impl<Fut> Send for Sendable<Fut> {}

impl<Fut> Sendable<Fut> {
  /// # Safety
  ///
  /// `future` must be `Send`, or never leave its thread.
  pub(crate) unsafe fn new(future: Fut) -> Self {
    Self { future }
  }
}

impl<Fut: Future> Future for Sendable<Fut> {
  type Output = Fut::Output;

  #[inline]
  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Fut::Output> {
    self.project().future.poll(cx)
  }
}
