use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};
use ts_rs::TS;

pub const INLINE_LIMIT: usize = 4096;

/// A JSON number cannot represent arbitrary u64 values in a WebView.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, TS)]
pub struct WireU64(#[ts(type = "string")] pub u64);

impl Serialize for WireU64 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for WireU64 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        if s.starts_with('+') || (s.len() > 1 && s.starts_with('0')) {
            return Err(D::Error::custom(
                "expected canonical unsigned decimal string",
            ));
        }
        s.parse().map(Self).map_err(D::Error::custom)
    }
}

/// Either an inline tool result or an already truncated preview, measured in UTF-8 bytes.
#[derive(Debug, PartialEq, Eq, Serialize, TS)]
pub struct InlineText(String);

impl InlineText {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for InlineText {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() > INLINE_LIMIT {
            return Err("inline payload exceeds 4096 bytes; send a BlobRef");
        }
        Ok(Self(value))
    }
}

impl<'de> Deserialize<'de> for InlineText {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .try_into()
            .map_err(D::Error::custom)
    }
}
