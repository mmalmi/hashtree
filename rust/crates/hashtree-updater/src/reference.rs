use crate::error::UpdateError;

/// Internal `tree_name` prefix marking a Haps package reference (`haps://npub/pkg`).
pub const HAPS_TREE_PREFIX: &str = "haps:";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UpdateRef {
    pub npub: String,
    pub tree_name: String,
    pub path: Option<String>,
}

impl UpdateRef {
    /// Construct a Haps package update reference (`haps://<npub>/<package>`).
    pub fn haps(npub: impl Into<String>, package: impl Into<String>) -> Self {
        Self {
            npub: npub.into(),
            tree_name: format!("{HAPS_TREE_PREFIX}{}", package.into()),
            path: None,
        }
    }

    /// Set an optional release channel on a Haps reference (`haps://<npub>/<package>/<channel>`).
    pub fn with_channel(mut self, channel: impl Into<String>) -> Self {
        self.path = Some(channel.into());
        self
    }

    pub fn is_haps(&self) -> bool {
        self.tree_name.starts_with(HAPS_TREE_PREFIX)
    }

    pub fn haps_package(&self) -> Option<&str> {
        self.tree_name
            .strip_prefix(HAPS_TREE_PREFIX)
            .filter(|name| !name.is_empty())
    }

    pub fn haps_channel(&self) -> Option<&str> {
        self.is_haps()
            .then_some(self.path.as_deref())
            .flatten()
            .filter(|channel| !channel.is_empty())
    }

    pub fn to_uri(&self) -> String {
        if let Some(pkg) = self.haps_package() {
            match self.haps_channel() {
                Some(channel) => format!("haps://{}/{pkg}/{channel}", self.npub),
                None => format!("haps://{}/{pkg}", self.npub),
            }
        } else {
            let encoded_tree = self.tree_name.replace('/', "%2F");
            match self.path.as_deref().filter(|p| !p.is_empty()) {
                Some(path) => format!("htree://{}/{encoded_tree}/{path}", self.npub),
                None => format!("htree://{}/{encoded_tree}", self.npub),
            }
        }
    }

    pub fn parse(input: &str) -> Result<Self, UpdateError> {
        let trimmed = input.trim();
        let is_haps = trimmed.starts_with("haps://");
        let stripped = if is_haps {
            trimmed.strip_prefix("haps://").unwrap_or(trimmed)
        } else {
            trimmed.strip_prefix("htree://").unwrap_or(trimmed)
        };
        let stripped = stripped.split('#').next().unwrap_or(stripped);
        let stripped = stripped
            .split('?')
            .next()
            .unwrap_or(stripped)
            .trim_matches('/');

        if !stripped.starts_with("npub1") {
            return Err(UpdateError::InvalidReference(
                "expected npub/path, htree://npub/path, or haps://npub/package".to_string(),
            ));
        }

        let mut parts = stripped.split('/');
        let npub = parts
            .next()
            .filter(|part| !part.is_empty())
            .ok_or_else(|| UpdateError::InvalidReference("missing npub".to_string()))?;
        let second = parts
            .next()
            .map(decode_segment)
            .filter(|part| !part.is_empty())
            .ok_or_else(|| {
                UpdateError::InvalidReference(if is_haps {
                    "missing Haps package name".to_string()
                } else {
                    "missing tree name".to_string()
                })
            })?;
        let path_parts = parts.map(decode_segment).collect::<Vec<_>>();

        if is_haps {
            if !is_safe_haps_name(&second) {
                return Err(UpdateError::InvalidReference(format!(
                    "invalid Haps package name: {second}"
                )));
            }
            if path_parts.len() > 1 {
                return Err(UpdateError::InvalidReference(
                    "haps:// reference accepts at most npub/package[/channel]".to_string(),
                ));
            }
            let channel = path_parts.into_iter().next().filter(|p| !p.is_empty());
            if let Some(ch) = channel.as_deref() {
                if !is_safe_haps_name(ch) || ch.len() > 64 {
                    return Err(UpdateError::InvalidReference(format!(
                        "invalid Haps channel name: {ch}"
                    )));
                }
            }
            return Ok(Self {
                npub: npub.to_string(),
                tree_name: format!("{HAPS_TREE_PREFIX}{second}"),
                path: channel,
            });
        }

        Ok(Self {
            npub: npub.to_string(),
            tree_name: second,
            path: (!path_parts.is_empty()).then(|| path_parts.join("/")),
        })
    }

    pub fn resolver_key(&self) -> String {
        format!("{}/{}", self.npub, self.tree_name)
    }
}

pub(crate) fn is_safe_haps_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn decode_segment(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;

    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hi = bytes[index + 1] as char;
            let lo = bytes[index + 2] as char;
            if let (Some(hi), Some(lo)) = (hi.to_digit(16), lo.to_digit(16)) {
                decoded.push(((hi << 4) | lo) as u8);
                index += 3;
                continue;
            }
        }

        decoded.push(bytes[index]);
        index += 1;
    }

    String::from_utf8(decoded).unwrap_or_else(|_| segment.to_string())
}
