//! The app's menus where no system menu bar shows them, as on Linux: a title
//! bar button opens what macOS has in its menu bar.

use gpui::{Action, App, Context, MenuItem, Pixels, Point, Window};

use super::{Command, Item};
use crate::model::AppModel;

impl AppModel {
    pub(crate) fn open_app_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.app_menu.clear();
        let items = crate::menus()
            .into_iter()
            .filter_map(|menu| {
                let rows = self.app_menu_rows(menu.items);
                (!rows.is_empty()).then(|| Item::submenu(menu.name, rows))
            })
            .collect();
        self.open_menu(items, position, window, cx);
    }

    /// A menu's rows, without what only a system menu bar can do: its own
    /// submenus, and the text field actions, which need the field's focus.
    fn app_menu_rows(&mut self, items: Vec<MenuItem>) -> Vec<Item> {
        let mut rows = Vec::new();
        let mut separate = false;
        for item in items {
            match item {
                MenuItem::Separator => separate = !rows.is_empty(),
                MenuItem::Action {
                    name,
                    action,
                    os_action: None,
                    ..
                } => {
                    let row = Item::action(name, Command::App(self.app_menu.len()));
                    self.app_menu.push(action);
                    rows.push(if std::mem::take(&mut separate) {
                        row.separated()
                    } else {
                        row
                    });
                }
                _ => {}
            }
        }
        rows
    }
}

/// The keys that run `action`, as the menu shows them.
pub(super) fn keys(action: &dyn Action, cx: &App) -> Option<String> {
    let bindings = cx.key_bindings();
    let bindings = bindings.borrow();
    let binding = bindings.bindings_for_action(action).next()?;
    let keys: Vec<_> = binding
        .keystrokes()
        .iter()
        .filter_map(|key| {
            muxy_ui::shortcuts::parse_keystroke(&key.unparse(muxy_ui::shortcuts::host_os())).ok()
        })
        .map(|key| key.display(muxy_ui::shortcuts::host_os()).to_string())
        .collect();
    (!keys.is_empty()).then(|| keys.join(" "))
}
