//! 液态玻璃折射渲染器（CPU 逐像素，零第三方依赖）。
//!
//! 窗口背景是程序化生成的（底色渐变 + 四团径向柔光 + 薄纱），参数全部在 Rust 侧，
//! 因此无需截屏即可在 CPU 上精确复刻背景色函数，对每个玻璃控件做「边缘透镜」折射：
//! 中心平坦、靠近边缘沿法线向外采样（放大边缘内容），并带轻微 R/B 色散。
//!
//! 视觉规格来自用户认可的 v5 预览图：
//! - 连续曲率圆角：贝塞尔起弯距离 L、手柄 k=0.45L；半径 L 的圆弧在 45° 处
//!   与该贝塞尔几乎重合（偏差 <0.5%），故 SDF 用半径 L 的圆角盒近似。
//! - 未选中玻璃内部近全透（深色冷白 tint≈10/255、浅色白 tint≈28/255），
//!   质感靠均匀亮边（顶亮底暗）+ 内缩 2.2px 厚度反光线，浅色另加灰蓝细边。
//! - 选中态奶白实色 + 蓝字；主按钮保持纯蓝实色（运行中红色）。
//!
//! 性能：tile 以设计像素 1:1 渲染（ui_scale>1 时由 Slint 平滑放大），
//! 背景色在 3px 粗网格上预计算后双线性插值；仅随 30fps 流光 tick 重算，
//! 窗口隐藏/最小化时定时器已停，天然零开销。

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

pub const DESIGN_W: f32 = 900.0;
pub const DESIGN_H: f32 = 560.0;

// ── 布局常量（设计像素）：UI 侧用绝对定位保证与此处完全一致 ──
pub const CARD: Rect = Rect { x: 20.0, y: 44.0, w: 330.0, h: 496.0 };
pub const CHIP_X0: f32 = 370.0;
pub const CHIP_Y: f32 = 98.0;
pub const CHIP_W: f32 = 94.0;
pub const CHIP_H: f32 = 50.0;
pub const CHIP_GAP: f32 = 10.0;
pub const INPUT: Rect = Rect { x: 422.0, y: 204.0, w: 120.0, h: 36.0 };
pub const APPLY: Rect = Rect { x: 552.0, y: 204.0, w: 72.0, h: 36.0 };
pub const LAUNCH: Rect = Rect { x: 370.0, y: 458.0, w: 176.0, h: 48.0 };
pub const MAIN: Rect = Rect { x: 558.0, y: 458.0, w: 322.0, h: 48.0 };
pub const SETTINGS: Rect = Rect { x: 452.0, y: 520.0, w: 44.0, h: 20.0 };

/// 控件矩形（设计像素，绝对坐标）
#[derive(Clone, Copy, Debug)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// 一团柔光的当前参数（由 app.rs 的流光驱动每帧写入）
#[derive(Clone, Copy, Debug)]
pub struct GlowParam {
    pub cx: f32,
    pub cy: f32,
    pub scale: f32,
    pub alpha: f32,
    pub rgb: (f32, f32, f32),
    /// tint 自身的不透明度（0..1）
    pub tint_a: f32,
}

impl Default for GlowParam {
    fn default() -> Self {
        Self { cx: 0.5, cy: 0.5, scale: 1.0, alpha: 1.0, rgb: (255.0, 255.0, 255.0), tint_a: 0.9 }
    }
}

/// 背景状态：深浅色 + 四团柔光。与 Slint 侧 Theme.base-gradient / Glow 完全对应。
#[derive(Clone)]
pub struct Background {
    pub dark: bool,
    pub glows: [GlowParam; 4],
}

impl Background {
    pub fn new(dark: bool) -> Self {
        Self { dark, glows: [GlowParam::default(); 4] }
    }

