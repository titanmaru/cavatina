pub mod config;
pub mod error;
pub mod omnibox;
pub mod storage;
pub mod workspace;

pub use config::Config;
pub use error::{CoreError, Result};
pub use omnibox::{OmniboxAction, OmniboxInput, OmniboxSuggestion};
pub use storage::{Bookmark, HistoryEntry, SitePrefs, Storage};
pub use workspace::{Tab, TabId, Workspace, WorkspaceId, WorkspaceManager};
