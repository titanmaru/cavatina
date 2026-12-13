use serde::{Deserialize, Serialize};

use crate::{CoreError, Result};

const MAX_CLOSED_TABS: usize = 50;

static FALLBACK_WORKSPACE: Workspace = Workspace {
    id: WorkspaceId(0),
    name: String::new(),
    tabs: Vec::new(),
    active_tab: None,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TabId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WorkspaceId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tab {
    pub id: TabId,
    pub url: String,
    pub title: String,
    pub pinned: bool,
    pub hibernated: bool,
    pub audible: bool,
    pub last_active_epoch_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: WorkspaceId,
    pub name: String,
    pub tabs: Vec<Tab>,
    pub active_tab: Option<TabId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceManager {
    workspaces: Vec<Workspace>,
    active_workspace: WorkspaceId,
    next_workspace_id: u64,
    next_tab_id: u64,
    closed_tabs: Vec<Tab>,
}

impl Default for WorkspaceManager {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkspaceManager {
    /// Creates a `WorkspaceManager` initialized with a single `"Main"` workspace.
    pub fn new() -> Self {
        let main_id = WorkspaceId(1);
        Self {
            workspaces: vec![Workspace {
                id: main_id,
                name: "Main".to_owned(),
                tabs: Vec::new(),
                active_tab: None,
            }],
            active_workspace: main_id,
            next_workspace_id: 2,
            next_tab_id: 1,
            closed_tabs: Vec::new(),
        }
    }

    /// Creates a new workspace with the given name and returns its `WorkspaceId`.
    pub fn create_workspace(&mut self, name: impl Into<String>) -> WorkspaceId {
        let id = WorkspaceId(self.next_workspace_id);
        self.next_workspace_id += 1;
        self.workspaces.push(Workspace {
            id,
            name: name.into(),
            tabs: Vec::new(),
            active_tab: None,
        });
        id
    }

    /// Switches the active workspace to `id`.
    pub fn switch_workspace(&mut self, id: WorkspaceId) -> Result<()> {
        if self.workspaces.iter().any(|ws| ws.id == id) {
            self.active_workspace = id;
            Ok(())
        } else {
            Err(CoreError::NotFound(format!("workspace {}", id.0)))
        }
    }

    /// Returns a slice of all workspaces.
    pub fn workspaces(&self) -> &[Workspace] {
        &self.workspaces
    }

    /// Returns a reference to the active workspace without panicking.
    pub fn active_workspace(&self) -> &Workspace {
        self.workspaces
            .iter()
            .find(|ws| ws.id == self.active_workspace)
            .or_else(|| self.workspaces.first())
            .unwrap_or(&FALLBACK_WORKSPACE)
    }

    /// Returns a mutable reference to the active workspace, restoring a `"Main"`
    /// workspace if the list was somehow empty (e.g., from malformed deserialization).
    pub fn active_workspace_mut(&mut self) -> &mut Workspace {
        if self.workspaces.is_empty() {
            let ws_id = WorkspaceId(self.next_workspace_id.max(1));
            self.next_workspace_id = ws_id.0 + 1;
            self.workspaces.push(Workspace {
                id: ws_id,
                name: "Main".to_owned(),
                tabs: Vec::new(),
                active_tab: None,
            });
            self.active_workspace = ws_id;
        }
        let target_id = self.active_workspace;
        let idx = self
            .workspaces
            .iter()
            .position(|ws| ws.id == target_id)
            .unwrap_or(0);
        &mut self.workspaces[idx]
    }

    /// Opens a new tab in the active workspace and marks it as active.
    pub fn open_tab(
        &mut self,
        url: impl Into<String>,
        title: impl Into<String>,
        now_secs: u64,
    ) -> TabId {
        let id = TabId(self.next_tab_id);
        self.next_tab_id += 1;

        let tab = Tab {
            id,
            url: url.into(),
            title: title.into(),
            pinned: false,
            hibernated: false,
            audible: false,
            last_active_epoch_secs: now_secs,
        };

        let ws = self.active_workspace_mut();
        ws.tabs.push(tab);
        ws.active_tab = Some(id);
        id
    }

    /// Activates `tab_id` in the active workspace, waking it from hibernation
    /// and refreshing `last_active_epoch_secs`.
    pub fn activate_tab(&mut self, tab_id: TabId, now_secs: u64) -> Result<()> {
        let ws = self.active_workspace_mut();
        let tab = ws
            .tabs
            .iter_mut()
            .find(|t| t.id == tab_id)
            .ok_or_else(|| CoreError::NotFound(format!("tab {}", tab_id.0)))?;

        tab.hibernated = false;
        tab.last_active_epoch_secs = now_secs;
        ws.active_tab = Some(tab_id);
        Ok(())
    }

    /// Closes `tab_id` in the active workspace, pushes it onto `closed_tabs`
    /// (capped at 50 entries), and selects an adjacent active tab if needed.
    pub fn close_tab(&mut self, tab_id: TabId) -> Result<Tab> {
        let ws = self.active_workspace_mut();
        let idx = ws
            .tabs
            .iter()
            .position(|t| t.id == tab_id)
            .ok_or_else(|| CoreError::NotFound(format!("tab {}", tab_id.0)))?;

        let removed = ws.tabs.remove(idx);
        if ws.active_tab == Some(tab_id) {
            ws.active_tab = if ws.tabs.is_empty() {
                None
            } else {
                let next_idx = idx.min(ws.tabs.len() - 1);
                Some(ws.tabs[next_idx].id)
            };
        }

        if self.closed_tabs.len() >= MAX_CLOSED_TABS {
            self.closed_tabs.remove(0);
        }
        self.closed_tabs.push(removed.clone());
        Ok(removed)
    }

    /// Reopens the most recently closed tab in the active workspace with a fresh `TabId`
    /// and `hibernated = false`.
    pub fn reopen_last_closed(&mut self, now_secs: u64) -> Option<TabId> {
        let mut tab = self.closed_tabs.pop()?;
        let id = TabId(self.next_tab_id);
        self.next_tab_id += 1;

        tab.id = id;
        tab.hibernated = false;
        tab.last_active_epoch_secs = now_secs;

        let ws = self.active_workspace_mut();
        ws.tabs.push(tab);
        ws.tabs.sort_by_key(|t| !t.pinned);
        ws.active_tab = Some(id);
        Some(id)
    }

    /// Updates `url` and/or `title` for `tab_id`.
    pub fn update_tab(
        &mut self,
        tab_id: TabId,
        url: Option<String>,
        title: Option<String>,
    ) -> Result<()> {
        let tab = self
            .find_tab_mut(tab_id)
            .ok_or_else(|| CoreError::NotFound(format!("tab {}", tab_id.0)))?;
        if let Some(new_url) = url {
            tab.url = new_url;
        }
        if let Some(new_title) = title {
            tab.title = new_title;
        }
        Ok(())
    }

    /// Toggles `pinned` on `tab_id` and reorders workspace tabs so pinned tabs
    /// appear before unpinned tabs.
    pub fn toggle_pin(&mut self, tab_id: TabId) -> Result<bool> {
        for ws in &mut self.workspaces {
            if let Some(tab) = ws.tabs.iter_mut().find(|t| t.id == tab_id) {
                tab.pinned = !tab.pinned;
                let new_state = tab.pinned;
                ws.tabs.sort_by_key(|t| !t.pinned);
                return Ok(new_state);
            }
        }
        Err(CoreError::NotFound(format!("tab {}", tab_id.0)))
    }

    /// Sets the `audible` flag on `tab_id`.
    pub fn set_audible(&mut self, tab_id: TabId, audible: bool) -> Result<()> {
        let tab = self
            .find_tab_mut(tab_id)
            .ok_or_else(|| CoreError::NotFound(format!("tab {}", tab_id.0)))?;
        tab.audible = audible;
        Ok(())
    }

    /// Hibernates idle non-active, unpinned, non-audible tabs across all workspaces
    /// whose idle time meets or exceeds `timeout_secs`.
    pub fn hibernate_idle_tabs(&mut self, now_secs: u64, timeout_secs: u64) -> Vec<TabId> {
        let mut newly_hibernated = Vec::new();
        for ws in &mut self.workspaces {
            let active_id = ws.active_tab;
            for tab in &mut ws.tabs {
                let is_active = active_id == Some(tab.id);
                let idle_secs = now_secs.saturating_sub(tab.last_active_epoch_secs);
                if !tab.hibernated
                    && !tab.pinned
                    && !tab.audible
                    && !is_active
                    && idle_secs >= timeout_secs
                {
                    tab.hibernated = true;
                    newly_hibernated.push(tab.id);
                }
            }
        }
        newly_hibernated
    }

    fn find_tab_mut(&mut self, tab_id: TabId) -> Option<&mut Tab> {
        self.workspaces
            .iter_mut()
            .flat_map(|ws| ws.tabs.iter_mut())
            .find(|t| t.id == tab_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn workspaces_start_with_main_and_switch() -> TestResult {
        let mut mgr = WorkspaceManager::default();
        assert_eq!(mgr.workspaces().len(), 1);
        assert_eq!(mgr.active_workspace().name, "Main");
        let main_id = mgr.active_workspace().id;

        let work_id = mgr.create_workspace("Work");
        assert_eq!(mgr.workspaces().len(), 2);
        assert_eq!(mgr.active_workspace().id, main_id);

        mgr.switch_workspace(work_id)?;
        assert_eq!(mgr.active_workspace().id, work_id);
        assert_eq!(mgr.active_workspace().name, "Work");

        let missing = mgr.switch_workspace(WorkspaceId(999));
        assert!(matches!(missing, Err(CoreError::NotFound(_))));
        Ok(())
    }

    #[test]
    fn open_close_neighbor_selection_and_reopen_stack() -> TestResult {
        let mut mgr = WorkspaceManager::new();
        let t1 = mgr.open_tab("https://one.example", "One", 10);
        let t2 = mgr.open_tab("https://two.example", "Two", 20);
        let t3 = mgr.open_tab("https://three.example", "Three", 30);
        assert_eq!(mgr.active_workspace().active_tab, Some(t3));

        // Activate middle tab, then close it -> selects right neighbor (t3).
        mgr.activate_tab(t2, 40)?;
        let closed_t2 = mgr.close_tab(t2)?;
        assert_eq!(closed_t2.id, t2);
        assert_eq!(mgr.active_workspace().active_tab, Some(t3));

        // Close rightmost tab (t3) -> selects left neighbor (t1).
        mgr.close_tab(t3)?;
        assert_eq!(mgr.active_workspace().active_tab, Some(t1));

        // Close last remaining tab -> active_tab becomes None.
        mgr.close_tab(t1)?;
        assert_eq!(mgr.active_workspace().active_tab, None);
        assert!(mgr.active_workspace().tabs.is_empty());

        // Reopen restores LIFO order with fresh TabId.
        let reopened_t1 = mgr.reopen_last_closed(50).ok_or("expected closed tab")?;
        assert_ne!(reopened_t1, t1);
        assert_eq!(mgr.active_workspace().active_tab, Some(reopened_t1));
        assert_eq!(mgr.active_workspace().tabs[0].url, "https://one.example");

        let reopened_t3 = mgr.reopen_last_closed(60).ok_or("expected closed tab")?;
        assert_eq!(mgr.active_workspace().tabs[1].url, "https://three.example");
        assert_eq!(mgr.active_workspace().active_tab, Some(reopened_t3));

        // Verify stack cap of 50 entries.
        for i in 0..55 {
            let id = mgr.open_tab(format!("https://{i}.example"), format!("T{i}"), 100);
            mgr.close_tab(id)?;
        }
        let mut reopened_count = 0;
        while mgr.reopen_last_closed(200).is_some() {
            reopened_count += 1;
        }
        assert_eq!(reopened_count, 50);
        Ok(())
    }

    #[test]
    fn pinning_sorts_pinned_tabs_before_unpinned() -> TestResult {
        let mut mgr = WorkspaceManager::new();
        let t1 = mgr.open_tab("https://a.example", "A", 1);
        let t2 = mgr.open_tab("https://b.example", "B", 2);
        let t3 = mgr.open_tab("https://c.example", "C", 3);

        assert!(mgr.toggle_pin(t3)?);
        let ids: Vec<TabId> = mgr.active_workspace().tabs.iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![t3, t1, t2]);

        assert!(mgr.toggle_pin(t2)?);
        let ids: Vec<TabId> = mgr.active_workspace().tabs.iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![t3, t2, t1]);

        assert!(!mgr.toggle_pin(t3)?);
        let ids: Vec<TabId> = mgr.active_workspace().tabs.iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![t2, t3, t1]);

        mgr.update_tab(
            t1,
            Some("https://a2.example".to_owned()),
            Some("A2".to_owned()),
        )?;
        let updated = mgr
            .active_workspace()
            .tabs
            .iter()
            .find(|t| t.id == t1)
            .ok_or("missing tab t1")?;
        assert_eq!(updated.url, "https://a2.example");
        assert_eq!(updated.title, "A2");
        Ok(())
    }

    #[test]
    fn hibernation_skips_active_pinned_audible_and_wakes_on_activate() -> TestResult {
        let mut mgr = WorkspaceManager::new();
        let idle_tab = mgr.open_tab("https://idle.example", "Idle", 100);
        let pinned_tab = mgr.open_tab("https://pinned.example", "Pinned", 100);
        let audible_tab = mgr.open_tab("https://audio.example", "Audio", 100);
        let active_tab = mgr.open_tab("https://active.example", "Active", 100);

        mgr.toggle_pin(pinned_tab)?;
        mgr.set_audible(audible_tab, true)?;

        // Also verify hibernation across inactive workspaces.
        let second_ws = mgr.create_workspace("Background");
        mgr.switch_workspace(second_ws)?;
        let bg_idle = mgr.open_tab("https://bg-idle.example", "BG Idle", 100);
        let bg_active = mgr.open_tab("https://bg-active.example", "BG Active", 100);
        mgr.switch_workspace(WorkspaceId(1))?;

        // Not enough time elapsed yet.
        assert!(mgr.hibernate_idle_tabs(150, 60).is_empty());

        // Enough time elapsed -> only idle_tab and bg_idle hibernate.
        let hibernated = mgr.hibernate_idle_tabs(200, 60);
        assert_eq!(hibernated, vec![idle_tab, bg_idle]);

        // Second pass does not re-report already hibernated tabs.
        assert!(mgr.hibernate_idle_tabs(300, 60).is_empty());

        // Check active/pinned/audible remained awake.
        for tab in &mgr.active_workspace().tabs {
            if tab.id == idle_tab {
                assert!(tab.hibernated);
            } else {
                assert!(!tab.hibernated);
                assert!(
                    matches!(tab.id, x if x == pinned_tab || x == audible_tab || x == active_tab)
                );
            }
        }
        let bg_ws = mgr
            .workspaces()
            .iter()
            .find(|w| w.id == second_ws)
            .ok_or("missing background workspace")?;
        assert!(bg_ws.tabs.iter().any(|t| t.id == bg_idle && t.hibernated));
        assert!(
            bg_ws
                .tabs
                .iter()
                .any(|t| t.id == bg_active && !t.hibernated)
        );

        // Activating a hibernated tab wakes it and updates timestamp.
        mgr.activate_tab(idle_tab, 500)?;
        let woken = mgr
            .active_workspace()
            .tabs
            .iter()
            .find(|t| t.id == idle_tab)
            .ok_or("missing woken tab")?;
        assert!(!woken.hibernated);
        assert_eq!(woken.last_active_epoch_secs, 500);
        assert_eq!(mgr.active_workspace().active_tab, Some(idle_tab));
        Ok(())
    }
}