    /// 复刻窗口背景色（设计坐标，返回 0..255 RGB）。
    /// 叠放顺序与 app.slint 一致：底色渐变 → g1 → g2 → g3(白) → g4 → 薄纱。
    pub fn color(&self, x: f32, y: f32) -> (f32, f32, f32) {
        let t = (x / DESIGN_W).clamp(0.0, 1.0);
        let mut c = if self.dark {
            grad3(t, &[(0.0, (42.0, 33.0, 48.0)), (0.46, (31.0, 34.0, 48.0)), (1.0, (26.0, 39.0, 64.0))])
        } else {
            grad3(t, &[
                (0.0, (255.0, 210.0, 228.0)),
                (0.30, (255.0, 242.0, 248.0)),
                (0.50, (255.0, 255.0, 255.0)),
                (0.70, (240.0, 247.0, 255.0)),
                (1.0, (203.0, 225.0, 255.0)),
            ])
        };
        // Slint 侧 Glow 的基准尺寸（乘以呼吸 scale）
        const BASE_SIZE: [f32; 4] = [1040.0, 1000.0, 820.0, 1060.0];
        for (i, g) in self.glows.iter().enumerate() {
            let size = BASE_SIZE[i] * g.scale;
            let radius = size * 0.5;
            let gx = g.cx * DESIGN_W;
            let gy = g.cy * DESIGN_H;
            let d = ((x - gx) * (x - gx) + (y - gy) * (y - gy)).sqrt() / radius;
            // radial-gradient(circle, tint 0%, fade 64%)：0→64% 线性淡出，之后全透
            let a = g.tint_a * g.alpha * (1.0 - d / 0.64).clamp(0.0, 1.0);
            if a > 0.001 {
                c = over(c, g.rgb, a);
            }
        }
        // 极薄纱（Theme.veil）
        c = if self.dark { over(c, (20.0, 24.0, 32.0), 0.30) } else { over(c, (255.0, 255.0, 255.0), 0.16) };
        c
    }
}

fn grad3(t: f32, stops: &[(f32, (f32, f32, f32))]) -> (f32, f32, f32) {
    if t <= stops[0].0 {
        return stops[0].1;
    }
    for w in stops.windows(2) {
        let (t0, c0) = w[0];
        let (t1, c1) = w[1];
        if t <= t1 {
            let k = (t - t0) / (t1 - t0).max(1e-6);
            return (c0.0 + (c1.0 - c0.0) * k, c0.1 + (c1.1 - c0.1) * k, c0.2 + (c1.2 - c0.2) * k);
        }
    }
    stops[stops.len() - 1].1
}

/// source-over 合成（RGB 0..255，alpha 0..1）
fn over(dst: (f32, f32, f32), src: (f32, f32, f32), a: f32) -> (f32, f32, f32) {
    (dst.0 + (src.0 - dst.0) * a, dst.1 + (src.1 - dst.1) * a, dst.2 + (src.2 - dst.2) * a)
}

/// 圆角盒 SDF（中心在原点，half 为半宽半高，r 为圆角半径）。
/// 负值在内部；连续曲率圆角用 r=L 近似（见模块注释）。
pub fn sdf(px: f32, py: f32, half_w: f32, half_h: f32, r: f32) -> f32 {
    let qx = px.abs() - (half_w - r);
    let qy = py.abs() - (half_h - r);
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

/// SDF 外法线（单位向量）：角部沿径向，直边沿轴。
fn sdf_normal(px: f32, py: f32, half_w: f32, half_h: f32, r: f32) -> (f32, f32) {
    let qx = px.abs() - (half_w - r);
    let qy = py.abs() - (half_h - r);
    if qx > 0.0 && qy > 0.0 {
        let len = (qx * qx + qy * qy).sqrt().max(1e-6);
        ((qx / len) * px.signum(), (qy / len) * py.signum())
    } else if qx > qy {
        (px.signum(), 0.0)
    } else {
        (0.0, py.signum())
    }
}

/// 边缘透镜折射位移：中心为 0，边缘最大 max_shift，band 内二次衰减。
pub fn refract_shift(dist_inside: f32, band: f32, max_shift: f32) -> f32 {
    if dist_inside >= band || dist_inside < 0.0 {
        return 0.0;
    }
    let k = 1.0 - dist_inside / band;
    max_shift * k * k
}

fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// 玻璃控件类型
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// 未选中液态玻璃（折射 + 亮边）
    Glass,
    /// 选中奶白实色
    Solid,
    /// 主按钮纯蓝实色
    Main,
    /// 主按钮运行中红色
    MainRunning,
}

/// 一个玻璃控件的渲染规格
#[derive(Clone, Copy)]
pub struct Spec {
    pub rect: Rect,
    /// 连续曲率圆角起弯距离 L（设计像素）
    pub l: f32,
    /// 折射带宽度
    pub band: f32,
    /// 边缘最大折射位移
    pub shift: f32,
    pub kind: Kind,
    /// tile 四周留白（容纳投影与亮边）
    pub margin: f32,
    /// 是否启用鼠标柔光斑 / 局部折射增强（仅大卡片）
    pub blob: bool,
}

