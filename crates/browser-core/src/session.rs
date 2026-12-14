use serde::{Deserialize, Serialize};

use crate::{CoreError, Result, Workspace, config::SPEED_DIAL_URL};

/// Maximum number of tabs persisted or restored in a workspace session snapshot.
pub const MAX_SESSION_TABS: usize = 64;

/// Maximum number of browser windows persisted or restored in a multi-window session snapshot.
pub const MAX_SESSION_WINDOWS: usize = 16;

/// Current JSON schema version for serialized workspace session snapshots.
pub const SESSION_SCHEMA_VERSION: u32 = 1;

/// Current JSON schema version for multi-window session snapshots.
pub const MULTI_WINDOW_SESSION_SCHEMA_VERSION: u32 = 2;

/// Minimum allowed persisted window width in pixels.
pub const MIN_WINDOW_WIDTH: i32 = 320;

/// Maximum allowed persisted window width in pixels.
pub const MAX_WINDOW_WIDTH: i32 = 7680;

/// Minimum allowed persisted window height in pixels.
pub const MIN_WINDOW_HEIGHT: i32 = 240;

/// Maximum allowed persisted window height in pixels.
pub const MAX_WINDOW_HEIGHT: i32 = 4320;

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

/// Serializable snapshot of a single browser window's tabs and optional geometry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowSession {
    pub tabs: Vec<SessionTab>,
    pub active_index: usize,
    #[serde(default)]
    pub width: Option<i32>,
    #[serde(default)]
    pub height: Option<i32>,
}

/// Serializable multi-window browser session snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiWindowSessionSnapshot {
    pub version: u32,
    pub windows: Vec<WindowSession>,
    pub active_window_index: usize,
}

impl MultiWindowSessionSnapshot {
    /// Returns `true` when there are no windows or every window has zero tabs.
    pub fn is_empty(&self) -> bool {
        self.windows.is_empty() || self.windows.iter().all(|window| window.tabs.is_empty())
    }

    /// Returns the total number of tabs across all windows.
    pub fn total_tabs(&self) -> usize {
        self.windows.iter().map(|window| window.tabs.len()).sum()
    }

