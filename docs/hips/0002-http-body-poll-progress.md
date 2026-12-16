# HIP-0002: `Body::poll_progress()`

- Authors: katelyn martin @cratelyn
- Created: 26-10-12
- PR: TBD

## Summary

This document proposes the introduction of a new `Body::poll_progress()`
trait method.

## Tenets

In addition to Hyper's project-level tenets (see `docs/TENETS.md`), this
proposal was written with the following tenets in mind:

- Do not break existing code. `Body` is a widely used and long-standing
  interface that is foundational to many parts of the Rust ecosystem. As a
  consequence of this fact, we should not make any additions or alterations to
  this trait that have the potential to break any existing code that polls and
  consumes a body.
- Be intuitive. This document proposes additions to the conceptual model of how
  a `Body` is polled. These additions should be intuitive based upon common
  existing conventions in the Rust ecosystem. In other words, the intent and
  purpose of any new `Body` methods should be discernible based upon the
  methods' names and type signatures.
- Avoid MSRV changes, if at all possible. Hyper is in use in many environments
  today, some of which are sensitive and thus subject to conservative postures
  with regards to dependency and toolchain upgrades. As a result of this broad
  footprint, we should generally strive to avoid disruptive updates to our
  minimum supported rust version (MSRV).

## Motivation

`http_body::Body` is a trait representing the streaming body of a request or
response. This trait is used throughout not only `hyper`, but also much of the
Rust ecosystem as the foundational interface representing the stream of data in
a message payload. This trait is designed for use in asynchronous applications
running inside of runtimes like `tokio`, a common pattern within the Rust
ecosystem for performantly dealing with asynchronous I/O.

To help explain the motivation for this new method, we will walk through some
conceptual properties of bodies. Skip ahead to "On Polling", below, for a
concise description of the issue.

### Bodies are streams

Today, the signature of the `Body` trait is shown below. For the purpose of
this discussion we will elide the hinting methods `Body::is_end_stream()` and
`Body::size_hint()`.

```rust
pub trait Body {
    type Data: Buf;
    type Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>>;
}
```

