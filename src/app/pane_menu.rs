use super::*;

/// A right-click context menu **inside a pane**: split or close it. Opened by
/// right-clicking anywhere in a pane's area.
pub struct PaneMenu {
    /// The right-clicked pane the actions target.
    pub pane: PaneId,
    /// Click point, or the pane center when `center_on_anchor` is set.
    pub anchor: (u16, u16),
    /// Keyboard opens center the popup on `anchor`. A pointer menu uses it as
    /// the top-left, clamped with the rest of the popup.
    pub center_on_anchor: bool,
    /// Keyboard-selected rendered item. Mouse-opened menus start without one.
    pub selected: Option<usize>,
    /// Keyboard-selected row in the move-to-tab submenu.
    pub move_selected: Option<usize>,
    /// Module actions offered here, snapshotted when the menu opened (docs/13 §3.8).
    pub module_actions: Vec<ModuleMenuAction>,
    /// "Move to tab" destinations (target + label), snapshotted at open. The
    /// submenu lists these when the "Move to tab" row is hovered.
    pub move_targets: Vec<(MoveTarget, String)>,
    /// Whether the move-to-tab submenu is showing (sticky: set while hovering the
    /// "Move to tab" row or the submenu itself, so the border gap doesn't flicker
    /// it off). Driven by the renderer from `App.hover`.
    pub move_open: bool,
    /// What was under the right-click, if anything (docs/58). Snapshotted with the
    /// rest of the menu because the pane keeps printing while it is open, so
    /// re-reading the grid on click could open a different target than the one the
    /// row was drawn for.
    pub link: Option<LinkTarget>,
    /// Whether this pane runs a fork-capable agent, snapshotted at open. Gates
    /// whether the "Fork to new pane" row is shown (docs/23).
    pub can_fork: bool,
    /// Whether the pane has a sibling split that can be transposed.
    pub can_transpose: bool,
    /// Exact tracked file + derived-preview kind snapshotted at menu open.
    /// Already-rendered previews and untracked shell/editor panes leave this empty.
    pub document_preview: Option<(PathBuf, crate::files::preview::PreviewKind)>,
}

/// Where "Move Pane" sends the pane: an existing tab of its workspace (by index),
/// a fresh one there, beside (`Axis::Col`) or below (`Axis::Row`) another pane in
/// any workspace, or a tab of the workspace with this stable ID (`None` = a fresh
/// tab). The ID keeps an open menu correct while workspaces are reordered.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum MoveTarget {
    Tab(usize),
    NewTab,
    NextTo { pane: PaneId, axis: Axis },
    Workspace { id: String, tab: Option<usize> },
}

/// Why an existing pane could not be re-parented to another tab. Indices in
/// [`MoveTarget`] are internal (zero-based); the CLI/API translates its public
/// one-based tab numbers before calling the mutation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PaneMoveError {
    PaneNotFound,
    SourceNotPaneTab,
    TargetOutOfRange,
    SameTab,
    TargetNotPaneTab,
    NoChange,
    /// The anchor pane is missing or not in a pane tab.
    TargetPaneNotFound,
    /// A pane cannot be placed next to itself.
    SamePane,
    WorkspaceNotFound,
    /// The destination's worktree is being deleted.
    WorkspaceDeleting,
}

/// The pane's new location after a successful move (internal zero-based indices).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PaneMoveResult {
    pub workspace: usize,
    pub tab: usize,
}