    /// Returns `true` if the snapshot contains content beyond a single speed-dial-only window.
    pub fn has_meaningful_content(&self) -> bool {
        if self.is_empty() {
            return false;
        }
        self.windows.len() > 1
            || self.windows.iter().any(|window| {
                window.tabs.iter().any(|tab| {
                    tab.url != SPEED_DIAL_URL && tab.url.strip_suffix('/') != Some(SPEED_DIAL_URL)
                })
            })
    }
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
    let (tabs, active_index) = collect_workspace_tabs(workspace);
    let snapshot = SessionSnapshot {
        version: SESSION_SCHEMA_VERSION,
        tabs,
        active_index,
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

    let (tabs, active_index) = sanitize_tabs_and_active(parsed.tabs, parsed.active_index);

    Ok(SessionSnapshot {
        version: parsed.version,
        tabs,
        active_index,
    })
}

/// Serializes multiple browser windows and their optional `(width, height)` dimensions into
/// a v2 JSON [`MultiWindowSessionSnapshot`].
pub fn serialize_multi_window_session(
    windows: &[(&Workspace, Option<(i32, i32)>)],
    active_window_index: usize,
) -> Result<String> {
    let mut serialized_windows = Vec::with_capacity(windows.len().min(MAX_SESSION_WINDOWS));
    let mut remapped_active_window = None;

    for (orig_idx, (workspace, dims)) in windows.iter().enumerate() {
        if serialized_windows.len() >= MAX_SESSION_WINDOWS {
            break;
        }
        let (tabs, active_index) = collect_workspace_tabs(workspace);
        if tabs.is_empty() {
            continue;
        }
        if orig_idx == active_window_index {
            remapped_active_window = Some(serialized_windows.len());
        }
        let (width, height) = match dims {
            Some((w, h)) => (
                clamp_dimension(Some(*w), MIN_WINDOW_WIDTH, MAX_WINDOW_WIDTH),
                clamp_dimension(Some(*h), MIN_WINDOW_HEIGHT, MAX_WINDOW_HEIGHT),
            ),
            None => (None, None),
        };
        serialized_windows.push(WindowSession {
            tabs,
            active_index,
            width,
            height,
        });
    }

    let snapshot = MultiWindowSessionSnapshot {
        version: MULTI_WINDOW_SESSION_SCHEMA_VERSION,
        windows: serialized_windows,
        active_window_index: remapped_active_window.unwrap_or(0),
    };

    serde_json::to_string(&snapshot).map_err(|err| CoreError::InvalidState(err.to_string()))
}

/// Parses and sanitizes either a v2 [`MultiWindowSessionSnapshot`] or a legacy v1
/// [`SessionSnapshot`], upgrading v1 snapshots into a single-window v2 snapshot.
pub fn deserialize_multi_window_session(json: &str) -> Result<MultiWindowSessionSnapshot> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|err| CoreError::InvalidState(err.to_string()))?;

    if value
        .get("windows")
        .is_some_and(serde_json::Value::is_array)
    {
        let parsed: MultiWindowSessionSnapshot = serde_json::from_value(value)
            .map_err(|err| CoreError::InvalidState(err.to_string()))?;

        let mut windows = Vec::with_capacity(parsed.windows.len().min(MAX_SESSION_WINDOWS));
        for window in parsed.windows {
            if windows.len() >= MAX_SESSION_WINDOWS {
                break;
            }
            let (tabs, active_index) = sanitize_tabs_and_active(window.tabs, window.active_index);
            if tabs.is_empty() {
                continue;
            }
            windows.push(WindowSession {
                tabs,
                active_index,
                width: clamp_dimension(window.width, MIN_WINDOW_WIDTH, MAX_WINDOW_WIDTH),
                height: clamp_dimension(window.height, MIN_WINDOW_HEIGHT, MAX_WINDOW_HEIGHT),
            });
        }

        let active_window_index = if windows.is_empty() {
            0
        } else {
            parsed.active_window_index.min(windows.len() - 1)
        };

        return Ok(MultiWindowSessionSnapshot {
            version: parsed.version,
            windows,
            active_window_index,
        });
    }

    let legacy = deserialize_session(json)?;
    let windows = if legacy.tabs.is_empty() {
        Vec::new()
    } else {
        vec![WindowSession {
            tabs: legacy.tabs,
            active_index: legacy.active_index,
            width: None,
            height: None,
        }]
    };

    Ok(MultiWindowSessionSnapshot {
        version: MULTI_WINDOW_SESSION_SCHEMA_VERSION,
        windows,
        active_window_index: 0,
    })
}

fn collect_workspace_tabs(workspace: &Workspace) -> (Vec<SessionTab>, usize) {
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

    (tabs, active_index.unwrap_or(0))
}

fn sanitize_tabs_and_active(
    tabs: Vec<SessionTab>,
    active_index: usize,
) -> (Vec<SessionTab>, usize) {
    let tabs: Vec<SessionTab> = tabs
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
        active_index.min(tabs.len() - 1)
    };

    (tabs, active_index)
}

