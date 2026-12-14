use axum::http::{header, HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

pub(super) const IRIS_FRAME_POLICY_FILENAME: &str = "iris-frame-policy.json";
pub(super) const MAX_IRIS_FRAME_POLICY_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum VirtualIrisLocalhostHost {
    Mutable {
        tree: String,
        npub: String,
        port: Option<u16>,
    },
    Immutable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ResolvedFramePolicy {
    Deny,
    AllowAncestors(Vec<String>),
}

#[derive(Debug, Deserialize)]
struct IrisFramePolicy {
    version: u32,
    #[serde(default)]
    #[allow(dead_code)]
    default: Option<String>,
    #[serde(default)]
    paths: HashMap<String, IrisFramePathPolicy>,
}

#[derive(Debug, Deserialize)]
struct IrisFramePathPolicy {
    #[serde(default, rename = "samePublisherApps")]
    same_publisher_apps: Vec<String>,
}

pub(super) fn is_dns_site_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && label
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && !label.starts_with('-')
        && !label.ends_with('-')
}

pub(super) fn parse_virtual_iris_localhost_host(
    host_header: &str,
) -> Option<VirtualIrisLocalhostHost> {
    let trimmed = host_header.trim().trim_end_matches('.');
    if trimmed.is_empty() || trimmed.contains('/') || trimmed.contains('@') {
        return None;
    }
    let (host_raw, port) = match trimmed.rsplit_once(':') {
        Some((head, tail)) => {
            let port = tail.parse::<u16>().ok()?;
            (head, Some(port))
        }
        None => (trimmed, None),
    };
    let host = host_raw.to_ascii_lowercase();
    let prefix = host.strip_suffix(".iris.localhost")?;
    let labels: Vec<&str> = prefix.split('.').collect();
    if let [tree, npub] = labels.as_slice() {
        if npub.starts_with("npub1") && is_dns_site_label(tree) && is_dns_site_label(npub) {
            return Some(VirtualIrisLocalhostHost::Mutable {
                tree: (*tree).to_string(),
                npub: (*npub).to_string(),
                port,
            });
        }
    }
    if !labels.is_empty()
        && labels.iter().all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
        && labels.concat().starts_with("nhash1")
    {
        return Some(VirtualIrisLocalhostHost::Immutable);
    }
    None
}

pub(super) fn canonicalize_policy_path(path: &str) -> String {
    let without_query = path
        .split('?')
        .next()
        .unwrap_or(path)
        .split('#')
        .next()
        .unwrap_or(path);
    let trimmed = without_query.trim_start_matches('/');
    if trimmed.is_empty() || trimmed == "index.html" || trimmed == "index.htm" {
        "/".to_string()
    } else {
        format!("/{trimmed}")
    }
}

pub(super) fn resolve_frame_policy(
    policy_bytes: &[u8],
    served_path: &str,
    host: &VirtualIrisLocalhostHost,
) -> ResolvedFramePolicy {
    if policy_bytes.len() > MAX_IRIS_FRAME_POLICY_BYTES {
        return ResolvedFramePolicy::Deny;
    }
    let Ok(policy) = serde_json::from_slice::<IrisFramePolicy>(policy_bytes) else {
        return ResolvedFramePolicy::Deny;
    };
    if policy.version != 1 {
        return ResolvedFramePolicy::Deny;
    }

    let canonical = canonicalize_policy_path(served_path);
    let Some(path_policy) = policy.paths.get(&canonical) else {
        return ResolvedFramePolicy::Deny;
    };

    let VirtualIrisLocalhostHost::Mutable { tree, npub, port } = host else {
        return ResolvedFramePolicy::Deny;
    };

    let mut seen = HashSet::new();
    let mut origins = Vec::new();
    for raw_app in &path_policy.same_publisher_apps {
        let app = raw_app.trim().to_ascii_lowercase();
        if app == *tree || !is_dns_site_label(&app) || !seen.insert(app.clone()) {
            continue;
        }
        let origin = match port {
            Some(port) => format!("http://{app}.{npub}.iris.localhost:{port}"),
            None => format!("http://{app}.{npub}.iris.localhost"),
        };
        origins.push(origin);
    }

    if origins.is_empty() {
        ResolvedFramePolicy::Deny
    } else {
        ResolvedFramePolicy::AllowAncestors(origins)
    }
}

pub(super) fn is_html_document_response(headers: &HeaderMap, served_path: &str) -> bool {
    if let Some(content_type) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    {
        let mime = content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if mime == "text/html" || mime == "application/xhtml+xml" {
            return true;
        }
    }
    std::path::Path::new(served_path)
        .extension()
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("html")
                || ext.eq_ignore_ascii_case("htm")
                || ext.eq_ignore_ascii_case("xhtml")
        })
}

