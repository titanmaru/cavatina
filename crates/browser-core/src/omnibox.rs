use std::net::Ipv4Addr;

use url::Url;

/// Resolved action produced by parsing raw omnibox input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OmniboxAction {
    /// Navigate directly to the resolved URL.
    Navigate(String),
    /// Perform a search query using a configured bang or the default search engine.
    Search {
        engine: String,
        query: String,
        url: String,
    },
}

impl OmniboxAction {
    /// Returns the target URL for either navigation or search.
    pub fn target_url(&self) -> &str {
        match self {
            Self::Navigate(url) | Self::Search { url, .. } => url.as_str(),
        }
    }
}

/// Stateless parser converting raw omnibox text into a navigation or search action.
pub struct OmniboxInput;

impl OmniboxInput {
    /// Resolves raw user input against `config` into an [`OmniboxAction`].
    pub fn resolve(raw: &str, config: &crate::Config) -> OmniboxAction {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return OmniboxAction::Navigate(config.homepage.clone());
        }

        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("cavatina://") || lower.starts_with("about:") {
            return OmniboxAction::Navigate(trimmed.to_string());
        }

        if (lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("file://"))
            && let Ok(url) = Url::parse(trimmed)
        {
            return OmniboxAction::Navigate(url.to_string());
        }

        if let Some(action) = resolve_bang(trimmed, config) {
            return action;
        }

        if let Some(action) = resolve_host_like(trimmed, &lower) {
            return action;
        }

        let url = format_search_url(&config.default_search_url, trimmed);
        OmniboxAction::Search {
            engine: "default".to_string(),
            query: trimmed.to_string(),
            url,
        }
    }
}

/// Origin category of an omnibox autocomplete suggestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestionSource {
    Bookmark,
    History,
    OpenTab,
}

/// Candidate suggestion displayed in the omnibox dropdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmniboxSuggestion {
    pub title: String,
    pub url: String,
    pub score: i64,
    pub source: SuggestionSource,
}

/// Ranks `candidates` case-insensitively against `query`, returning at most `limit` items.
///
/// Matches are prioritized as prefix > substring > subsequence across `title` and `url`.
/// Empty queries preserve candidate input order up to `limit`.
pub fn rank_suggestions(
    query: &str,
    candidates: &[OmniboxSuggestion],
    limit: usize,
) -> Vec<OmniboxSuggestion> {
    if limit == 0 {
        return Vec::new();
    }

    let trimmed = query.trim();
    if trimmed.is_empty() {
        return candidates.iter().take(limit).cloned().collect();
    }

    let query_lower = trimmed.to_lowercase();
    let mut scored: Vec<OmniboxSuggestion> = candidates
        .iter()
        .filter_map(|candidate| {
            let title_score = score_field(&query_lower, &candidate.title, 500);
            let url_score = score_field(&query_lower, &candidate.url, 250);
            let best_match = title_score.max(url_score);
            if best_match == 0 {
                return None;
            }
            let both_bonus = if title_score > 0 && url_score > 0 {
                100
            } else {
                0
            };
            let mut ranked = candidate.clone();
            ranked.score = best_match
                .saturating_add(both_bonus)
                .saturating_add(candidate.score);
            Some(ranked)
        })
        .collect();

    scored.sort_by_key(|a| std::cmp::Reverse(a.score));
    scored.truncate(limit);
    scored
}

fn encode_query(query: &str) -> String {
    url::form_urlencoded::byte_serialize(query.as_bytes()).collect()
}

fn format_search_url(template: &str, query: &str) -> String {
    let encoded = encode_query(query);
    if template.contains("{}") {
        template.replace("{}", &encoded)
    } else {
        format!("{template}{encoded}")
    }
}

fn resolve_bang(trimmed: &str, config: &crate::Config) -> Option<OmniboxAction> {
    let (bang, rest) = trimmed.split_once(char::is_whitespace)?;
    let query = rest.trim_start();
    if query.is_empty() {
        return None;
    }
    let template = config.bangs.get(bang)?;
    let url = format_search_url(template, query);
    Some(OmniboxAction::Search {
        engine: bang.to_string(),
        query: query.to_string(),
        url,
    })
}