fn clamp_dimension(value: Option<i32>, min: i32, max: i32) -> Option<i32> {
    value.filter(|&v| v > 0).map(|v| v.clamp(min, max))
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

    #[test]
    fn multi_window_round_trip_remaps_active_window_and_clamps_dimensions() -> TestResult {
        let empty_ws = Workspace {
            id: WorkspaceId(1),
            name: "Empty".to_owned(),
            tabs: vec![make_tab(1, "about:blank", "Blank", false)],
            active_tab: Some(TabId(1)),
        };
        let ws_one = Workspace {
            id: WorkspaceId(2),
            name: "One".to_owned(),
            tabs: vec![
                make_tab(2, "javascript:alert(1)", "Bad", false),
                make_tab(3, "https://docs.rs", "Docs.rs", true),
                make_tab(4, "https://rust-lang.org", "Rust", false),
            ],
            active_tab: Some(TabId(4)),
        };
        let ws_two = Workspace {
            id: WorkspaceId(3),
            name: "Two".to_owned(),
            tabs: vec![make_tab(5, "cavatina://speeddial", "Speed Dial", false)],
            active_tab: Some(TabId(5)),
        };

        let json = serialize_multi_window_session(
            &[
                (&empty_ws, Some((800, 600))),
                (&ws_one, Some((100, 99999))),
                (&ws_two, Some((0, -50))),
            ],
            2,
        )?;
        let snapshot = deserialize_multi_window_session(&json)?;

        assert_eq!(snapshot.version, MULTI_WINDOW_SESSION_SCHEMA_VERSION);
        assert_eq!(snapshot.windows.len(), 2);
        // Original index 2 shifted to 1 after index 0 was dropped.
        assert_eq!(snapshot.active_window_index, 1);
        assert_eq!(snapshot.windows[0].active_index, 1);
        assert_eq!(snapshot.windows[0].width, Some(MIN_WINDOW_WIDTH));
        assert_eq!(snapshot.windows[0].height, Some(MAX_WINDOW_HEIGHT));
        assert_eq!(snapshot.windows[1].width, None);
        assert_eq!(snapshot.windows[1].height, None);
        assert_eq!(snapshot.total_tabs(), 3);
        assert!(!snapshot.is_empty());
        assert!(snapshot.has_meaningful_content());

        // Active window dropped -> falls back to 0.
        let fallback_json =
            serialize_multi_window_session(&[(&empty_ws, None), (&ws_one, None)], 0)?;
        let fallback = deserialize_multi_window_session(&fallback_json)?;
        assert_eq!(fallback.windows.len(), 1);
        assert_eq!(fallback.active_window_index, 0);

        // Out-of-bounds active window -> falls back to 0.
        let oob_json = serialize_multi_window_session(&[(&ws_one, None), (&ws_two, None)], 99)?;
        let oob = deserialize_multi_window_session(&oob_json)?;
        assert_eq!(oob.active_window_index, 0);
        Ok(())
    }

    #[test]
    fn multi_window_upgrades_legacy_v1_snapshots() -> TestResult {
        let v1_json = serde_json::json!({
            "version": 1,
            "tabs": [
                { "url": "javascript:alert(1)", "title": "XSS", "pinned": false },
                { "url": "https://example.com", "title": "  Example\u{202E}  ", "pinned": true }
            ],
            "active_index": 5
        })
        .to_string();

        let upgraded = deserialize_multi_window_session(&v1_json)?;
        assert_eq!(upgraded.version, MULTI_WINDOW_SESSION_SCHEMA_VERSION);
        assert_eq!(upgraded.active_window_index, 0);
        assert_eq!(upgraded.windows.len(), 1);
        assert_eq!(upgraded.windows[0].active_index, 0);
        assert_eq!(upgraded.windows[0].width, None);
        assert_eq!(upgraded.windows[0].height, None);
        assert_eq!(upgraded.windows[0].tabs[0].title, "Example");

        let empty_v1 = serde_json::json!({
            "version": 1,
            "tabs": [
                { "url": "about:blank", "title": "Blank", "pinned": false }
            ],
            "active_index": 0
        })
        .to_string();
        let empty_upgraded = deserialize_multi_window_session(&empty_v1)?;
        assert_eq!(empty_upgraded.version, MULTI_WINDOW_SESSION_SCHEMA_VERSION);
        assert!(empty_upgraded.windows.is_empty());
        assert!(empty_upgraded.is_empty());
        assert_eq!(empty_upgraded.active_window_index, 0);
        Ok(())
    }

    #[test]
    fn multi_window_deserialize_sanitizes_urls_titles_dims_and_caps() -> TestResult {
        let mut raw_windows = Vec::new();
        // Window 0: all unsafe -> dropped
        raw_windows.push(serde_json::json!({
            "tabs": [{ "url": "file:///etc/passwd", "title": "Secrets", "pinned": false }],
            "active_index": 0,
            "width": 1200,
            "height": 800
        }));

        // Windows 1..=20: valid windows with oversized tabs, bad titles, out-of-range dims
        for w in 0..(MAX_SESSION_WINDOWS + 4) {
            let tabs: Vec<_> = (0..(MAX_SESSION_TABS + 5))
                .map(|t| {
                    serde_json::json!({
                        "url": format!("https://{w}-{t}.example.com"),
                        "title": format!("  Win\u{200E} {w}\nTab {t}  "),
                        "pinned": t == 0
                    })
                })
                .collect();
            raw_windows.push(serde_json::json!({
                "tabs": tabs,
                "active_index": MAX_SESSION_TABS + 99,
                "width": if w == 0 { -10 } else { 100 },
                "height": if w == 0 { 0 } else { 9000 }
            }));
        }

        let raw = serde_json::json!({
            "version": 2,
            "windows": raw_windows,
            "active_window_index": 999
        })
        .to_string();

        let restored = deserialize_multi_window_session(&raw)?;
        assert_eq!(restored.windows.len(), MAX_SESSION_WINDOWS);
        assert_eq!(restored.active_window_index, MAX_SESSION_WINDOWS - 1);
        assert_eq!(restored.windows[0].tabs.len(), MAX_SESSION_TABS);
        assert_eq!(restored.windows[0].active_index, MAX_SESSION_TABS - 1);
        assert_eq!(restored.windows[0].tabs[0].title, "Win 0Tab 0");
        assert_eq!(restored.windows[0].width, None);
        assert_eq!(restored.windows[0].height, None);
        assert_eq!(restored.windows[1].width, Some(MIN_WINDOW_WIDTH));
        assert_eq!(restored.windows[1].height, Some(MAX_WINDOW_HEIGHT));

        // Serialize capping check too
        let ws = Workspace {
            id: WorkspaceId(1),
            name: "W".to_owned(),
            tabs: vec![make_tab(1, "https://example.com", "Ex", false)],
            active_tab: Some(TabId(1)),
        };
        let many: Vec<_> = (0..(MAX_SESSION_WINDOWS + 3))
            .map(|_| (&ws, Some((1280, 720))))
            .collect();
        let capped_json = serialize_multi_window_session(&many, MAX_SESSION_WINDOWS + 1)?;
        let capped = deserialize_multi_window_session(&capped_json)?;
        assert_eq!(capped.windows.len(), MAX_SESSION_WINDOWS);
        assert_eq!(capped.active_window_index, 0);
        Ok(())
    }

    #[test]
    fn multi_window_has_meaningful_content_rules() {
        let empty = MultiWindowSessionSnapshot {
            version: MULTI_WINDOW_SESSION_SCHEMA_VERSION,
            windows: Vec::new(),
            active_window_index: 0,
        };
        assert!(empty.is_empty());
        assert_eq!(empty.total_tabs(), 0);
        assert!(!empty.has_meaningful_content());

        let speed_dial_only = MultiWindowSessionSnapshot {
            version: MULTI_WINDOW_SESSION_SCHEMA_VERSION,
            windows: vec![WindowSession {
                tabs: vec![
                    SessionTab {
                        url: "cavatina://speeddial".to_owned(),
                        title: "Speed Dial".to_owned(),
                        pinned: false,
                    },
                    SessionTab {
                        url: "cavatina://speeddial/".to_owned(),
                        title: "Speed Dial".to_owned(),
                        pinned: false,
                    },
                ],
                active_index: 0,
                width: None,
                height: None,
            }],
            active_window_index: 0,
        };
        assert!(!speed_dial_only.is_empty());
        assert_eq!(speed_dial_only.total_tabs(), 2);
        assert!(!speed_dial_only.has_meaningful_content());

        let two_speed_dial_windows = MultiWindowSessionSnapshot {
            version: MULTI_WINDOW_SESSION_SCHEMA_VERSION,
            windows: vec![
                speed_dial_only.windows[0].clone(),
                speed_dial_only.windows[0].clone(),
            ],
            active_window_index: 0,
        };
        assert!(two_speed_dial_windows.has_meaningful_content());

        let single_with_site = MultiWindowSessionSnapshot {
            version: MULTI_WINDOW_SESSION_SCHEMA_VERSION,
            windows: vec![WindowSession {
                tabs: vec![SessionTab {
                    url: "https://example.com".to_owned(),
                    title: "Example".to_owned(),
                    pinned: false,
                }],
                active_index: 0,
                width: Some(1280),
                height: Some(800),
            }],
            active_window_index: 0,
        };
        assert!(single_with_site.has_meaningful_content());
    }
}