pub(super) fn apply_frame_policy_headers(headers: &mut HeaderMap, policy: &ResolvedFramePolicy) {
    let csp_name = HeaderName::from_static("content-security-policy");
    let xfo_name = HeaderName::from_static("x-frame-options");
    let opener_policy = HeaderName::from_static("cross-origin-opener-policy");
    let resource_policy = HeaderName::from_static("cross-origin-resource-policy");

    match policy {
        ResolvedFramePolicy::Deny => {
            headers.insert(csp_name, HeaderValue::from_static("frame-ancestors 'none'"));
            headers.insert(xfo_name, HeaderValue::from_static("DENY"));
            headers.insert(opener_policy, HeaderValue::from_static("same-origin"));
            headers.insert(resource_policy, HeaderValue::from_static("same-origin"));
        }
        ResolvedFramePolicy::AllowAncestors(origins) => {
            let csp = format!("frame-ancestors {}", origins.join(" "));
            if let Ok(value) = HeaderValue::from_str(&csp) {
                headers.insert(csp_name, value);
                headers.remove(&xfo_name);
                headers.remove(&opener_policy);
                headers.insert(resource_policy, HeaderValue::from_static("cross-origin"));
            } else {
                apply_frame_policy_headers(headers, &ResolvedFramePolicy::Deny);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_NPUB: &str = "npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm";

    #[test]
    fn resolves_same_publisher_origins_with_exact_npub_and_port() {
        let host = parse_virtual_iris_localhost_host(&format!(
            "wallet.{SAMPLE_NPUB}.iris.localhost:17321"
        ))
        .expect("mutable host");
        let policy = br#"{
            "version": 1,
            "default": "none",
            "paths": {
                "/bridge.html": {
                    "samePublisherApps": ["torrents", "social", "wallet", "bad.app", "*", "torrents"]
                }
            }
        }"#;

        assert_eq!(
            resolve_frame_policy(policy, "index.html", &host),
            ResolvedFramePolicy::Deny
        );
        assert_eq!(
            resolve_frame_policy(policy, "/", &host),
            ResolvedFramePolicy::Deny
        );
        assert_eq!(
            resolve_frame_policy(policy, "bridge.html", &host),
            ResolvedFramePolicy::AllowAncestors(vec![
                format!("http://torrents.{SAMPLE_NPUB}.iris.localhost:17321"),
                format!("http://social.{SAMPLE_NPUB}.iris.localhost:17321"),
            ])
        );
    }

    #[test]
    fn immutable_and_malformed_policies_fail_closed() {
        let policy = br#"{
            "version": 1,
            "default": "none",
            "paths": { "/bridge.html": { "samePublisherApps": ["torrents"] } }
        }"#;
        let immutable =
            parse_virtual_iris_localhost_host("nhash1example.iris.localhost:17321").unwrap();
        assert_eq!(
            resolve_frame_policy(policy, "/bridge.html", &immutable),
            ResolvedFramePolicy::Deny
        );

        let mutable =
            parse_virtual_iris_localhost_host(&format!("wallet.{SAMPLE_NPUB}.iris.localhost:8080"))
                .unwrap();
        assert_eq!(
            resolve_frame_policy(b"{invalid", "/bridge.html", &mutable),
            ResolvedFramePolicy::Deny
        );
        assert_eq!(
            resolve_frame_policy(
                br#"{"version": 2, "paths": {"/bridge.html": {"samePublisherApps": ["torrents"]}}}"#,
                "/bridge.html",
                &mutable
            ),
            ResolvedFramePolicy::Deny
        );
    }
}
