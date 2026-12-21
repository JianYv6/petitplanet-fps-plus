//! 系统托盘：左键显示窗口，菜单提供显示 / 退出。

use muda::{Menu, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

pub struct TrayIds(pub muda::MenuId, pub muda::MenuId);

static IDS: std::sync::OnceLock<TrayIds> = std::sync::OnceLock::new();

pub fn create() -> Option<TrayIcon> {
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
    let quit = MenuItem::new("退出", true, None);
    let _ = menu.append_items(&[
        &show,
        &PredefinedMenuItem::separator(),
        &quit,
    ]);
    IDS.set(TrayIds(show.id().clone(), quit.id().clone())).ok();

    TrayIconBuilder::new()
        .with_icon(icon)
        .with_tooltip("PetitPlanet FPS+")
        .with_menu(Box::new(menu))
        .build()
        .ok()
}

pub fn menu_ids() -> (muda::MenuId, muda::MenuId) {
    let ids = IDS.get().expect("tray not created");
    (ids.0.clone(), ids.1.clone())
}

pub fn set_tooltip(tray: Option<&TrayIcon>, text: &str) {
    if let Some(t) = tray {
        let _ = t.set_tooltip(Some(text));
    }
}
