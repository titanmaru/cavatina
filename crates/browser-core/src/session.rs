use serde::{Deserialize, Serialize};

use crate::{CoreError, Result, Workspace, config::SPEED_DIAL_URL};

/// Maximum number of tabs persisted or restored in a workspace session snapshot.
pub const MAX_SESSION_TABS: usize = 64;

/// Current JSON schema version for serialized workspace session snapshots.
pub const SESSION_SCHEMA_VERSION: u32 = 1;

/// Minimal per-tab state persisted across browser restarts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTab {
    pub url: String,
    pub title: String,
    pub pinned: bool,
}

/// Serializable snapshot of a workspace's open tabs and active selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub version: u32,
    pub tabs: Vec<SessionTab>,
    pub active_index: usize,
}

/// Returns `true` only if `raw` is safe and eligible to restore across sessions.
///
/// Allows `cavatina://speeddial` (with or without trailing slash) and valid `http`/`https`
/// URLs with a non-empty host.
pub fn is_restorable_session_url(raw: &str) -> bool {
    if raw == SPEED_DIAL_URL || raw.strip_suffix('/') == Some(SPEED_DIAL_URL) {
        return true;
    }

    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };

    matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some_and(|host| !host.is_empty())
}

/// Serializes `workspace` into a JSON [`SessionSnapshot`], filtering non-restorable URLs
/// and capping the tab list at [`MAX_SESSION_TABS`].
pub fn serialize_session(workspace: &Workspace) -> Result<String> {
    let mut tabs = Vec::with_capacity(workspace.tabs.len().min(MAX_SESSION_TABS));
    let mut active_index = None;

    for tab in workspace
        .tabs
        .iter()
        .filter(|tab| is_restorable_session_url(&tab.url))
        .take(MAX_SESSION_TABS)
    {
        if workspace.active_tab == Some(tab.id) {
            active_index = Some(tabs.len());
        }
        tabs.push(SessionTab {
            url: tab.url.clone(),
            title: tab.title.clone(),
            pinned: tab.pinned,
        });
    }

    let snapshot = SessionSnapshot {
        version: SESSION_SCHEMA_VERSION,
        tabs,
        active_index: active_index.unwrap_or(0),
    };

    serde_json::to_string(&snapshot).map_err(|err| CoreError::InvalidState(err.to_string()))
}

/// Parses and sanitizes a JSON [`SessionSnapshot`].
///
/// Drops non-restorable tab URLs, caps tabs at [`MAX_SESSION_TABS`], sanitizes tab titles,
/// and clamps `active_index` into bounds.
pub fn deserialize_session(json: &str) -> Result<SessionSnapshot> {
    let parsed: SessionSnapshot =
        serde_json::from_str(json).map_err(|err| CoreError::InvalidState(err.to_string()))?;

    let tabs: Vec<SessionTab> = parsed
        .tabs
        .into_iter()
        .filter(|tab| is_restorable_session_url(&tab.url))
        .take(MAX_SESSION_TABS)
        .map(|tab| SessionTab {
            url: tab.url,
            title: sanitize_title(&tab.title),
            pinned: tab.pinned,
        })
        .collect();

    let active_index = if tabs.is_empty() {
        0
    } else {
        parsed.active_index.min(tabs.len() - 1)
    };

    Ok(SessionSnapshot {
        version: parsed.version,
        tabs,
        active_index,
    })
}

fn is_unsafe_title_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{061C}'
                | '\u{FEFF}'
        )
}

