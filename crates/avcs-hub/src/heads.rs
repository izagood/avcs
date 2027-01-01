//! What a hub sent before the body of an answer, if that could not be read.
//!
//! An answer whose head `ureq` cannot read is an error that does not say what the status was. A
//! redirect has to be known as one also then, whatever is wrong with its head.

use std::cell::RefCell;

use ureq::Error;
use ureq::unversioned::transport::{Buffers, ConnectionDetails, Connector, NextTimeout, Transport};

/// More than what `ureq` reads of a head.
const MOST: usize = 128 << 10;

thread_local! {
    /// The last head that came in this thread, as far as it came. A request is made in the thread
    /// that asks for it.
    static LAST: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Forget what came before.
pub fn forget() {
    LAST.set(Vec::new());
}

/// The status and the `Location` of the last head, if it is that of a redirect. For when the answer
/// was an error.
pub fn unread_redirect() -> Option<(u16, Option<Vec<u8>>)> {
    read(&LAST.take())
}

fn read(head: &[u8]) -> Option<(u16, Option<Vec<u8>>)> {
    let mut lines = head.split(|b| *b == b'\n');
    let status = loop {
        match status(lines.next()?)? {
            // Another head comes after this one.
            100..200 => {
                lines.find(|line| line.trim_ascii().is_empty())?;
            }
            status => break status,
        }
    };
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

/// The status in the first line of a head, whatever comes after it.
fn status(line: &[u8]) -> Option<u16> {
    let rest = line.strip_prefix(b"HTTP/")?;
    let rest = &rest[rest.iter().position(|b| *b == b' ')? + 1..];
    let length = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    (length == 3).then(|| str::from_utf8(&rest[..length]).ok()?.parse().ok())?
}

/// Whether an answer with this status points to another address.
pub fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Keeps the last head of what comes over the connections of another connector.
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
            LAST.with_borrow_mut(|last| {
                last.clear();
                last.extend_from_slice(head);
            });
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
        assert_eq!(to(b"HTTP/1.1 3022 X\r\n"), None);
        assert_eq!(to(b"HTTP/1.1 302\rX\r\n\r\n"), Some((302, None)));
        // One that is not the last comes before it.
        assert_eq!(
            to(b"HTTP/1.1 100 X\r\nlocation: b\r\n\r\nHTTP/1.1 302 X\r\nlocation: a\rc\r\n\r\n"),
            Some((302, Some(b" a\rc".to_vec())))
        );
        assert_eq!(to(b"HTTP/1.1 100 X\r\n\r\n"), None);
    }
}
