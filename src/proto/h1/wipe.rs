//! Wiping of received bytes before their memory is freed.
//!
//! A request head can carry credentials (an `Authorization` value, a cookie, a
//! token in the path). The read buffer the head is parsed from, the slices a
//! parsed head hands out (header values, the URI) and the body chunks read from
//! it all live in blocks of memory that are returned to the allocator when the
//! last of them is dropped, with the peer's bytes still in them.
//!
//! With the `zeroize` feature enabled, every byte read from the peer is
//! overwritten before its block is released:
//!
//! - the read buffer is a [`WipingBuf`]: its filled bytes are wiped when it is
//!   dropped, and when it grows into a new block the old block is wiped before
//!   it is freed;
//! - what is taken out of it ([`split_to`], [`hold`]) is copied once into a
//!   block that wipes itself when the last `Bytes` sharing it is dropped, and
//!   the bytes left behind in the read buffer's block are wiped at once.
//!
//! Without the feature, nothing is wiped or copied: [`hold`] and [`split_to`]
//! freeze the bytes in place, exactly as before.

use std::fmt;
use std::ops::{Deref, DerefMut};

use bytes::{Bytes, BytesMut};

/// Overwrites `bytes` with zeros.
#[cfg(feature = "zeroize")]
pub(crate) fn wipe(bytes: &mut [u8]) {
    zeroize::Zeroize::zeroize(bytes);
}

/// Does nothing: the `zeroize` feature is disabled.
#[cfg(not(feature = "zeroize"))]
pub(crate) fn wipe(_bytes: &mut [u8]) {}

/// A block holding a copy of a peer's bytes; wiped before it is freed.
#[cfg(feature = "zeroize")]
struct Wiped(Box<[u8]>);

#[cfg(feature = "zeroize")]
impl AsRef<[u8]> for Wiped {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

#[cfg(feature = "zeroize")]
impl Drop for Wiped {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

/// Moves the bytes of `taken` into a block that wipes itself when the last
/// `Bytes` sharing it is dropped, and wipes `taken` where it stands.
#[cfg(feature = "zeroize")]
pub(crate) fn hold(taken: &mut BytesMut) -> Bytes {
    if taken.is_empty() {
        return Bytes::new();
    }
    let held = Bytes::from_owner(Wiped(Box::from(&**taken)));
    wipe(taken);
    held
}

/// Takes the bytes of `taken` without copying them.
#[cfg(not(feature = "zeroize"))]
pub(crate) fn hold(taken: &mut BytesMut) -> Bytes {
    taken.split().freeze()
}

/// Splits the first `at` bytes off `buf` (see [`hold`]).
pub(crate) fn split_to(buf: &mut BytesMut, at: usize) -> Bytes {
    let mut taken = buf.split_to(at);
    hold(&mut taken)
}

/// The read buffer: a `BytesMut` whose filled bytes are wiped before its block
/// is released.
pub(crate) struct WipingBuf(BytesMut);

impl WipingBuf {
    pub(crate) fn with_capacity(capacity: usize) -> WipingBuf {
        WipingBuf(BytesMut::with_capacity(capacity))
    }

    /// Makes room for at least `additional` more bytes.
    ///
    /// With the `zeroize` feature, when that takes a new block, the filled
    /// bytes are copied into it and the old block is wiped before it is freed
    /// (`BytesMut::reserve` would free or reuse it with the bytes still in it).
    pub(crate) fn reserve(&mut self, additional: usize) {
        if self.0.capacity() - self.0.len() >= additional {
            return;
        }
        if cfg!(feature = "zeroize") {
            let mut grown = BytesMut::with_capacity(self.0.len() + additional);
            grown.extend_from_slice(&self.0);
            wipe(&mut self.0);
            self.0 = grown;
        } else {
            self.0.reserve(additional);
        }
    }

    /// Hands the filled bytes over (see [`hold`]).
    pub(crate) fn into_bytes(mut self) -> Bytes {
        hold(&mut self.0)
    }
}

impl Deref for WipingBuf {
    type Target = BytesMut;

    fn deref(&self) -> &BytesMut {
        &self.0
    }
}

impl DerefMut for WipingBuf {
    fn deref_mut(&mut self) -> &mut BytesMut {
        &mut self.0
    }
}

impl fmt::Debug for WipingBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl Drop for WipingBuf {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"authorization: Bearer sk-wipe-test-0123456789";

    #[test]
    fn hold_keeps_the_bytes() {
        let mut taken = BytesMut::from(SECRET);
        let held = hold(&mut taken);
        assert_eq!(&held[..], SECRET);
    }

    #[cfg(feature = "zeroize")]
    #[test]
    fn hold_wipes_where_the_bytes_stood() {
        let mut taken = BytesMut::from(SECRET);
        let _held = hold(&mut taken);
        assert_eq!(taken.len(), SECRET.len());
        assert!(taken.iter().all(|b| *b == 0));
    }

    #[test]
    fn wipe_zeroes_only_with_the_feature() {
        let mut bytes = SECRET.to_vec();
        wipe(&mut bytes);
        if cfg!(feature = "zeroize") {
            assert!(bytes.iter().all(|b| *b == 0));
        } else {
            assert_eq!(&bytes[..], SECRET);
        }
    }

    #[test]
    fn split_to_takes_the_front() {
        let mut buf = BytesMut::from(SECRET);
        buf.extend_from_slice(b"\r\n\r\nbody");
        let head = split_to(&mut buf, SECRET.len());
        assert_eq!(&head[..], SECRET);
        assert_eq!(&buf[..], b"\r\n\r\nbody");
        // Slices of the taken bytes share them and read the same bytes.
        assert_eq!(&head.slice(15..21)[..], b"Bearer");
    }

    #[test]
    fn hold_of_nothing_is_empty() {
        let mut taken = BytesMut::new();
        assert!(hold(&mut taken).is_empty());
    }

    #[test]
    fn reserve_keeps_the_filled_bytes_when_it_moves_them() {
        let mut buf = WipingBuf::with_capacity(8);
        buf.extend_from_slice(&SECRET[..8]);
        buf.reserve(4096);
        assert!(buf.capacity() - buf.len() >= 4096);
        buf.extend_from_slice(&SECRET[8..]);
        assert_eq!(&buf[..], SECRET);
        // Room already there: nothing moves.
        let before = buf.as_ptr();
        buf.reserve(1);
        assert_eq!(buf.as_ptr(), before);
    }

    #[test]
    fn into_bytes_hands_over_the_filled_bytes() {
        let mut buf = WipingBuf::with_capacity(0);
        buf.reserve(SECRET.len());
        buf.extend_from_slice(SECRET);
        assert_eq!(&buf.into_bytes()[..], SECRET);
    }
}
