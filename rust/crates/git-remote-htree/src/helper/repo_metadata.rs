//! Repository metadata and publisher extraction for NIP-34 (`kind: 30617`) announcements
//! and repository publishing identity checks.
//!
//! Explicit sources (`.hashtree/project.toml`, `.hashtree/meta.toml`, `git config htree.*`)
//! override any existing announcement fields; inferred sources (`package.json`, `Cargo.toml`,
//! `pyproject.toml`, `.git/description`, `README`) act only as fallbacks when no explicit
//! metadata or existing announcement field is present.

use anyhow::{bail, Result};
use nostr_sdk::PublicKey;
use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Command;

const MAX_DESCRIPTION_CHARS: usize = 240;
const MAX_TOPICS: usize = 12;
const MAX_TOPIC_LEN: usize = 40;
const MAX_READ_BYTES: usize = 64 * 1024;
const PROJECT_CONFIG_PATHS: &[&str] = &[".hashtree/project.toml", ".hashtree/meta.toml"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeclaredPublisher {
    pub(crate) pubkey_hex: String,
    pub(crate) source: String,
}

pub(crate) fn parse_public_key_hex(raw: &str, source: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Empty publisher public key in {source}");
    }
    if trimmed.to_ascii_lowercase().starts_with("nsec1") {
        bail!(
            "{source} publisher must be a public key (npub1... or 64-char hex), never a secret key"
        );
    }
    let pk = PublicKey::parse(trimmed).map_err(|_| {
        anyhow::anyhow!(
            "Invalid publisher public key in {source}: expected npub1... or 64-char hex"
        )
    })?;
    Ok(pk.to_hex())
}

pub(crate) fn parse_project_publisher(content: &str, source: &str) -> Result<Option<String>> {
    let mut current_section = "";
    let mut publisher: Option<String> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            current_section = line[1..line.len() - 1].trim();
            continue;
        }
        if !matches!(current_section, "" | "project" | "publish") {
            continue;
        }
        let Some((key, value_part)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "publisher" {
            continue;
        }
        let Some(value) = parse_toml_string(value_part) else {
            bail!(
                "Invalid publisher value in {source}: expected quoted public key string (npub1... or 64-char hex)"
            );
        };
        let pubkey_hex = parse_public_key_hex(&value, source)?;
        if let Some(existing) = &publisher {
            if existing != &pubkey_hex {
                bail!("Conflicting publisher keys in {source}");
            }
        } else {
            publisher = Some(pubkey_hex);
        }
    }

    Ok(publisher)
}

fn read_git_toplevel() -> Option<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if raw.is_empty() {
        None
    } else {
        Some(PathBuf::from(raw))
    }
}

fn read_worktree_file(root: &std::path::Path, rel_path: &str) -> Option<String> {
    let bytes = std::fs::read(root.join(rel_path)).ok()?;
    if bytes.is_empty() {
        return None;
    }
    let slice = if bytes.len() > MAX_READ_BYTES {
        &bytes[..MAX_READ_BYTES]
    } else {
        &bytes[..]
    };
    Some(String::from_utf8_lossy(slice).into_owned())
}

pub(crate) fn read_git_config_publisher() -> Result<Option<DeclaredPublisher>> {
    let Some(raw) = read_git_config_value("htree.publisher") else {
        return Ok(None);
    };
    let pubkey_hex = parse_public_key_hex(&raw, "git config htree.publisher")?;
    Ok(Some(DeclaredPublisher {
        pubkey_hex,
        source: "git config htree.publisher".to_string(),
    }))
}

/// Resolve the repository's declared canonical publisher public key from local git config
/// (`htree.publisher`) or `.hashtree/project.toml` / `.hashtree/meta.toml`.
pub(crate) fn resolve_repo_publisher_from_git() -> Result<Option<DeclaredPublisher>> {
    if let Some(configured) = read_git_config_publisher()? {
        return Ok(Some(configured));
    }
    if let Some(root) = read_git_toplevel() {
        for path in PROJECT_CONFIG_PATHS {
            if let Some(content) = read_worktree_file(&root, path) {
                if let Some(pubkey_hex) = parse_project_publisher(&content, path)? {
                    return Ok(Some(DeclaredPublisher {
                        pubkey_hex,
                        source: (*path).to_string(),
                    }));
                }
            }
        }
        return Ok(None);
    }
    for path in PROJECT_CONFIG_PATHS {
        if let Some(content) = read_commit_file("HEAD", path) {
            if let Some(pubkey_hex) = parse_project_publisher(&content, path)? {
                return Ok(Some(DeclaredPublisher {
                    pubkey_hex,
                    source: (*path).to_string(),
                }));
            }
        }
    }
    Ok(None)
}

