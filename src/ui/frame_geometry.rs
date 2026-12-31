//! Render-owned frame geometry and hit-test interface.
//!
//! Every render pass constructs a fresh [`FrameGeometry`] from scratch. The
//! interactive client commits its frame onto `App::active_frame`; passive
//! client projections consume their own [`FrameGeometry`] into a
//! [`ClientProjection`] and drop it without touching `App`.
//!
//! This eliminates manual save/restore choreography across ~105 hit-test fields
//! and makes passive-client geometry leakage impossible by construction.

use std::collections::HashMap;
use std::path::PathBuf;

use ratatui::layout::Rect;

use crate::app::{
    AgentMenuItem, DiffMenuItem, FileMenuItem, MoveTarget, OrchHit, OrchMenuItem, PaneMenuItem,
    PickerHit, PopupId, RenderedHyperlink, SessionMenuItem, SettingsTab, Side, SwitcherScope,
    SwitcherTarget, TabMenuItem, TabMenuTarget, WsMenuItem,
};
use crate::bar::{BarHit, OverflowHit};
use crate::diff::{DiffKey, DiffSide, FilesMode};
use crate::git::Section;
use crate::ids::PaneId;
use crate::mission::MissionScope;
use crate::search::SearchScope;
use crate::ui::ClientProjection;

/// Complete hit-test and viewport geometry produced by one render pass.
#[derive(Default)]
pub struct FrameGeometry {
    // ── Viewport / layout geometry ──
    pub compact: bool,
    pub main_area: Rect,
    pub pane_area: Rect,
    pub left_seam: Option<Rect>,
    pub right_seam: Option<Rect>,
    pub dock_dividers: Vec<(Side, usize, u16)>,
    pub commander_area: Option<Rect>,
    pub client_shell_dock_rect: Option<Rect>,
    pub last_cursor: Option<(u16, u16)>,

    // ── Panes & tabs ──
    pub pane_rects: Vec<(PaneId, Rect)>,
    pub pane_content_rects: Vec<(PaneId, Rect)>,
    pub(crate) rendered_hyperlinks: Vec<RenderedHyperlink>,
    pub pane_title_rects: Vec<(PaneId, Rect)>,
    pub pane_close_rect: Option<Rect>,
    pub pane_zoom_rect: Option<Rect>,
    pub tab_rects: Vec<(usize, Rect)>,
    pub tab_close_rects: Vec<(usize, Rect)>,
    pub tab_prev_rect: Option<Rect>,
    pub tab_next_rect: Option<Rect>,

    // ── Sidebar chrome & docks ──
    pub settings_icon_rect: Option<Rect>,
    pub sidebar_toggle_rect: Option<Rect>,
    pub right_sidebar_toggle_rect: Option<Rect>,
    pub version_rect: Option<Rect>,

    pub workspaces_area: Rect,
    pub ws_rects: Vec<(usize, Rect)>,
    pub(crate) workspace_hit_ids: HashMap<usize, String>,
    pub new_ws_rect: Option<Rect>,
    pub workspace_clear_rect: Option<Rect>,
    pub workspace_clear_is_search: bool,

    pub agents_area: Rect,
    pub agents_filter_rects: Vec<(bool, Rect)>,
    pub agents_elsewhere_rect: Option<(PaneId, Rect)>,
    pub agent_rects: Vec<(PaneId, Rect)>,
    pub automation_rects: Vec<(String, Rect)>,
    pub session_rects: Vec<(usize, Rect)>,
    pub(crate) session_hit_ids: HashMap<usize, String>,
    pub agent_clear_rect: Option<Rect>,
    pub agent_clear_is_search: bool,

    pub files_area: Rect,
    pub file_tree_rects: Vec<(usize, Rect)>,
    pub(crate) file_hit_paths: HashMap<usize, PathBuf>,
    pub files_mode_rects: Vec<(FilesMode, Rect)>,
    pub file_search_clear_rect: Option<Rect>,
    pub file_filter_clear_rect: Option<Rect>,
    pub file_clear_is_search: bool,

    pub diff_row_rects: Vec<(usize, Rect)>,
    pub(crate) diff_hit_keys: HashMap<usize, DiffKey>,
    pub diff_clear_rect: Option<Rect>,
    pub diff_clear_is_search: bool,
    pub diff_source_rects: Vec<(PaneId, usize, DiffSide, Rect)>,
    pub diff_note_rects: Vec<(PaneId, String, Rect)>,
    pub preview_link_rects: Vec<(PaneId, String, Rect)>,
    pub module_dock_rects: Vec<(String, usize, Rect)>,

