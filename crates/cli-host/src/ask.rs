//! Version 1 of the stdin/stdout protocol for reviewed, local, read-only
//! adapters. Neither terminal bytes nor a wire EventDelta enter this decoder.
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead};

const MAX_LINE: usize = 16 * 1024;
const MAX_FRAMES: usize = 1024;
pub const MAX_ANSWER: usize = 256 * 1024;

#[derive(Serialize)]
struct Question<'a> {
    version: u8,
    prompt: &'a str,
}

pub fn question(prompt: &str) -> io::Result<Vec<u8>> {
    if prompt.trim().is_empty() || prompt.len() > 64 * 1024 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut bytes = serde_json::to_vec(&Question { version: 1, prompt })?;
    bytes.push(b'\n');
    Ok(bytes)
}

#[derive(Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
enum Frame {
    Text { text: String },
    End {},
}

pub(crate) fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid CLI response")
}

pub(crate) fn line(
    input: &mut impl BufRead,
    line: &mut Vec<u8>,
    remaining: &mut usize,
    limit: usize,
) -> io::Result<()> {
    line.clear();
    loop {
        let data = input.fill_buf()?;
        let len = data
            .iter()
            .position(|&b| b == b'\n')
            .map_or(data.len(), |i| i + 1);
        if len == 0 || len > *remaining || line.len() + len > limit {
            return Err(invalid());
        }
        *remaining -= len;
        line.extend_from_slice(&data[..len]);
        input.consume(len);
        if line.ends_with(b"\n") {
            return Ok(());
        }
    }
}

pub(crate) fn valid_text(text: &str) -> bool {
    !text.is_empty()
        && !text.chars().any(|c| {
            (c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

/// End only seals the answer. The owner still checks EOF, exit, cancellation,
/// the deadline and the Stop Hook before publishing any part of it.
pub fn answer(mut input: impl BufRead) -> io::Result<String> {
    let mut answer = String::new();
    let mut line = Vec::new();
    let mut remaining = 512 * 1024;
    for _ in 0..=MAX_FRAMES {
        self::line(&mut input, &mut line, &mut remaining, MAX_LINE)?;
        match serde_json::from_slice(&line).map_err(|_| invalid())? {
            Frame::Text { text }
                if valid_text(&text) && answer.len() + text.len() <= MAX_ANSWER =>
            {
                answer.push_str(&text);
            }
            Frame::End {} if !answer.trim().is_empty() && input.fill_buf()?.is_empty() => {
                return Ok(answer);
            }
            _ => return Err(invalid()),
        }
    }
    Err(invalid())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    #[test]
    fn one_question_and_fragmented_unicode_frames() -> io::Result<()> {
        let bytes = question("中文\n--help")?;
        assert_eq!(bytes.iter().filter(|&&b| b == b'\n').count(), 1);
        let input = "{\"type\":\"Text\",\"text\":\"中文\"}\r\n{\"type\":\"End\"}\n";
        assert_eq!(
            answer(BufReader::with_capacity(1, input.as_bytes()))?,
            "中文"
        );
        Ok(())
    }

    #[test]
    fn no_authority_trailing_data_or_missing_eof_marker() {
        let first = "{\"type\":\"Text\",\"text\":\"data\"}\n";
        for tail in [
            "",
            "ok\n",
            "{\"type\":\"End\"}",
            "{\"type\":\"End\"}\n\n",
            "{\"type\":\"End\",\"approved\":true}\n",
            "{\"type\":\"ApprovalResolved\"}\n",
            "{\"type\":\"End\"}\n{\"type\":\"End\"}\n",
            "{\"type\":\"Text\",\"text\":\"\\u001b\"}\n{\"type\":\"End\"}\n",
        ] {
            assert!(answer(format!("{first}{tail}").as_bytes()).is_err());
        }
        assert!(answer(&b"{\"type\":\"End\"}\n"[..]).is_err());
        assert!(answer(&vec![b' '; MAX_LINE + 1][..]).is_err());
        assert!(
            answer(format!("{}{{\"type\":\"End\"}}\n", first.repeat(MAX_FRAMES + 1)).as_bytes())
                .is_err()
        );
    }
}
