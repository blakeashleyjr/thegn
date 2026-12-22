//! Input and memory guards the transports apply, as pure functions.
//!
//! - [`check_bearer_token`]: a credential is interpolated into an HTTP header,
//!   so one holding CR or LF could forge further headers.
//! - [`BodyBudget`]: a response body is bounded *while it is read*, so a
//!   hostile server cannot make the browser buffer gigabytes before the cap
//!   is looked at.
//! - [`QueueBudget`]: the browser pushes WebSocket messages from an event
//!   handler that cannot apply backpressure, so the queue it fills is bounded
//!   and overflow ends the connection.

use crate::error::ClientError;

/// Refuse a bearer token that cannot safely sit in a header value.
///
/// Every byte must be visible ASCII (`0x21..=0x7E`): no CR, LF, NUL, space,
/// DEL or non-ASCII. An empty token means "no credential" and passes; the
/// callers decide whether that is allowed.
pub fn check_bearer_token(token: &str) -> Result<(), ClientError> {
    if token.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        Ok(())
    } else if token.bytes().any(|b| matches!(b, b'\r' | b'\n')) {
        Err(ClientError::InvalidCredential(
            "the token contains a line break",
        ))
    } else {
        Err(ClientError::InvalidCredential(
            "the token holds a character outside visible ASCII",
        ))
    }
}

/// The running size of one response body against its cap.
#[cfg(any(test, target_arch = "wasm32"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BodyBudget {
    max: usize,
    seen: usize,
}

#[cfg(any(test, target_arch = "wasm32"))]
impl BodyBudget {
    pub fn new(max: usize) -> Self {
        Self { max, seen: 0 }
    }

    fn too_big(&self) -> ClientError {
        ClientError::InvalidResponse(format!("response exceeds {} bytes", self.max))
    }

    /// Check a declared `Content-Length` before reading anything. A value
    /// that is absent or unparsable is not an error here (chunked responses
    /// have none): the streamed count in [`Self::add`] is the real bound.
    pub fn declared(&self, content_length: Option<&str>) -> Result<(), ClientError> {
        match content_length.and_then(|v| v.trim().parse::<u64>().ok()) {
            Some(n) if n > self.max as u64 => Err(self.too_big()),
            _ => Ok(()),
        }
    }

    /// Account for a chunk of `n` bytes just read.
    pub fn add(&mut self, n: usize) -> Result<(), ClientError> {
        self.seen = self.seen.saturating_add(n);
        if self.seen > self.max {
            Err(self.too_big())
        } else {
            Ok(())
        }
    }
}

/// Most WebSocket messages the browser may hold unread.
#[cfg(any(test, target_arch = "wasm32"))]
pub const MAX_QUEUED_MESSAGES: usize = 4096;
/// Most message bytes the browser may hold unread (4 MiB: four maximum
/// frames, far more than a live attach ever has in flight).
#[cfg(any(test, target_arch = "wasm32"))]
pub const MAX_QUEUED_BYTES: usize = 4 * 1024 * 1024;

/// What the browser's receive queue holds. Shared between the socket's
/// `onmessage` handler (which [`Self::admit`]s) and `recv` (which
/// [`Self::release`]s).
#[cfg(any(test, target_arch = "wasm32"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueBudget {
    max_messages: usize,
    max_bytes: usize,
    messages: usize,
    bytes: usize,
    overflowed: bool,
}

#[cfg(any(test, target_arch = "wasm32"))]
impl QueueBudget {
    pub fn new(max_messages: usize, max_bytes: usize) -> Self {
        Self {
            max_messages,
            max_bytes,
            messages: 0,
            bytes: 0,
            overflowed: false,
        }
    }

    /// Whether a message of `len` bytes may be queued. After the first
    /// refusal every later message is refused too: the connection is being
    /// dropped, and a gap in the stream must never be papered over by a later
    /// frame getting through.
    pub fn admit(&mut self, len: usize) -> Result<(), ClientError> {
        if self.overflowed
            || self.messages >= self.max_messages
            || self.bytes.saturating_add(len) > self.max_bytes
        {
            self.overflowed = true;
            return Err(ClientError::Oversized(format!(
                "receive queue full ({} messages, {} bytes unread): the consumer is not keeping up",
                self.messages, self.bytes
            )));
        }
        self.messages += 1;
        self.bytes += len;
        Ok(())
    }

    /// A queued message of `len` bytes was taken by the consumer.
    pub fn release(&mut self, len: usize) {
        self.messages = self.messages.saturating_sub(1);
        self.bytes = self.bytes.saturating_sub(len);
    }