    // ── Bar hit geometry ──
    pub bar_hits: Vec<BarHit>,
    pub bar_overflow_hits: Vec<OverflowHit>,
    pub bar_overflow_rect: Option<Rect>,
    pub bar_generation: u64,

    // ── Dashboards ──
    pub git_section_rects: Vec<(Section, Rect)>,
    pub orch_area: Rect,
    pub orch_hits: Vec<(OrchHit, Rect)>,
    pub mission_area: Rect,
    pub mission_scope_rects: Vec<(MissionScope, Rect)>,
    pub mission_automation_rects: Vec<(String, Rect)>,
    pub mission_row_rects: Vec<(usize, Rect)>,
    pub mission_refresh_rect: Option<Rect>,

    // ── Overlays, modals, pickers, switcher, sessions ──
    pub picker_rects: Vec<(PickerHit, Rect)>,
    pub worktree_open_rects: Vec<(PickerHit, Rect)>,
    pub worktree_prompt_rect: Option<Rect>,
    pub modal_commit_rect: Option<Rect>,
    pub modal_cancel_rect: Option<Rect>,

    pub settings_modal_rect: Option<Rect>,
    pub settings_close_rect: Option<Rect>,
    pub settings_tab_rects: Vec<(SettingsTab, Rect)>,
    pub settings_ctl_rects: Vec<(usize, Rect)>,
    pub settings_theme_remove_rects: Vec<(String, Rect)>,
    pub settings_arrow_rects: Vec<(usize, i32, Rect)>,

    pub help_scroll_max: u16,

    pub changelog_modal_rect: Option<Rect>,
    pub changelog_close_rect: Option<Rect>,
    pub changelog_check_rect: Option<Rect>,
    pub changelog_link_rects: Vec<(Rect, String)>,
    pub changelog_copy_rects: Vec<(Rect, String)>,

    pub switcher_rects: Vec<(SwitcherTarget, Rect)>,
    pub switcher_scope_rects: Vec<(SwitcherScope, Rect)>,
    pub switcher_button_rect: Option<Rect>,
    pub mobile_pane_prev_rect: Option<Rect>,
    pub mobile_pane_next_rect: Option<Rect>,
    pub switcher_close_rect: Option<Rect>,

    pub named_session_slot_rect: Option<Rect>,
    pub named_session_button_rect: Option<Rect>,
    pub named_session_menu_rect: Option<Rect>,
    pub named_session_close_rect: Option<Rect>,
    pub named_session_row_rects: Vec<(usize, Rect)>,

    pub search_rects: Vec<(usize, Rect)>,
    pub search_scope_rects: Vec<(SearchScope, Rect)>,

    // ── Context-menu popup frames & item hitboxes ──
    pub menu_frames: Vec<(PopupId, Rect, usize)>,
    pub ws_menu_items: Vec<(WsMenuItem, Rect)>,
    pub ws_menu_quick_rects: Vec<(WsMenuItem, Rect)>,
    pub tab_menu_items: Vec<(TabMenuItem, Rect)>,
    pub tab_menu_swap_rects: Vec<(TabMenuTarget, Rect)>,
    pub pane_menu_items: Vec<(PaneMenuItem, Rect)>,
    pub pane_menu_tab_rects: Vec<(MoveTarget, Rect)>,
    pub agent_menu_items: Vec<(AgentMenuItem, Rect)>,
    pub session_menu_items: Vec<(SessionMenuItem, Rect)>,
    pub file_menu_items: Vec<(FileMenuItem, Rect)>,
    pub diff_menu_items: Vec<(DiffMenuItem, Rect)>,
    pub orch_menu_items: Vec<(OrchMenuItem, Rect)>,
    pub dock_menu_rects: Vec<Rect>,
}

impl FrameGeometry {
    /// Whether cell `(col, row)` lies inside `rect`.
    #[inline]
    pub fn rect_contains(rect: Rect, col: u16, row: u16) -> bool {
        col >= rect.x && col < rect.right() && row >= rect.y && row < rect.bottom()
    }

