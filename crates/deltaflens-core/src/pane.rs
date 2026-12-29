use std::collections::HashSet;

use eyre::{Result, eyre};

use crate::{Tab, TabContent, TabId};

/// A row of tabs with at most one active tab.
#[derive(Debug, Clone, Default)]
pub struct Pane {
    tabs: Vec<Tab>,
    /// Index into `tabs`. `None` if and only if `tabs` is empty.
    active: Option<usize>,
}

impl Pane {
    #[must_use]
    pub fn tabs(&self) -> &[Tab] {
        &self.tabs
    }

    #[must_use]
    pub fn active_tab(&self) -> Option<&Tab> {
        self.active.map(|index| &self.tabs[index])
    }

    /// Inserts `tab` to the right of the active tab and activates it.
    pub(crate) fn add_tab(&mut self, tab: Tab) {
        let index = self.active.map_or(0, |active| active + 1);
        self.tabs.insert(index, tab);
        self.active = Some(index);
    }

    /// Closes the tab. If it was active, the tab to its right (or left, if there
    /// is none) becomes active.
    ///
    /// # Errors
    ///
    /// Returns an error if the pane has no tab with `id`.
    pub fn close_tab(&mut self, id: TabId) -> Result<()> {
        self.take_tab(id).map(|_| ())
    }

    /// Moves the tab so that it ends up at `index` (or last, if `index` is past
    /// the end). The active tab stays the same tab.
    ///
    /// # Errors
    ///
    /// Returns an error if the pane has no tab with `id`.
    pub fn move_tab(&mut self, id: TabId, index: usize) -> Result<()> {
        let from = self.index_of(id)?;
        let active = self.active.map(|active| self.tabs[active].id());
        let tab = self.tabs.remove(from);
        let to = index.min(self.tabs.len());
        self.tabs.insert(to, tab);
        self.active = active.and_then(|active| self.tabs.iter().position(|tab| tab.id() == active));
        Ok(())
    }

    /// Inserts `tab` at `index` (or last, if `index` is past the end) and
    /// activates it.
    pub(crate) fn insert_tab(&mut self, index: usize, tab: Tab) {
        let index = index.min(self.tabs.len());
        self.tabs.insert(index, tab);
        self.active = Some(index);
    }

    /// Adds `tabs` after the last tab. The active tab stays; if there was none,
    /// the first added tab becomes active.
    pub(crate) fn append_tabs(&mut self, tabs: Vec<Tab>) {
        if self.active.is_none() && !tabs.is_empty() {
            self.active = Some(self.tabs.len());
        }
        self.tabs.extend(tabs);
    }

    /// Removes all tabs and returns them.
    pub(crate) fn take_tabs(&mut self) -> Vec<Tab> {
        self.active = None;
        std::mem::take(&mut self.tabs)
    }

    /// Removes the tab and returns it. The active tab changes as with
    /// [`Self::close_tab`].
    pub(crate) fn take_tab(&mut self, id: TabId) -> Result<Tab> {
        let index = self.index_of(id)?;
        let tab = self.tabs.remove(index);
        self.active = match self.active {
            _ if self.tabs.is_empty() => None,
            Some(active) if index < active => Some(active - 1),
            // The right neighbor has moved into `index`.
            Some(active) if index == active => Some(index.min(self.tabs.len() - 1)),
            active => active,
        };
        Ok(tab)
    }

    /// # Errors
    ///
    /// Returns an error if the pane has no tab with `id`.
    pub fn activate_tab(&mut self, id: TabId) -> Result<()> {
        self.active = Some(self.index_of(id)?);
        Ok(())
    }

    /// Replaces what the tab shows, for example when moving to the next image.
    ///
    /// # Errors
    ///
    /// Returns an error if the pane has no tab with `id`.
    pub fn set_tab_content(&mut self, id: TabId, content: TabContent) -> Result<()> {
        let index = self.index_of(id)?;
        self.tabs[index].set_content(content);
        Ok(())
    }

    /// Activates the next tab, wrapping around at the end. Does nothing if the
    /// pane has no tabs.
    pub fn activate_next_tab(&mut self) {
        if let Some(active) = self.active {
            self.active = Some((active + 1) % self.tabs.len());
        }
    }

    /// Activates the previous tab, wrapping around at the start. Does nothing if
    /// the pane has no tabs.
    pub fn activate_previous_tab(&mut self) {
        if let Some(active) = self.active {
            self.active = Some(active.checked_sub(1).unwrap_or(self.tabs.len() - 1));
        }
    }

    /// Whether two or more tabs in this pane show the same content.
    #[must_use]
    pub fn has_duplicated_tabs(&self) -> bool {
        let mut seen = HashSet::new();
        self.tabs.iter().any(|tab| !seen.insert(tab.content()))
    }