    /// Whether the queue has refused a message.
    pub fn overflowed(&self) -> bool {
        self.overflowed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_with_header_breaking_bytes_are_refused() {
        for ok in ["", "tgc1_abc_0123456789abcdef", "a.b-c~d", "!~"] {
            assert_eq!(check_bearer_token(ok), Ok(()), "{ok:?}");
        }
        for (bad, why) in [
            ("tok\r\nX-Evil: 1", "line break"),
            ("tok\nX: y", "line break"),
            ("tok\rx", "line break"),
            ("tok en", "visible ASCII"),
            ("tok\0", "visible ASCII"),
            ("tok\t", "visible ASCII"),
            ("tok\x7f", "visible ASCII"),
            ("t\u{00e9}", "visible ASCII"),
            ("\u{2028}", "visible ASCII"),
        ] {
            match check_bearer_token(bad) {
                Err(ClientError::InvalidCredential(m)) => {
                    assert!(m.contains(why), "{bad:?}: {m}");
                }
                other => panic!("{bad:?}: {other:?}"),
            }
        }
    }

    #[test]
    fn a_declared_length_over_the_cap_is_refused_before_reading() {
        let b = BodyBudget::new(100);
        assert_eq!(b.declared(None), Ok(()));
        assert_eq!(b.declared(Some("100")), Ok(()));
        assert_eq!(b.declared(Some(" 7 ")), Ok(()));
        assert_eq!(b.declared(Some("not a number")), Ok(()));
        for over in ["101", "99999999999999999999999"] {
            // The second value overflows u64 and so parses as "absent"; the
            // streamed count still bounds it.
            let r = b.declared(Some(over));
            if over == "101" {
                assert!(matches!(r, Err(ClientError::InvalidResponse(_))));
            } else {
                assert_eq!(r, Ok(()));
            }
        }
    }

    #[test]
    fn a_streamed_body_is_cut_off_at_the_cap() {
        let mut b = BodyBudget::new(10);
        assert_eq!(b.add(4), Ok(()));
        assert_eq!(b.add(6), Ok(()));
        assert!(matches!(b.add(1), Err(ClientError::InvalidResponse(m)) if m.contains("10 bytes")));
        // Saturation: a huge chunk cannot wrap around to "fits".
        let mut b = BodyBudget::new(10);
        b.add(usize::MAX).unwrap_err();
        b.add(usize::MAX).unwrap_err();
    }

    #[test]
    fn the_receive_queue_is_bounded_by_messages_and_bytes() {
        // By count.
        let mut q = QueueBudget::new(2, 1000);
        assert_eq!(q.admit(1), Ok(()));
        assert_eq!(q.admit(1), Ok(()));
        assert!(matches!(q.admit(1), Err(ClientError::Oversized(_))));
        // By bytes.
        let mut q = QueueBudget::new(100, 10);
        assert_eq!(q.admit(6), Ok(()));
        assert!(
            matches!(q.admit(5), Err(ClientError::Oversized(m)) if m.contains("1 messages, 6 bytes"))
        );
        assert!(q.overflowed());
    }

    #[test]
    fn releasing_makes_room_until_the_queue_has_overflowed() {
        let mut q = QueueBudget::new(2, 100);
        q.admit(10).unwrap();
        q.admit(10).unwrap();
        q.release(10);
        assert_eq!(q.admit(10), Ok(()), "a drained slot is reusable");
        q.admit(10).unwrap_err();
        // After an overflow nothing more is admitted, even with room: the
        // stream already has a hole in it.
        q.release(10);
        q.release(10);
        assert!(q.admit(1).is_err());
        assert!(q.overflowed());
        // Releasing more than was queued never underflows.
        q.release(1_000);
        q.release(1_000);
    }

    #[test]
    fn the_queue_limits_hold_a_few_maximum_frames() {
        use thegn_proto::control_wire::MAX_WIRE_FRAME;
        const { assert!(MAX_QUEUED_BYTES >= 2 * MAX_WIRE_FRAME) };
        let mut q = QueueBudget::new(MAX_QUEUED_MESSAGES, MAX_QUEUED_BYTES);
        for _ in 0..3 {
            q.admit(MAX_WIRE_FRAME).unwrap();
        }
        assert!(
            q.admit(MAX_WIRE_FRAME).is_err(),
            "four 1 MiB frames plus headers exceed 4 MiB"
        );
    }
}