fn resolve_host_like(trimmed: &str, lower: &str) -> Option<OmniboxAction> {
    if trimmed.chars().any(char::is_whitespace) || trimmed.contains("://") {
        return None;
    }

    if is_localhost_input(lower) {
        let candidate = format!("http://{trimmed}");
        return parse_url_with_host(&candidate).map(OmniboxAction::Navigate);
    }

    let authority = match trimmed.find(['/', '?', '#']) {
        Some(idx) => &trimmed[..idx],
        None => trimmed,
    };
    let host = strip_port(authority);

    if host.parse::<Ipv4Addr>().is_ok() {
        let candidate = format!("http://{trimmed}");
        return parse_url_with_host(&candidate).map(OmniboxAction::Navigate);
    }

    if is_domain_like(host) {
        let candidate = format!("https://{trimmed}");
        return parse_url_with_host(&candidate).map(OmniboxAction::Navigate);
    }

    None
}

fn is_localhost_input(lower: &str) -> bool {
    lower == "localhost"
        || lower.starts_with("localhost:")
        || lower.starts_with("localhost/")
        || lower.starts_with("localhost?")
        || lower.starts_with("localhost#")
}

fn strip_port(authority: &str) -> &str {
    match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => host,
        _ => authority,
    }
}

fn is_domain_like(host: &str) -> bool {
    !host.is_empty()
        && host.contains('.')
        && !host.starts_with('.')
        && !host.ends_with('.')
        && !host.contains("..")
        && !host.contains(':')
        && !host.contains('@')
}

fn parse_url_with_host(candidate: &str) -> Option<String> {
    let url = Url::parse(candidate).ok()?;
    if url.has_host() {
        Some(url.to_string())
    } else {
        None
    }
}

