# 交接说明 / Handover

本压缩包是 《星布谷地》(Petit Planet) 帧率解锁器 **PetitPlanet FPS+** 的完整 Rust 工程源码。
开发中断在这里，下一位接手者请先读本文。

---

## 一、这是什么

给游戏 `PetitPlanet.exe` 解锁帧率上限的 Windows GUI 工具。
单文件 exe、无外部依赖、Win11 亚克力毛玻璃界面、MiSans 字体。

**原理**：游戏用 Unity 写的，帧率上限存在 `UnityPlayer.dll` 的 `.data` 段一个全局 float 里，
游戏每帧从它读值决定渲染帧率。工具用 `WriteProcessMemory` 把目标值写进去即可。

关键地址（当前游戏版本有效）：

- `UnityPlayer.dll + 0x1E01E60` — 目标 float 变量（已知 RVA）
- `UnityPlayer.dll + 0x68B40` — getter 函数，特征码匹配用

特征码（getter 的函数体，用于版本更新后重新定位）：

```
8B 05 <disp32> C3 CC CC CC CC CC CC CC CC 89 0D <disp32> C3
```

匹配到后由 `disp32`（RIP 相对位移）反算回变量真实地址。
护栏值域 `20..=1000`，写入间隔 500ms，每次写前校验原值仍在值域内（防游戏重置后写脏数据）。

## 二、当前完成度

| 模块 | 状态 |
|---|---|
| 引擎（找进程 / 定位 / 写入 / 护栏） | 完成，宿主机单测 4/4 通过 |
| Slint 横屏 UI（900×560） | 完成 |
| MiSans 字体子集 + 内嵌注册 | 完成 |
| 鱼图标（七档 ico + 1024 png） | 完成 |
| 托盘、免管理员 UAC manifest | 完成 |
| **Win11 亚克力 + 原生圆角** | **改了但没编译通过，见下** |
| GitHub 仓库打包 | 未做 |
| exe 交付 | 未完成 |

## 三、接手第一件事：修编译错误

最后一次构建（Linux → MSVC cross，`cargo xwin`）报了一个未解决的导入错误：

```
error[E0432]: unresolved import ...
```

原日志已丢，重新构建即可复现：

```bash
cargo install cargo-xwin          # 首次
rustup target add x86_64-pc-windows-msvc
cargo xwin build --release --target x86_64-pc-windows-msvc
```

极可能是 `src/platform/frame.rs` 顶部的 `windows-sys` 导入路径不对
（`MONITORINFO` / `GetMonitorInfoW` / `MonitorFromWindow` 属于 `Win32::Graphics::Gdi`，
`CBT_CREATEWNDW` / `NCCALCSIZE_PARAMS` / `HCBT_*` 属于 `Win32::UI::WindowsAndMessaging`，
`SetWindowSubclass` / `DefSubclassProc` / `RemoveWindowSubclass` 属于 `Win32::UI::Shell`）。
逐条按编译器提示挪模块即可，纯体力活。

## 四、为什么必须用 Skia 渲染器（重点，别再踩坑）

前面走过一次弯路：用 `renderer-femtovg`（OpenGL）+ `no-frame` + `DwmSetWindowAttribute(SYSTEMBACKDROP_TYPE)`
想做亚克力，结果**只有透明、没有模糊、也没有圆角**。

原因：OpenGL 渲染窗口的像素不进 DWM 的逐像素 alpha 合成通道，
系统 backdrop 材质画不出来，而 API 还返回 S_OK 骗过判断。

正解（本工程已改为这套）：

1. `slint` 特性用 `renderer-skia`，**不要** `renderer-femtovg` / `renderer-software`
2. 窗口 `no-frame: true` + `background: transparent`
3. CBT Hook（`WH_CBT`）在 `HCBT_ACTIVATE` 首帧之前注入 DWM 属性，避免闪烁
4. `DwmExtendFrameIntoClientArea` 底边 1px 延伸 → 触发 DWM 原生窗口阴影
5. `SetWindowSubclass` 拦 `WM_NCCALCSIZE` 返回 0 → 视觉无边框但 DWM 仍按正常窗口对待，
   原生圆角才生效；最大化时手动把 `rgrc[0]` 设为 `rcWork` 修正
6. `DWMWA_SYSTEMBACKDROP_TYPE = 3`（Acrylic）、`DWMWA_WINDOW_CORNER_PREFERENCE = 2`（Round）

这套机制参考并移植自 MIT 模板 <https://github.com/Secrtect/slint-windows-mica-template>，
对应代码在 `src/platform/frame.rs`（含 CBT Hook 与子类化进程）。

## 五、构建环境

- **不能**用 mingw（`x86_64-pc-windows-gnu`）：Skia 在该目标下没有预编译包
- 必须 MSVC 目标；Linux 上靠 `cargo-xwin` 自动下载 Windows SDK/CRT
- 非 Windows 宿主交叉编译时，`build.rs` 会用 `llvm-rc` 生成 `.res` 直接喂给 `lld-link`
  （`winres` 会去找 Windows 的 `rc.exe`，交叉时找不到）
- 注意 `llvm-rc` 的 VERSIONINFO **不吃非 ASCII 字符**，版本信息里别写中文和 `—`
- 在原生 Windows 上直接 `cargo build --release` 即可，走 `winres` 分支

依赖：`apt install clang lld llvm`，`cargo install cargo-xwin`

## 六、UI 结构

- `ui/app.slint` — 全部界面，900×560 固定横屏
  - 左侧 330px 状态卡：呼吸灯四态（等待/已连接/解锁中/护栏暂停）、72px 大数字显示内存当前值、PID、定位方式、写入次数
  - 右侧控制区：目标帧率大数字、60/120/144/165/240 胶囊按钮、30–360 滑条、自定义输入框（5–1000，回车应用）、48px 渐变主按钮、托盘复选框
  - 自绘 44px 标题栏，拖动走 `WM_NCLBUTTONDOWN`
  - 粉白蓝双径向光晕
- 字体：`MiSans Medium`（正文）/ `MiSans Demibold`（标题），运行期 `AddFontMemResourceEx` 注册
  子集按 `assets/subset_chars.txt` 裁剪，**新增界面文字要重新生成子集**，否则出豆腐块

重新生成字体子集：

```bash
pyftsubset assets/MiSans-Medium.ttf --text-file=assets/subset_chars.txt \
  --output-file=assets/MiSans-Medium.subset.ttf --layout-features='*' --no-hinting
```

## 七、已知待办

1. 修上面那个 E0432，编译出 exe
2. 实机验证：亚克力模糊是否真的出来、圆角是否平滑、最大化是否贴边正确
3. 界面文字对比度（上一版灰字在亮色毛玻璃上偏淡，已调深但未验证）
4. `Cargo.toml` 的 `repository` 已指向 <https://github.com/JianYv6/petitplanet-fps-plus>
5. 仓库已上线（public，只有源码；暂未打 zip、暂未做 Release）

## 八、说明

- 打包时已排除 `target/`、`MiSans.zip`（227MB 原包）、完整 ttf 原件、旧 exe
- 仓库里 `assets/` 保留的是**子集 ttf**和图标，够编译
- 旧 exe 是 OpenGL 那版（透明无模糊），已丢弃，不要拿它当基准
- 本项目为个人学习用途，图标素材版权归米哈游所有，见 `DISCLAIMER.md`