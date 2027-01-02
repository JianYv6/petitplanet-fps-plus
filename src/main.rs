#![cfg_attr(all(target_os = "windows", not(test)), windows_subsystem = "windows")]

mod config;
mod engine;
mod glass;
mod lens_glass;
mod par_pool;
#[cfg(target_os = "windows")]
mod platform;
mod sys_info;
mod updater;

#[cfg(target_os = "windows")]
mod app;
#[cfg(target_os = "windows")]
mod tray;

// Slint 生成的类型挂到 crate 根（模板平台层按 crate::AppWindow 引用）
slint::include_modules!();

fn main() {
    #[cfg(target_os = "windows")]
    app::run();

    #[cfg(not(target_os = "windows"))]
    eprintln!("PetitPlanet FPS+ 仅支持 Windows。");
}