fn sanitize_title(raw: &str) -> String {
    raw.chars()
        .filter(|ch| !is_unsafe_title_char(*ch))
        .collect::<String>()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Tab, TabId, WorkspaceId};

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn make_tab(id: u64, url: &str, title: &str, pinned: bool) -> Tab {
        Tab {
            id: TabId(id),
            url: url.to_owned(),
            title: title.to_owned(),
            pinned,
            hibernated: false,
            audible: false,
            last_active_epoch_secs: 0,
        }
    }

    #[test]
    fn restorable_url_whitelist_and_rejections() {
        assert!(is_restorable_session_url("http://example.com"));
        assert!(is_restorable_session_url("https://docs.rs/serde"));
        assert!(is_restorable_session_url("https://127.0.0.1:8080/test"));
        assert!(is_restorable_session_url("cavatina://speeddial"));
        assert!(is_restorable_session_url("cavatina://speeddial/"));

        assert!(!is_restorable_session_url(""));
        assert!(!is_restorable_session_url("javascript:alert(1)"));
        assert!(!is_restorable_session_url("file:///etc/passwd"));
        assert!(!is_restorable_session_url("data:text/html,<h1>hi</h1>"));
        assert!(!is_restorable_session_url("about:blank"));
        assert!(!is_restorable_session_url("cavatina://unknown"));
        assert!(!is_restorable_session_url("cavatina://speeddial/extra"));
        assert!(!is_restorable_session_url("http://"));
        assert!(!is_restorable_session_url("https://"));
    }

    #[test]
    fn round_trip_preserves_tabs_pinned_and_active_index() -> TestResult {
        let workspace = Workspace {
            id: WorkspaceId(1),
            name: "Main".to_owned(),
            tabs: vec![
                make_tab(1, "cavatina://speeddial", "Speed Dial", true),
                make_tab(2, "javascript:alert(1)", "Unsafe", false),
                make_tab(3, "https://docs.rs", "Docs.rs", true),
                make_tab(4, "http://localhost:3000/app", "Local App", false),
            ],
            active_tab: Some(TabId(3)),
        };

        let json = serialize_session(&workspace)?;
        let snapshot = deserialize_session(&json)?;

        assert_eq!(snapshot.version, SESSION_SCHEMA_VERSION);
        assert_eq!(snapshot.active_index, 1);
        assert_eq!(
            snapshot.tabs,
            vec![
                SessionTab {
                    url: "cavatina://speeddial".to_owned(),
                    title: "Speed Dial".to_owned(),
                    pinned: true,
                },
                SessionTab {
                    url: "https://docs.rs".to_owned(),
                    title: "Docs.rs".to_owned(),
                    pinned: true,
                },
                SessionTab {
                    url: "http://localhost:3000/app".to_owned(),
                    title: "Local App".to_owned(),
                    pinned: false,
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn deserialize_sanitizes_urls_and_titles() -> TestResult {
        let raw = serde_json::json!({
            "version": 1,
            "tabs": [
                { "url": "javascript:alert(1)", "title": "XSS", "pinned": false },
                { "url": "file:///etc/hosts", "title": "Local File", "pinned": false },
                { "url": "data:text/plain,hi", "title": "Data", "pinned": false },
                { "url": "about:blank", "title": "Blank", "pinned": false },
                { "url": "cavatina://unknown", "title": "Unknown", "pinned": false },
                { "url": "https://example.com", "title": "  Example\n\tSite  ", "pinned": true },
                { "url": "http://rust-lang.org", "title": "   \n ", "pinned": false },
                { "url": "cavatina://speeddial", "title": "Speed Dial", "pinned": false }
            ],
            "active_index": 2
        })
        .to_string();

        let snapshot = deserialize_session(&raw)?;
        assert_eq!(snapshot.tabs.len(), 3);
        assert_eq!(snapshot.tabs[0].url, "https://example.com");
        assert_eq!(snapshot.tabs[0].title, "ExampleSite");
        assert!(snapshot.tabs[0].pinned);
        assert_eq!(snapshot.tabs[1].url, "http://rust-lang.org");
        assert_eq!(snapshot.tabs[1].title, "");
        assert_eq!(snapshot.tabs[2].url, "cavatina://speeddial");
        assert_eq!(snapshot.active_index, 2);
        Ok(())
    }

    #[test]
    fn caps_tabs_at_max_session_tabs_on_serialize_and_deserialize() -> TestResult {
        let mut tabs = Vec::new();
        for i in 0..(MAX_SESSION_TABS + 10) {
            tabs.push(make_tab(
                (i + 1) as u64,
                &format!("https://{i}.example.com"),
                &format!("Tab {i}"),
                i == 0,
            ));
        }
        let workspace = Workspace {
            id: WorkspaceId(1),
            name: "Main".to_owned(),
            tabs,
            active_tab: Some(TabId((MAX_SESSION_TABS + 5) as u64)),
        };

        let json = serialize_session(&workspace)?;
        let serialized_parsed: SessionSnapshot = serde_json::from_str(&json)?;
        assert_eq!(serialized_parsed.tabs.len(), MAX_SESSION_TABS);
        // Active tab beyond cap falls back to 0.
        assert_eq!(serialized_parsed.active_index, 0);

        let oversized = SessionSnapshot {
            version: SESSION_SCHEMA_VERSION,
            tabs: (0..(MAX_SESSION_TABS + 15))
                .map(|i| SessionTab {
                    url: format!("https://site{i}.example"),
                    title: format!("Site {i}"),
                    pinned: false,
                })
                .collect(),
            active_index: MAX_SESSION_TABS + 10,
        };
        let oversized_json = serde_json::to_string(&oversized)?;
        let restored = deserialize_session(&oversized_json)?;
        assert_eq!(restored.tabs.len(), MAX_SESSION_TABS);
        assert_eq!(restored.active_index, MAX_SESSION_TABS - 1);
        Ok(())
    }

    #[test]
    fn clamps_out_of_range_active_index_and_handles_empty_or_malformed_json() -> TestResult {
        let empty_raw = serde_json::json!({
            "version": 1,
            "tabs": [
                { "url": "about:blank", "title": "Blank", "pinned": false }
            ],
            "active_index": 5
        })
        .to_string();
        let empty_restored = deserialize_session(&empty_raw)?;
        assert!(empty_restored.tabs.is_empty());
        assert_eq!(empty_restored.active_index, 0);

        let clamped_raw = serde_json::json!({
            "version": 1,
            "tabs": [
                { "url": "https://one.example", "title": "One", "pinned": false },
                { "url": "https://two.example", "title": "Two", "pinned": false }
            ],
            "active_index": 42
        })
        .to_string();
        let clamped_restored = deserialize_session(&clamped_raw)?;
        assert_eq!(clamped_restored.active_index, 1);

        let malformed = deserialize_session("{not valid json");
        assert!(matches!(malformed, Err(CoreError::InvalidState(_))));
        Ok(())
    }
}
