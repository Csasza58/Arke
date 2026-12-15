//! The submenus of the window's own menus (a drive's or a folder's in the sidebar and on Home, a
//! heading's, a bar's; `workspace/sidebar/menu.rs`): drawn and walked as the file list's menu's
//! submenus are, by the same code.
//!
//! The window's menu is a single level of its own. A submenu of it is a menu here whose first
//! level is that one ([`SideMenu::parent`], drawn there) with one row, open: the level beside it
//! is drawn, and its hover, keys, pins and nested submenus work, as under any other row. "More
//! options" holds the Windows menu of the folder clicked; the others list rows of the window's,
//! which runs the one picked ([`ExplorerEvent::SideMenu`]).

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;

use gpui::{AnyElement, Bounds, Context, FocusHandle, Pixels, Point, SharedString, Window};
use rust_i18n::t;

use super::{ContextMenu, LevelPopup, MenuCommand, MenuEntry, item, placeholder, text_row};
use crate::assets::Icon;
use crate::explorer::{Explorer, ExplorerEvent};
use crate::shell::Access;

/// The window's menu a submenu belongs to.
pub(crate) struct SideMenu {
    /// Which menu: its popup's number.
    pub(crate) serial: u64,
    /// The popup it is drawn in.
    pub(crate) parent: Rc<crate::popup::PopupState>,
    /// Where the row that opens the submenu is, in that popup.
    pub(crate) row: Rc<dyn Fn() -> Option<Bounds<Pixels>>>,
    /// What has that menu's keys: the keyboard goes back there.
    pub(crate) focus: FocusHandle,
    /// Set as the pointer comes onto a row of the submenu: a row of the window's menu it crossed
    /// on its way doesn't close it.
    pub(crate) entered: Rc<Cell<bool>>,
    /// Set when the submenu closed to go back to that menu (Left, Esc), which then stays open.
    pub(crate) back: Rc<Cell<bool>>,
}

/// A row of a submenu that the window runs.
pub(crate) struct SideRow {
    pub(crate) label: SharedString,
    pub(crate) access: Option<Access>,
    pub(crate) icon: Option<Icon>,
}

/// What a submenu holds.
pub(crate) enum SideRows {
    /// The Windows menu of a folder or drive.
    Windows(PathBuf),
    /// Rows the window runs.
    Own(Vec<SideRow>),
}

/// Windows' rows left out of "More options" for a folder clicked in the sidebar or on Home: the
/// ones the window's menu has (Open is a click), and the ones that act on files picked in a list
/// (Cut, Paste, Rename, Delete), which File Explorer itself runs, not the menu.
const LEFT_OUT: [MenuCommand; 11] = [
    MenuCommand::Open,
    MenuCommand::OpenInNewTab,
    MenuCommand::OpenInNewWindow,
    MenuCommand::OpenTerminal,
    MenuCommand::Cut,
    MenuCommand::Copy,
    MenuCommand::Paste,
    MenuCommand::Rename,
    MenuCommand::Delete,
    MenuCommand::CopyPath,
    MenuCommand::Properties,
];

