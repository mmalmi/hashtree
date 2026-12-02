//! Exact `NFKC-lowercase@1` tokenizer matching `@hashtree/index` `tokenizePostSearchV5Field`.

use std::sync::OnceLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

pub const MAX_TERM_BYTES: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenOccurrence {
    pub term: String,
    pub position: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenizedField {
    pub length: usize,
    pub occurrences: Vec<TokenOccurrence>,
}

fn token_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"#([\p{L}\p{N}\p{M}_]+)|[\p{L}\p{N}][\p{L}\p{N}\p{M}]*(?:['’][\p{L}\p{N}\p{M}]+)*",
        )
        .expect("valid token regex")
    })
}

/// Tokenize one field's string values using `NFKC-lowercase@1`.
pub fn tokenize_field(values: &[String], max_tokens: usize) -> TokenizedField {
    let re = token_regex();
    let mut occurrences = Vec::new();
    let mut length = 0usize;
    let mut position = 0usize;

    for raw in values {
        if raw.is_empty() {
            continue;
        }
        let normalized: String = if raw.is_ascii() {
            raw.to_ascii_lowercase()
        } else {
            raw.nfkc()
                .collect::<String>()
                .to_lowercase()
                .replace('’', "'")
        };
        for caps in re.captures_iter(&normalized) {
            if length >= max_tokens {
                return TokenizedField {
                    length,
                    occurrences,
                };
            }
            let (hashtag, term) = if let Some(m) = caps.get(1) {
                (true, m.as_str())
            } else if let Some(m) = caps.get(0) {
                (false, m.as_str())
            } else {
                continue;
            };
            if term.is_empty() {
                continue;
            }
            let byte_len = term.len() + usize::from(hashtag);
            if byte_len > MAX_TERM_BYTES {
                continue;
            }
            occurrences.push(TokenOccurrence {
                term: term.to_owned(),
                position,
            });
            if hashtag {
                let mut hash_term = String::with_capacity(term.len() + 1);
                hash_term.push('#');
                hash_term.push_str(term);
                occurrences.push(TokenOccurrence {
                    term: hash_term,
                    position,
                });
            }
            length += 1;
            position += 1;
        }
    }

    TokenizedField {
        length,
        occurrences,
    }
}