impl Spec {
    pub const fn glass(rect: Rect, l: f32, band: f32, shift: f32, margin: f32, blob: bool) -> Self {
        Self { rect, l, band, shift, kind: Kind::Glass, margin, blob }
    }
}

/// 背景粗网格：3px 一格预计算，双线性插值采样（背景本身是柔和渐变，无损观感）。
struct BgGrid {
    x0: f32,
    y0: f32,
    step: f32,
    cols: usize,
    rows: usize,
    data: Vec<(f32, f32, f32)>,
}

impl BgGrid {
    fn build(bg: &Background, x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        let step = 3.0;
        let cols = ((x1 - x0) / step).ceil() as usize + 2;
        let rows = ((y1 - y0) / step).ceil() as usize + 2;
        let mut data = Vec::with_capacity(cols * rows);
        for j in 0..rows {
            for i in 0..cols {
                data.push(bg.color(x0 + i as f32 * step, y0 + j as f32 * step));
            }
        }
        Self { x0, y0, step, cols, rows, data }
    }

    fn sample(&self, x: f32, y: f32) -> (f32, f32, f32) {
        let fx = ((x - self.x0) / self.step).clamp(0.0, (self.cols - 1) as f32 - 0.001);
        let fy = ((y - self.y0) / self.step).clamp(0.0, (self.rows - 1) as f32 - 0.001);
        let i0 = fx as usize;
        let j0 = fy as usize;
        let tx = fx - i0 as f32;
        let ty = fy - j0 as f32;
        let i1 = (i0 + 1).min(self.cols - 1);
        let j1 = (j0 + 1).min(self.rows - 1);
        let c00 = self.data[j0 * self.cols + i0];
        let c10 = self.data[j0 * self.cols + i1];
        let c01 = self.data[j1 * self.cols + i0];
        let c11 = self.data[j1 * self.cols + i1];
        (
            (c00.0 + (c10.0 - c00.0) * tx) + ((c01.0 + (c11.0 - c01.0) * tx) - (c00.0 + (c10.0 - c00.0) * tx)) * ty,
            (c00.1 + (c10.1 - c00.1) * tx) + ((c01.1 + (c11.1 - c01.1) * tx) - (c00.1 + (c10.1 - c00.1) * tx)) * ty,
            (c00.2 + (c10.2 - c00.2) * tx) + ((c01.2 + (c11.2 - c01.2) * tx) - (c00.2 + (c10.2 - c00.2) * tx)) * ty,
        )
    }
}

/// 渲染参数：hover 强度 0..1 与平滑后的鼠标局部坐标（仅 blob 规格使用）。
#[derive(Clone, Copy, Default)]
pub struct Hover {
    pub amount: f32,
    pub mx: f32,
    pub my: f32,
}

