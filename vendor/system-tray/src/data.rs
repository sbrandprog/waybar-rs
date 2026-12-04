use crate::{
    item::StatusNotifierItem,
    menu::{MenuDiff, MenuItem, MenuItemUpdate, TrayMenu},
};
use std::sync::{Arc, Mutex};

#[cfg(feature = "data")]
use {crate::client::UpdateEvent, tracing::debug};

#[cfg(feature = "data")]
pub type BaseMap = std::collections::HashMap<String, (StatusNotifierItem, Option<TrayMenu>)>;

#[cfg(not(feature = "data"))]
type BaseMap = std::collections::HashSet<String>;

#[derive(Debug, Clone)]
pub(crate) struct TrayItemMap {
    inner: Arc<Mutex<BaseMap>>,
}

impl TrayItemMap {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(BaseMap::default())),
        }
    }

    #[cfg(feature = "data")]
    pub(crate) fn get_map(&self) -> Arc<Mutex<BaseMap>> {
        self.inner.clone()
    }

    pub(crate) fn new_item(&self, dest: String, item: &StatusNotifierItem) {
        let mut lock = self.inner.lock().expect("mutex lock should succeed");
        cfg_if::cfg_if! {
            if #[cfg(feature = "data")] {
                lock.insert(dest, (item.clone(), None));
            }else {
                let _ = item;
                lock.insert(dest);
            }
        }
    }

    pub(crate) fn remove_item(&self, dest: &str) {
        self.inner
            .lock()
            .expect("mutex lock should succeed")
            .remove(dest);
    }

    pub(crate) fn clear_items(&self) -> Vec<String> {
        let mut lock = self.inner.lock().expect("mutex lock should succeed");
        cfg_if::cfg_if! {
            if #[cfg(feature = "data")] {
                lock.drain().map(|(k, _)| k).collect()
            }else {
                lock.drain().collect()
            }
        }
    }

    pub(crate) fn update_menu(&self, dest: &str, menu: &TrayMenu) {
        cfg_if::cfg_if! {
            if #[cfg(feature = "data")] {
                if let Some((_, menu_cache)) = self.inner
                        .lock()
                        .expect("should get lock")
                        .get_mut(dest) {
                    menu_cache.replace(menu.clone());
                } else {
                    // waybar-rs patch: expected if the item went away.
                    tracing::debug!("could not find item in state");
                }
            }else {
                let _ = menu;
                let _ = dest;
            }
        }
    }

    /// waybar-rs patch: merge a `LayoutUpdated(parent != 0)` reply into the
    /// cached root menu instead of replacing it.
    ///
    /// `GetLayout(parent)` returns only the subtree, and `TrayMenu` keeps only
    /// that node's children, so replacing the root cache would turn a submenu
    /// into the item's root menu. Pinging submenus for `aboutToShow` relies on
    /// this merge.
    pub(crate) fn update_submenu(&self, dest: &str, parent: i32, menu: &TrayMenu) {
        cfg_if::cfg_if! {
            if #[cfg(feature = "data")] {
                if parent == 0 {
                    self.update_menu(dest, menu);
                    return;
                }
                let mut lock = self.inner.lock().expect("should get lock");
                let Some((_, Some(root))) = lock.get_mut(dest) else {
                    tracing::debug!("could not find item in state");
                    return;
                };
                if !replace_submenu(&mut root.submenus, parent, &menu.submenus) {
                    // An unknown parent would corrupt the root if applied.
                    tracing::debug!("no submenu with id {parent} in state");
                }
            }else {
                let _ = (menu, parent);
                let _ = dest;
            }
        }
    }

    #[cfg(feature = "data")]
    pub(crate) fn apply_update_event(&self, dest: &str, event: &UpdateEvent) {
        if let Some((item, menu)) = self
            .inner
            .lock()
            .expect("mutex lock should succeed")
            .get_mut(dest)
        {
            match event {
                UpdateEvent::AttentionIcon(icon_name) => {
                    item.attention_icon_name.clone_from(icon_name);
                }
                UpdateEvent::Icon {
                    icon_name,
                    icon_pixmap,
                } => {
                    item.icon_name.clone_from(icon_name);
                    item.icon_pixmap.clone_from(icon_pixmap);
                }
                UpdateEvent::OverlayIcon(icon_name) => item.overlay_icon_name.clone_from(icon_name),
                UpdateEvent::Status(status) => item.status = *status,
                UpdateEvent::Title(title) => item.title.clone_from(title),
                UpdateEvent::Tooltip(tooltip) => item.tool_tip.clone_from(tooltip),
                UpdateEvent::Menu(tray_menu) => *menu = Some(tray_menu.clone()),
                UpdateEvent::MenuConnect(menu) => item.menu = Some(menu.clone()),
                UpdateEvent::MenuDiff(menu_diffs) => {
                    if let Some(menu) = menu {
                        apply_menu_diffs(menu, menu_diffs);
                    }
                }
            }
        } else {
            // waybar-rs patch: expected if the item went away.
            debug!("could not find item in state");
        }
    }
}

