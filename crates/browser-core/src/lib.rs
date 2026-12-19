pub mod adblock;
pub mod config;
pub mod error;
pub mod omnibox;
pub mod redact;
pub mod session;
pub mod storage;
pub mod workspace;

pub use adblock::{
    DEFAULT_FILTER_LIST_URLS, MAX_ADBLOCK_SHARDS, MAX_RULES_PER_WEBKIT_SHARD,
    compile_rules_to_webkit_shards, load_or_build_webkit_shards, refresh_filter_lists,
};
pub use config::Config;
pub use error::{CoreError, Result};
pub use omnibox::{
    OmniboxAction, OmniboxInput, OmniboxSuggestion, SuggestionSource, rank_suggestions,
};
pub use redact::{redact_error_for_log, redact_host_for_log, redact_uri_for_log};
pub use session::{
    MAX_SESSION_TABS, MultiWindowSessionSnapshot, SESSION_SCHEMA_VERSION, SessionSnapshot,
    SessionTab, WindowSession, deserialize_multi_window_session, deserialize_session,
    is_restorable_session_url, serialize_multi_window_session, serialize_session,
};
pub use storage::{
    Bookmark, HistoryEntry, SitePrefs, StartupSessionState, Storage, normalize_adblock_host,
};
pub use workspace::{Tab, TabId, Workspace, WorkspaceId, WorkspaceManager};