/// An action offered by the pane context menu. `SplitVertical` puts the new pane
/// side by side (a vertical divider, like `v`); `SplitHorizontal` stacks it (a
/// horizontal divider, like `s`). `Divider` is a non-interactive separator.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PaneMenuItem {
    SplitVertical,
    SplitHorizontal,
    Transpose,
    /// "Open Link" — open the URL that was under the right-click (docs/58). Only
    /// offered when there actually was one, so the row is never a dead end.
    OpenLink,
    /// "Open File" — open the file path that was under the right-click, in luvus
    /// rather than the OS (docs/58). Offered only for a path that exists.
    OpenFile,
    /// "Fork Right" / "Fork Down": branch this pane's agent session into a new
    /// pane to the right or below, preserving the original's context (docs/23).
    /// Shown only for fork-capable agents.
    ForkPane,
    ForkPaneDown,
    /// "What's running here?" — the OS process tree for this pane (docs/07).
    RunningCmd,
    /// Parent row ("Move Pane"): opens a submenu of tabs to move this pane into
    /// and other panes to place it beside or below.
    MoveToTab,
    /// "Rename" this pane (sets its live name, shown on the title strip).
    RenamePane,
    OpenMarkdownPreview,
    OpenMermaidPreview,
    Divider,
    Close,
    /// The `i`-th module action declaring `contexts = ["pane"]` (docs/13 §3.8).
    Module(usize),
}

impl PaneMenuItem {
    /// The built-in rows, in render order. Module actions are appended after a
    /// divider by [`App::pane_menu_items`].
    pub const ALL: &'static [PaneMenuItem] = &[
        PaneMenuItem::SplitVertical,
        PaneMenuItem::SplitHorizontal,
        PaneMenuItem::Transpose,
        PaneMenuItem::ForkPane,
        PaneMenuItem::ForkPaneDown,
        PaneMenuItem::OpenLink,
        PaneMenuItem::OpenFile,
        PaneMenuItem::RunningCmd,
        PaneMenuItem::RenamePane,
        PaneMenuItem::OpenMarkdownPreview,
        PaneMenuItem::OpenMermaidPreview,
        PaneMenuItem::MoveToTab,
        PaneMenuItem::Divider,
        PaneMenuItem::Close,
    ];
}

/// The pane-rename modal: sets a pane's live name (the same alias `pane name` /
/// `agent name` set), which addresses the agent and shows on the pane's title.
/// Pre-filled with the current name. The grammar is enforced as you type.
pub struct PaneRename {
    pub pane: PaneId,
    pub buffer: String,
    /// Caret as a char index into `buffer` (see [`line_edit`]).
    pub cursor: usize,
}

/// Cap a live pane name at the addressable-name length (`[a-z][a-z0-9_-]{0,31}`).
pub(super) const PANE_NAME_MAX: usize = 32;

impl App {
    /// The pane context-menu items: the built-ins, then any module actions
    /// declaring `contexts = ["pane"]` below a divider. "Move to tab" is dropped
    /// when there's nowhere to move to.
    pub fn pane_menu_items(&self) -> Vec<PaneMenuItem> {
        let has_move = self
            .pane_menu
            .as_ref()
            .is_some_and(|m| !m.move_targets.is_empty());
        let can_fork = self.pane_menu.as_ref().is_some_and(|m| m.can_fork);
        let can_transpose = self.pane_menu.as_ref().is_some_and(|m| m.can_transpose);
        let document_preview = self
            .pane_menu
            .as_ref()
            .and_then(|menu| menu.document_preview.as_ref().map(|(_, kind)| *kind));
        let (has_url, has_file) = match self.pane_menu.as_ref().and_then(|m| m.link.as_ref()) {
            Some(LinkTarget::Url(_)) => (true, false),
            Some(LinkTarget::File { .. }) => (false, true),
            None => (false, false),
        };
        let mut items: Vec<PaneMenuItem> = PaneMenuItem::ALL
            .iter()
            .copied()
            .filter(|it| has_move || *it != PaneMenuItem::MoveToTab)
            .filter(|it| {
                can_fork || !matches!(it, PaneMenuItem::ForkPane | PaneMenuItem::ForkPaneDown)
            })
            .filter(|it| can_transpose || *it != PaneMenuItem::Transpose)
            .filter(|it| has_url || *it != PaneMenuItem::OpenLink)
            .filter(|it| has_file || *it != PaneMenuItem::OpenFile)
            .filter(|it| {
                *it != PaneMenuItem::OpenMarkdownPreview
                    || document_preview == Some(crate::files::preview::PreviewKind::Markdown)
            })
            .filter(|it| {
                *it != PaneMenuItem::OpenMermaidPreview
                    || document_preview == Some(crate::files::preview::PreviewKind::Mermaid)
            })
            .collect();
        let extras = self
            .pane_menu
            .as_ref()
            .map_or(0, |m| m.module_actions.len());
        if extras > 0 {
            items.push(PaneMenuItem::Divider);
            items.extend((0..extras).map(PaneMenuItem::Module));
        }
        items
    }

