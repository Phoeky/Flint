use std::collections::BTreeSet;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixEntry {
    pub key: String,
    pub content: Vec<u8>,
}

impl PrefixEntry {
    pub fn new(key: impl Into<String>, content: impl Into<Vec<u8>>) -> Self {
        Self {
            key: key.into(),
            content: content.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StablePrefixInput {
    pub system_prompt: Option<Vec<u8>>,
    pub rules: Vec<PrefixEntry>,
    pub tools: Vec<PrefixEntry>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum StablePrefixError {
    #[error("{section} key must not be empty")]
    EmptyKey { section: &'static str },
    #[error("duplicate {section} key: {key}")]
    DuplicateKey { section: &'static str, key: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixFingerprint {
    combined: [u8; 32],
    system_prompt: [u8; 32],
    rules: [u8; 32],
    tools: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefixChange {
    Initial,
    Unchanged,
    Changed {
        system_prompt: bool,
        rules: bool,
        tools: bool,
    },
}

impl PrefixFingerprint {
    pub fn calculate(input: &StablePrefixInput) -> Result<Self, StablePrefixError> {
        let system_prompt = hash_optional_bytes(
            b"flint.stable-prefix.system.v1",
            input.system_prompt.as_deref(),
        );
        let rules = hash_entries(b"flint.stable-prefix.rules.v1", "rule", &input.rules)?;
        let tools = hash_entries(b"flint.stable-prefix.tools.v1", "tool", &input.tools)?;

        let mut combined = blake3::Hasher::new();
        combined.update(b"flint.stable-prefix.v1");
        combined.update(&system_prompt);
        combined.update(&rules);
        combined.update(&tools);

        Ok(Self {
            combined: *combined.finalize().as_bytes(),
            system_prompt,
            rules,
            tools,
        })
    }

    pub fn as_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut encoded = String::with_capacity(64);
        for byte in self.combined {
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 0x0f) as usize] as char);
        }
        encoded
    }

    /// Local provenance for the wire prefix. Never persist prompt or rule text.
    pub fn sections(&self) -> [&[u8; 32]; 3] {
        [&self.system_prompt, &self.rules, &self.tools]
    }

    pub fn change_from(&self, previous: Option<&Self>) -> PrefixChange {
        let Some(previous) = previous else {
            return PrefixChange::Initial;
        };
        if self.combined == previous.combined {
            return PrefixChange::Unchanged;
        }
        PrefixChange::Changed {
            system_prompt: self.system_prompt != previous.system_prompt,
            rules: self.rules != previous.rules,
            tools: self.tools != previous.tools,
        }
    }
}

fn hash_optional_bytes(domain: &[u8], content: Option<&[u8]>) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    match content {
        Some(content) => {
            hasher.update(&[1]);
            hash_bytes(&mut hasher, content);
        }
        None => {
            hasher.update(&[0]);
        }
    }
    *hasher.finalize().as_bytes()
}

fn hash_entries(
    domain: &[u8],
    section: &'static str,
    entries: &[PrefixEntry],
) -> Result<[u8; 32], StablePrefixError> {
    let mut sorted = entries.iter().collect::<Vec<_>>();
    sorted.sort_by(|left, right| left.key.cmp(&right.key));

    let mut seen = BTreeSet::new();
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    hasher.update(&(sorted.len() as u64).to_be_bytes());
    for entry in sorted {
        if entry.key.is_empty() {
            return Err(StablePrefixError::EmptyKey { section });
        }
        if !seen.insert(entry.key.as_str()) {
            return Err(StablePrefixError::DuplicateKey {
                section,
                key: entry.key.clone(),
            });
        }
        hash_bytes(&mut hasher, entry.key.as_bytes());
        hash_bytes(&mut hasher, &entry.content);
    }
    Ok(*hasher.finalize().as_bytes())
}

fn hash_bytes(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> StablePrefixInput {
        StablePrefixInput {
            system_prompt: Some(b"system rules".to_vec()),
            rules: vec![
                PrefixEntry::new("AGENTS.md", b"project rules".to_vec()),
                PrefixEntry::new("src/guide.md", b"coding guide".to_vec()),
            ],
            tools: vec![
                PrefixEntry::new("read_file", b"{\"type\":\"object\"}".to_vec()),
                PrefixEntry::new("search", b"{\"type\":\"object\"}".to_vec()),
            ],
        }
    }

    #[test]
    fn entry_order_does_not_change_the_fingerprint() -> Result<(), StablePrefixError> {
        let first = PrefixFingerprint::calculate(&input())?;
        let mut reordered = input();
        reordered.rules.reverse();
        reordered.tools.reverse();
        let second = PrefixFingerprint::calculate(&reordered)?;
        assert_eq!(first, second);
        assert_eq!(first.change_from(Some(&second)), PrefixChange::Unchanged);
        assert_eq!(first.as_hex().len(), 64);
        Ok(())
    }

    #[test]
    fn reports_changed_prefix_sections() -> Result<(), StablePrefixError> {
        let previous = PrefixFingerprint::calculate(&input())?;
        let mut changed = input();
        changed.system_prompt = Some(b"updated system rules".to_vec());
        changed.rules[0].content = b"updated project rules".to_vec();
        let current = PrefixFingerprint::calculate(&changed)?;
        assert_eq!(
            current.change_from(Some(&previous)),
            PrefixChange::Changed {
                system_prompt: true,
                rules: true,
                tools: false,
            }
        );
        assert_eq!(current.change_from(None), PrefixChange::Initial);
        Ok(())
    }

    #[test]
    fn rejects_empty_and_duplicate_rule_or_tool_keys() {
        let mut invalid = input();
        invalid
            .rules
            .push(PrefixEntry::new("AGENTS.md", b"duplicate".to_vec()));
        assert!(matches!(
            PrefixFingerprint::calculate(&invalid),
            Err(StablePrefixError::DuplicateKey {
                section: "rule",
                ..
            })
        ));

        let mut invalid = input();
        invalid.tools[0].key.clear();
        assert!(matches!(
            PrefixFingerprint::calculate(&invalid),
            Err(StablePrefixError::EmptyKey { section: "tool" })
        ));
    }
}
