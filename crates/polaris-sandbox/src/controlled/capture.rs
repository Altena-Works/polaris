//! Shared bounded capture; platform readers decide how to obtain each chunk.
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::io::{self, Read};
pub(crate) const LIMIT: usize = 256 * 1024;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) const QUANTUM: usize = 64 * 1024;
#[derive(Default)]
pub(crate) struct Capture {
    pub(crate) bytes: Vec<u8>,
    pub(crate) truncated: bool,
    pub(crate) eof: bool,
}
impl Capture {
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        let keep = bytes.len().min(LIMIT - self.bytes.len());
        self.bytes.extend_from_slice(&bytes[..keep]);
        self.truncated |= keep != bytes.len();
    }
    pub(crate) fn text(&mut self) -> String {
        let mut text = String::from_utf8_lossy(&self.bytes).into_owned();
        if text.len() > LIMIT {
            let mut end = LIMIT;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
            text.shrink_to_fit();
            self.truncated = true;
        }
        text
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn drain(&mut self, stream: &mut Option<impl Read>) -> io::Result<()> {
        let Some(reader) = stream.as_mut() else {
            return Ok(());
        };
        let mut buf = [0; 8192];
        let mut count = 0;
        while count < QUANTUM {
            match reader.read(&mut buf) {
                Ok(0) => {
                    self.eof = true;
                    *stream = None;
                    break;
                }
                Ok(n) => {
                    count += n;
                    self.push(&buf[..n]);
                }
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::Interrupted =>
                {
                    break;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}
