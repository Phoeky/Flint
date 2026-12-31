use super::{History, HistoryError, Result, WriteBatch};
use blake3::Hash;
use rusqlite::Transaction;
use std::sync::Arc;

// Images are always external, including icons below the text/snapshot inline
// threshold. This catalog shares physical hashes with the existing blob store.
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS desktop_images(
            session_id TEXT NOT NULL, turn_no INTEGER NOT NULL,
            position INTEGER NOT NULL CHECK(position BETWEEN 0 AND 3),
            blob_hash TEXT NOT NULL CHECK(length(blob_hash)=64 AND blob_hash NOT GLOB '*[^0-9a-f]*'),
            byte_len INTEGER NOT NULL CHECK(byte_len BETWEEN 1 AND 10485760),
            mime_type TEXT NOT NULL CHECK(mime_type IN ('image/png','image/jpeg','image/webp')),
            PRIMARY KEY(session_id,turn_no,position),
            FOREIGN KEY(session_id,turn_no) REFERENCES turns(session_id,turn_no) ON DELETE CASCADE
         ) STRICT, WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS desktop_images_hash ON desktop_images(blob_hash);
         CREATE TRIGGER IF NOT EXISTS desktop_image_gc AFTER DELETE ON desktop_images BEGIN
            INSERT OR IGNORE INTO desktop_blob_gc VALUES(OLD.blob_hash);
         END;")?;
    Ok(())
}

#[derive(Clone, PartialEq, Eq)]
pub struct TurnImage {
    mime: &'static str,
    data: Arc<Vec<u8>>,
}

impl std::fmt::Debug for TurnImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnImage")
            .field("mime", &self.mime)
            .field("length", &self.data.len())
            .finish()
    }
}

impl TurnImage {
    pub const MAX_BYTES: usize = 10 * 1024 * 1024;
    pub const MAX_COUNT: usize = 4;

    pub fn new(mime: &str, bytes: Vec<u8>) -> Result<Self> {
        if bytes.len() > Self::MAX_BYTES {
            return Err(HistoryError::Invalid("image exceeds size limit"));
        }
        let mime = match mime {
            "image/png" if png(&bytes) => "image/png",
            "image/jpeg" if jpeg(&bytes) => "image/jpeg",
            "image/webp" if webp(&bytes) => "image/webp",
            _ => return Err(HistoryError::Invalid("unsupported or malformed image")),
        };
        Ok(Self {
            mime,
            data: Arc::new(bytes),
        })
    }

    pub fn mime_type(&self) -> &'static str {
        self.mime
    }
    pub fn bytes(&self) -> &[u8] {
        self.data.as_slice()
    }
}

// Check the container and required image chunks without decompressing untrusted
// pixels on the daemon. Never accept a filename, URL or client MIME alone.
fn png(bytes: &[u8]) -> bool {
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")
        || bytes.len() < 45
        || bytes[16..20] == [0; 4]
        || bytes[20..24] == [0; 4]
    {
        return false;
    }
    let mut rest = &bytes[33..];
    let mut data = false;
    while let [a, b, c, d, kind @ ..] = rest {
        let len = u32::from_be_bytes([*a, *b, *c, *d]) as usize;
        let Some(next) = kind.get(len.saturating_add(8)..) else {
            return false;
        };
        match &kind[..4] {
            b"IDAT" => data |= len > 0,
            b"IEND" => return data && len == 0 && next.is_empty(),
            _ => {}
        }
        rest = next;
    }
    false
}

fn jpeg(bytes: &[u8]) -> bool {
    if !bytes.starts_with(b"\xff\xd8") || !bytes.ends_with(b"\xff\xd9") {
        return false;
    }
    let mut rest = &bytes[2..];
    let mut frame = false;
    while let [0xff, marker, hi, lo, ..] = rest {
        if *marker == 0xff {
            rest = &rest[1..];
            continue;
        }
        let len = usize::from(u16::from_be_bytes([*hi, *lo]));
        if len < 2 || len + 2 > rest.len() {
            return false;
        }
        if matches!(marker,0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
            frame = len >= 8 && rest[5..7] != [0; 2] && rest[7..9] != [0; 2];
        }
        if *marker == 0xda {
            return frame && len >= 6 && rest.len() > len + 4;
        }
        rest = &rest[len + 2..];
    }
    false
}

fn webp(bytes: &[u8]) -> bool {
    if bytes.len() < 20
        || !bytes.starts_with(b"RIFF")
        || &bytes[8..12] != b"WEBP"
        || bytes[4..8] != ((bytes.len() - 8) as u32).to_le_bytes()
    {
        return false;
    }
    let mut rest = &bytes[12..];
    let mut image = false;
    while rest.len() >= 8 {
        let len = u32::from_le_bytes([rest[4], rest[5], rest[6], rest[7]]) as usize;
        let Some(next) = rest.get(len.saturating_add(8 + len % 2)..) else {
            return false;
        };
        image |= match &rest[..4] {
            b"VP8 " => len >= 10 && rest[11..14] == [0x9d, 1, 0x2a],
            b"VP8L" => len >= 5 && rest[8] == 0x2f,
            b"ANMF" => len >= 24 && matches!(&rest[24..28], b"VP8 " | b"VP8L" | b"ALPH"),
            _ => false,
        };
        rest = next;
    }
    image && rest.is_empty()
}

impl History {
    pub(super) fn begin_with_images(
        &self,
        images: &[TurnImage],
    ) -> Result<(WriteBatch<'_>, Vec<Hash>)> {
        if images.len() > TurnImage::MAX_COUNT {
            return Err(HistoryError::Invalid("too many images"));
        }
        let mut staged = Vec::with_capacity(images.len());
        for image in images {
            match self.blobs.put_image(image.bytes()) {
                Ok(hash) => staged.push(hash),
                Err(e) => {
                    for hash in staged {
                        self.blobs.unlock_pending(hash)?;
                    }
                    return Err(e.into());
                }
            }
        }
        let batch = match self.write_batch() {
            Ok(batch) => batch,
            Err(e) => {
                for hash in staged {
                    self.blobs.unlock_pending(hash)?;
                }
                return Err(e);
            }
        };
        batch
            .pending_hashes
            .borrow_mut()
            .extend(staged.iter().copied());
        Ok((batch, staged))
    }
}