pub fn apply_menu_diffs(tray_menu: &mut TrayMenu, diffs: &[MenuDiff]) {
    let mut diff_iter = diffs.iter().peekable();
    tray_menu.submenus.iter_mut().for_each(|item| {
        if let Some(diff) = diff_iter.next_if(|d| d.id == item.id) {
            apply_menu_item_diff(item, &diff.update);
        }
    });
}

fn apply_menu_item_diff(menu_item: &mut MenuItem, update: &MenuItemUpdate) {
    if let Some(label) = &update.label {
        menu_item.label.clone_from(label);
    }
    if let Some(enabled) = update.enabled {
        menu_item.enabled = enabled;
    }
    if let Some(visible) = update.visible {
        menu_item.visible = visible;
    }
    if let Some(icon_name) = &update.icon_name {
        menu_item.icon_name.clone_from(icon_name);
    }
    if let Some(icon_data) = &update.icon_data {
        menu_item.icon_data.clone_from(icon_data);
    }
    if let Some(toggle_state) = update.toggle_state {
        menu_item.toggle_state = toggle_state;
    }
    if let Some(disposition) = update.disposition {
        menu_item.disposition = disposition;
    }
}

/// waybar-rs patch: replace the children of the menu item `parent`, searching
/// recursively. Returns `false` when no such item exists.
#[cfg(feature = "data")]
fn replace_submenu(items: &mut [MenuItem], parent: i32, submenus: &[MenuItem]) -> bool {
    for item in items {
        if item.id == parent {
            item.submenu = submenus.to_vec();
            return true;
        }
        if replace_submenu(&mut item.submenu, parent, submenus) {
            return true;
        }
    }
    false
}

#[cfg(all(test, feature = "data"))]
mod tests {
    use super::replace_submenu;
    use crate::menu::MenuItem;

    fn item(id: i32, child_id: Option<i32>) -> MenuItem {
        MenuItem {
            id,
            submenu: child_id
                .map(|child| vec![MenuItem { id: child, ..Default::default() }])
                .unwrap_or_default(),
            ..Default::default()
        }
    }

    #[test]
    fn replaces_a_nested_submenu_and_keeps_the_root() {
        let mut root = vec![item(1, None), item(2, Some(3))];
        let replacement = vec![MenuItem {
            id: 9,
            ..Default::default()
        }];

        assert!(replace_submenu(&mut root, 2, &replacement));
        assert_eq!(root.len(), 2);
        assert_eq!(root[0].id, 1);
        assert_eq!(root[1].id, 2);
        assert_eq!(root[1].submenu.len(), 1);
        assert_eq!(root[1].submenu[0].id, 9);
    }

    #[test]
    fn rejects_an_unknown_parent() {
        let mut root = vec![item(1, None)];
        assert!(!replace_submenu(&mut root, 42, &[]));
        assert_eq!(root.len(), 1);
    }
}
