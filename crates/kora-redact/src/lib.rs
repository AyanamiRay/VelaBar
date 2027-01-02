//! Zero-backtracking unified secret & production-IP redaction engine (`regex-lite`).
//!
//! Shared across:
//! - `KoraShell`: session log streaming & clipboard/file export (`Redact Secrets`)
//! - `KoraAI`: mandatory pre-send redaction & diff preview before any non-local cloud API request
//! - `KoraClip`: sensitive secret pattern detection to keep credentials out of clipboard history

#![forbid(unsafe_code)]

use std::sync::OnceLock;

use regex_lite::Regex;

/// Category of a detected secret or sensitive token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretKind {
    BearerToken,
    ApiKey,
    AwsAccessKey,
    PrivateKeyBlock,
    PasswordAssignment,
    ConnectionUriSecret,
    PublicIpv4,
}

impl SecretKind {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::BearerToken => "bearer_token",
            Self::ApiKey => "api_key",
            Self::AwsAccessKey => "aws_key",
            Self::PrivateKeyBlock => "private_key",
            Self::PasswordAssignment => "password",
            Self::ConnectionUriSecret => "uri_credential",
            Self::PublicIpv4 => "ip_address",
        }
    }
}

/// Summary report returned to callers (e.g. `KoraAI` attachment preview pill).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedactionReport {
    pub redacted_text: String,
    pub count: usize,
    pub kinds: Vec<SecretKind>,
}

struct CompiledRules {
    bearer: Regex,
    api_key: Regex,
    aws_key: Regex,
    pem_block: Regex,
    password_kv: Regex,
    uri_cred: Regex,
    ipv4: Regex,
}

fn rules() -> &'static CompiledRules {
    static RULES: OnceLock<CompiledRules> = OnceLock::new();
    RULES.get_or_init(|| CompiledRules {
        bearer: Regex::new(r"(?i)\b(Bearer|Basic)\s+[A-Za-z0-9\-._~+/]+=*").expect("valid regex"),
        api_key: Regex::new(
            r"\b(sk-[A-Za-z0-9_\-]{16,}|gh[pousr]_[A-Za-z0-9]{20,}|AIza[0-9A-Za-z\-_]{25,}|xox[baprs]-[0-9A-Za-z\-]{16,})\b",
        )
        .expect("valid regex"),
        aws_key: Regex::new(r"\b(AKIA|ASIA)[0-9A-Z]{16}\b").expect("valid regex"),
        pem_block: Regex::new(
            r"-----BEGIN [A-Z0-9 ]+PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]+PRIVATE KEY-----",
        )
        .expect("valid regex"),
        password_kv: Regex::new(
            r#"(?i)\b(password|passwd|pwd|secret|api_key|apikey|token|access_token)\s*([:=])\s*['"]?([^\s'",;]{4,})['"]?"#,
        )
        .expect("valid regex"),
        uri_cred: Regex::new(r"://([^/\s:@]{1,64}):([^/\s@]{3,128})@").expect("valid regex"),
        ipv4: Regex::new(r"\b(?:\d{1,3}\.){3}\d{1,3}\b").expect("valid regex"),
    })
}

/// Redact all secrets (and optionally IPv4 addresses for Presentation / Cloud AI privacy).
#[must_use]
pub fn redact(input: &str, redact_ips: bool) -> RedactionReport {
    let r = rules();
    let mut text = input.to_string();
    let mut count = 0usize;
    let mut kinds = Vec::new();

    let mut apply = |re: &Regex, kind: SecretKind, repl: &str| {
        let matches = re.find_iter(&text).count();
        if matches > 0 {
            count += matches;
            kinds.push(kind);
            text = re.replace_all(&text, repl).into_owned();
        }
    };

    apply(&r.pem_block, SecretKind::PrivateKeyBlock, "[REDACTED_PRIVATE_KEY]");
    apply(&r.bearer, SecretKind::BearerToken, "$1 [REDACTED]");
    apply(&r.api_key, SecretKind::ApiKey, "[REDACTED_API_KEY]");
    apply(&r.aws_key, SecretKind::AwsAccessKey, "[REDACTED_AWS_KEY]");
    apply(&r.uri_cred, SecretKind::ConnectionUriSecret, "://$1:[REDACTED]@");
    apply(&r.password_kv, SecretKind::PasswordAssignment, "$1$2[REDACTED]");

    if redact_ips {
        let matches = r.ipv4.find_iter(&text).count();
        if matches > 0 {
            // Preserve localhost `127.0.0.1` and `0.0.0.0` while masking routable/internal hosts
            let mut replaced = 0usize;
            text = r
                .ipv4
                .replace_all(&text, |caps: &regex_lite::Captures<'_>| {
                    let ip = caps.get(0).map_or("", |m| m.as_str());
                    if ip == "127.0.0.1" || ip == "0.0.0.0" {
                        ip.to_string()
                    } else {
                        replaced += 1;
                        "[REDACTED_IP]".to_string()
                    }
                })
                .into_owned();
            if replaced > 0 {
                count += replaced;
                kinds.push(SecretKind::PublicIpv4);
            }
        }
    }

    RedactionReport {
        redacted_text: text,
        count,
        kinds,
    }
}

/// Fast check used by `KoraClip` to detect whether a plain-text clipboard entry looks like a secret.
#[must_use]
pub fn contains_secret(input: &str) -> bool {
    let r = rules();
    r.pem_block.is_match(input)
        || r.bearer.is_match(input)
        || r.api_key.is_match(input)
        || r.aws_key.is_match(input)
        || r.uri_cred.is_match(input)
        || r.password_kv.is_match(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_tokens_passwords_aws_keys_and_ips_preserving_localhost() {
        let sample = "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.abc.def\n\
                      export OPENAI_API_KEY=sk-proj1234567890abcdef1234\n\
                      aws=AKIAIOSFODNN7EXAMPLE\n\
                      postgres://ops:SuperSecret99@10.20.30.40:5432/prod\n\
                      listening on 127.0.0.1:8080\n";
        let report = redact(sample, true);
        assert!(report.count >= 5);
        assert!(!report.redacted_text.contains("eyJhbGci"));
        assert!(!report.redacted_text.contains("sk-proj1234567890"));
        assert!(!report.redacted_text.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(!report.redacted_text.contains("SuperSecret99"));
        assert!(!report.redacted_text.contains("10.20.30.40"));
        assert!(report.redacted_text.contains("127.0.0.1:8080"));
    }
}
