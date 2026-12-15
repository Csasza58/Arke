//! The description follows a file Arke copied or moved, and switching files does not write it.

use std::path::Path;
use std::sync::Arc;

use super::{FakeShell, loaded, setup_fs, wait_until, wait_until_app};
use crate::descriptions::TestDb;
use crate::explorer::Explorer;

fn bytes() -> Vec<u8> {
    let mut bytes = vec![7u8; 200 * 1024];
    bytes[0] = 1;
    let last = bytes.len() - 1;
    bytes[last] = 2;
    bytes
}

fn description_text(view: &gpui::Entity<Explorer>, cx: &mut gpui::VisualTestContext) -> String {
    view.update(cx, |v, cx| v.preview.read(cx).description_text(cx))
}

/// Save on a file, select another file in the same folder, then a copy and a move of it. The
/// field shows the text on the copy and the move, and the other file's selection does not delete
/// it.
#[gpui::test]
fn a_saved_description_follows_a_copy_and_a_move(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let db = TestDb::at(&dir.path().join("descriptions.sqlite"));
    let root = dir.path().join("a");
    let notes = root.join("notes.docx");
    let body = bytes();
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(&notes, &body).unwrap();
    std::fs::write(root.join("other.txt"), b"other").unwrap();
    let start = root.to_str().unwrap();
    let (view, cx) = setup_fs(
        cx,
        Arc::new(arke_core::RealFs),
        Arc::new(FakeShell::default()),
        start,
    );
    wait_until(cx, &view, "load", loaded(start));
    cx.simulate_resize(gpui::size(gpui::px(1400.), gpui::px(900.)));
    view.update(cx, |v, cx| {
        v.display.preview_pane = true;
        cx.notify();
    });
    select(&view, cx, &root, "notes.docx");
    shown(&view, cx, "notes.docx");
    view.update(cx, |v, cx| {
        v.preview.update(cx, |p, cx| {
            p.write_description("kept across a copy".into(), cx);
        });
    });
    let notes_saved = notes.clone();
    wait_until(cx, &view, "saved", move |_| {
        crate::descriptions::get(&notes_saved)
            .ok()
            .and_then(|found| found.map(|d| d.text))
            .as_deref()
            == Some("kept across a copy")
    });

    // Another file in the same folder: the field clears, and nothing is written or deleted.
    select(&view, cx, &root, "other.txt");
    shown(&view, cx, "other.txt");
    wait_until_app(cx, &view, "cleared", |v, cx| {
        v.preview.read(cx).description_text(cx).is_empty()
    });
    assert_eq!(
        crate::descriptions::get(&notes).unwrap().unwrap().text,
        "kept across a copy",
        "selecting another file left the description in place"
    );

    let copied = dir.path().join("b").join("notes.docx");
    std::fs::create_dir_all(copied.parent().unwrap()).unwrap();
    std::fs::copy(&notes, &copied).unwrap();
    select(&view, cx, copied.parent().unwrap(), "notes.docx");
    shown(&view, cx, "notes.docx");
    wait_until_app(cx, &view, "copy", |v, cx| {
        v.preview.read(cx).description_text(cx) == "kept across a copy"
    });

    let moved = dir.path().join("c").join("notes.docx");
    std::fs::create_dir_all(moved.parent().unwrap()).unwrap();
    std::fs::rename(&notes, &moved).unwrap();
    select(&view, cx, moved.parent().unwrap(), "notes.docx");
    shown(&view, cx, "notes.docx");
    wait_until_app(cx, &view, "move", |v, cx| {
        v.preview.read(cx).description_text(cx) == "kept across a copy"
    });
    assert_eq!(description_text(&view, cx), "kept across a copy");
    drop(db);
}

fn select(view: &gpui::Entity<Explorer>, cx: &mut gpui::VisualTestContext, dir: &Path, name: &str) {
    let dir = dir.to_path_buf();
    let name: Arc<str> = Arc::from(name);
    view.update(cx, |v, cx| {
        v.navigate_selecting(dir, arke_core::NavKind::New, Some(name), cx);
    });
}

fn shown(view: &gpui::Entity<Explorer>, cx: &mut gpui::VisualTestContext, name: &str) {
    let name = name.to_owned();
    wait_until_app(cx, view, "shown", move |v, cx| {
        v.preview
            .read(cx)
            .shown()
            .is_some_and(|p| p.entry.name.as_ref() == name)
    });
}
