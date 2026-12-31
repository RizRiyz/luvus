use super::*;

/// End-to-end against a **real** repo: edit a tracked file and confirm the
/// markers land on the right lines. The parser tests above use canned diff
/// text; this proves the actual `git diff -U0` invocation agrees with it.
#[test]
fn file_changes_reads_a_real_working_tree_edit() {
    let dir = std::env::temp_dir().join(format!("luvus-chg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let g = |args: &[&str]| {
        let _ = run(&dir, args);
    };
    g(&["init", "-q"]);
    g(&["config", "user.email", "t@t"]);
    g(&["config", "user.name", "t"]);
    // Git for Windows ships `core.autocrlf=true` system-wide; keep checkouts byte-exact.
    g(&["config", "core.autocrlf", "false"]);

    let file = dir.join("a.txt");
    std::fs::write(&file, "one\ntwo\nthree\nfour\nfive\n").unwrap();
    g(&["add", "a.txt"]);
    g(&["commit", "-qm", "base"]);

    // Clean file: no markers at all.
    assert!(
        file_changes(&file).is_empty(),
        "an unmodified file has no markers"
    );

    // Modify line 2, append two lines, delete line 4 ("four").
    std::fs::write(&file, "one\nTWO\nthree\nfive\nsix\nseven\n").unwrap();
    let spans = file_changes(&file);
    assert!(!spans.is_empty(), "a modified file reports markers");

    let kind_at = |line: u32| {
        spans
            .iter()
            .find(|s| line >= s.start && line < s.end)
            .map(|s| s.kind)
    };
    assert_eq!(kind_at(1), None, "unchanged line 1 is unmarked");
    assert_eq!(kind_at(2), Some(ChangeKind::Modified), "line 2 was edited");
    assert_eq!(
        kind_at(6),
        Some(ChangeKind::Added),
        "the appended line is marked added"
    );
    // The deletion of "four" is flagged somewhere at or after line 3.
    assert!(
        spans.iter().any(|s| s.kind == ChangeKind::Removed),
        "the deleted line is flagged: {spans:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Outside a repo (and for a path with no parent) markers degrade to empty
/// rather than erroring — they are an enhancement, never a requirement.
#[test]
fn file_changes_degrades_outside_a_repo() {
    let dir = std::env::temp_dir().join(format!("luvus-norepo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("loose.txt");
    std::fs::write(&file, "hello\n").unwrap();
    assert!(file_changes(&file).is_empty(), "no repo → no markers");
    assert!(
        file_changes(Path::new("/")).is_empty(),
        "no parent → no markers"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parses_added_modified_and_removed_hunks() {
    // A real `git diff -U0` shape: pure add, pure delete, and a replacement.
    let diff = "\
diff --git a/x.rs b/x.rs
index 111..222 100644
--- a/x.rs
+++ b/x.rs
@@ -0,0 +1,2 @@
+one
+two
@@ -10,3 +12,0 @@ fn ctx()
-gone
-also gone
-and this
@@ -20,2 +18,2 @@ fn ctx()
-old a
-old b
+new a
+new b
";
    let spans = parse_hunks(diff);
    assert_eq!(
        spans,
        vec![
            ChangeSpan {
                start: 1,
                end: 3,
                kind: ChangeKind::Added
            },
            ChangeSpan {
                start: 12,
                end: 13,
                kind: ChangeKind::Removed
            },
            ChangeSpan {
                start: 18,
                end: 20,
                kind: ChangeKind::Modified
            },
        ]
    );
}

/// A hunk with no comma means a single line — the most common one-line edit.
#[test]
fn a_count_less_header_means_one_line() {
    let spans = parse_hunks("@@ -5 +5 @@\n-a\n+b\n");
    assert_eq!(
        spans,
        vec![ChangeSpan {
            start: 5,
            end: 6,
            kind: ChangeKind::Modified
        }]
    );
}

/// A deletion at the very top reports `+0`, which must not underflow to line 0.
#[test]
fn deletion_at_the_top_of_the_file_clamps_to_line_one() {
    let spans = parse_hunks("@@ -1,2 +0,0 @@\n-a\n-b\n");
    assert_eq!(
        spans,
        vec![ChangeSpan {
            start: 1,
            end: 2,
            kind: ChangeKind::Removed
        }]
    );
}

/// Garbage must never panic or produce spans — markers are best-effort.
#[test]
fn malformed_input_yields_no_spans() {
    for junk in [
        "",
        "not a diff",
        "@@ nonsense @@",
        "@@ -x,y +z,w @@",
        "@@ -1,1 @@",
    ] {
        assert!(parse_hunks(junk).is_empty(), "junk: {junk:?}");
    }
}
