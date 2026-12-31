# 交接说明 / Handover

《星布谷地》(Petit Planet) 帧率解锁器 **PetitPlanet FPS+**（当前 v0.5，Rust + Slint）的工程说明。
接手或让模型继续改之前先读本文与 `README.md`。

## 一、原理

- 游戏基于 Unity，帧率上限是 `UnityPlayer.dll` 数据段里的一个 int32 全局变量（`Application.targetFrameRate`）。
- 已知 RVA `UnityPlayer.dll + 0x1E01E60`（读值须落在 `20..=1000` 护栏内）；失效时按 getter/setter 特征码重新定位：

  ```
  8B 05 ?? ?? ?? ??   mov eax, [rip+disp]   ; getter
  C3                  ret
  CC × 9              对齐填充
  89 0D ?? ?? ?? ??   mov [rip+disp], ecx   ; setter
  C3                  ret
  ```

- 只做 `ReadProcessMemory` / `WriteProcessMemory`，不注入、不挂钩子、不改游戏文件与注册表。
- 引擎线程每 50ms 读一次值，发现被游戏写回（切图、结算）才补写（写入间隔 `WRITE_INTERVAL_MS`）；
  停止 / 退出时按 `RestoreTracker` 仅在内存仍持有本工具写入值时还原游戏原值。
  详见 `src/engine/{process,locate,writer}.rs`（含单测）。

## 二、模块地图

| 路径 | 职责 |
|---|---|
| `src/main.rs` | 入口；挂 `slint::include_modules!()` |
| `src/app.rs` | 应用主流程：`run()`、`poll` 100ms 轮询、`GlassState`/`sync_glass`（30fps 贴图调度）、`restore/clear_render_caches`（最小化/收托盘释放与恢复）、`DockMotion` 滑块弹簧、`anim_fx` 16ms 动效、`apply_aurora` 流光（移植 HyperOS OS3 `BgEffectPainter`：四团锚点嵌套相位正弦摆动、三阶段配色 `[colors2 均衡 → colors1 粉浓 → colors3 蓝浓]` 每 3.3s 五次平滑轮换）、`show_window/hide_to_tray/minimize_to_taskbar` |
| `src/glass.rs` | CPU 玻璃渲染器 v1（小控件：输入框/应用/启动游戏/设置）+ 背景贴图（移植官方 `OS3_BG_FRAG`：四团 `radius≈DESIGN_W` 的 smoothstep 光幕顺序 mix 后按合成 alpha 归一化不留白缝，再叠 256 格周期 Perlin 丝绸雾做局部去饱和与提亮；固定完全不透明、亮度型抖动直接输出 alpha=255 的 RGBA8）+ `SceneField`（4px 网格背景场）+ 布局常量（`CARD/PROGRESS_TRACK/INPUT/APPLY/LAUNCH/SETTINGS/DOCK`） |
| `src/lens_glass.rs` | Lens 光学配方渲染器 v2（左大卡片、进度条轨道、dock 选中滑块），按 `px_scale` 设备像素光栅化 |
| `src/config.rs` | `%APPDATA%\PetitPlanetFPS+\config.ini` 读写、旧版游戏目录配置迁移（窗口透明功能已删除，旧 ini 残留的 `window_opacity` 键被直接忽略、重写时不再输出） |
| `src/tray.rs` | 托盘图标与菜单（显示 / 启动游戏 / 退出） |
| `src/engine/` | 找进程、定位地址、写入引擎线程 |
| `src/platform/attributes.rs` | DWM 属性（暗色 / 圆角 / 亚克力）与系统深浅色检测 |
| `src/platform/borderless.rs` | 无边框窗口子类化：标题栏按钮命中、拖拽、边缘拉伸、Snap 命中、`WM_SIZE/WM_SHOWWINDOW` 恢复贴图钩子 |
| `src/platform/controls.rs` | `WindowControls` 全局单例适配器（拖拽 / 双击绑定；关闭与最小化由 `app.rs` 绑定） |
| `src/platform/effects.rs` | 仅保留 `apply_mica_effect` 视觉标记；窗口透明功能及其 DWM BlurBehind/backdrop 代码已整体移除，窗口固定完全不透明 |
| `src/platform/single_instance.rs` | 单实例互斥 + 二次启动唤醒已有实例 |
| `src/platform/display.rs` | 按鼠标所在显示器 DPI 居中窗口、防超屏 |
| `ui/app.slint` / `ui/titlebar.slint` | 界面（900×560 设计尺寸，整体 `transform-scale: ui-scale`）与自绘标题栏 |

## 三、开发约定 / 坑

- **改前先备份**：`backups/` 下按 `src_<path>.bak_<tag>` 命名；不要动 `backups/` 以外历史文件。
- **不要主动 git push / 触发 CI**：只在用户明确说「上传 / 推上去 / 发布」时才推送。
- **坐标双份**：`glass.rs` 里的 `Rect` 常量与 `ui/app.slint` 的绝对定位必须一一对应；
  进度条轨道统一用 `glass::PROGRESS_TRACK`，不要在两处各写一份数字。
- **px_scale**：背景贴图、卡片、进度条轨道、dock 滑块都传 `px_scale_of(ui)`（ui_scale × 窗口 DPI）；
  任何新贴图写死 1.0 都会在高 DPI / 界面放大时发糊。
- **贴图生命周期**：最小化 / 收托盘由 `poll` 对账 `show_running` → `clear_render_caches`；
  恢复走 `restore_render_caches`（`trigger_tiles_restore` 由 `WM_SIZE/WM_SHOWWINDOW` 钩子与 `show_window` 同步触发）。
  新增 tile 时 `clear_render_caches` 与恢复清单要同步加。
- **原生窗口初始化**：不用 CBT Hook。统一走 `app.rs::setup_native_window`（`ui.show()` 后调一次，
  `poll` 在 `window_shown && hwnd_cell == 0` 时兜底重试；`show_window` 首次开窗也调它），
  拿到 HWND 后只做一次 `restore_native_frame` + `window_attributes` + `frame.apply_to_hwnd`。
  枚举兜底必须严格匹配标题 `"PetitPlanet FPS+"` 且宽度 ≥ 400——进程里有 18×18 的可见辅助窗口，误挂子类化会导致标题栏按钮全失灵、背景材质错乱。
- **构建**：MSVC 工具链 + `.cargo/config.toml` 指定的 `link.exe`；`cargo clippy --release -- -W clippy::all` 须 0 警告；
  `[profile.release]` 为 `opt-level="z", lto, codegen-units=1, panic="abort", strip`。
  带 `requireAdministrator` manifest 的产物在普通权限会话里无法直接运行（`os error 740`），实机验证放到管理员会话。
- `config::log_event` 已移除；调试日志统一走 `app.rs::log()`，仅当环境变量 `PETITPLANET_DEBUG` 存在时写 `%TEMP%\PetitPlanetFPS+.log`。

## 四、发布

- 默认不发版：本地编译产物复制到交付目录即可；GitHub Release 由 tag 触发的 `.github/workflows/release.yml` 构建。
- `assets/` 内嵌 MiSans 子集字体与图标；`icon.ico` / `app.manifest` 由 `build.rs` 直接调 `rc.exe` 编译进资源。