This is worth comparing to the signature of `std::async_iter::AsyncIterator`
(rust-lang/rust#79024), which defines the concept of an asynchronous
iterator.

```rust
pub trait AsyncIterator {
    type Item;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Self::Item>>;
}
```

Notice how `Body::poll_frame()` and `AsyncIterator::poll_next()` share the
same `Pin<&mut Self>` receiver, and both require a mutable reference to the
`std::task::Context` of an asynchronous task. Notice that both return a
`Poll<Option<T>>` value, but `Body::poll_frame()` differs in two ways: (1)
polling a body is a _fallible_ operation, and (2) a body yields
`http_body::Frame<T>`s, which may be either a chunk of data or a collection
of trailers.

To put this succinctly, `http_body::Body` is a fallible stream of frames,
intended for use in HTTP clients and servers.

### Bodies are not buffered streams

The idea for `Body::poll_progress()` is inspired in part by a problem that the
Rust project's async working group calls "_Barbara battles buffered streams_".
To briefly summarize, polling a collection of futures and processing their
results can be tricky, even for experienced Rust developers.

There is a wealth of previous literature on this topic that we can draw from,
but it's worth delineating how bodies _differ_ from something like
`FuturesUnordered` or `BufferUnordered`.

Most importantly, a body is _ordered_. Its contents are typically considered to
be consecutive chunks of a single object, each of which is a `Buf` of bytes.
These chunks are often coalesced using a combinator like
`http_body_util::combinators::Collect` into a single buffer, e.g. `Bytes`.

Relatedly, a body is _serial_. The individual chunks of a body are not, and can
not be, polled concurrently like the children contained within a collection
like `FuturesUnordered`. A body exposes a very similar public interface, but it
is not a composite of multiple concurrent asynchronous tasks.

### Futurelock is less applicable

"Futurelock" is an especially important part of the design space of
`AsyncIterator::poll_progress()`. Put briefly, asynchronous applications must
be wary of deadlocks caused by the interaction between cancellation and
contended resources.

Bodies and futures are similar in shape, but have subtly different concerns.
Futures are a general abstraction to represent the broader concept of
asynchrony, while bodies are narrowly focused upon streams of data being sent
across a network. Request and response bodies implementations do not typically
interact with locked resources.

### On Polling

If bodies are ordered, and not a collection of concurrent futures like those
that inspired `AsyncIterator::poll_progress()`, why would it benefit from a
mechanism like this? This excerpt from the documentation of
`std::future::Future::poll()` describes what occurs when an executor polls a
future that is not yet ready to yield a value:

> When a future is not ready yet, `poll` returns `Poll::Pending` and stores a
> clone of the `Waker` copied from the current `Context`. This `Waker` is then
> woken once the future can make progress. For example, a future waiting for a
> socket to become readable would call `.clone()` on the `Waker` and store it.
> When a signal arrives elsewhere indicating that the socket is readable,
> `Waker::wake` is called and the socket future's task is awoken. Once a task
> has been woken up, it should attempt to `poll` the future again, which may or
> may not produce a final value.

Now consider this snippet from Sean's post describing the motivation for
`Body::poll_progress()`, piping a body into a destination sink of some kind:

```rust
while let Some(frame) = body.frame().await? {
    // what if body (^) cancels while we wait here?
    dst.send(frame).await?;
}
```

> The destination might not have space, and so we’ll wait for it to get more.
> But the body could give up during that time. Since the task is only waiting
> on when the `dst` is ready, it could wait a significant amount of time and
> never notice that the body (source) has canceled.

To restate this succinctly: `Body` needs a way to propagate cancellation when
backpressure is being applied.

## Recommendation

Introduce a new method to `http_body::Body`, with the following signature:

```rust
fn poll_progress(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>
) -> Poll<Result<std::convert::Infallible, Self::Error>> {
    Poll::Pending
}
```

When `Body::poll_frame()` returns `Poll::Pending`, consumers may then call
`poll_progress()`. A call to `Body::poll_progress()` may return either
`Poll::Pending` or `Poll::Ready(Err(_))`. Body middleware may use this method
to indicate to their consumers that a stream should be aborted.

<!-- markdownlint-disable-next-line heading-increment -->
#### The Rules of `poll_progress()`

A consumer is not required to call `poll_progress()` after `poll_frame()`
returns `Poll::Pending`.

A body _must_ allow calling `poll_progress()` after `poll_frame()` returns
`Poll::Pending`. A body is not required to support calling `poll_progress()`
until `poll_frame()` returns `Poll::Pending`.

After `poll_frame()` returns `Poll::Pending`, a consumer may continue to call
`poll_progress()` repeatedly.

When `poll_progress()` returns an error `Poll::Ready(Err(_))`, the consumer
should propagate this error as if it was an error returned by `poll_frame()`,
and discard the body. Consumers should not call `poll_frame()` after
`poll_progress()` returns an error.

A consumer should not continue calling `poll_progress()` after
the body has been polled to completion, i.e. `poll_frame()` has returned
`Poll::Ready(None)`, or `is_end_stream()` has returned `true`.

<!-- markdownlint-disable-next-line heading-increment -->
#### `Body::poll_progress()` is a provided method

Above, this proposal suggests a default implementation for this trait method,
following what is outlined in the hyperium/http-body#90. It is worth taking a
moment to explicitly describe the tradeoff being made here, by opting to define
this as a provided method, rather than a required method.

Introducing a new provided method with a default implementation will not be a
breaking change. For a foundational crate like `http-body` that much of the
Rust ecosystem depends on, this is valuable, and avoids upgrade churn and
compatibility issues as different dependents upgrade to this new version of
the `Body` trait.

The downside of this is that users who wish to make use of this functionality
will need to manually audit their body combinators, types akin to those in
`http_body_util::combinators::*` that wrap an inner `B: Body`, for any missing
delegation.

For example, consider the following simple wrapper, that logs when
`Body::poll_frame()` is called via `tracing`:

```rust
struct Combinator<B> {
    inner: B,
}

impl<B: Body> Body for Combinator<B>
{
    type Data = B::Data;
    type Error = B::Error;
    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.project();
        tracing::info!("poll_frame was called");
        this.inner.poll_frame(cx)
    }
}
```

This code, as written, would not call `<B as Body>::poll_progress()` when
`<Combinator<B> as Body>::poll_progress()` is called, because of the provided
default implementation that always returns `Poll::Pending`. If the inner `B` is
a body whose implementation of `Body` contains meaningful logic within its
`poll_progress()`, this could be surprising to developers.

This is unfortunate, and requires care on the part of library authors and those
that wish to use `Body::poll_progress()` in their applications. However, this
is ultimately the same problem those that wish to make use of hints
(`is_end_stream()` or `size_hint()`) when consuming bodies in their
applications.

Finally, we may always promote a provided method into a required method at a
later date, in the unlikely event that these downsides turn out to outweigh the
compatibility issues that a 2.0 major release would entail. Introducing this
method with a default implementation is ultimately the conservative choice,
and one that can be reevaluated later if needed.

## Unresolved Questions

## User Experience

Generally, most end users of hyper will not need to implement this method
directly. Code within hyper will be updated to account for this trait method,
and library maintainers responsible for body middleware
(e.g. `http-body-util`) will need to update combinators to delegate to their
inner bodies.

Existing code should not typically need to be reworked
significantly. To repeat the `Combinator<B>` example from before, the

```diff
 struct Combinator<B> {
     inner: B,
 }

 impl<B: Body> Body for Combinator<B>
 {
     type Data = B::Data;
     type Error = B::Error;
     fn poll_frame(
         self: Pin<&mut Self>,
         cx: &mut Context<'_>,
     ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
         let this = self.project();
         tracing::info!("poll_frame was called");
         this.inner.poll_frame(cx)
     }
+
+    fn poll_progress(
+        self: Pin<&mut Self>,
+        cx: &mut Context<'_>
+    ) -> Poll<Result<std::convert::Infallible, Self::Error>> {
+        Poll::Pending
+    }
 }
```

Note that `Body::poll_progress()` _extends_ the contract of a body, rather
than changing it. In other words, this permits the authorship of _new_
middleware layers that e.g. enforce timeouts where doing so was not
previously possible. The semantics of existing middleware is not expected to
be significantly impacted by this.

## Implementation

As outlined above, this is not a particularly _large_ introduction. Adding
this method to `http_body` itself is on the order of 6 lines of new code,
not counting the task of documenting `Body::poll_progress()`, using verbiage
from this proposal.

Once this is available, hyper should be updated to make use of this new
interface. This has been prototyped already, in hyperium/hyper#3169, but should
be updated to be based on the current state of the `master` branch with merge
conflicts addressed.

On the HTTP/1 side, `Dispatcher<D, Bs, I, T>::poll_write()` should be changed
to check for an early error from `poll_progress()`, in the cases where
buffering a body is not possible. On the HTTP/2 side, `<PipeToSendStream<S> as
Future>::poll()` should be changed to check for errors from `poll_progress()`
when `SendStream<_>::poll_capacity()` returns `Poll::pending`.

We may also wish to introduce new body middleware layers to `http-body-util`
to provide off-the-shelf implementations of common patterns enabled by this
method. As a start, a `TimeoutBody<B>` middleware with a configurable idle
timeout between frames would be immediately useful.

## Testing Plan

(Optional: are there any special considerations for testing required?)

## Security Considerations

The introduction of `Body::poll_progress()` generally improves hyper's security
posture. This new method provides a mechanism that allows servers to
proactively defend against situations in which, for example, a slow-reading
client causes a stream to become stalled. Above, we note that `poll_progress()`
will be a provided method with a default implementation that always returns
`Poll::Pending`. This default implementation mirrors the existing behavior,
because no errors can be eagerly reported between calls to `poll_frame()`
today. Introducing this will not degrade the security of any existing code.

Introducing `Body::poll_progress()` should not introduce any opportunity for
existing code to truncate or otherwise corrupt body streams. Existing callers
can continue to strictly invoke `poll_frame()` to ready a body, without
experiencing any changes in behavior. Users that wish to _opt-in_ to use this
method should also not experience any correctness or security issues, so long
as they follow the rules outlined in the section above.

Combinators that forget to override `Body::poll_progress()` should not cause
any corruption of body data. If a combinator does not delegate down to an
inner implementation of this method, while no errors will be propagated,
there will not be any misuse of the method: calling this method is strictly
optional!

## Alternatives

### What about `Poll<Result<(), Self::Error>>`?

One alternative signature could involve using the empty unit type `()` in our
return type, rather than the uninhabited `std::convert::Infallible`.

This is not ideal, particularly because the intention and semantics of the
method are both muddied when `Body::poll_progress()` can return either
`Poll::Pending` or `Poll::Ready(Ok(()))`. For example, it is not immediately
intuitive whether a caller must _continue_ to call `poll_progress()` until it
returns `Poll::Ready(Ok(()))`, or whether `poll_progress()` can be called
again after `Poll::Ready(Ok(()))` is returned once.

Modeling this method using `std::convert::Infallible` rules these questions
out by virtue of `Poll::Ready(Ok(_))` never happening in the first place.

### What about `Poll<Result<!, Self::Error>>`?

Another alternative could be to use the _primitive_ "never" type.
The `!` type has now been stabilized (see rust-lang/rust#155499), and is
stable as of Rust 1.100. This was suggested
[multiple](https://github.com/hyperium/http-body/pull/90#issuecomment-2821998494)
[times](https://github.com/hyperium/http-body/pull/90#discussion_r1428381267)
during discussion in hyperium/http-body#90, and thus bears some examination.

```rust
fn poll_progress(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>
) -> Poll<Result<!, Self::Error>> {
    Poll::Pending
}
```

The primary downside of using `!` for this would be disrupting hyper's minimum
supported rust version (MSRV). As a refresher, the MSRV policy is outlined
in `docs/MSRV.md`, and at time of writing is as follows:

> hyper's current policy is to always support a Rust version at least 6 months
> old. That is, a compiler version released within the last 6 months can
> compile hyper. It is possible that an older compiler can work, but that is
> not guaranteed. We try to increase the MSRV responsibly, only when a
> significant new feature is needed.
>
> The current MSRV is: **1.63**.

Rust 1.100, which stabilized `!`, was released on November 12th,
2026. Rust 1.100 version would accordingly become a candidate for potential use
in hyper on May 12th, 2027 at the soonest. This would be a significant step
forward for hyper, and could leave some users in some sensitive environments
stranded without a viable path towards further upgrades.

Using `std::convert::Infallible` lets us sidestep this quandry. In 1.100, this
type is a type alias to the primitive `!` type:

```rust
pub type Infallible = !;
```

Using `Infallible` means that we can ship something now, without waiting an
interminable amount of time for our MSRV to facilitate using `!`, in a manner
that will be equivalent in the future.

### Other Names

A variety of names for this method have been suggested over the last few years.
While I am not personally very subjectively drawn to any of these suggestions,
I want to catalogue them here (in roughly chronological order), for posterity:

- `poll_abort`
- `poll_healthy`
- `is_healthy`
- `poll_closed`
- `is_closed`
- `poll_canceled`
- `poll_frame_error`
- `poll_failure`

Above, we outlined some of the practical differences between `AsyncIterator`
and `Body`. Because these two interfaces both abstract over "streams",
adhering to a common convention of methods named `poll_progress` seems like a
strong point in favor of calling this method `poll_progress`.

There is fairly established consensus at this point that this mechanism should
have a `Pin<&mut Self>` receiver and accept a mutable reference to the current
`Context`, so that timers can be polled, and to facilitate other background
progress that might otherwise occur in `poll_frame`. With this in mind,
alternate names like `is_healthy` or `is_closed` would not follow the typical
API conventions of `is_*` methods having `&self` receivers and returning a
boolean.

Suggestions like `poll_frame_error` or `poll_failure` stemmed from questions
about error semantics, and I believe this can be addressed by providing clear
documentation about the rules of this interface.

## References

- <https://docs.rs/http-body-util/latest/http_body_util/combinators/struct.Collect.html>
- <https://docs.rs/bytes/latest/bytes/buf/trait.Buf.html>
- <https://docs.rs/futures/latest/futures/prelude/trait.Stream.html>
- <https://github.com/rust-lang/rust/issues/79024>

<!-- markdownlint-disable-next-line heading-increment -->
#### Barbara Battles Buffered Streams

Other previous writing on the buffered stream problem can be found below:

- <https://github.com/rust-lang/wg-async/blob/master/src/vision/submitted_stories/status_quo/barbara_battles_buffered_streams.md>
- <https://rfd.shared.oxide.computer/rfd/0609>
- <https://tmandry.gitlab.io/blog/posts/for-await-buffered-streams/>
- <https://without.boats/blog/poll-progress/>
- <https://jacko.io/snooze.html>

<!-- markdownlint-disable-next-line heading-increment -->
#### Related Hyper Issues & PR's

- <https://seanmonstar.com/blog/body-poll-progress/>
- <https://github.com/hyperium/hyper/issues/3121>
- <https://github.com/hyperium/hyper/pull/3169>
- <https://github.com/hyperium/http-body/pull/90>

<!-- markdownlint-disable-next-line heading-increment -->
#### Rust RFC's

- <https://github.com/rust-lang/rfcs/pull/4019>
- <https://github.com/rust-lang/rfcs/pull/4020>