    pub fn pane_at(&self, col: u16, row: u16) -> Option<PaneId> {
        self.pane_rects
            .iter()
            .find(|(_, rect)| Self::rect_contains(*rect, col, row))
            .map(|(id, _)| *id)
    }

    pub fn pane_rect(&self, pane: PaneId) -> Option<Rect> {
        self.pane_rects
            .iter()
            .find(|(id, _)| *id == pane)
            .map(|(_, rect)| *rect)
    }

    pub fn pane_content(&self, pane: PaneId) -> Option<Rect> {
        self.pane_content_rects
            .iter()
            .find(|(id, _)| *id == pane)
            .map(|(_, rect)| *rect)
    }

    pub fn pane_content_at(&self, col: u16, row: u16) -> Option<(PaneId, Rect)> {
        self.pane_content_rects
            .iter()
            .find(|(_, rect)| Self::rect_contains(*rect, col, row))
            .copied()
    }

    pub fn pane_title_at(&self, col: u16, row: u16) -> Option<PaneId> {
        self.pane_title_rects
            .iter()
            .find(|(_, rect)| Self::rect_contains(*rect, col, row))
            .map(|(id, _)| *id)
    }

    pub fn tab_at(&self, col: u16, row: u16) -> Option<usize> {
        self.tab_rects
            .iter()
            .find(|(_, rect)| Self::rect_contains(*rect, col, row))
            .map(|(index, _)| *index)
    }

    pub fn tab_close_at(&self, col: u16, row: u16) -> Option<usize> {
        self.tab_close_rects
            .iter()
            .find(|(_, rect)| Self::rect_contains(*rect, col, row))
            .map(|(index, _)| *index)
    }

    pub fn workspace_at(&self, col: u16, row: u16) -> Option<usize> {
        self.ws_rects
            .iter()
            .find(|(_, rect)| Self::rect_contains(*rect, col, row))
            .map(|(index, _)| *index)
    }

    pub fn agent_at(&self, col: u16, row: u16) -> Option<PaneId> {
        self.agent_rects
            .iter()
            .find(|(_, rect)| Self::rect_contains(*rect, col, row))
            .map(|(id, _)| *id)
    }

    pub fn automation_at(&self, col: u16, row: u16) -> Option<&str> {
        self.automation_rects
            .iter()
            .find(|(_, rect)| Self::rect_contains(*rect, col, row))
            .map(|(id, _)| id.as_str())
    }

    pub fn session_at(&self, col: u16, row: u16) -> Option<usize> {
        self.session_rects
            .iter()
            .find(|(_, rect)| Self::rect_contains(*rect, col, row))
            .map(|(index, _)| *index)
    }

    pub fn file_row_at(&self, col: u16, row: u16) -> Option<usize> {
        self.file_tree_rects
            .iter()
            .find(|(_, rect)| Self::rect_contains(*rect, col, row))
            .map(|(index, _)| *index)
    }

    pub fn files_mode_at(&self, col: u16, row: u16) -> Option<FilesMode> {
        self.files_mode_rects
            .iter()
            .find(|(_, rect)| Self::rect_contains(*rect, col, row))
            .map(|(mode, _)| *mode)
    }

    pub fn diff_row_at(&self, col: u16, row: u16) -> Option<usize> {
        self.diff_row_rects
            .iter()
            .find(|(_, rect)| Self::rect_contains(*rect, col, row))
            .map(|(index, _)| *index)
    }

    pub fn diff_source_at(&self, col: u16, row: u16) -> Option<(PaneId, usize, DiffSide)> {
        self.diff_source_rects
            .iter()
            .find(|(_, _, _, rect)| Self::rect_contains(*rect, col, row))
            .map(|(pane, source_row, side, _)| (*pane, *source_row, *side))
    }

    pub fn diff_note_at(&self, col: u16, row: u16) -> Option<(PaneId, String)> {
        self.diff_note_rects
            .iter()
            .find(|(_, _, rect)| Self::rect_contains(*rect, col, row))
            .map(|(pane, note_id, _)| (*pane, note_id.clone()))
    }

    pub fn preview_link_at(&self, col: u16, row: u16) -> Option<(PaneId, &str)> {
        self.preview_link_rects
            .iter()
            .find(|(_, _, rect)| Self::rect_contains(*rect, col, row))
            .map(|(pane, target, _)| (*pane, target.as_str()))
    }

