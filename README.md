# PetitPlanet FPS+

星布谷地（Petit Planet）帧率解锁器 · Rust · 参考小米我的设备界面UI

![界面预览](assets/screenshot.png)

> ⚠️ **使用前必读 [DISCLAIMER.md](DISCLAIMER.md)**：本工具通过读写游戏进程内存工作，
> 违反游戏用户协议，存在封号风险，仅供学习研究，后果自负。

## 下载

[Releases](https://github.com/JianYv6/petitplanet-fps-plus/releases) · 单文件、免安装、无需运行库，双击即用。

## 更新日志

- **v0.5**（0.4 → 0.5 完整更新日志见 [RELEASE_NOTES.md](RELEASE_NOTES.md)）—— *其实只是想更新一下 ui*：
  - **液态玻璃 UI 与 HyperOS 流光**：CPU 逐像素真折射（Lens 光学配方：斜面法线 + Snell 折射 + 边缘色散 + 高光/焦散，无需截屏），左侧大卡片、进度条轨道与选中滑块按设备像素倍率 1:1 光栅化；背景移植小米「我的设备」HyperOS `OS3_BG_FRAG` 流光（四团光幕互混 + Perlin 丝绸柔雾 + 无偏抖动消色带，明暗两套配色）；窗口固定完全不透明（移除窗口透明开关）；`#1E78F4` 进度条直接跟手、果冻弹簧滑块、hover 柔光斑、数字滚轮、非法输入琥珀描边横震、主按钮斜光扫过。
  - **性能与内存**：背景/玻璃贴图渲染改为常驻工作池复用（不再每帧用 `thread::scope` 新建 4 个临时线程，实测前台 CPU 时间占比下降约 26%、私有内存减少约 158 MB，闲时阻塞 0 CPU）；Perlin 哈希 LUT + 参数预算提速；最小化/收进托盘暂停流光并释放贴图与派生缓存，恢复无闪白。
  - **解锁还原与修复**：停止解锁与退出统一写回 `60` 还原（断线重连按 PID 追踪补写）；`KNOWN_RVA` 代码指令交叉校验（失效自动回退特征码扫描）、坏块跳过续扫、按 PID 缓存定位结果；修复护栏/断线重连主按钮状态不同步、固定窗口误显拉伸光标、设置弹窗提示折行挤压按钮等问题（设置弹窗高度 480px）。
- **v0.4** — 合并 PR [#5](https://github.com/JianYv6/petitplanet-fps-plus/pull/5)（停止/退出自动恢复原帧率、单实例防多开并唤醒已有实例、配置文件迁移至 `%APPDATA%`）；按用户习惯定制窗口按钮：`—` 最小化到任务栏，新增标题栏托盘图标按钮收进系统托盘，`✕` 直接关闭程序；修复双击标题栏误最大化、最小化时暂停流光动画；默认目标帧率 120。
- **v0.3** — 合并 PR [#4](https://github.com/JianYv6/petitplanet-fps-plus/pull/4)（无感启动、主界面/托盘快捷启动游戏、关闭游戏自动退出、四级游戏路径自动检测）；配置文件移至游戏目录下的 `PetitPlanetFPS+.ini`，不再在 exe 同目录生成 ini 或日志文件；默认目标帧率 120，版本号同步升至 v0.3。
- **v0.2** — 修复 2560×1440 + 显示缩放 100% 下界面整体向左上偏移的问题（[#1](https://github.com/JianYv6/petitplanet-fps-plus/issues/1)）：`content` 的 `transform-scale` 原点改为左上角，与居中算式对齐；窗口版本号同步更新。
- **v0.1** — 首个预发行版。

## 功能

- 自动检测游戏进程，连接后一键解锁帧率上限
- 预设 60 / 120 / 144 / 165 / 240，滑条微调，自定义 5–1000 任意值
- 已知偏移 + 特征码双重定位，游戏小版本更新后仍可自动找到目标
- 写入护栏：目标地址值越界立即暂停并重新定位，绝不盲写
- 固定不透明的 HyperOS 流光背景、Win11 圆角、明暗模式跟随、内嵌 MiSans 字体
- 窗口按钮分工：新增标题栏托盘图标按钮收进系统托盘继续后台运行，`—` 最小化到任务栏，`✕` 关闭直接退出并写回 60 帧还原；托盘左键或菜单可恢复主界面，托盘右键「退出」真正退出；游戏退出自动等待、重开自动重连
- 停止解锁、托盘退出或关闭程序时统一将游戏帧率上限写回 `60` 还原（断线重连后按进程 PID 追踪补写）
- 主界面与系统托盘快捷「启动游戏」入口，支持自动检测游戏路径（运行中进程 / 米哈游启动器 HYP 注册表 / 卸载注册表 / 常见目录）
- 设置面板支持「无感启动」（启动软件时自动拉起游戏、解锁帧率并零窗口静默驻留托盘）、「启动游戏后最小化到托盘」与「关闭游戏后自动退出」
- 单实例防多开：重复打开程序会自动唤醒并前置已运行的实例（含托盘/静默启动状态）
- 配置文件保存在 Windows 标准应用配置目录 `%APPDATA%\PetitPlanetFPS+\config.ini`（首次启动自动兼容迁移 v0.3 游戏目录下的 `PetitPlanetFPS+.ini`；不污染 exe 所在目录，也不生成事件日志文件）
- 单个 exe，无运行库依赖，双击即用（自动请求管理员权限）

## 原理

游戏基于 Unity，帧率上限即 `Application.targetFrameRate`，对应
`UnityPlayer.dll` 数据段中的一个 int32 全局变量。本工具：

1. 通过 Toolhelp 快照找到 `PetitPlanet.exe` 并确认加载了 `UnityPlayer.dll`；
2. 优先尝试已知 RVA `0x1E01E60`（读值须落在 20–1000）；
3. 失效时扫描引擎为 getter/setter 生成的特征码：

   ```text
   8B 05 ?? ?? ?? ??   mov eax, [rip+disp]   ; getter
   C3                  ret
   CC × 9              对齐填充
   89 0D ?? ?? ?? ??   mov [rip+disp], ecx   ; setter
   C3                  ret
   ```

   由 RIP 相对位移反算变量地址；
4. 每 500ms 校验一次护栏，发现被游戏写回（切场景、进地图、结算）就补写目标值。

不注入 DLL、不挂钩子、不改任何游戏文件与注册表。

## 构建

需要 Rust MSVC 工具链（UI 用 Slint + FemtoVG(OpenGL) 渲染器，**不支持 mingw 目标**——
mingw 下 DWM 亚克力/圆角等窗口效果无法按预期生效，见下）：

```bash
cargo build --release
# 产物: target/release/petitplanet-fps-plus.exe
```

Linux 交叉编译（cargo-xwin，自动拉取 Windows SDK/CRT 与预编译 Skia）：

```bash
cargo install cargo-xwin
rustup target add x86_64-pc-windows-msvc
cargo xwin build --release --target x86_64-pc-windows-msvc
```

单元测试（定位器纯逻辑，跨平台可跑）：

```bash
cargo test
```

## 偏移失效怎么办

游戏大更新后若提示"护栏暂停"且无法重定位，说明引擎代码形状变了。
用调试器在 `UnityPlayer.dll` 中重新搜索上述 getter/setter 字节序列，
找到新的 RVA 后修改 `src/engine/locate.rs` 中的 `KNOWN_RVA` 重新编译，
或直接提 Issue 附上新版本号。

## 字体

内嵌 [MiSans](https://hyperos.mi.com/font/)（小米官方免费商用字体）子集，
仅包含界面用字，详见 [NOTICE-MiSans.md](NOTICE-MiSans.md)。

## 贡献者

- **[JianYv6](https://github.com/JianYv6)** — 作者
- **[DeepSeek](https://www.deepseek.com)** — AI 协作

## License

MIT — 见 [LICENSE](LICENSE)。图标素材来自游戏内截图，版权归米哈游所有，
本项目仅作非商业学习用途。

窗口圆角与 Mica 相关实现参考 MIT 模板
[slint-windows-mica-template](https://github.com/Secrtect/slint-windows-mica-template)。