/// 渲染单个 tile 到 RGBA 缓冲（含 margin 留白）。
pub fn render_tile_buf(bg: &Background, spec: &Spec, hover: Hover) -> SharedPixelBuffer<Rgba8Pixel> {
    let r = spec.rect;
    let m = spec.margin;
    let w = (r.w + 2.0 * m).round() as u32;
    let h = (r.h + 2.0 * m).round() as u32;
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    let dark = bg.dark;

    // 背景网格覆盖 tile + 折射外扩
    let pad = m + spec.shift + 4.0;
    let grid = BgGrid::build(bg, r.x - pad, r.y - pad, r.x + r.w + pad, r.y + r.h + pad);

    let hw = r.w * 0.5;
    let hh = r.h * 0.5;
    let l = spec.l.min(hw).min(hh);

    // 投影参数（v5 配方）
    let (sh_rgb, sh_a, sh_blur, sh_dy) = match spec.kind {
        Kind::Glass if spec.blob => {
            if dark { ((10.0, 14.0, 30.0), 85.0 / 255.0, 14.0, 8.0) } else { ((70.0, 95.0, 150.0), 24.0 / 255.0, 14.0, 8.0) }
        }
        Kind::Glass => {
            if dark { ((0.0, 0.0, 0.0), 46.0 / 255.0, 7.0, 2.0) } else { ((50.0, 80.0, 140.0), 24.0 / 255.0, 7.0, 2.0) }
        }
        Kind::Solid => {
            if dark { ((15.0, 20.0, 40.0), 80.0 / 255.0, 8.0, 3.0) } else { ((40.0, 70.0, 130.0), 52.0 / 255.0, 8.0, 3.0) }
        }
        Kind::Main => {
            if dark { ((40.0, 120.0, 255.0), 78.0 / 255.0, 10.0, 5.0) } else { ((25.0, 105.0, 240.0), 68.0 / 255.0, 10.0, 5.0) }
        }
        Kind::MainRunning => {
            if dark { ((235.0, 80.0, 80.0), 80.0 / 255.0, 10.0, 5.0) } else { ((215.0, 70.0, 70.0), 66.0 / 255.0, 10.0, 5.0) }
        }
    };
    // hover 时投影略增强
    let sh_a = sh_a * (1.0 + 0.25 * hover.amount);

    // 亮边 / 厚度线 alpha（顶 → 底）
    let (rim_top, rim_bot) = if dark { (175.0, 118.0) } else { (220.0, 155.0) };
    let (in_top, in_bot) = if dark { (28.0, 16.0) } else { (80.0, 40.0) };
    let tint: (f32, f32, f32) = if dark { (240.0, 244.0, 255.0) } else { (255.0, 255.0, 255.0) };
    let tint_a = (if dark { 10.0 } else { 28.0 }) / 255.0 * (1.0 + 1.3 * hover.amount);

    let pixels = buf.make_mut_bytes();
    for j in 0..h {
        let ly = j as f32 + 0.5 - m; // 相对控件左上角
        let py = ly - hh;
        let vgrad = (1.0 - ly / r.h).clamp(0.0, 1.0);
        // 只依赖行坐标的量提到行循环外（powf 每像素调用会吃掉半个核）
        let sheen_a = if dark { 12.0 * vgrad * vgrad + 2.0 } else { 24.0 * vgrad.powf(1.8) + 6.0 } / 255.0;
        let rim_base = (rim_bot + (rim_top - rim_bot) * vgrad.powf(1.5)) / 255.0;
        let inner_base = (in_bot + (in_top - in_bot) * vgrad.powf(1.5)) / 255.0;
        let solid_p2 = (1.0 - ly / (r.h * 0.5)).clamp(0.0, 1.0);
        let main_t = (ly / r.h).clamp(0.0, 1.0);
        for i in 0..w {
            let lx = i as f32 + 0.5 - m;
            let px = lx - hw;
            let d = sdf(px, py, hw, hh, l);
            let cov = (0.5 - d).clamp(0.0, 1.0);

            // ── 投影（形状外柔和衰减）──
            let d_sh = sdf(px, py - sh_dy, hw, hh, l);
            let sa = sh_a * (1.0 - smoothstep(0.0, sh_blur, d_sh));
            let mut cr = sh_rgb.0;
            let mut cg = sh_rgb.1;
            let mut cb = sh_rgb.2;
            let mut ca = sa;

            if cov > 0.0 {
                let gx = r.x + lx;
                let gy = r.y + ly;
                let (ir, ig, ib) = match spec.kind {
                    Kind::Glass => {
                        let d_in = -d;
                        let mut f = refract_shift(d_in, spec.band, spec.shift);
                        // 鼠标周围 70px 折射增强 25%
                        if spec.blob && hover.amount > 0.01 && f > 0.01 {
                            let dm = ((lx - hover.mx) * (lx - hover.mx) + (ly - hover.my) * (ly - hover.my)).sqrt();
                            f *= 1.0 + 0.25 * hover.amount * (-(dm / 70.0) * (dm / 70.0)).exp();
                        }
                        let (nx, ny) = if f > 0.01 { sdf_normal(px, py, hw, hh, l) } else { (0.0, 0.0) };
                        let mut c = grid.sample(gx + nx * f, gy + ny * f);
                        // 边缘 8px 内轻微色散：R 外扩 / B 内收
                        if f > 0.3 && d_in < 8.0 {
                            let fr = f * 1.12;
                            let fb = f * 0.88;
                            c.0 = grid.sample(gx + nx * fr, gy + ny * fr).0;
                            c.2 = grid.sample(gx + nx * fb, gy + ny * fb).2;
                        }
                        // tint
                        c = over(c, tint, tint_a);
                        // 顶部 sheen（v5：深 12*(1-p)^2+2，浅 24*(1-p)^1.8+6，按行预计算）
                        c = over(c, (255.0, 255.0, 255.0), sheen_a);
                        // 鼠标柔光斑（140px 直径量级，峰值白 12%；距离包围盒外直接跳过 exp）
                        if spec.blob && hover.amount > 0.01 {
                            let dx = lx - hover.mx;
                            let dy = ly - hover.my;
                            if dx.abs() < 150.0 && dy.abs() < 150.0 {
                                let g = (-((dx * dx + dy * dy) / (70.0 * 70.0)) * 2.0).exp();
                                c = over(c, (255.0, 255.0, 255.0), 0.12 * hover.amount * g);
                            }
                        }
                        c
                    }
                    Kind::Solid => {
                        let base = if dark { (251.0, 251.0, 253.0) } else { (255.0, 255.0, 255.0) };
                        over(base, (255.0, 255.0, 255.0), 50.0 / 255.0 * solid_p2)
                    }
                    Kind::Main | Kind::MainRunning => {
                        let t = main_t;
                        let (top, bot) = if spec.kind == Kind::MainRunning {
                            if dark { ((236.0, 100.0, 100.0), (216.0, 72.0, 72.0)) } else { ((226.0, 88.0, 88.0), (206.0, 62.0, 62.0)) }
                        } else if dark {
                            ((62.0, 145.0, 255.0), (45.0, 126.0, 250.0))
                        } else {
                            ((32.0, 128.0, 250.0), (20.0, 104.0, 238.0))
                        };
                        let boost = 10.0 * hover.amount;
                        (
                            (top.0 + (bot.0 - top.0) * t + boost).min(255.0),
                            (top.1 + (bot.1 - top.1) * t + boost).min(255.0),
                            (top.2 + (bot.2 - top.2) * t + boost).min(255.0),
                        )
                    }
                };
                // 内部覆盖到投影上
                let a = cov;
                cr = cr * (1.0 - a) + ir * a;
                cg = cg * (1.0 - a) + ig * a;
                cb = cb * (1.0 - a) + ib * a;
                ca = ca * (1.0 - a) + a;
            }

            // ── 亮边 / 厚度线 / 浅色外沿细线（解析 AA，跨边缘绘制）──
            if spec.kind == Kind::Glass {
                let rim_p = (1.0 - d.abs() / 0.7).max(0.0);
                if rim_p > 0.0 {
                    let mut a = rim_base * rim_p;
                    // 近鼠标侧亮边 +40%（包围盒外跳过 exp）
                    if hover.amount > 0.01 {
                        let dx = lx - hover.mx;
                        let dy = ly - hover.my;
                        if dx.abs() < 220.0 && dy.abs() < 220.0 {
                            a *= 1.0 + 0.4 * hover.amount * (-((dx * dx + dy * dy) / (110.0 * 110.0))).exp();
                        }
                    }
                    let a = a.min(1.0);
                    cr = cr * (1.0 - a) + 255.0 * a;
                    cg = cg * (1.0 - a) + 255.0 * a;
                    cb = cb * (1.0 - a) + 255.0 * a;
                    ca = ca * (1.0 - a) + a;
                }
                let in_p = (1.0 - (d + 2.2).abs() / 0.6).max(0.0);
                if in_p > 0.0 && cov > 0.0 {
                    let a = inner_base * in_p;
                    cr = cr * (1.0 - a) + 255.0 * a;
                    cg = cg * (1.0 - a) + 255.0 * a;
                    cb = cb * (1.0 - a) + 255.0 * a;
                    ca = ca * (1.0 - a) + a;
                }
                if !dark {
                    let out_p = (1.0 - (d - 0.6).abs() / 0.5).max(0.0);
                    if out_p > 0.0 {
                        let a = 120.0 / 255.0 * out_p;
                        cr = cr * (1.0 - a) + 112.0 * a;
                        cg = cg * (1.0 - a) + 136.0 * a;
                        cb = cb * (1.0 - a) + 178.0 * a;
                        ca = ca * (1.0 - a) + a;
                    }
                }
            }

            let o = (j * w + i) as usize * 4;
            pixels[o] = cr.clamp(0.0, 255.0) as u8;
            pixels[o + 1] = cg.clamp(0.0, 255.0) as u8;
            pixels[o + 2] = cb.clamp(0.0, 255.0) as u8;
            pixels[o + 3] = (ca.clamp(0.0, 1.0) * 255.0) as u8;
        }
    }
    buf
}

