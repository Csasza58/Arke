//! GPUI tests for a tab following its folder when the folder, or one above it, is renamed
//! (#690): in Properties, or in File Explorer. A deleted folder is not followed.

use arke_core::Location;

use super::*;

fn rename(cx: &mut VisualTestContext, from: &str, to: &str) {
    cx.cx.update(|cx| {
        crate::workspace::follow_rename_everywhere(Path::new(from), Path::new(to), cx);
    });
}

fn back_of(cx: &mut VisualTestContext, view: &Entity<Explorer>) -> Option<Location> {
    view.update(cx, |v, _| v.history.back_target().cloned())
}

/// The folder shown is renamed: the tab, its path bar and its way back follow it, and the new
/// folder's own contents are listed.
#[gpui::test]
fn a_shown_folder_that_is_renamed_is_followed(cx: &mut TestAppContext) {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\a", vec![dir("x")]);
    fs.insert_dir(r"C:\a\x", vec![file("old.txt", 1)]);
    let (ws, cx) = setup_workspace(cx, Arc::clone(&fs), r"C:\a");
    let view = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &view, "load", loaded(r"C:\a"));
    view.update(cx, |v, cx| {
        v.navigate(PathBuf::from(r"C:\a\x"), NavKind::New, cx);
    });
    wait_until(cx, &view, "x", loaded(r"C:\a\x"));

    fs.insert_dir(r"C:\a\y", vec![file("old.txt", 1)]);
    rename(cx, r"C:\a\x", r"C:\a\y");
    wait_until(cx, &view, "y", loaded(r"C:\a\y"));
    view.update(cx, |v, _| {
        assert_eq!(v.display_path(), Some(Path::new(r"C:\a\y")));
        assert_eq!(v.error, None, "no error for the old name");
        assert!(v.failed.is_none());
    });
    assert_eq!(back_of(cx, &view), Some(Location::Folder(r"C:\a".into())));
}

/// A folder above the one shown is renamed: the tab keeps the rest of its path, and so does
/// every entry of its history that was under the folder.
#[gpui::test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_renamed_ancestor_is_followed(cx: &mut TestAppContext) {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\a\b", vec![dir("c")]);
    fs.insert_dir(r"C:\a\b\c", vec![file("f.txt", 1)]);
    let (ws, cx) = setup_workspace(cx, Arc::clone(&fs), r"C:\a\b");
    let view = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &view, "load", loaded(r"C:\a\b"));
    view.update(cx, |v, cx| {
        v.navigate(PathBuf::from(r"C:\a\b\c"), NavKind::New, cx);
    });
    wait_until(cx, &view, "c", loaded(r"C:\a\b\c"));

    fs.insert_dir(r"C:\z\b", vec![dir("c")]);
    fs.insert_dir(r"C:\z\b\c", vec![file("f.txt", 1)]);
    rename(cx, r"C:\a", r"C:\z");
    wait_until(cx, &view, "moved", loaded(r"C:\z\b\c"));
    assert_eq!(back_of(cx, &view), Some(Location::Folder(r"C:\z\b".into())));
    // Back opens the renamed folder, not the old path.
    view.update(cx, |v, cx| {
        v.navigate(PathBuf::from(r"C:\z\b"), NavKind::Back, cx);
    });
    wait_until(cx, &view, "back", loaded(r"C:\z\b"));
}

/// Every tab showing the folder follows, not just the active one; a tab elsewhere stays.
#[gpui::test]
fn every_tab_showing_the_folder_follows(cx: &mut TestAppContext) {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\a\x", vec![file("f.txt", 1)]);
    fs.insert_dir(r"C:\other", vec![file("g.txt", 1)]);
    let (ws, cx) = setup_workspace(cx, Arc::clone(&fs), r"C:\a\x");
    let first = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &first, "load", loaded(r"C:\a\x"));
    for path in [r"C:\a\x", r"C:\other"] {
        ws.update_in(cx, |ws, window, cx| {
            let at = ws.tab_views().count();
            ws.open_tab(PathBuf::from(path), at, true, window, cx);
        });
        let view = ws.update(cx, |ws, _| ws.active_view().clone());
        wait_until(cx, &view, path, loaded(path));
    }
    let views: Vec<_> = ws.update(cx, |ws, _| ws.tab_views().cloned().collect());

    fs.insert_dir(r"C:\a\y", vec![file("f.txt", 1)]);
    rename(cx, r"C:\a\x", r"C:\a\y");
    wait_until(cx, &views[0], "first", loaded(r"C:\a\y"));
    wait_until(cx, &views[1], "second", loaded(r"C:\a\y"));
    wait_until(cx, &views[2], "other", loaded(r"C:\other"));
}

/// A folder that is deleted is not a rename: the tab doesn't follow an unrelated rename, and the
/// refresh that finds it gone goes up to the nearest folder still there, as any deleted folder
/// shown does.
#[gpui::test]
#[cfg_attr(not(windows), ignore = "written with Windows paths")]
fn a_deleted_folder_is_not_followed(cx: &mut TestAppContext) {
    let fs = FakeFs::new();
    fs.insert_dir(r"C:\a", vec![dir("x")]);
    fs.insert_dir(r"C:\a\x", vec![file("f.txt", 1)]);
    let (ws, cx) = setup_workspace(cx, Arc::clone(&fs), r"C:\a\x");
    let view = ws.update(cx, |ws, _| ws.active_view().clone());
    wait_until(cx, &view, "load", loaded(r"C:\a\x"));

    fs.remove_dir(Path::new(r"C:\a\x"));
    rename(cx, r"C:\elsewhere", r"C:\renamed");
    view.update(cx, |v, cx| {
        v.navigate(PathBuf::from(r"C:\a\x"), NavKind::Refresh, cx);
    });
    wait_until(cx, &view, "the tab leaves the deleted folder", |v| {
        v.display_path() != Some(Path::new(r"C:\a\x"))
    });
    view.update(cx, |v, _| {
        assert_eq!(v.display_path(), Some(Path::new(r"C:\a")));
    });
}