/// Resolve and validate the declared publisher for a specific commit being pushed.
/// Always validates any `.hashtree/project.toml` / `.hashtree/meta.toml` present in the commit
/// so secret keys (`nsec1...`) or malformed publisher entries fail fast before upload.
pub(crate) fn resolve_repo_publisher_for_commit(sha: &str) -> Result<Option<DeclaredPublisher>> {
    let mut committed: Option<DeclaredPublisher> = None;
    let root_entries = list_root_entries(sha);
    if root_entries.contains(".hashtree") {
        for path in PROJECT_CONFIG_PATHS {
            if let Some(content) = read_commit_file(sha, path) {
                if let Some(pubkey_hex) = parse_project_publisher(&content, path)? {
                    if committed.is_none() {
                        committed = Some(DeclaredPublisher {
                            pubkey_hex,
                            source: (*path).to_string(),
                        });
                    }
                }
            }
        }
    }
    if let Some(configured) = read_git_config_publisher()? {
        return Ok(Some(configured));
    }
    Ok(committed)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ExtractedRepoMetadata {
    pub(super) description: Option<String>,
    pub(super) topics: Vec<String>,
    pub(super) image: Option<String>,
    pub(super) homepage: Option<String>,
    pub(super) inferred_description: Option<String>,
    pub(super) inferred_topics: Vec<String>,
    pub(super) inferred_homepage: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ParsedMetaFields {
    description: Option<String>,
    topics: Vec<String>,
    image: Option<String>,
    homepage: Option<String>,
}

pub(super) fn extract_repo_metadata_for_commit(sha: &str) -> ExtractedRepoMetadata {
    let mut result = ExtractedRepoMetadata::default();
    let root_entries = list_root_entries(sha);

    // 1. Explicit in-repo metadata (.hashtree/project.toml or .hashtree/meta.toml)
    if root_entries.contains(".hashtree") {
        for path in [".hashtree/project.toml", ".hashtree/meta.toml"] {
            if let Some(content) = read_commit_file(sha, path) {
                let parsed = parse_project_toml(&content);
                merge_explicit(&mut result, parsed);
                break;
            }
        }
    }

    // 2. Explicit git config overrides (htree.*)
    let git_cfg = read_git_config_metadata();
    merge_explicit(&mut result, git_cfg);

    // 3. Inferred metadata from manifests, .git/description, and README
    let mut inferred = ParsedMetaFields::default();

    if root_entries.contains("package.json") {
        if let Some(content) = read_commit_file(sha, "package.json") {
            merge_parsed(&mut inferred, parse_package_json(&content));
        }
    }

    if inferred.description.is_none() || inferred.topics.is_empty() || inferred.homepage.is_none() {
        if root_entries.contains("Cargo.toml") {
            if let Some(content) = read_commit_file(sha, "Cargo.toml") {
                merge_parsed(&mut inferred, parse_cargo_toml(&content));
            }
        }
    }

    if (inferred.description.is_none() || inferred.topics.is_empty() || inferred.homepage.is_none())
        && root_entries.contains("rust")
    {
        if let Some(content) = read_commit_file(sha, "rust/Cargo.toml") {
            merge_parsed(&mut inferred, parse_cargo_toml(&content));
        }
    }

    if (inferred.description.is_none() || inferred.topics.is_empty() || inferred.homepage.is_none())
        && root_entries.contains("pyproject.toml")
    {
        if let Some(content) = read_commit_file(sha, "pyproject.toml") {
            merge_parsed(&mut inferred, parse_pyproject_toml(&content));
        }
    }

    if inferred.description.is_none() {
        if let Some(git_desc) = read_git_description_file() {
            inferred.description = Some(git_desc);
        }
    }

    if inferred.description.is_none() {
        if let Some(readme_name) = find_readme_entry(&root_entries) {
            if let Some(content) = read_commit_file(sha, &readme_name) {
                inferred.description = extract_readme_description(&content);
            }
        }
    }

    result.inferred_description = inferred.description;
    result.inferred_topics = inferred.topics;
    result.inferred_homepage = inferred.homepage;
    result
}

fn merge_explicit(target: &mut ExtractedRepoMetadata, source: ParsedMetaFields) {
    if target.description.is_none() {
        target.description = source.description;
    }
    if target.topics.is_empty() && !source.topics.is_empty() {
        target.topics = source.topics;
    }
    if target.image.is_none() {
        target.image = source.image;
    }
    if target.homepage.is_none() {
        target.homepage = source.homepage;
    }
}

fn merge_parsed(target: &mut ParsedMetaFields, source: ParsedMetaFields) {
    if target.description.is_none() {
        target.description = source.description;
    }
    if target.topics.is_empty() && !source.topics.is_empty() {
        target.topics = source.topics;
    }
    if target.image.is_none() {
        target.image = source.image;
    }
    if target.homepage.is_none() {
        target.homepage = source.homepage;
    }
}

fn list_root_entries(sha: &str) -> HashSet<String> {
    let Ok(output) = Command::new("git")
        .args(["ls-tree", "--name-only", sha])
        .output()
    else {
        return HashSet::new();
    };
    if !output.status.success() {
        return HashSet::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn read_commit_file(sha: &str, path: &str) -> Option<String> {
    let spec = format!("{sha}:{path}");
    let output = Command::new("git").args(["show", &spec]).output().ok()?;
    if !output.status.success() || output.stdout.is_empty() {
        return None;
    }
    let slice = if output.stdout.len() > MAX_READ_BYTES {
        &output.stdout[..MAX_READ_BYTES]
    } else {
        &output.stdout[..]
    };
    Some(String::from_utf8_lossy(slice).into_owned())
}

fn read_git_config_value(key: &str) -> Option<String> {
    let output = Command::new("git")
        .args(["config", "--get", key])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

fn read_git_config_metadata() -> ParsedMetaFields {
    let description =
        read_git_config_value("htree.description").and_then(|value| normalize_description(&value));
    let topics = read_git_config_value("htree.topics")
        .map(|raw| {
            normalize_topics(
                raw.split(|ch: char| ch == ',' || ch.is_whitespace())
                    .map(str::to_string),
            )
        })
        .unwrap_or_default();
    let image = read_git_config_value("htree.image")
        .or_else(|| read_git_config_value("htree.icon"))
        .and_then(|value| sanitize_http_url(&value));
    let homepage =
        read_git_config_value("htree.homepage").and_then(|value| sanitize_http_url(&value));
    ParsedMetaFields {
        description,
        topics,
        image,
        homepage,
    }
}

fn read_git_description_file() -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", "--git-path", "description"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw_path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if raw_path.is_empty() {
        return None;
    }
    let content = std::fs::read_to_string(PathBuf::from(raw_path)).ok()?;
    let trimmed = content.trim();
    if trimmed.is_empty() || trimmed.starts_with("Unnamed repository;") {
        return None;
    }
    normalize_description(trimmed)
}

fn find_readme_entry(root_entries: &HashSet<String>) -> Option<String> {
    const CANDIDATES: &[&str] = &["readme.md", "readme.markdown", "readme.txt", "readme"];
    for target in CANDIDATES {
        if let Some(found) = root_entries
            .iter()
            .find(|entry| entry.eq_ignore_ascii_case(target))
        {
            return Some(found.clone());
        }
    }
    None
}

pub(crate) fn sanitize_http_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return None;
    }
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if host.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

pub(crate) fn normalize_description(raw: &str) -> Option<String> {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() <= MAX_DESCRIPTION_CHARS {
        return Some(trimmed.to_string());
    }

    let mut cut_byte = trimmed.len();
    for (idx, (byte_pos, _)) in trimmed.char_indices().enumerate() {
        if idx == MAX_DESCRIPTION_CHARS {
            cut_byte = byte_pos;
            break;
        }
    }
    let prefix = &trimmed[..cut_byte];
    // Prefer ending cleanly on a sentence boundary if one falls in the back half.
    if let Some(period) = prefix.rfind(". ") {
        if period >= cut_byte / 2 {
            return Some(prefix[..=period].trim().to_string());
        }
    }
    // Otherwise cut at the last word boundary and append ellipsis.
    let word_cut = prefix.rfind(' ').unwrap_or(prefix.len());
    let candidate = prefix[..word_cut].trim_end_matches([',', ';', ':', '-', ' ']);
    if candidate.is_empty() {
        None
    } else {
        Some(format!("{candidate}..."))
    }
}

pub(crate) fn normalize_topics<I, S>(topics: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in topics {
        let cleaned = raw
            .as_ref()
            .trim()
            .trim_start_matches('#')
            .to_ascii_lowercase();
        if cleaned.is_empty()
            || cleaned == "personal-fork"
            || cleaned.len() > MAX_TOPIC_LEN
            || cleaned
                .chars()
                .any(|ch| ch.is_control() || ch.is_whitespace())
        {
            continue;
        }
        if seen.insert(cleaned.clone()) {
            out.push(cleaned);
            if out.len() >= MAX_TOPICS {
                break;
            }
        }
    }
    out
}

fn parse_toml_string(raw: &str) -> Option<String> {
    let trimmed = strip_toml_comment(raw).trim();
    if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2 {
        return serde_json::from_str::<String>(trimmed).ok();
    }
    if trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2 {
        return Some(trimmed[1..trimmed.len() - 1].to_string());
    }
    None
}

fn parse_toml_string_array(raw: &str) -> Option<Vec<String>> {
    let trimmed = strip_toml_comment(raw).trim();
    if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        return None;
    }
    let inner = trimmed[1..trimmed.len() - 1].trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let mut items = Vec::new();
    for part in inner.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some(value) = parse_toml_string(part) {
            items.push(value);
        }
    }
    Some(items)
}