pub fn render_tile(bg: &Background, spec: &Spec, hover: Hover) -> Image {
    Image::from_rgba8(render_tile_buf(bg, spec, hover))
}

/// 全部 tile 的渲染规格（与 app.slint 绝对布局一一对应）
pub fn chip_rect(i: usize) -> Rect {
    Rect { x: CHIP_X0 + i as f32 * (CHIP_W + CHIP_GAP), y: CHIP_Y, w: CHIP_W, h: CHIP_H }
}

pub fn spec_card() -> Spec { Spec::glass(CARD, 19.2, 11.2, 4.8, 22.0, true) }
pub fn spec_chip(i: usize) -> Spec { Spec::glass(chip_rect(i), 13.6, 7.2, 2.8, 12.0, false) }
pub fn spec_input() -> Spec { Spec::glass(INPUT, 12.8, 7.0, 2.6, 12.0, false) }
pub fn spec_apply() -> Spec { Spec::glass(APPLY, 12.8, 7.0, 2.6, 12.0, false) }
pub fn spec_launch() -> Spec { Spec::glass(LAUNCH, 14.0, 8.0, 3.0, 14.0, false) }
pub fn spec_settings() -> Spec { Spec::glass(SETTINGS, 10.0, 5.0, 1.8, 10.0, false) }