impl Explorer {
    /// Opens the submenu of row `label` of the window's menu `side`, holding `rows`. `by_key`:
    /// opened from the keyboard, so its first row is picked and the access keys are underlined.
    /// `position` is where that menu was opened, for the windows Windows' commands open.
    pub(crate) fn open_side_menu(
        &mut self,
        side: SideMenu,
        label: SharedString,
        rows: SideRows,
        by_key: bool,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_early_menu();
        self.release_shell_menu();
        let shell = matches!(rows, SideRows::Windows(_));
        // The first level isn't drawn here: its rows only say what Windows' menu repeats.
        let (mut entries, targets, children) = match rows {
            SideRows::Windows(path) => (
                LEFT_OUT
                    .into_iter()
                    .map(|command| item("", None, command))
                    .collect(),
                vec![(path, true)],
                vec![placeholder(t!("menu.loading"))],
            ),
            SideRows::Own(rows) => {
                let children = rows.into_iter().enumerate().map(|(ix, row)| {
                    let mut entry = text_row(row.label, None, MenuCommand::Side(ix), true);
                    entry.access = row.access;
                    entry.glyph = row.icon;
                    MenuEntry::Item(entry)
                });
                (Vec::new(), Vec::new(), children.collect())
            }
        };
        let row = entries.len();
        entries.push(MenuEntry::Submenu {
            label,
            access: None,
            enabled: true,
            icon: None,
            glyph: None,
            children,
            shell,
            lazy: None,
            key: None,
            pin: None,
        });
        let mut menu = ContextMenu::new(position, entries, cx.focus_handle(), targets);
        menu.shell_slot = shell.then_some(row);
        menu.open = vec![row];
        menu.popups.push(LevelPopup {
            path: Vec::new(),
            state: Rc::clone(&side.parent),
        });
        menu.side = Some(side);
        // It opened under a pointer that moved there, or by a key.
        menu.pointer_moved = true;
        if by_key {
            menu.highlighted = menu.level(1).iter().position(MenuEntry::selectable);
            menu.keyboard = true;
            menu.cues.pressed();
        }
        if shell {
            self.request_shell_menu(&mut menu);
        }
        window.focus(&menu.focus, cx);
        self.show_menu(menu, window, cx);
    }

    /// The submenu of the window's menu `serial`, if it is open.
    pub(crate) fn side_menu_open(&self, serial: u64) -> bool {
        self.side_menu().is_some_and(|side| side.serial == serial)
    }

    fn side_menu(&self) -> Option<&SideMenu> {
        self.context_menu.open.as_ref()?.side.as_ref()
    }

    /// Whether an open submenu of the window's menu has the keyboard.
    pub(crate) fn side_menu_has_keys(&self, window: &Window) -> bool {
        self.side_menu().is_some()
            && self
                .context_menu
                .open
                .as_ref()
                .is_some_and(|menu| menu.focus.is_focused(window))
    }

    /// Whether the submenu opened to the left of the window's menu.
    pub(crate) fn side_menu_opens_left(&self) -> bool {
        self.side_menu().is_some()
            && self
                .context_menu
                .open
                .as_ref()
                .and_then(|menu| menu.popups.get(1))
                .is_some_and(|popup| popup.state.opens_left())
    }

    /// What an open submenu of the window's menu keeps in the window (`render_context_menu`),
    /// drawn by the window beside its menu: this pane may be under a page.
    pub(crate) fn render_side_menu(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.side_menu()?;
        self.render_menu_keys(cx)
    }

    /// The window's menu closed its submenu (another row, or the menu itself went).
    pub(crate) fn close_side_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.side_menu().is_some() {
            self.close_menu(window, cx);
        }
    }

    /// Left or Esc in the submenu's first level: back to the window's menu, which takes the
    /// keyboard. `false` elsewhere.
    pub(super) fn leave_side_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let first_level = self
            .context_menu
            .open
            .as_ref()
            .is_some_and(|menu| menu.open.len() == 1);
        let Some(side) = self.side_menu().filter(|_| first_level) else {
            return false;
        };
        side.back.set(true);
        self.close_menu(window, cx);
        true
    }

    /// The keyboard leaves `menu`: to the window's menu for a submenu of it (unless something
    /// else took it meanwhile), else to the file list.
    pub(super) fn give_back_keys(
        &self,
        menu: &ContextMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &menu.side {
            Some(side) if menu.focus.is_focused(window) => window.focus(&side.focus, cx),
            Some(_) => {}
            None => window.focus(&self.list_focus, cx),
        }
    }

    /// Row `ix` of a submenu of the window's menu was picked: the window runs it.
    pub(super) fn run_side_row(ix: usize, cx: &mut Context<Self>) {
        cx.emit(ExplorerEvent::SideMenu(ix));
    }
}