fn score_field(query_lower: &str, field: &str, field_bonus: i64) -> i64 {
    let field_lower = field.to_lowercase();
    if field_lower.starts_with(query_lower) {
        30_000 + field_bonus
    } else if field_lower.contains(query_lower) {
        20_000 + field_bonus
    } else if is_subsequence(query_lower, &field_lower) {
        10_000 + field_bonus
    } else {
        0
    }
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut needle_chars = needle.chars();
    let Some(mut current) = needle_chars.next() else {
        return true;
    };
    for ch in haystack.chars() {
        if ch == current {
            match needle_chars.next() {
                Some(next) => current = next,
                None => return true,
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    #[test]
    fn empty_input_navigates_to_homepage() {
        let cfg = Config::default();
        let action = OmniboxInput::resolve("   \t  ", &cfg);
        assert_eq!(action, OmniboxAction::Navigate(cfg.homepage.clone()));
        assert_eq!(action.target_url(), cfg.homepage);
    }

    #[test]
    fn internal_schemes_navigate_directly() {
        let cfg = Config::default();
        assert_eq!(
            OmniboxInput::resolve("cavatina://speeddial", &cfg),
            OmniboxAction::Navigate("cavatina://speeddial".to_string())
        );
        assert_eq!(
            OmniboxInput::resolve("  about:blank ", &cfg),
            OmniboxAction::Navigate("about:blank".to_string())
        );
    }

    #[test]
    fn explicit_http_https_file_urls_navigate() {
        let cfg = Config::default();
        assert_eq!(
            OmniboxInput::resolve("https://example.com/docs?q=1", &cfg),
            OmniboxAction::Navigate("https://example.com/docs?q=1".to_string())
        );
        assert_eq!(
            OmniboxInput::resolve("http://example.org", &cfg),
            OmniboxAction::Navigate("http://example.org/".to_string())
        );
        assert_eq!(
            OmniboxInput::resolve("file:///tmp/index.html", &cfg),
            OmniboxAction::Navigate("file:///tmp/index.html".to_string())
        );
    }

    #[test]
    fn localhost_and_ipv4_resolve_to_http() {
        let cfg = Config::default();
        assert_eq!(
            OmniboxInput::resolve("localhost", &cfg),
            OmniboxAction::Navigate("http://localhost/".to_string())
        );
        assert_eq!(
            OmniboxInput::resolve("localhost:3000", &cfg),
            OmniboxAction::Navigate("http://localhost:3000/".to_string())
        );
        assert_eq!(
            OmniboxInput::resolve("localhost/api/health", &cfg),
            OmniboxAction::Navigate("http://localhost/api/health".to_string())
        );
        assert_eq!(
            OmniboxInput::resolve("127.0.0.1:8080", &cfg),
            OmniboxAction::Navigate("http://127.0.0.1:8080/".to_string())
        );
        assert_eq!(
            OmniboxInput::resolve("192.168.1.10/status", &cfg),
            OmniboxAction::Navigate("http://192.168.1.10/status".to_string())
        );
    }

    #[test]
    fn bare_domains_resolve_to_https() {
        let cfg = Config::default();
        assert_eq!(
            OmniboxInput::resolve("rust-lang.org", &cfg),
            OmniboxAction::Navigate("https://rust-lang.org/".to_string())
        );
        assert_eq!(
            OmniboxInput::resolve("docs.rs/tokio/latest/tokio/", &cfg),
            OmniboxAction::Navigate("https://docs.rs/tokio/latest/tokio/".to_string())
        );
    }

    #[test]
    fn opera_bangs_expand_and_percent_encode() {
        let cfg = Config::default();
        let action = OmniboxInput::resolve("gh  rust async & await", &cfg);
        assert_eq!(
            action,
            OmniboxAction::Search {
                engine: "gh".to_string(),
                query: "rust async & await".to_string(),
                url: "https://github.com/search?q=rust+async+%26+await".to_string(),
            }
        );
        assert_eq!(
            action.target_url(),
            "https://github.com/search?q=rust+async+%26+await"
        );
    }

    #[test]
    fn bang_without_query_falls_back_to_default_search() {
        let cfg = Config::default();
        let action = OmniboxInput::resolve("g", &cfg);
        assert_eq!(
            action,
            OmniboxAction::Search {
                engine: "default".to_string(),
                query: "g".to_string(),
                url: "https://duckduckgo.com/?q=g".to_string(),
            }
        );
    }

    #[test]
    fn plain_text_uses_default_search_with_encoding() {
        let cfg = Config::default();
        let action = OmniboxInput::resolve("c++ 20 & rust? 100%", &cfg);
        assert_eq!(
            action,
            OmniboxAction::Search {
                engine: "default".to_string(),
                query: "c++ 20 & rust? 100%".to_string(),
                url: "https://duckduckgo.com/?q=c%2B%2B+20+%26+rust%3F+100%25".to_string(),
            }
        );
    }

    #[test]
    fn suggestion_ranking_prioritizes_prefix_substring_subsequence() {
        let candidates = vec![
            OmniboxSuggestion {
                title: "Unrelated Page".to_string(),
                url: "https://example.com".to_string(),
                score: 999,
                source: SuggestionSource::History,
            },
            OmniboxSuggestion {
                title: "R-u-s-t Notes".to_string(),
                url: "https://notes.example/".to_string(),
                score: 100,
                source: SuggestionSource::Bookmark,
            },
            OmniboxSuggestion {
                title: "Learning Rust".to_string(),
                url: "https://doc.example/book".to_string(),
                score: 10,
                source: SuggestionSource::OpenTab,
            },
            OmniboxSuggestion {
                title: "Rust Programming Language".to_string(),
                url: "https://www.rust-lang.org/".to_string(),
                score: 5,
                source: SuggestionSource::Bookmark,
            },
        ];

        let ranked = rank_suggestions("RUST", &candidates, 3);
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0].title, "Rust Programming Language");
        assert_eq!(ranked[1].title, "Learning Rust");
        assert_eq!(ranked[2].title, "R-u-s-t Notes");
        assert!(ranked[0].score > ranked[1].score);
        assert!(ranked[1].score > ranked[2].score);

        // Matches against URL case-insensitively as well.
        let url_ranked = rank_suggestions("doc.example", &candidates, 5);
        assert_eq!(url_ranked.len(), 1);
        assert_eq!(url_ranked[0].title, "Learning Rust");
    }

    #[test]
    fn empty_query_preserves_order_and_respects_limit() {
        let candidates = vec![
            OmniboxSuggestion {
                title: "First".to_string(),
                url: "https://first.example".to_string(),
                score: 1,
                source: SuggestionSource::OpenTab,
            },
            OmniboxSuggestion {
                title: "Second".to_string(),
                url: "https://second.example".to_string(),
                score: 50,
                source: SuggestionSource::Bookmark,
            },
            OmniboxSuggestion {
                title: "Third".to_string(),
                url: "https://third.example".to_string(),
                score: 100,
                source: SuggestionSource::History,
            },
        ];

        let ranked = rank_suggestions("   ", &candidates, 2);
        assert_eq!(ranked, candidates[..2]);
        assert!(rank_suggestions("first", &candidates, 0).is_empty());
    }
}