    /// Open the pane-rename modal for `pane`, pre-filled with its current name.
    pub fn open_pane_rename(&mut self, pane: PaneId) {
        let buffer = self
            .agent_names
            .iter()
            .find_map(|(name, target)| (*target == pane).then_some(name.as_str()))
            .unwrap_or("")
            .to_string();
        let cursor = buffer.chars().count();
        self.pane_rename = Some(PaneRename {
            pane,
            buffer,
            cursor,
        });
    }

    /// Key handling while the pane-rename modal is open. `Enter` applies the name
    /// (empty clears it), `Esc` cancels. Typing is restricted to the addressable
    /// grammar, so the buffer is always a valid name.
    pub fn handle_pane_rename_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.pane_rename = None,
            KeyCode::Enter => {
                if let Some(r) = self.pane_rename.take() {
                    let name = r.buffer.trim();
                    self.set_agent_name(r.pane, (!name.is_empty()).then_some(name));
                }
            }
            _ => {
                if let Some(r) = self.pane_rename.as_mut() {
                    let key = match key.code {
                        KeyCode::Char(c) => {
                            KeyEvent::new(KeyCode::Char(c.to_ascii_lowercase()), key.modifiers)
                        }
                        _ => key,
                    };
                    // Every edit must keep the name addressable: a letter first,
                    // then letters, digits, `_`, or `-`. Deleting a leading letter
                    // that would expose a digit is refused like a bad keystroke.
                    let addressable = |name: &str| {
                        let mut chars = name.chars();
                        chars.next().is_none_or(|c| c.is_ascii_lowercase())
                            && chars.all(|c| {
                                c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-'
                            })
                    };
                    line_edit::edit_line(
                        &mut r.buffer,
                        &mut r.cursor,
                        key,
                        PANE_NAME_MAX,
                        addressable,
                    );
                }
            }
        }
    }

    pub(crate) fn close_pane_menu(&mut self) {
        self.pane_menu = None;
        self.active_frame.clear_pane_menu();
    }

    /// Open the pane context menu (split / close) for `pane`, anchored at the
    /// click. No-op on a dashboard tab (no real panes to act on).
    pub fn open_pane_menu(&mut self, pane: PaneId, col: u16, row: u16) {
        if self.active_is_git() || self.active_is_orch() || self.active_is_mission() {
            return;
        }
        let move_targets = self.pane_move_targets(pane);
        let can_fork = self.can_fork_pane(pane);
        let can_transpose = self
            .pane_location(pane)
            .and_then(|(workspace, tab)| self.workspaces.get(workspace)?.tabs.get(tab))
            .is_some_and(|tab| tab.layout.len() > 1);
        let link = self.link_at_screen(col, row).map(|h| h.target);
        let document_preview = match self.views.get(&pane) {
            Some(ViewKind::File(view)) => crate::files::preview::PreviewKind::for_path(&view.path)
                .map(|kind| (view.path.clone(), kind)),
            Some(ViewKind::Preview(_) | ViewKind::Diff(_)) => None,
            None => self.editor_files.get(&pane).and_then(|editor| {
                crate::files::preview::PreviewKind::for_path(&editor.path)
                    .map(|kind| (editor.path.clone(), kind))
            }),
        };
        self.active_frame.clear_pane_menu();
        self.pane_menu = Some(PaneMenu {
            pane,
            anchor: (col, row),
            center_on_anchor: false,
            selected: None,
            move_selected: None,
            module_actions: self.module_menu_actions("pane"),
            move_targets,
            move_open: false,
            can_fork,
            can_transpose,
            link,
            document_preview,
        });
    }

    /// Whether `pane` has both a native fork implementation and a safe source
    /// session. Codex deliberately has no cwd-based fallback: several rollouts
    /// commonly share a directory, so showing Fork without its exact binding
    /// would offer an action that must fail or fork the wrong conversation.
    pub(super) fn can_fork_pane(&self, pane: PaneId) -> bool {
        let Some(st) = self.status.get(&pane) else {
            return false;
        };
        if !crate::agent::can_fork(&st.agent) {
            return false;
        }
        let Some(cwd) = self.panes.get(&pane).map(|pane| &pane.cwd) else {
            return false;
        };
        crate::agent::fork_session_id(
            &st.agent,
            st.agent_session
                .as_ref()
                .map(|session| session.session_id.as_str()),
            cwd,
        )
        .is_some()
    }

    /// Where this pane could move: every other real pane tab in the workspace
    /// (not the current one, not a dashboard), a fresh tab, beside or below the
    /// workspace's other panes, then a fresh tab in each other workspace. Empty
    /// when there's nowhere useful to move (one pane in one tab and workspace).
    pub(super) fn pane_move_targets(&self, source: PaneId) -> Vec<(MoveTarget, String)> {
        let wsi = self.active_ws;
        let cur = self.workspaces[wsi].active_tab;
        let mut targets = Vec::new();
        for (ti, tab) in self.workspaces[wsi].tabs.iter().enumerate() {
            if ti == cur || !tab.is_renameable() {
                continue;
            }
            // A named tab shows its name; an unnamed one its number (as in the tab
            // bar), which needs no translation.
            let label = tab.name.clone().unwrap_or_else(|| format!("#{}", ti + 1));
            targets.push((MoveTarget::Tab(ti), label));
        }
        // Offer "new tab" only when it would actually separate panes or there are
        // other tabs — i.e. don't offer a pointless move for a lone pane.
        let other_tabs = !targets.is_empty();
        let many_panes = self.workspaces[wsi]
            .tabs
            .get(cur)
            .is_some_and(|t| t.layout.len() > 1);
        if other_tabs || many_panes {
            targets.push((MoveTarget::NewTab, self.catalog.menu_new_tab.to_string()));
        }
        // Then beside / below every other pane in this workspace: panes in the
        // current tab first (rearranging), then those in other pane tabs, which
        // carry their tab label so equal names stay distinguishable.
        let tabs = &self.workspaces[wsi].tabs;
        let order = std::iter::once(cur).chain((0..tabs.len()).filter(|ti| *ti != cur));
        for ti in order {
            let Some(tab) = tabs.get(ti).filter(|tab| tab.is_renameable()) else {
                continue;
            };
            for anchor in tab.layout.leaves() {
                if anchor == source {
                    continue;
                }
                let mut label = self.pane_move_label(anchor);
                if ti != cur {
                    let tab_label = tab.name.clone().unwrap_or_else(|| format!("#{}", ti + 1));
                    label = format!("{label} · {tab_label}");
                }
                for (axis, template) in [
                    (Axis::Col, self.catalog.menu_move_right_of),
                    (Axis::Row, self.catalog.menu_move_below),
                ] {
                    targets.push((
                        MoveTarget::NextTo { pane: anchor, axis },
                        template.replace("{pane}", &label),
                    ));
                }
            }
        }
        // Other workspaces come last, in sidebar order, so the rows above keep
        // their places as projects open and close.
        for (index, _) in self.workspace_display_order() {
            if index == wsi || self.workspace_delete_pending(index) {
                continue;
            }
            targets.push((
                MoveTarget::Workspace {
                    id: self.workspaces[index].id.clone(),
                    tab: None,
                },
                self.catalog
                    .menu_move_new_tab_in
                    .replace("{workspace}", &self.workspace_move_label(index)),
            ));
        }
        targets
    }

    /// A workspace's name in the move menu, with its parent folder when another
    /// open workspace has the same name.
    pub(super) fn workspace_move_label(&self, index: usize) -> String {
        let workspace = &self.workspaces[index];
        let shared = self
            .workspaces
            .iter()
            .filter(|other| other.name == workspace.name)
            .count()
            > 1;
        match workspace.cwd.parent().and_then(|parent| parent.file_name()) {
            Some(parent) if shared => {
                format!("{} ({})", workspace.name, parent.to_string_lossy())
            }
            _ => workspace.name.clone(),
        }
    }

    /// A short name for a pane in the move menu: its alias, else its agent,
    /// else its numeric ID (the same ID `luvus pane` commands accept).
    pub(super) fn pane_move_label(&self, pane: PaneId) -> String {
        let id = pane.0.to_string();
        let name = self.agent_name_for(pane).map(str::to_string).or_else(|| {
            self.is_agent_pane(pane)
                .then(|| self.status.get(&pane).map(|st| st.agent.clone()))
                .flatten()
                .filter(|agent| !agent.is_empty())
        });
        match name {
            Some(name) => format!("{name} ({id})"),
            None => self.catalog.menu_pane_id.replace("{id}", &id),
        }
    }

    /// A click inside the open pane menu: a submenu tab (move the pane), the
    /// "Move to tab" row (open the submenu), another item (run it), else dismiss.
    pub fn pane_menu_click(&mut self, col: u16, row: u16) {
        if self.pane_menu.is_none() {
            return;
        }
        let in_rect = |r: &Rect| col >= r.x && col < r.right() && row >= r.y && row < r.bottom();
        // A submenu tab row → move the pane there.
        let tab_hit = self
            .active_frame
            .pane_menu_tab_rects
            .iter()
            .find(|(_, r)| in_rect(r))
            .map(|(tg, _)| tg.clone());
        if let Some(tg) = tab_hit {
            if let Some(pane) = self.pane_menu.as_ref().map(|m| m.pane) {
                self.close_pane_menu();
                let _ = self.move_pane_to_tab(pane, tg);
            }
            return;
        }
        let hit = self
            .active_frame
            .pane_menu_items
            .iter()
            .find(|(_, r)| in_rect(r))
            .map(|(it, _)| *it);
        match hit {
            // Open the submenu; the tabs list appears to the side.
            Some(PaneMenuItem::MoveToTab) => {
                if let Some(m) = self.pane_menu.as_mut() {
                    m.move_open = true;
                }
            }
            Some(PaneMenuItem::Divider) => {} // non-interactive; keep the menu open
            Some(it) => self.pane_menu_action(it),
            None => self.close_pane_menu(), // click outside dismisses
        }
    }

    /// Run a pane context-menu action on its target pane, then close the menu.
    pub fn pane_menu_action(&mut self, item: PaneMenuItem) {
        let Some((pane, actions, link, document_preview)) = self.pane_menu.as_ref().map(|m| {
            (
                m.pane,
                m.module_actions.clone(),
                m.link.clone(),
                m.document_preview.clone(),
            )
        }) else {
            return;
        };
        self.close_pane_menu();
        // Transpose resolves the stable menu target globally and preserves focus,
        // including after a background request has moved or closed that pane.
        if item == PaneMenuItem::Transpose {
            self.transpose_pane(pane);
            return;
        }
        // Act on the right-clicked pane, not whatever was focused before.
        self.layout_mut().focus = pane;
        match item {
            PaneMenuItem::Divider => {}
            PaneMenuItem::Module(i) => {
                if let Some(a) = actions.get(i).cloned() {
                    let mut target = Target::pane(pane);
                    target.selection = self.selection_text();
                    self.run_module_menu_action("pane", a, target);
                }
            }
            PaneMenuItem::SplitVertical => self.split(Axis::Col), // side by side
            PaneMenuItem::SplitHorizontal => self.split(Axis::Row), // stacked
            PaneMenuItem::Transpose => {} // handled above without changing focus
            PaneMenuItem::ForkPane => {
                self.fork_pane_toward(pane, Axis::Col);
            }
            PaneMenuItem::ForkPaneDown => {
                self.fork_pane_toward(pane, Axis::Row);
            }
            PaneMenuItem::OpenLink | PaneMenuItem::OpenFile => {
                if let Some(t) = link {
                    self.activate_link(t);
                }
            }
            PaneMenuItem::RunningCmd => self.open_cmd_inspect(pane),
            PaneMenuItem::RenamePane => self.open_pane_rename(pane),
            PaneMenuItem::OpenMarkdownPreview | PaneMenuItem::OpenMermaidPreview => {
                if let Some((path, kind)) = document_preview {
                    self.open_document_preview_pane(path, kind);
                }
            }
            // Handled in `pane_menu_click` (opens a submenu, keeps the menu open);
            // reachable here only via a direct call — treat as a no-op.
            PaneMenuItem::MoveToTab => {}
            PaneMenuItem::Close => self.close_pane(pane),
        }
    }

    /// Open the focused pane's context menu from the keyboard.
    ///
    /// The popup is centered on that pane when its screen rect is known, and
    /// the first action starts selected so it can be run without a pointer.
    pub fn open_focused_pane_menu(&mut self) {
        let pane = self.layout().focus;
        let anchor = self
            .active_frame
            .pane_rect(pane)
            .map(|rect| {
                (
                    rect.x.saturating_add(rect.width / 2),
                    rect.y.saturating_add(rect.height / 2),
                )
            })
            .unwrap_or((1, 1));
        self.open_pane_menu(pane, anchor.0, anchor.1);
        if self.pane_menu.is_some() {
            // The anchor is the pane center, not a cell the user pointed at.
            // Drop the link lookup so a URL drawn there cannot become Open Link.
            if let Some(menu) = self.pane_menu.as_mut() {
                menu.link = None;
                menu.center_on_anchor = true;
            }
            let first = self
                .pane_menu_items()
                .iter()
                .position(|item| *item != PaneMenuItem::Divider);
            if let Some(menu) = self.pane_menu.as_mut() {
                menu.selected = first;
            }
        }
    }

    /// The Move to Tab row was drawn and then scrolled out of the popup.
    pub(super) fn move_to_tab_row_is_undrawn(&self) -> bool {
        self.pane_menu.is_some()
            && self
                .active_frame
                .pane_menu_items
                .iter()
                .any(|(item, rect)| *item == PaneMenuItem::MoveToTab && rect.height == 0)
    }

    /// Keyboard navigation for the pane menu, matching the AGENTS and FILES menus.
    pub fn handle_pane_menu_key(&mut self, key: KeyEvent) {
        if self.pane_menu.is_none() {
            return;
        }
        if self.pane_menu.as_ref().is_some_and(|menu| menu.move_open) {
            // Keys are applied before the next draw, so this rect can still be
            // the previous frame's empty row. A keyboard selection on Move to
            // Tab keeps the submenu; the following frame reveals that parent.
            // Only a pointer-owned menu drops destinations that are not drawn.
            let keyboard_selection = self
                .pane_menu
                .as_ref()
                .is_some_and(|menu| menu.selected.is_some());
            if self.move_to_tab_row_is_undrawn() && !keyboard_selection {
                if let Some(menu) = self.pane_menu.as_mut() {
                    menu.move_open = false;
                    menu.move_selected = None;
                }
                self.active_frame.clear_pane_menu_move();
            } else {
                self.handle_pane_move_menu_key(key);
                return;
            }
        }
        let items = self.pane_menu_items();
        let selectable: Vec<usize> = items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| (*item != PaneMenuItem::Divider).then_some(index))
            .collect();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.close_pane_menu(),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Up | KeyCode::Char('k') => {
                if selectable.is_empty() {
                    return;
                }
                let current = self
                    .pane_menu
                    .as_ref()
                    .and_then(|menu| menu.selected)
                    .and_then(|selected| selectable.iter().position(|index| *index == selected));
                let next = if matches!(key.code, KeyCode::Up | KeyCode::Char('k')) {
                    current
                        .map(|position| position.checked_sub(1).unwrap_or(selectable.len() - 1))
                        .unwrap_or(selectable.len() - 1)
                } else {
                    current.map_or(0, |position| (position + 1) % selectable.len())
                };
                if let Some(menu) = self.pane_menu.as_mut() {
                    menu.selected = Some(selectable[next]);
                }
            }
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Enter => {
                let item = self.pane_menu.as_ref().and_then(|menu| {
                    if let Some(index) = menu.selected {
                        items.get(index).copied()
                    } else if key.code == KeyCode::Enter {
                        let (col, row) = self.hover?;
                        self.active_frame
                            .pane_menu_items
                            .iter()
                            .find(|(item, rect)| {
                                *item != PaneMenuItem::Divider
                                    && col >= rect.x
                                    && col < rect.right()
                                    && row >= rect.y
                                    && row < rect.bottom()
                            })
                            .map(|(item, _)| *item)
                    } else {
                        None
                    }
                });
                if item == Some(PaneMenuItem::MoveToTab) {
                    if let Some(menu) = self.pane_menu.as_mut() {
                        menu.move_open = true;
                        menu.move_selected = Some(0);
                    }
                } else if key.code == KeyCode::Enter {
                    if let Some(item) = item {
                        self.pane_menu_action(item);
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn handle_pane_move_menu_key(&mut self, key: KeyEvent) {
        let len = self
            .pane_menu
            .as_ref()
            .map(|menu| menu.move_targets.len())
            .unwrap_or(0);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.close_pane_menu(),
            KeyCode::Left | KeyCode::Char('h') => {
                // Select the parent row. A mouse-opened menu has no selection,
                // and the pointer may still be over Move to Tab; without a
                // selection the next frame treats that hover as a request to
                // open the destinations again.
                let parent = self
                    .pane_menu_items()
                    .iter()
                    .position(|item| *item == PaneMenuItem::MoveToTab);
                if let Some(menu) = self.pane_menu.as_mut() {
                    menu.move_open = false;
                    menu.move_selected = None;
                    menu.selected = parent;
                }
                self.active_frame.clear_pane_menu_move();
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Up | KeyCode::Char('k') if len > 0 => {
                let current = self.pane_menu.as_ref().and_then(|menu| menu.move_selected);
                let next = if matches!(key.code, KeyCode::Up | KeyCode::Char('k')) {
                    current
                        .map(|index| index.checked_sub(1).unwrap_or(len - 1))
                        .unwrap_or(len - 1)
                } else {
                    current.map_or(0, |index| (index + 1) % len)
                };
                if let Some(menu) = self.pane_menu.as_mut() {
                    menu.move_selected = Some(next);
                }
            }
            KeyCode::Enter => {
                let choice = self.pane_menu.as_ref().and_then(|menu| {
                    if let Some(index) = menu.move_selected {
                        menu.move_targets
                            .get(index)
                            .map(|(target, _)| target.clone())
                    } else {
                        let (col, row) = self.hover?;
                        self.active_frame
                            .pane_menu_tab_rects
                            .iter()
                            .find(|(_, rect)| {
                                col >= rect.x
                                    && col < rect.right()
                                    && row >= rect.y
                                    && row < rect.bottom()
                            })
                            .map(|(target, _)| target.clone())
                    }
                });
                if let Some(target) = choice {
                    let pane = self.pane_menu.as_ref().map(|menu| menu.pane);
                    self.close_pane_menu();
                    if let Some(pane) = pane {
                        let _ = self.move_pane_to_tab(pane, target);
                    }
                }
            }
            _ => {}
        }
    }
}
