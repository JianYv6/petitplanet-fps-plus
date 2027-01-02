//! 系统托盘：左键显示窗口，菜单提供显示 / 启动游戏 / 退出。

use std::cell::{Cell, RefCell};

use muda::{Menu, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

pub struct TrayHandle {
    icon: TrayIcon,
    pub show_id: muda::MenuId,
    pub launch_id: muda::MenuId,
    pub update_id: muda::MenuId,
    pub quit_id: muda::MenuId,
    launch_item: MenuItem,
    update_item: MenuItem,
    last_launch_enabled: Cell<bool>,
    last_launch_label: RefCell<String>,
    last_update_enabled: Cell<bool>,
    last_update_label: RefCell<String>,
    last_tooltip: RefCell<String>,
}

impl TrayHandle {
    pub fn set_tooltip(&self, text: &str) {
        if self.last_tooltip.borrow().as_str() == text {
            return;
        }
        let _ = self.icon.set_tooltip(Some(text));
        *self.last_tooltip.borrow_mut() = text.to_string();
    }

    pub fn set_launch_state(&self, enabled: bool, label: &str) {
        let changed_enabled = self.last_launch_enabled.get() != enabled;
        let changed_label = self.last_launch_label.borrow().as_str() != label;
        if changed_enabled {
            self.launch_item.set_enabled(enabled);
            self.last_launch_enabled.set(enabled);
        }
        if changed_label {
            self.launch_item.set_text(label);
            *self.last_launch_label.borrow_mut() = label.to_string();
        }
    }

    pub fn set_update_state(&self, enabled: bool, label: &str) {
        let changed_enabled = self.last_update_enabled.get() != enabled;
        let changed_label = self.last_update_label.borrow().as_str() != label;
        if changed_enabled {
            self.update_item.set_enabled(enabled);
            self.last_update_enabled.set(enabled);
        }
        if changed_label {
            self.update_item.set_text(label);
            *self.last_update_label.borrow_mut() = label.to_string();
        }
    }
}

pub fn create() -> Option<TrayHandle> {
    use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;

    // 通知区的格子是系统写死的：100% 缩放 16px、125% 是 20px。
    // 原来直接把 96×96 方画布的鱼缩到 64 再交给系统，鱼只占画布 38% 高，
    // 最后落到 16px 里只有 6px 高的细条——所以改用「圆角方块 + 白色鱼剪影」的徽标，
    // 整块填满格子，小尺寸下才立得住。
    // 这里按当前 DPI 直接算出真实像素数再缩放，避开系统二次重采样把边缘糊掉。
    let scale = unsafe { GetDpiForSystem() }.max(96) as f32 / 96.0;
    let px = (16.0 * scale).round().max(16.0) as u32;
    let img = image::load_from_memory(include_bytes!("../assets/tray_badge.png"))
        .ok()?
        .resize(px, px, image::imageops::FilterType::Lanczos3)
        .to_rgba8();
    let (w, h) = img.dimensions();
    let icon = Icon::from_rgba(img.into_raw(), w, h).ok()?;

    let menu = Menu::new();
    let show = MenuItem::new("显示主界面", true, None);
    let launch_label = "启动游戏";
    let launch = MenuItem::new(launch_label, true, None);
    let update_label = "检查更新";
    let update = MenuItem::new(update_label, true, None);
    let quit = MenuItem::new("退出", true, None);
    let _ = menu.append_items(&[
        &show,
        &launch,
        &update,
        &PredefinedMenuItem::separator(),
        &quit,
    ]);

    let show_id = show.id().clone();
    let launch_id = launch.id().clone();
    let update_id = update.id().clone();
    let quit_id = quit.id().clone();

    let tray_icon = TrayIconBuilder::new()
        .with_icon(icon)
        .with_tooltip("PetitPlanet FPS+")
        .with_menu(Box::new(menu))
        .build()
        .ok()?;

    Some(TrayHandle {
        icon: tray_icon,
        show_id,
        launch_id,
        update_id,
        quit_id,
        launch_item: launch,
        update_item: update,
        last_launch_enabled: Cell::new(true),
        last_launch_label: RefCell::new(launch_label.to_string()),
        last_update_enabled: Cell::new(true),
        last_update_label: RefCell::new(update_label.to_string()),
        last_tooltip: RefCell::new("PetitPlanet FPS+".to_string()),
    })
}

pub fn set_tooltip(tray: Option<&TrayHandle>, text: &str) {
    if let Some(t) = tray {
        t.set_tooltip(text);
    }
}