    pub fn module_dock_at(&self, col: u16, row: u16) -> Option<(&str, usize)> {
        self.module_dock_rects
            .iter()
            .find(|(_, _, rect)| Self::rect_contains(*rect, col, row))
            .map(|(dock_id, row_index, _)| (dock_id.as_str(), *row_index))
    }

    /// Which sidebar edge seam sits under `(col, row)`, if any.
    pub fn sidebar_seam_at(&self, col: u16, row: u16) -> Option<Side> {
        for (side, seam) in [(Side::Left, self.left_seam), (Side::Right, self.right_seam)] {
            if let Some(seam) = seam {
                if row >= seam.y && row < seam.bottom() && col == seam.x {
                    return Some(side);
                }
            }
        }
        None
    }

    /// Which stacked-dock divider sits under `(col, row)`, if any.
    pub fn dock_divider_at(&self, col: u16, row: u16) -> Option<(Side, usize)> {
        self.dock_dividers
            .iter()
            .find(|(side, _, dy)| {
                let within = match side {
                    Side::Left => self.left_seam.is_some_and(|s| col <= s.x),
                    Side::Right => self.right_seam.is_some_and(|s| col >= s.x),
                };
                within && row == *dy
            })
            .map(|&(side, index, _)| (side, index))
    }

    /// Topmost open context-menu popup containing `(col, row)`, returning
    /// `(popup_id, max_scroll)`.
    pub fn menu_popup_at(&self, col: u16, row: u16) -> Option<(PopupId, usize)> {
        self.menu_frames
            .iter()
            .rev()
            .copied()
            .find(|(_, rect, _)| Self::rect_contains(*rect, col, row))
            .map(|(id, _, max)| (id, max))
    }

    /// Whether `(col, row)` falls inside any rendered context-menu popup.
    pub fn on_any_menu_popup(&self, col: u16, row: u16) -> bool {
        self.menu_frames
            .iter()
            .any(|(_, rect, _)| Self::rect_contains(*rect, col, row))
    }

    fn clear_menu_frames(&mut self, ids: &[PopupId]) {
        self.menu_frames.retain(|(id, _, _)| !ids.contains(id));
    }

    pub fn clear_ws_menu(&mut self) {
        self.ws_menu_items.clear();
        self.ws_menu_quick_rects.clear();
        self.clear_menu_frames(&[PopupId::Ws, PopupId::WsQuick]);
    }

    pub fn clear_ws_menu_quick(&mut self) {
        self.ws_menu_quick_rects.clear();
        self.clear_menu_frames(&[PopupId::WsQuick]);
    }

    pub fn clear_tab_menu(&mut self) {
        self.tab_menu_items.clear();
        self.tab_menu_swap_rects.clear();
        self.clear_menu_frames(&[PopupId::Tab, PopupId::TabSwap]);
    }

    pub fn clear_pane_menu(&mut self) {
        self.pane_menu_items.clear();
        self.pane_menu_tab_rects.clear();
        self.clear_menu_frames(&[PopupId::Pane, PopupId::PaneMove]);
    }

    pub fn clear_pane_menu_move(&mut self) {
        self.pane_menu_tab_rects.clear();
        self.clear_menu_frames(&[PopupId::PaneMove]);
    }

    pub fn clear_agent_menu(&mut self) {
        self.agent_menu_items.clear();
        self.clear_menu_frames(&[PopupId::Agent]);
    }

    pub fn clear_session_menu(&mut self) {
        self.session_menu_items.clear();
        self.clear_menu_frames(&[PopupId::Session]);
    }

    pub fn clear_file_menu(&mut self) {
        self.file_menu_items.clear();
        self.clear_menu_frames(&[PopupId::File]);
    }

    pub fn clear_diff_menu(&mut self) {
        self.diff_menu_items.clear();
        self.clear_menu_frames(&[PopupId::Diff]);
    }

    pub fn clear_orch_menu(&mut self) {
        self.orch_menu_items.clear();
        self.clear_menu_frames(&[PopupId::Orch]);
    }

    pub fn clear_dock_menu(&mut self) {
        self.dock_menu_rects.clear();
        self.clear_menu_frames(&[PopupId::Dock]);
    }

    pub fn clear_search(&mut self) {
        self.search_rects.clear();
        self.search_scope_rects.clear();
    }