fn strip_toml_comment(raw: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            match ch {
                '\\' => escaped = true,
                '"' => in_double = false,
                _ => {}
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '#' => return &raw[..idx],
            _ => {}
        }
    }
    raw
}

fn parse_toml_sections(content: &str, allowed_sections: &[&str]) -> ParsedMetaFields {
    let mut out = ParsedMetaFields::default();
    let mut current_section = "";
    let lines: Vec<&str> = content.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i].trim();
        i += 1;
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            current_section = line[1..line.len() - 1].trim();
            continue;
        }
        if !allowed_sections.contains(&current_section) {
            continue;
        }
        let Some((key, value_part)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let mut raw_value = strip_toml_comment(value_part).trim().to_string();

        // Support multiline TOML arrays for topics/keywords.
        if raw_value.starts_with('[') && !raw_value.ends_with(']') {
            while i < lines.len() && !raw_value.ends_with(']') {
                let next_part = strip_toml_comment(lines[i]).trim();
                if !next_part.is_empty() {
                    raw_value.push(' ');
                    raw_value.push_str(next_part);
                }
                i += 1;
            }
        }

        match key {
            "about" | "description" if out.description.is_none() => {
                if let Some(value) = parse_toml_string(&raw_value) {
                    out.description = normalize_description(&value);
                }
            }
            "topics" | "keywords" if out.topics.is_empty() => {
                if let Some(values) = parse_toml_string_array(&raw_value) {
                    out.topics = normalize_topics(values);
                }
            }
            "icon" | "image" if out.image.is_none() => {
                if let Some(value) = parse_toml_string(&raw_value) {
                    out.image = sanitize_http_url(&value);
                }
            }
            "homepage" | "website" if out.homepage.is_none() => {
                if let Some(value) = parse_toml_string(&raw_value) {
                    out.homepage = sanitize_http_url(&value);
                }
            }
            _ => {}
        }
    }

    out
}

