//! What a hub sent before the body of an answer, if that could not be read.
//!
//! An answer with a control character in its head is an error for `ureq`, which then does not say
//! what the status was. A redirect has to be known as one also then.

use std::cell::RefCell;

use ureq::Error;
use ureq::unversioned::transport::{Buffers, ConnectionDetails, Connector, NextTimeout, Transport};

/// More than what `ureq` reads of a head.
const MOST: usize = 128 << 10;

thread_local! {
    /// The last head with a control character that came in this thread. A request is made in the
    /// thread that asks for it.
    static LAST: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
}

/// Forget what came before.
pub fn forget() {
    LAST.set(None);
}

/// The status and the `Location` of the last head that could not be read, if it is that of a redirect.
pub fn broken_redirect() -> Option<(u16, Option<Vec<u8>>)> {
    read(&LAST.take()?)
}

fn read(head: &[u8]) -> Option<(u16, Option<Vec<u8>>)> {
    let mut lines = head.split(|b| *b == b'\n');
    let mut words = lines.next()?.split(|b| *b == b' ');
    let status = str::from_utf8(words.nth(1)?).ok()?.trim().parse().ok()?;
    if !is_redirect(status) {
        return None;
    }
    let to = lines.take_while(|line| !line.trim_ascii().is_empty());
    let to = to.filter_map(|line| {
        let colon = line.iter().position(|b| *b == b':')?;
        let (name, value) = line.split_at(colon);
        let value = value[1..].strip_suffix(b"\r").unwrap_or(&value[1..]);
        name.eq_ignore_ascii_case(b"location")
            .then(|| value.to_vec())
    });
    let to = to.collect::<Vec<_>>().into_iter().next();
    Some((status, to))
}

/// Whether an answer with this status points to another address.
pub fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Keeps the heads that cannot be read of all that comes over the connections of another connector.
#[derive(Debug)]
pub struct Heads;

impl<In: Transport> Connector<In> for Heads {
    type Out = Watched<In>;

    fn connect(
        &self,
        _: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, Error> {
        Ok(chained.map(Watched))
    }
}

#[derive(Debug)]
pub struct Watched<T>(T);

impl<T: Transport> Transport for Watched<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.0.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        self.0.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        let came = self.0.await_input(timeout)?;
        let input = self.0.buffers().input();
        if input.starts_with(b"HTTP/") {
            let head = &input[..input.len().min(MOST)];
            let is_known = |b: &u8| !b.is_ascii_control() || b"\r\n\t".contains(b);
            if !head.iter().all(is_known) {
                LAST.set(Some(head.to_vec()));
            }
        }
        Ok(came)
    }

    fn is_open(&mut self) -> bool {
        self.0.is_open()
    }

    fn is_tls(&self) -> bool {
        self.0.is_tls()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_redirect_is_read_from_a_broken_head() {
        let to = |head: &[u8]| read(head);
        assert_eq!(
            to(b"HTTP/1.1 302 Found\r\nA: b\r\nlocation: https://a\x1bb/\r\n\r\nLocation: c"),
            Some((302, Some(b" https://a\x1bb/".to_vec())))
        );
        // The rest may not have come yet.
        assert_eq!(
            to(b"HTTP/1.1 307 \r\nLOCATION:a\x01"),
            Some((307, Some(b"a\x01".to_vec())))
        );
        assert_eq!(
            to(b"HTTP/1.1 301 X\r\nx: \x01\r\n\r\nlocation: a"),
            Some((301, None))
        );
        assert_eq!(to(b"HTTP/1.1 200 OK\r\nlocation: \x01\r\n\r\n"), None);
        assert_eq!(to(b"HTTP/1.1\x01"), None);
    }
}