    /// Active bar segment hits, empty if the bar mutated since this frame.
    pub fn bar_hits_for(&self, generation: u64) -> &[BarHit] {
        if self.bar_generation == generation {
            &self.bar_hits
        } else {
            &[]
        }
    }

    /// Active bar overflow trigger hits, empty if the bar mutated since this frame.
    pub fn bar_overflow_hits_for(&self, generation: u64) -> &[OverflowHit] {
        if self.bar_generation == generation {
            &self.bar_overflow_hits
        } else {
            &[]
        }
    }

    /// Convert a passive render pass's geometry into the narrow client baseline
    /// owned by the server's per-client connection state.
    pub(crate) fn into_client_projection(self, shell_overlay: Option<Rect>) -> ClientProjection {
        ClientProjection {
            pane_content: self.pane_content_rects,
            hyperlinks: self.rendered_hyperlinks,
            shell_dock: self.client_shell_dock_rect,
            left_seam: self.left_seam,
            right_seam: self.right_seam,
            main_area: self.main_area,
            pane_area: self.pane_area,
            shell_overlay,
            session_slot: self.named_session_slot_rect,
            session_button: self.named_session_button_rect,
        }
    }

    #[cfg(test)]
    pub(crate) fn menu_popup_rect(&self, id: PopupId) -> Option<Rect> {
        self.menu_frames
            .iter()
            .rev()
            .find_map(|&(drawn, rect, _)| (drawn == id).then_some(rect))
    }
}

/// Viewport feedback produced by rendering an active Git dashboard tab.
pub(super) struct GitFeedback {
    pub id: u64,
    pub scroll: usize,
    pub list_area: Rect,
    pub contributors_more_rect: Option<Rect>,
    pub status_staged_rows: std::ops::Range<usize>,
    pub status_unstaged_rows: std::ops::Range<usize>,
    pub detail_text_cache: Option<crate::git::DetailTextCache>,
}

/// Disposable viewport-local scroll, cursor-alignment, submenu, and cache
/// feedback produced by a pure `&App` render pass.
///
/// Interactive renders (`render_into`) commit this back onto `App`. Passive
/// client projections (`render_projection`) drop it without mutating `App`.
pub(super) struct ViewportFeedback {
    pub workspaces_scroll: usize,
    pub last_active_ws_shown: usize,
    pub workspace_cursor: usize,
    pub workspace_selected_cleared: bool,
    pub agents_scroll: usize,
    pub agent_cursor: usize,
    pub agent_selected_cleared: bool,
    pub file_tree_cursor: usize,
    pub file_tree_scroll: usize,
    pub diff_scroll: usize,
    pub diff_viewport: usize,
    pub orch_scroll: usize,
    pub orch_detail_scroll: usize,
    pub mission_scroll: usize,
    pub mission_rows: Option<Vec<crate::mission::MissionRowView>>,
    pub switcher_scroll: usize,
    pub named_session_scroll: Option<usize>,
    pub help_scroll: u16,
    pub changelog_scroll: u16,
    pub changelog_rows: Option<(u16, String, Vec<crate::ui::changelog::Row>)>,
    pub settings_list_scroll: Option<usize>,
    pub git: Option<GitFeedback>,
    pub menu_offsets: HashMap<PopupId, usize>,
    pub ws_menu_quick: Option<(bool, Option<usize>)>,
    pub tab_menu_swap_open: Option<bool>,
    pub pane_menu_move: Option<(bool, Option<usize>)>,
}

impl ViewportFeedback {
    pub(super) fn from_app(app: &crate::app::App) -> Self {
        Self {
            workspaces_scroll: app.workspaces_scroll,
            last_active_ws_shown: app.last_active_ws_shown,
            workspace_cursor: app.workspace_cursor,
            workspace_selected_cleared: false,
            agents_scroll: app.agents_scroll,
            agent_cursor: app.agent_cursor,
            agent_selected_cleared: false,
            file_tree_cursor: app.file_tree.cursor,
            file_tree_scroll: app.file_tree.scroll,
            diff_scroll: app.diff.scroll,
            diff_viewport: app.diff.viewport,
            orch_scroll: app.orch_scroll,
            orch_detail_scroll: app.orch_detail_scroll,
            mission_scroll: app.mission_scroll,
            mission_rows: None,
            switcher_scroll: app.switcher_scroll,
            named_session_scroll: app.named_session_menu.as_ref().map(|menu| menu.scroll),
            help_scroll: app.help_scroll,
            changelog_scroll: app.changelog_scroll,
            changelog_rows: None,
            settings_list_scroll: app.settings.as_ref().map(|s| s.list_scroll),
            git: None,
            menu_offsets: app.menu_scroll.offsets_snapshot(),
            ws_menu_quick: app
                .ws_menu
                .as_ref()
                .map(|menu| (menu.quick_open, menu.quick_selected)),
            tab_menu_swap_open: app.tab_menu.as_ref().map(|menu| menu.swap_open),
            pane_menu_move: app
                .pane_menu
                .as_ref()
                .map(|menu| (menu.move_open, menu.move_selected)),
        }
    }