fn parse_project_toml(content: &str) -> ParsedMetaFields {
    parse_toml_sections(content, &["", "project"])
}

fn parse_cargo_toml(content: &str) -> ParsedMetaFields {
    parse_toml_sections(content, &["package", "workspace.package"])
}

fn parse_pyproject_toml(content: &str) -> ParsedMetaFields {
    parse_toml_sections(content, &["project", "tool.poetry"])
}

fn parse_package_json(content: &str) -> ParsedMetaFields {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(content) else {
        return ParsedMetaFields::default();
    };
    let description = value
        .get("description")
        .and_then(serde_json::Value::as_str)
        .and_then(normalize_description);
    let topics = value
        .get("keywords")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            normalize_topics(
                items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_string),
            )
        })
        .unwrap_or_default();
    let homepage = value
        .get("homepage")
        .and_then(serde_json::Value::as_str)
        .and_then(sanitize_http_url);

    ParsedMetaFields {
        description,
        topics,
        image: None,
        homepage,
    }
}

fn extract_readme_description(content: &str) -> Option<String> {
    let mut in_code_block = false;
    let mut in_html_comment = false;
    let mut paragraph_lines: Vec<String> = Vec::new();

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();

        if in_html_comment {
            if trimmed.contains("-->") {
                in_html_comment = false;
            }
            continue;
        }
        if trimmed.starts_with("<!--") {
            if !trimmed.contains("-->") {
                in_html_comment = true;
            }
            continue;
        }

        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_code_block = !in_code_block;
            if !paragraph_lines.is_empty() {
                break;
            }
            continue;
        }
        if in_code_block {
            continue;
        }

        if trimmed.is_empty() {
            if !paragraph_lines.is_empty() {
                break;
            }
            continue;
        }

        // Skip markdown headings, setext underlines, rules, HTML tags, badge/image lines, lists, tables, blockquotes.
        if trimmed.starts_with('#')
            || trimmed.starts_with('>')
            || trimmed.starts_with('<')
            || trimmed.starts_with("![")
            || trimmed.starts_with("[![")
            || trimmed.starts_with('|')
            || trimmed.starts_with("- ")
            || trimmed.starts_with("* ")
            || trimmed
                .chars()
                .all(|c| matches!(c, '=' | '-' | '_' | '*' | ' '))
        {
            if !paragraph_lines.is_empty() {
                break;
            }
            continue;
        }

        // Skip pure link/separator nav rows like "[Docs](...) · [GitHub](...)" before a paragraph starts.
        if paragraph_lines.is_empty() && is_link_nav_line(trimmed) {
            continue;
        }

        let cleaned = strip_inline_markdown(trimmed);
        if !cleaned.is_empty() {
            paragraph_lines.push(cleaned);
        }
    }

    if paragraph_lines.is_empty() {
        return None;
    }

    let combined = paragraph_lines.join(" ");
    if combined.len() < 12 {
        return None;
    }
    normalize_description(&combined)
}