pub fn spec_chip_selected() -> Spec {
    Spec { kind: Kind::Solid, ..spec_chip(0) }
}
pub fn spec_launch_hover() -> Spec {
    Spec { kind: Kind::Main, margin: 14.0, ..spec_launch() }
}
pub fn spec_main(running: bool) -> Spec {
    Spec { rect: MAIN, l: 14.4, band: 0.0, shift: 0.0, kind: if running { Kind::MainRunning } else { Kind::Main }, margin: 18.0, blob: false }
}

/// 每帧渲染结果：玻璃 tile 随背景漂移更新；实色 tile 仅主题变化时重算。
pub struct Tiles {
    pub card: Image,
    pub chip: [Image; 5],
    pub chip_hover: [Image; 5],
    pub input: Image,
    pub apply: Image,
    pub apply_hover: Image,
    pub launch: Image,
    pub settings: Image,
    pub settings_hover: Image,
}

/// 主题静态 tile（不依赖背景位置）
pub struct StaticTiles {
    pub chip_selected: Image,
    pub chip_selected_hover: Image,
    pub launch_hover: Image,
    pub main: Image,
    pub main_hover: Image,
    pub main_run: Image,
    pub main_run_hover: Image,
}

pub fn render_static(bg: &Background) -> StaticTiles {
    let h0 = Hover::default();
    let h1 = Hover { amount: 1.0, mx: -999.0, my: -999.0 };
    StaticTiles {
        chip_selected: render_tile(bg, &spec_chip_selected(), h0),
        chip_selected_hover: render_tile(bg, &spec_chip_selected(), h1),
        launch_hover: render_tile(bg, &spec_launch_hover(), h0),
        main: render_tile(bg, &spec_main(false), h0),
        main_hover: render_tile(bg, &spec_main(false), h1),
        main_run: render_tile(bg, &spec_main(true), h0),
        main_run_hover: render_tile(bg, &spec_main(true), h1),
    }
}