    pub(super) fn menu_reveal(&mut self, id: PopupId, selected: usize, window: usize, max: usize) {
        if window == 0 {
            return;
        }
        let current = self.menu_offsets.get(&id).copied().unwrap_or(0).min(max);
        let next = if selected < current {
            selected
        } else if selected >= current.saturating_add(window) {
            selected.saturating_add(1).saturating_sub(window)
        } else {
            current
        };
        self.menu_offsets.insert(id, next.min(max));
    }

    pub(super) fn menu_record(
        &mut self,
        geom: &mut FrameGeometry,
        id: PopupId,
        popup: Rect,
        max: usize,
    ) -> usize {
        let offset = self.menu_offsets.get(&id).copied().unwrap_or(0).min(max);
        self.menu_offsets.insert(id, offset);
        geom.menu_frames.push((id, popup, max));
        offset
    }

    pub(super) fn commit(self, app: &mut crate::app::App, geom: &FrameGeometry) {
        app.workspaces_scroll = self.workspaces_scroll;
        app.last_active_ws_shown = self.last_active_ws_shown;
        app.workspace_cursor = self.workspace_cursor;
        if self.workspace_selected_cleared {
            app.clear_workspace_selection();
        }
        app.agents_scroll = self.agents_scroll;
        app.agent_cursor = self.agent_cursor;
        if self.agent_selected_cleared {
            app.clear_agent_selection();
        }
        app.file_tree.cursor = self.file_tree_cursor;
        app.file_tree.scroll = self.file_tree_scroll;
        app.diff.scroll = self.diff_scroll;
        app.diff.viewport = self.diff_viewport;
        app.orch_scroll = self.orch_scroll;
        app.orch_detail_scroll = self.orch_detail_scroll;
        app.mission_scroll = self.mission_scroll;
        if let Some(rows) = self.mission_rows {
            app.mission_rows = rows;
        }
        app.switcher_scroll = self.switcher_scroll;
        if let (Some(scroll), Some(menu)) =
            (self.named_session_scroll, app.named_session_menu.as_mut())
        {
            menu.scroll = scroll;
        }
        app.help_scroll = self.help_scroll;
        app.changelog_scroll = self.changelog_scroll;
        if let Some(rows) = self.changelog_rows {
            app.changelog_rows = Some(rows);
        }
        if let (Some(scroll), Some(settings)) = (self.settings_list_scroll, app.settings.as_mut()) {
            settings.list_scroll = scroll;
        }
        if let Some(git_fb) = self.git {
            if let Some(git) = app.active_git_mut().filter(|git| git.id == git_fb.id) {
                git.scroll = git_fb.scroll;
                git.list_area = git_fb.list_area;
                git.contributors_more_rect = git_fb.contributors_more_rect;
                git.status_staged_rows = git_fb.status_staged_rows;
                git.status_unstaged_rows = git_fb.status_unstaged_rows;
                if let Some(cache) = git_fb.detail_text_cache {
                    git.detail_text_cache = Some(cache);
                }
            }
        }
        app.menu_scroll
            .apply_frame(&geom.menu_frames, self.menu_offsets);
        if let (Some((open, selected)), Some(menu)) = (self.ws_menu_quick, app.ws_menu.as_mut()) {
            menu.quick_open = open;
            menu.quick_selected = selected;
        }
        if let (Some(open), Some(menu)) = (self.tab_menu_swap_open, app.tab_menu.as_mut()) {
            menu.swap_open = open;
        }
        if let (Some((open, selected)), Some(menu)) = (self.pane_menu_move, app.pane_menu.as_mut())
        {
            menu.move_open = open;
            menu.move_selected = selected;
        }
        if let (Some(open), Some(rect)) = (app.bar.overflow.as_mut(), geom.bar_overflow_rect) {
            open.rect = rect;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bar::{BarHit, BarRegion, BarWidgetKey, OverflowHit};

    #[test]
    fn hit_test_queries_resolve_boundaries_and_miss_outside() {
        let mut geom = FrameGeometry::default();
        let p1 = PaneId(1);
        let p2 = PaneId(2);
        geom.pane_rects = vec![
            (p1, Rect::new(20, 1, 40, 20)),
            (p2, Rect::new(60, 1, 40, 20)),
        ];
        geom.pane_content_rects = vec![
            (p1, Rect::new(21, 2, 38, 18)),
            (p2, Rect::new(61, 2, 38, 18)),
        ];
        geom.pane_title_rects = vec![(p1, Rect::new(21, 1, 20, 1))];
        geom.tab_rects = vec![(0, Rect::new(20, 0, 10, 1)), (1, Rect::new(30, 0, 10, 1))];
        geom.tab_close_rects = vec![(0, Rect::new(28, 0, 1, 1))];
        geom.ws_rects = vec![(0, Rect::new(0, 3, 19, 2))];
        geom.agent_rects = vec![(p2, Rect::new(0, 8, 19, 2))];
        geom.automation_rects = vec![("auto-1".into(), Rect::new(0, 10, 19, 2))];
        geom.session_rects = vec![(3, Rect::new(0, 12, 19, 2))];
        geom.file_tree_rects = vec![(4, Rect::new(0, 15, 19, 1))];
        geom.files_mode_rects = vec![(FilesMode::Diff, Rect::new(10, 14, 6, 1))];
        geom.diff_row_rects = vec![(2, Rect::new(0, 16, 19, 1))];
        geom.diff_source_rects = vec![(p1, 7, DiffSide::New, Rect::new(25, 5, 10, 1))];
        geom.diff_note_rects = vec![(p1, "note-9".into(), Rect::new(25, 6, 10, 1))];
        geom.preview_link_rects = vec![(p2, "https://example.com".into(), Rect::new(65, 5, 12, 1))];
        geom.module_dock_rects = vec![("devices".into(), 1, Rect::new(0, 18, 19, 1))];

        assert_eq!(geom.pane_at(20, 1), Some(p1));
        assert_eq!(geom.pane_at(59, 20), Some(p1));
        assert_eq!(geom.pane_at(60, 1), Some(p2));
        assert_eq!(geom.pane_at(19, 1), None);
        assert_eq!(geom.pane_rect(p2), Some(Rect::new(60, 1, 40, 20)));
        assert_eq!(geom.pane_content(p1), Some(Rect::new(21, 2, 38, 18)));
        assert_eq!(
            geom.pane_content_at(21, 2),
            Some((p1, Rect::new(21, 2, 38, 18)))
        );
        assert_eq!(geom.pane_content_at(20, 1), None);
        assert_eq!(geom.pane_title_at(25, 1), Some(p1));
        assert_eq!(geom.tab_at(30, 0), Some(1));
        assert_eq!(geom.tab_close_at(28, 0), Some(0));
        assert_eq!(geom.workspace_at(5, 4), Some(0));
        assert_eq!(geom.agent_at(5, 9), Some(p2));
        assert_eq!(geom.automation_at(5, 10), Some("auto-1"));
        assert_eq!(geom.session_at(5, 13), Some(3));
        assert_eq!(geom.file_row_at(5, 15), Some(4));
        assert_eq!(geom.files_mode_at(12, 14), Some(FilesMode::Diff));
        assert_eq!(geom.diff_row_at(5, 16), Some(2));
        assert_eq!(geom.diff_source_at(26, 5), Some((p1, 7, DiffSide::New)));
        assert_eq!(geom.diff_note_at(26, 6), Some((p1, "note-9".into())));
        assert_eq!(
            geom.preview_link_at(66, 5),
            Some((p2, "https://example.com"))
        );
        assert_eq!(geom.module_dock_at(4, 18), Some(("devices", 1)));
    }

    #[test]
    fn sidebar_seams_and_dock_dividers_follow_side_ownership() {
        let mut geom = FrameGeometry {
            left_seam: Some(Rect::new(23, 0, 1, 30)),
            right_seam: Some(Rect::new(96, 0, 1, 30)),
            dock_dividers: vec![(Side::Left, 0, 12), (Side::Right, 0, 15)],
            ..FrameGeometry::default()
        };

        assert_eq!(geom.sidebar_seam_at(23, 10), Some(Side::Left));
        assert_eq!(geom.sidebar_seam_at(22, 10), None);
        assert_eq!(geom.sidebar_seam_at(96, 29), Some(Side::Right));
        assert_eq!(geom.sidebar_seam_at(96, 30), None);

        assert_eq!(geom.dock_divider_at(0, 12), Some((Side::Left, 0)));
        assert_eq!(geom.dock_divider_at(23, 12), Some((Side::Left, 0)));
        assert_eq!(geom.dock_divider_at(24, 12), None);
        assert_eq!(geom.dock_divider_at(96, 15), Some((Side::Right, 0)));
        assert_eq!(geom.dock_divider_at(119, 15), Some((Side::Right, 0)));
        assert_eq!(geom.dock_divider_at(95, 15), None);

        // Removing the sidebar seam disables divider hits for that side.
        geom.right_seam = None;
        assert_eq!(geom.dock_divider_at(100, 15), None);
    }

    #[test]
    fn menu_popup_queries_prefer_topmost_overlapping_submenu() {
        let geom = FrameGeometry {
            menu_frames: vec![
                (PopupId::Pane, Rect::new(40, 2, 20, 10), 4),
                (PopupId::PaneMove, Rect::new(46, 2, 20, 10), 7),
            ],
            ..FrameGeometry::default()
        };

        assert_eq!(geom.menu_popup_at(50, 5), Some((PopupId::PaneMove, 7)));
        assert_eq!(geom.menu_popup_at(42, 5), Some((PopupId::Pane, 4)));
        assert_eq!(geom.menu_popup_at(10, 5), None);
        assert!(geom.on_any_menu_popup(50, 5));
        assert!(!geom.on_any_menu_popup(10, 5));
    }

    #[test]
    fn bar_hits_are_gated_by_geometry_generation() {
        let mut geom = FrameGeometry {
            bar_generation: 5,
            bar_hits: vec![BarHit {
                key: BarWidgetKey::new("module", "status"),
                segment: 0,
                rect: Rect::new(80, 29, 8, 1),
                action: "open".into(),
                value: None,
            }],
            bar_overflow_hits: vec![OverflowHit {
                region: BarRegion::BottomRight,
                rect: Rect::new(90, 29, 3, 1),
                hidden: vec!["module:extra".into()],
            }],
            ..FrameGeometry::default()
        };

        assert_eq!(geom.bar_hits_for(5).len(), 1);
        assert_eq!(geom.bar_overflow_hits_for(5).len(), 1);
        assert!(geom.bar_hits_for(6).is_empty());
        assert!(geom.bar_overflow_hits_for(6).is_empty());

        geom.bar_generation = 6;
        assert_eq!(geom.bar_hits_for(6).len(), 1);
    }

    #[test]
    fn into_client_projection_exports_only_client_baseline() {
        let pane = PaneId(4);
        let content = Rect::new(25, 2, 60, 20);
        let dock = Rect::new(0, 3, 24, 20);
        let seam = Rect::new(23, 0, 1, 24);
        let main = Rect::new(0, 0, 100, 24);
        let pane_area = Rect::new(24, 1, 76, 23);
        let slot = Rect::new(0, 1, 23, 1);
        let button = Rect::new(2, 1, 12, 1);
        let overlay = Rect::new(30, 5, 40, 12);

        let geom = FrameGeometry {
            pane_content_rects: vec![(pane, content)],
            client_shell_dock_rect: Some(dock),
            left_seam: Some(seam),
            main_area: main,
            pane_area,
            named_session_slot_rect: Some(slot),
            named_session_button_rect: Some(button),
            ..FrameGeometry::default()
        };
        let proj = geom.into_client_projection(Some(overlay));
        assert_eq!(proj.pane_content, vec![(pane, content)]);
        assert_eq!(proj.shell_dock, Some(dock));
        assert_eq!(proj.left_seam, Some(seam));
        assert_eq!(proj.right_seam, None);
        assert_eq!(proj.main_area, main);
        assert_eq!(proj.pane_area, pane_area);
        assert_eq!(proj.shell_overlay, Some(overlay));
        assert_eq!(proj.session_slot, Some(slot));
        assert_eq!(proj.session_button, Some(button));
    }
}
