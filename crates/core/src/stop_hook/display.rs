//! Display only complete, bounded, sanitized lines. Each pipe has its own
//! decoder, so fragmented diagnostics never mix or expose a partial secret.
use std::{io, sync::Arc};

pub(super) type Sink = Arc<dyn Fn(&str) -> io::Result<()> + Send + Sync>;
const LIMIT: usize = 4096;
const HIDDEN: &str = "[输出行已隐藏]";

pub(super) struct Lines {
    emit: Sink,
    bytes: Vec<u8>,
    overflow: bool,
}

impl Lines {
    pub(super) fn new(emit: Sink) -> Self {
        Self {
            emit,
            bytes: Vec::new(),
            overflow: false,
        }
    }

    pub(super) fn accept(&mut self, bytes: &[u8]) -> io::Result<()> {
        for part in bytes.split_inclusive(|&b| b == b'\n') {
            let data = part.strip_suffix(b"\n").unwrap_or(part);
            if data.len() + self.bytes.len() > LIMIT {
                self.overflow = true;
            } else if !self.overflow {
                self.bytes.extend_from_slice(data);
            }
            if data.len() != part.len() {
                self.flush()?;
            }
        }
        Ok(())
    }

    pub(super) fn finish(mut self) -> io::Result<()> {
        if self.overflow || !self.bytes.is_empty() {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        let bytes = self.bytes.strip_suffix(b"\r").unwrap_or(&self.bytes);
        let text = if self.overflow {
            None
        } else {
            std::str::from_utf8(bytes).ok().and_then(plain_text)
        };
        (self.emit)(text.as_deref().unwrap_or(HIDDEN))?;
        self.bytes.clear();
        self.overflow = false;
        Ok(())
    }
}

// Remove formatting before checking sensitive labels.
// Do not render cursor moves, hyperlinks, clipboard escapes or bidi overrides.
fn plain_text(mut text: &str) -> Option<String> {
    // On shutdown ConPTY can emit this exact pair just before the last
    // buffered row or at its end, optionally followed by an SGR reset.
    // Accept it once at a boundary. Never interpret arbitrary private CSI.
    const TEARDOWN: &str = "\x1b[?9001l\x1b[?1004l";
    if let Some(row) = text.strip_prefix(TEARDOWN) {
        text = row;
    } else if let Some(row) = text
        .strip_suffix("\x1b[m")
        .unwrap_or(text)
        .strip_suffix(TEARDOWN)
    {
        text = row;
    }
    let mut plain = String::with_capacity(text.len());
    while let Some((head, tail)) = text.split_once('\x1b') {
        plain.push_str(head);
        let (params, rest) = tail.strip_prefix('[')?.split_once('m')?;
        if !params
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b';' | b':'))
        {
            return None;
        }
        text = rest;
    }
    plain.push_str(text);
    if plain.chars().any(|c| {
        (c.is_control() && c != '\t')
            || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    }) {
        return None;
    }
    Some(super::redact_line(&plain))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn conpty_teardown_preserves_the_last_row_without_exposing_controls() -> io::Result<()> {
        let output = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&output);
        let mut decoder = Lines::new(Arc::new(move |line| {
            sink.lock().expect("collector").push(line.to_owned());
            Ok(())
        }));
        let stream = concat!(
            "\x1b[37mend-099999 中文日志\x1b[?9001l\x1b[?1004l\x1b[m\r\n",
            "pass\x1b[32mword hidden\x1b[?9001l\x1b[?1004l\x1b[m\n",
            "unsafe\x1b[?9001l\x1b[?1004l\x1b[2J\n",
            "unsafe\x1b[?9001l\x1b[?1004h\x1b[m\n",
            "unsafe\x1b[?9001l\x1b[?1004lmore\n",
            "unsafe\x1b[?9001l\n",
            "last\x1b[?9001l\x1b[?1004l",
        );
        for byte in stream.as_bytes() {
            decoder.accept(&[*byte])?;
        }
        decoder.finish()?;
        assert_eq!(
            *output.lock().expect("lines"),
            [
                "end-099999 中文日志",
                "[redacted sensitive output]",
                HIDDEN,
                HIDDEN,
                HIDDEN,
                HIDDEN,
                "last"
            ]
        );
        Ok(())
    }

    #[test]
    fn conpty_can_reset_before_the_last_buffered_row() -> io::Result<()> {
        let output = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&output);
        let mut decoder = Lines::new(Arc::new(move |line| {
            sink.lock().expect("collector").push(line.to_owned());
            Ok(())
        }));
        let stream = concat!(
            "waiting\r\n\x1b[?9001l\x1b[?1004lreview-end 中文\r\n",
            "\x1b[?9001l\x1b[?1004lpass\x1b[0mword hidden\n",
            "\x1b[?9001l\x1b[?1004hunsafe\n",
            "\x1b[?9001l\x1b[?1004l\x1b[2Junsafe\n",
            "\x1b[?9001l\x1b[?1004l\x1b[?9001l\x1b[?1004lunsafe\n",
        );
        for byte in stream.as_bytes() {
            decoder.accept(&[*byte])?;
        }
        decoder.finish()?;
        assert_eq!(
            *output.lock().expect("lines"),
            [
                "waiting",
                "review-end 中文",
                "[redacted sensitive output]",
                HIDDEN,
                HIDDEN,
                HIDDEN
            ]
        );
        Ok(())
    }

    #[test]
    fn fragmented_stream_omits_unsafe_or_oversized_lines_and_flushes_tail() -> io::Result<()> {
        let output = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&output);
        let mut decoder = Lines::new(Arc::new(move |line| {
            sink.lock().expect("collector").push(line.to_owned());
            Ok(())
        }));
        for byte in
            "\x1b[31m中文\x1b[0m\r\npass\x1b[0mword hidden\n\x1b]52;blocked\x07\n".as_bytes()
        {
            decoder.accept(&[*byte])?;
        }
        decoder.accept(&[b'x'; LIMIT])?;
        decoder.accept(b"y\n\xff\nlast")?;
        decoder.finish()?;
        assert_eq!(
            *output.lock().expect("lines"),
            [
                "中文",
                "[redacted sensitive output]",
                HIDDEN,
                HIDDEN,
                HIDDEN,
                "last"
            ]
        );
        Ok(())
    }
}
