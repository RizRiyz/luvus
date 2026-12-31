use super::*;

#[test]
fn small_window_drops_stale_query_clear_targets() {
    use crate::app::App;
    let _env = crate::persist::test_env("small-window-clear-targets");
    let mut app = App::new(80, 24, std::sync::mpsc::channel().0).unwrap();
    app.workspace_clear_rect = Some(Rect::new(4, 4, 8, 1));
    app.agent_clear_rect = Some(Rect::new(4, 5, 8, 1));
    app.file_search_clear_rect = Some(Rect::new(4, 6, 8, 1));
    app.file_filter_clear_rect = Some(Rect::new(4, 7, 8, 1));
    app.diff_clear_rect = Some(Rect::new(4, 8, 8, 1));
    let area = Rect::new(0, 0, 20, 5);
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    render_into_mode(&mut RenderTarget::new(&mut buffer, area), &mut app, false);
    assert!(app.workspace_clear_rect.is_none() && app.agent_clear_rect.is_none());
    assert!(app.file_search_clear_rect.is_none() && app.file_filter_clear_rect.is_none());
    assert!(app.diff_clear_rect.is_none());
}

#[test]
fn short_path_keeps_a_wide_paths_tail_within_its_column_budget() {
    let shortened = short_path(Path::new("界界/important-project"), 20);
    assert!(display_width(&shortened) <= 20);
    assert!(shortened.ends_with("important-project"));
}

#[test]
fn short_path_keeps_joined_emoji_intact() {
    let family = "👨‍👩‍👧";
    let shortened = short_path(Path::new(&format!("/tmp/very-long-workspace/{family}")), 6);
    assert!(display_width(&shortened) <= 6);
    assert!(shortened.ends_with(family));
}

#[test]
fn short_path_honors_zero_and_one_column_budgets() {
    let path = Path::new("long/path");
    assert_eq!(short_path(path, 0), "");
    assert_eq!(short_path(path, 1), "…");
}