    fn index_of(&self, id: TabId) -> Result<usize> {
        self.tabs
            .iter()
            .position(|tab| tab.id() == id)
            .ok_or_else(|| eyre!("tab {id:?} is not in the pane"))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn tab(id: u64) -> Tab {
        Tab::new(
            TabId(id),
            TabContent::Viewer {
                path: PathBuf::from(format!("{id}.jxl")),
            },
        )
    }

    /// Creates a pane with tabs `0..count`, the last one active.
    fn pane_with_tabs(count: u64) -> Pane {
        let mut pane = Pane::default();
        for id in 0..count {
            pane.add_tab(tab(id));
        }
        pane
    }

    fn tab_ids(pane: &Pane) -> Vec<u64> {
        pane.tabs().iter().map(|tab| tab.id().0).collect()
    }

    fn active_id(pane: &Pane) -> Option<u64> {
        pane.active_tab().map(|tab| tab.id().0)
    }

    #[test]
    fn new_pane_is_empty() {
        let pane = Pane::default();
        assert_eq!(pane.tabs(), []);
        assert_eq!(active_id(&pane), None);
    }

    #[test]
    fn add_tab_inserts_right_of_active_and_activates() {
        let mut pane = pane_with_tabs(3);
        pane.activate_tab(TabId(0)).unwrap();
        pane.add_tab(tab(3));
        assert_eq!(tab_ids(&pane), vec![0, 3, 1, 2]);
        assert_eq!(active_id(&pane), Some(3));
    }

    #[test]
    fn close_active_tab_activates_right_neighbor() {
        let mut pane = pane_with_tabs(3);
        pane.activate_tab(TabId(1)).unwrap();
        pane.close_tab(TabId(1)).unwrap();
        assert_eq!(tab_ids(&pane), vec![0, 2]);
        assert_eq!(active_id(&pane), Some(2));
    }

    #[test]
    fn close_rightmost_active_tab_activates_left_neighbor() {
        let mut pane = pane_with_tabs(3);
        pane.close_tab(TabId(2)).unwrap();
        assert_eq!(tab_ids(&pane), vec![0, 1]);
        assert_eq!(active_id(&pane), Some(1));
    }

    #[test]
    fn close_tab_left_of_active_keeps_active() {
        let mut pane = pane_with_tabs(3);
        pane.close_tab(TabId(0)).unwrap();
        assert_eq!(tab_ids(&pane), vec![1, 2]);
        assert_eq!(active_id(&pane), Some(2));
    }

    #[test]
    fn close_tab_right_of_active_keeps_active() {
        let mut pane = pane_with_tabs(3);
        pane.activate_tab(TabId(0)).unwrap();
        pane.close_tab(TabId(2)).unwrap();
        assert_eq!(tab_ids(&pane), vec![0, 1]);
        assert_eq!(active_id(&pane), Some(0));
    }

    #[test]
    fn close_last_tab_leaves_pane_empty() {
        let mut pane = pane_with_tabs(1);
        pane.close_tab(TabId(0)).unwrap();
        assert_eq!(pane.tabs(), []);
        assert_eq!(active_id(&pane), None);
    }

    #[test]
    fn move_tab_to_the_start() {
        let mut pane = pane_with_tabs(3);
        pane.move_tab(TabId(2), 0).unwrap();
        assert_eq!(tab_ids(&pane), vec![2, 0, 1]);
        assert_eq!(active_id(&pane), Some(2));
    }

    #[test]
    fn move_tab_to_the_end() {
        let mut pane = pane_with_tabs(3);
        pane.move_tab(TabId(0), 2).unwrap();
        assert_eq!(tab_ids(&pane), vec![1, 2, 0]);
        pane.move_tab(TabId(1), 99).unwrap();
        assert_eq!(tab_ids(&pane), vec![2, 0, 1]);
    }

    #[test]
    fn move_tab_keeps_the_active_tab() {
        let mut pane = pane_with_tabs(3);
        pane.activate_tab(TabId(1)).unwrap();
        pane.move_tab(TabId(0), 2).unwrap();
        assert_eq!(tab_ids(&pane), vec![1, 2, 0]);
        assert_eq!(active_id(&pane), Some(1));
        pane.move_tab(TabId(1), 1).unwrap();
        assert_eq!(tab_ids(&pane), vec![2, 1, 0]);
        assert_eq!(active_id(&pane), Some(1));
    }

    #[test]
    fn move_tab_to_the_same_place_changes_nothing() {
        let mut pane = pane_with_tabs(3);
        pane.move_tab(TabId(1), 1).unwrap();
        assert_eq!(tab_ids(&pane), vec![0, 1, 2]);
        assert_eq!(active_id(&pane), Some(2));
    }

    #[test]
    fn move_missing_tab_fails_without_change() {
        let mut pane = pane_with_tabs(2);
        assert!(pane.move_tab(TabId(9), 0).is_err());
        assert_eq!(tab_ids(&pane), vec![0, 1]);
    }

    #[test]
    fn insert_tab_activates_it() {
        let mut pane = pane_with_tabs(2);
        pane.insert_tab(0, tab(5));
        assert_eq!(tab_ids(&pane), vec![5, 0, 1]);
        assert_eq!(active_id(&pane), Some(5));
        pane.insert_tab(99, tab(6));
        assert_eq!(tab_ids(&pane), vec![5, 0, 1, 6]);
        assert_eq!(active_id(&pane), Some(6));
    }

    #[test]
    fn append_tabs_keeps_the_active_tab() {
        let mut pane = pane_with_tabs(2);
        pane.activate_tab(TabId(0)).unwrap();
        pane.append_tabs(vec![tab(5), tab(6)]);
        assert_eq!(tab_ids(&pane), vec![0, 1, 5, 6]);
        assert_eq!(active_id(&pane), Some(0));
    }

    #[test]
    fn append_tabs_to_empty_pane_activates_the_first() {
        let mut pane = Pane::default();
        pane.append_tabs(vec![tab(5), tab(6)]);
        assert_eq!(active_id(&pane), Some(5));
        pane.append_tabs(Vec::new());
        assert_eq!(active_id(&pane), Some(5));
    }

    #[test]
    fn take_tabs_empties_the_pane() {
        let mut pane = pane_with_tabs(2);
        let tabs = pane.take_tabs();
        assert_eq!(tabs, vec![tab(0), tab(1)]);
        assert_eq!(pane.tabs(), []);
        assert_eq!(active_id(&pane), None);
    }

    #[test]
    fn close_tab_in_empty_pane_fails() {
        let mut pane = Pane::default();
        assert!(pane.close_tab(TabId(0)).is_err());
    }

    #[test]
    fn close_missing_tab_fails_without_change() {
        let mut pane = pane_with_tabs(2);
        assert!(pane.close_tab(TabId(9)).is_err());
        assert_eq!(tab_ids(&pane), vec![0, 1]);
        assert_eq!(active_id(&pane), Some(1));
    }

    #[test]
    fn activate_missing_tab_fails_without_change() {
        let mut pane = pane_with_tabs(2);
        assert!(pane.activate_tab(TabId(9)).is_err());
        assert_eq!(active_id(&pane), Some(1));
    }

    #[test]
    fn set_tab_content_replaces_only_that_tab() {
        let mut pane = pane_with_tabs(2);
        let content = TabContent::Viewer {
            path: PathBuf::from("new.jxl"),
        };
        pane.set_tab_content(TabId(0), content.clone()).unwrap();
        assert_eq!(pane.tabs()[0].content(), &content);
        assert_eq!(pane.tabs()[1].content(), tab(1).content());
        assert_eq!(tab_ids(&pane), vec![0, 1]);
        assert_eq!(active_id(&pane), Some(1));
    }

    #[test]
    fn set_content_of_missing_tab_fails() {
        let mut pane = pane_with_tabs(1);
        let content = TabContent::Viewer {
            path: PathBuf::from("new.jxl"),
        };
        assert!(pane.set_tab_content(TabId(9), content).is_err());
        assert_eq!(pane.tabs()[0], tab(0));
    }

    #[test]
    fn activate_next_tab_wraps_around() {
        let mut pane = pane_with_tabs(3);
        pane.activate_tab(TabId(1)).unwrap();
        pane.activate_next_tab();
        assert_eq!(active_id(&pane), Some(2));
        pane.activate_next_tab();
        assert_eq!(active_id(&pane), Some(0));
    }

    #[test]
    fn activate_previous_tab_wraps_around() {
        let mut pane = pane_with_tabs(3);
        pane.activate_tab(TabId(1)).unwrap();
        pane.activate_previous_tab();
        assert_eq!(active_id(&pane), Some(0));
        pane.activate_previous_tab();
        assert_eq!(active_id(&pane), Some(2));
    }

    #[test]
    fn activate_next_and_previous_in_empty_pane_do_nothing() {
        let mut pane = Pane::default();
        pane.activate_next_tab();
        pane.activate_previous_tab();
        assert_eq!(active_id(&pane), None);
    }

    #[test]
    fn has_duplicated_tabs_detects_matching_content() {
        let mut pane = Pane::default();
        assert!(!pane.has_duplicated_tabs());

        pane.add_tab(Tab::new(
            TabId(0),
            TabContent::Viewer {
                path: PathBuf::from("a.jxl"),
            },
        ));
        pane.add_tab(Tab::new(
            TabId(1),
            TabContent::Explorer {
                dir: PathBuf::from("a.jxl"),
            },
        ));
        pane.add_tab(Tab::new(TabId(2), TabContent::Settings));
        assert!(!pane.has_duplicated_tabs());

        pane.add_tab(Tab::new(
            TabId(3),
            TabContent::Viewer {
                path: PathBuf::from("a.jxl"),
            },
        ));
        assert!(pane.has_duplicated_tabs());

        pane.close_tab(TabId(3)).unwrap();
        assert!(!pane.has_duplicated_tabs());

        pane.add_tab(Tab::new(
            TabId(4),
            TabContent::Explorer {
                dir: PathBuf::from("a.jxl"),
            },
        ));
        assert!(pane.has_duplicated_tabs());
    }
}