pub fn render_glass(bg: &Background, card_hover: Hover) -> Tiles {
    let h0 = Hover::default();
    let h1 = Hover { amount: 1.0, mx: -999.0, my: -999.0 };
    Tiles {
        card: render_tile(bg, &spec_card(), card_hover),
        chip: std::array::from_fn(|i| render_tile(bg, &spec_chip(i), h0)),
        chip_hover: std::array::from_fn(|i| render_tile(bg, &spec_chip(i), h1)),
        input: render_tile(bg, &spec_input(), h0),
        apply: render_tile(bg, &spec_apply(), h0),
        apply_hover: render_tile(bg, &spec_apply(), h1),
        launch: render_tile(bg, &spec_launch(), h0),
        settings: render_tile(bg, &spec_settings(), h0),
        settings_hover: render_tile(bg, &spec_settings(), h1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdf_sign_and_corner() {
        // 中心在内部，远处在外部
        assert!(sdf(0.0, 0.0, 50.0, 25.0, 13.0) < 0.0);
        assert!(sdf(60.0, 0.0, 50.0, 25.0, 13.0) > 0.0);
        // 圆角 45° 处：贝塞尔连续圆角与 r=L 圆弧偏差应小于 0.5%L
        let l = 13.6f32;
        let bez = 0.29375 * l; // B(0.5) = 2.35L/8
        let arc = l * (1.0 - std::f32::consts::FRAC_1_SQRT_2);
        assert!((bez - arc).abs() < 0.005 * l);
    }

    #[test]
    fn refraction_zero_center_max_edge() {
        assert_eq!(refract_shift(20.0, 11.2, 4.8), 0.0);
        assert!((refract_shift(0.0, 11.2, 4.8) - 4.8).abs() < 1e-4);
        let mid = refract_shift(5.6, 11.2, 4.8);
        assert!(mid > 0.0 && mid < 4.8);
        // 二次衰减：半带处应为峰值的 1/4
        assert!((mid - 1.2).abs() < 1e-3);
    }

    #[test]
    fn background_endpoints_match_theme() {
        let bg = Background::new(false);
        // 无光团时左端应为粉底 #FFD2E4 加白纱
        let c = bg.color(0.0, 280.0);
        assert!(c.0 > 250.0 && c.1 > 210.0);
        let bgd = Background::new(true);
        let d = bgd.color(0.0, 280.0);
        assert!(d.0 < 60.0 && d.2 < 80.0);
    }

    #[test]
    fn tile_corner_transparent_center_opaque() {
        let bg = Background::new(true);
        let spec = spec_chip(0);
        let buf = render_tile_buf(&bg, &spec, Hover::default());
        let w = buf.width() as usize;
        let h = buf.height() as usize;
        let px = buf.as_bytes();
        let at = |x: usize, y: usize| px[(y * w + x) * 4 + 3];
        // 四角留白处应近乎全透（投影很弱）
        assert!(at(0, 0) < 40);
        assert!(at(w - 1, h - 1) < 60);
        // 中心应完全不透明
        assert_eq!(at(w / 2, h / 2), 255);
    }

    #[test]
    fn hover_brightens_tile() {
        let bg = Background::new(true);
        let spec = spec_chip(0);
        let a = render_tile_buf(&bg, &spec, Hover::default());
        let b = render_tile_buf(&bg, &spec, Hover { amount: 1.0, mx: -999.0, my: -999.0 });
        let w = a.width() as usize;
        let h = a.height() as usize;
        let o = ((h / 2) * w + w / 2) * 4;
        // hover 后中心更亮（tint 增强）
        assert!(b.as_bytes()[o] >= a.as_bytes()[o]);
    }

    #[test]
    fn chip_layout_matches_design() {
        let r4 = chip_rect(4);
        // 最右按钮右缘 = 370 + 4*104 + 94 = 880 = 900 - 20 边距
        assert!((r4.x + r4.w - 880.0).abs() < 1e-3);
        assert!((CARD.x + CARD.w + 20.0 - CHIP_X0).abs() < 1e-3);
    }

    /// 性能冒烟（手动跑：cargo test --release glass::tests::render_perf -- --ignored --nocapture）
    #[test]
    #[ignore]
    fn render_perf() {
        let mut bg = Background::new(false);
        bg.glows[0] = GlowParam { cx: 0.2, cy: 0.3, scale: 1.05, alpha: 0.95, rgb: (255.0, 160.0, 205.0), tint_a: 0.92 };
        bg.glows[3] = GlowParam { cx: 0.8, cy: 0.7, scale: 1.02, alpha: 0.9, rgb: (140.0, 188.0, 255.0), tint_a: 0.92 };
        let hv = Hover { amount: 1.0, mx: 160.0, my: 240.0 };
        let t0 = std::time::Instant::now();
        let n = 30;
        for _ in 0..n {
            let _ = render_glass(&bg, hv);
        }
        let per = t0.elapsed().as_secs_f64() / n as f64 * 1000.0;
        println!("render_glass 平均 {per:.2} ms/帧（30fps 预算 33ms）");
        assert!(per < 33.0, "单帧折射渲染超预算: {per:.2}ms");
    }
}