fn is_link_nav_line(line: &str) -> bool {
    if line.matches("](").count() < 2 {
        return false;
    }
    let without_links = strip_markdown_links_completely(line);
    let residual = without_links
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .count();
    residual == 0
}

fn strip_markdown_links_completely(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(close_bracket) = input[i + 1..].find("](") {
                let after_open_paren = i + 1 + close_bracket + 2;
                if let Some(close_paren) = input[after_open_paren..].find(')') {
                    i = after_open_paren + close_paren + 1;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_inline_markdown(input: &str) -> String {
    // Convert `[label](url)` -> `label`, drop `![alt](url)`.
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'!' && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            if let Some(close_bracket) = input[i + 2..].find("](") {
                let after_open_paren = i + 2 + close_bracket + 2;
                if let Some(close_paren) = input[after_open_paren..].find(')') {
                    i = after_open_paren + close_paren + 1;
                    continue;
                }
            }
        }
        if bytes[i] == b'[' {
            if let Some(close_bracket) = input[i + 1..].find("](") {
                let label = &input[i + 1..i + 1 + close_bracket];
                let after_open_paren = i + 1 + close_bracket + 2;
                if let Some(close_paren) = input[after_open_paren..].find(')') {
                    out.push_str(label);
                    i = after_open_paren + close_paren + 1;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        if !matches!(ch, '`' | '*') {
            out.push(ch);
        }
        i += ch.len_utf8();
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_package_json_metadata() {
        let parsed = parse_package_json(
            r##"{
                "name": "iris-git",
                "description": "Git repositories on Nostr and hashtree",
                "keywords": ["#Nostr", "Git", "nostr", "personal-fork", "hashtree"],
                "homepage": "https://git.iris.to/"
            }"##,
        );
        assert_eq!(
            parsed.description.as_deref(),
            Some("Git repositories on Nostr and hashtree")
        );
        assert_eq!(parsed.topics, vec!["nostr", "git", "hashtree"]);
        assert_eq!(parsed.homepage.as_deref(), Some("https://git.iris.to/"));
    }

    #[test]
    fn parses_cargo_and_project_toml_metadata() {
        let project = parse_project_toml(
            r#"
[project]
about = "Decentralized Git host"
icon = "https://git.iris.to/icon.png"
homepage = "https://git.iris.to"
topics = [
  "nostr",
  "git",
]
"#,
        );
        assert_eq!(
            project.description.as_deref(),
            Some("Decentralized Git host")
        );
        assert_eq!(
            project.image.as_deref(),
            Some("https://git.iris.to/icon.png")
        );
        assert_eq!(project.homepage.as_deref(), Some("https://git.iris.to"));
        assert_eq!(project.topics, vec!["nostr", "git"]);

        let cargo = parse_cargo_toml(
            r#"
[workspace.package]
description = "Content-addressed storage in Rust"
keywords = ["hashtree", "nostr", "git"]
homepage = "https://iris.to"
"#,
        );
        assert_eq!(
            cargo.description.as_deref(),
            Some("Content-addressed storage in Rust")
        );
        assert_eq!(cargo.topics, vec!["hashtree", "nostr", "git"]);
        assert_eq!(cargo.homepage.as_deref(), Some("https://iris.to"));
    }

    #[test]
    fn extracts_clean_first_paragraph_from_readme() {
        let readme = r#"
# hashtree

[![CI](https://example.com/badge.svg)](https://example.com)

[Docs](https://example.com) · [GitHub](https://github.com/example)

Content-addressed storage for files, apps, and `Git`, implemented in **Rust** and
[TypeScript](https://typescriptlang.org).

## Second section

More details.
"#;
        assert_eq!(
            extract_readme_description(readme).as_deref(),
            Some("Content-addressed storage for files, apps, and Git, implemented in Rust and TypeScript.")
        );
    }

    #[test]
    fn rejects_unsafe_urls() {
        assert_eq!(sanitize_http_url("javascript:alert(1)"), None);
        assert_eq!(sanitize_http_url("data:image/png;base64,abc"), None);
        assert_eq!(
            sanitize_http_url("https://example.com/icon.png"),
            Some("https://example.com/icon.png".to_string())
        );
    }

    #[test]
    fn parses_project_toml_publisher_and_rejects_secrets() {
        use nostr_sdk::prelude::{Keys, ToBech32};

        let keys = Keys::generate();
        let npub = keys.public_key().to_bech32().unwrap();
        let hex = keys.public_key().to_hex();
        let nsec = keys.secret_key().to_bech32().unwrap();

        assert_eq!(
            parse_project_publisher(
                &format!("[project]\npublisher = \"{npub}\"\n"),
                ".hashtree/project.toml",
            )
            .unwrap()
            .as_deref(),
            Some(hex.as_str())
        );
        assert_eq!(
            parse_project_publisher(
                &format!("[publish]\npublisher = '{hex}'\n"),
                ".hashtree/project.toml",
            )
            .unwrap()
            .as_deref(),
            Some(hex.as_str())
        );
        assert_eq!(
            parse_project_publisher(
                &format!("publisher = \"{npub}\" # canonical key\n"),
                ".hashtree/project.toml",
            )
            .unwrap()
            .as_deref(),
            Some(hex.as_str())
        );

        let err = parse_project_publisher(
            &format!("[project]\npublisher = \"{nsec}\"\n"),
            ".hashtree/project.toml",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("never a secret key"),
            "unexpected error: {err}"
        );

        assert!(parse_project_publisher(
            "[project]\npublisher = \"not-a-key\"\n",
            ".hashtree/project.toml"
        )
        .is_err());

        let other = Keys::generate().public_key().to_bech32().unwrap();
        assert!(parse_project_publisher(
            &format!("publisher = \"{npub}\"\n[publish]\npublisher = \"{other}\"\n"),
            ".hashtree/project.toml",
        )
        .is_err());
    }
}
