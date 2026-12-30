//! 液态玻璃折射渲染器（CPU 逐像素，零第三方运行时依赖）。
//!
//! 光学模型参考 Lens（design-systems/lens）实时透镜着色器与 Qyin Liquid Glass 规范移植：
//! - 斜面法线：SDF 梯度方向 n2 与 bevel 斜率 pow(edge,1.65) 叠加极轻表面曲率，中心平整清澈。
//! - Snell 折射：入射光线 (0,0,-1) 经折射率 1.45 介质折射，按厚度投影出采样偏移，并叠加
//!   轻微向中心聚拢的透镜放大效应（offset -= p * k）。
//! - 背景采样：全窗口共享的可分离高斯模糊背景场 + 锐利背景场按 frost 混合，避免逐 tile 重算。
//! - 边缘色散：R/B 通道沿法线反向微移（pow(edge,2.8) 包络，仅边缘出现彩虹色散）。
//! - 高光与厚度：窄而方向性的亮边（随鼠标位置改变光向）+ 焦散细环 + 环境反射（Fresnel）
//!   + 极淡鼠标柔光斑与局部凸透镜放大（跟随鼠标流动）+ 背光侧暗边撑出立体感（少泛白）。
//! - 颜色输出：统一标准 source-over 合成 straight-alpha 像素交给 `Image::from_rgba8`，
//!   不再出现半透明边缘颜色被预乘假设污染导致的接缝/灰边。
//!
//! 性能设计：
//! - 几何与法线、Snell 基础偏移、outline、caustic、fresnel 等静态量按控件尺寸缓存一次；
//! - 背景模糊场每帧只算一次，所有玻璃 tile 共享；
//! - 与背景漂移同步的小玻璃 tile 由 app.rs 分频刷新，大卡片（鼠标交互）每帧刷新。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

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
pub const MODAL: Rect = Rect { x: 180.0, y: 16.0, w: 540.0, h: 528.0 };
/// 浮动导航（参考 Lens dock）：外框槽与选中玻璃滑块几何（逻辑像素）
pub const DOCK: Rect = Rect { x: 370.0, y: 90.0, w: 510.0, h: 66.0 };
pub const DOCK_THUMB_W: f32 = 100.4;
pub const DOCK_THUMB_H: f32 = 58.0;
pub const DOCK_THUMB_MARGIN: f32 = 24.0;
pub const CARD_LENS_MARGIN: f32 = 28.0;
pub const MODAL_LENS_MARGIN: f32 = 28.0;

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

/// 背景状态：深浅色 + 四团柔光 + 背景层不透明度。与 Slint 侧背景绘制完全对应。
#[derive(Clone)]
pub struct Background {
    pub dark: bool,
    pub glows: [GlowParam; 4],
    /// 背景 UI（底色渐变 + 流光 + 薄纱）的不透明度（0..1），文字/玻璃内容不受其影响
    pub bg_alpha: f32,
    /// 3 条斜向流光色带的当前中心位置（逻辑坐标），角度固定 -24°
    pub bands: [(f32, f32); 4],
}

impl Background {
    pub fn new(dark: bool) -> Self {
        Self { dark, glows: [GlowParam::default(); 4], bg_alpha: 1.0, bands: [(135.0, 185.0), (370.0, 275.0), (625.0, 250.0), (815.0, 160.0)] }
    }

    /// 复刻窗口背景色（设计坐标，返回 0..255 RGB，不含 bg_alpha）。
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
            // Slint @radial-gradient(circle, tint 0%, fade 64%) 未指定半径时默认 farthest-corner，
            // 对居中的正方形 Glow 来说 farthest-corner = size / √2（旧版用 size/2 导致半径差 1.414 倍）。
            let radius = size * std::f32::consts::FRAC_1_SQRT_2;
            let gx = g.cx * DESIGN_W;
            let gy = g.cy * DESIGN_H;
            let dx = x - gx;
            let dy = y - gy;
            let d = (dx * dx + dy * dy).sqrt() / radius;
            // radial-gradient 从 0% 到 64% 线性淡出（预乘插值，等价 source-over）
            let a = g.tint_a * g.alpha * (1.0 - d / 0.64).clamp(0.0, 1.0);
            if a > 0.001 {
                c = over(c, g.rgb, a);
            }
        }
        // 极薄纱（Theme.veil）
        if self.dark {
            over(c, (20.0, 24.0, 32.0), 0.30)
        } else {
            over(c, (255.0, 255.0, 255.0), 0.16)
        }
    }
}

impl Background {
    /// 供弹窗玻璃折射采样：底色与薄纱按 bg_alpha² 衰减，彩色流光独立保留（与 app.slint 背景层一致）。
    pub fn color_scene(&self, x: f32, y: f32) -> (f32, f32, f32) {
        let ba = self.bg_alpha.clamp(0.0, 1.0);
        let t = (x / DESIGN_W).clamp(0.0, 1.0);
        let grad = if self.dark {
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
        // bg_alpha 低时透出的桌面亚克力模糊底色近似（冷调灰）
        let desk = if self.dark { (38.0, 46.0, 64.0) } else { (212.0, 220.0, 234.0) };
        let mut c = over(desk, grad, ba * ba);
        const BASE_SIZE: [f32; 4] = [1040.0, 1000.0, 820.0, 1060.0];
        for (i, g) in self.glows.iter().enumerate() {
            let size = BASE_SIZE[i] * g.scale;
            let radius = size * std::f32::consts::FRAC_1_SQRT_2;
            let dx = x - g.cx * DESIGN_W;
            let dy = y - g.cy * DESIGN_H;
            let d = (dx * dx + dy * dy).sqrt() / radius;
            let a = g.tint_a * g.alpha * (1.0 - d / 0.64).clamp(0.0, 1.0);
            if a > 0.001 {
                c = over(c, g.rgb, a);
            }
        }
        // 斜向流光色带（与 Slint 旋转矩形 90deg 渐变层严格同一公式：不随 bg_alpha 变淡）
        for (i, &(bx, by)) in self.bands.iter().enumerate() {
            c = sample_band(self.dark, i, x, y, bx, by, c);
        }
        if self.dark {
            over(c, (20.0, 24.0, 32.0), 0.30 * ba * ba)
        } else {
            over(c, (255.0, 255.0, 255.0), 0.16 * ba * ba)
        }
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

/// source-over 颜色混合（RGB 0..255，alpha 0..1）
#[inline]
fn over(dst: (f32, f32, f32), src: (f32, f32, f32), a: f32) -> (f32, f32, f32) {
    (dst.0 + (src.0 - dst.0) * a, dst.1 + (src.1 - dst.1) * a, dst.2 + (src.2 - dst.2) * a)
}

/// 圆角盒 SDF（中心在原点，half 为半宽半高，r 为圆角半径）。负值在内部。
#[inline]
pub fn sdf(px: f32, py: f32, half_w: f32, half_h: f32, r: f32) -> f32 {
    let qx = px.abs() - (half_w - r);
    let qy = py.abs() - (half_h - r);
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

#[inline]
fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// 玻璃控件类型
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// 未选中液态玻璃
    Glass,
    /// 选中奶白实色
    Solid,
    /// 主按钮纯蓝实色
    Main,
    /// 主按钮运行中红色
    MainRunning,
    /// 设置弹窗液态玻璃面板（奶白基底更通透、固定填充保证文字清晰）
    ModalGlass,
}

/// 一个玻璃控件的渲染规格
#[derive(Clone, Copy, Debug)]
pub struct Spec {
    pub rect: Rect,
    /// 圆角半径（设计像素）
    pub radius: f32,
    /// 边缘斜面宽度 bevel（设计像素）
    pub bevel: f32,
    /// 折射强度系数（1.0 为基准透镜厚度）
    pub refraction: f32,
    /// 边缘色散系数（设计像素）
    pub dispersion: f32,
    pub kind: Kind,
    /// tile 四周留白（容纳投影与柔光）
    pub margin: f32,
    /// 是否启用鼠标局部凸透镜放大与跟随光源（大卡片）
    pub interactive: bool,
}

impl Spec {
    pub const fn glass(rect: Rect, radius: f32, bevel: f32, refraction: f32, dispersion: f32, margin: f32, interactive: bool) -> Self {
        Self { rect, radius, bevel, refraction, dispersion, kind: Kind::Glass, margin, interactive }
    }
}

// ── 背景场：全窗口 2px 网格 + 可分离模糊，供所有 tile 共享采样 ──

const FIELD_STEP: f32 = 2.0;
const FIELD_PAD: f32 = 64.0;

struct BgField {
    x0: f32,
    y0: f32,
    cols: usize,
    rows: usize,
    /// 毛玻璃混合采样场（50% 清晰原图 + 50% 柔化模糊，中心微透、边缘磨砂）
    mixed: Vec<(f32, f32, f32)>,
}

impl BgField {
    fn build(bg: &Background) -> Self {
        let x0 = -FIELD_PAD;
        let y0 = -FIELD_PAD;
        let cols = ((DESIGN_W + 2.0 * FIELD_PAD) / FIELD_STEP).ceil() as usize + 1;
        let rows = ((DESIGN_H + 2.0 * FIELD_PAD) / FIELD_STEP).ceil() as usize + 1;
        // 直接存清晰背景原色（底色随 bg_alpha² 衰减、流光保留），模糊交给原版九点核现算
        let mut mixed = Vec::with_capacity(cols * rows);
        for j in 0..rows {
            let y = y0 + j as f32 * FIELD_STEP;
            for i in 0..cols {
                mixed.push(bg.color_scene(x0 + i as f32 * FIELD_STEP, y));
            }
        }
        Self { x0, y0, cols, rows, mixed }
    }

    #[inline]
    fn sample_arr(data: &[(f32, f32, f32)], x0: f32, y0: f32, step: f32, cols: usize, rows: usize, x: f32, y: f32) -> (f32, f32, f32) {
        let fx = ((x - x0) / step).clamp(0.0, (cols - 1) as f32 - 0.001);
        let fy = ((y - y0) / step).clamp(0.0, (rows - 1) as f32 - 0.001);
        let i0 = fx as usize;
        let j0 = fy as usize;
        let tx = fx - i0 as f32;
        let ty = fy - j0 as f32;
        let row0 = j0 * cols;
        let row1 = (j0 + 1).min(rows - 1) * cols;
        let c00 = data[row0 + i0];
        let c10 = data[row0 + (i0 + 1).min(cols - 1)];
        let c01 = data[row1 + i0];
        let c11 = data[row1 + (i0 + 1).min(cols - 1)];
        let r = (c00.0 + (c10.0 - c00.0) * tx) + ((c01.0 + (c11.0 - c01.0) * tx) - (c00.0 + (c10.0 - c00.0) * tx)) * ty;
        let g = (c00.1 + (c10.1 - c00.1) * tx) + ((c01.1 + (c11.1 - c01.1) * tx) - (c00.1 + (c10.1 - c00.1) * tx)) * ty;
        let b = (c00.2 + (c10.2 - c00.2) * tx) + ((c01.2 + (c11.2 - c01.2) * tx) - (c00.2 + (c10.2 - c00.2) * tx)) * ty;
        (r, g, b)
    }

    #[inline]
    fn sample_mixed(&self, x: f32, y: f32) -> (f32, f32, f32) {
        Self::sample_arr(&self.mixed, self.x0, self.y0, FIELD_STEP, self.cols, self.rows, x, y)
    }

    #[inline]
    fn sample_raw(&self, x: f32, y: f32) -> (f32, f32, f32) {
        // 色散差值只需通道差，用混合场原位置与偏移位置采样即可
        Self::sample_arr(&self.mixed, self.x0, self.y0, FIELD_STEP, self.cols, self.rows, x, y)
    }
}

/// 可分离盒式模糊（滑动窗口 O(1) 每格），两轮逼近柔和毛玻璃模糊。
#[allow(dead_code)]
fn box_blur_grid(src: &[(f32, f32, f32)], cols: usize, rows: usize, radius: usize) -> Vec<(f32, f32, f32)> {
    let w = radius * 2 + 1;
    let wf = w as f32;
    let mut tmp = vec![(0.0f32, 0.0f32, 0.0f32); cols * rows];
    let mut dst = tmp.clone();
    for j in 0..rows {
        let base = j * cols;
        let (mut sr, mut sg, mut sb) = (0.0, 0.0, 0.0);
        for k in 0..w {
            let idx = base + k.min(cols - 1);
            sr += src[idx].0;
            sg += src[idx].1;
            sb += src[idx].2;
        }
        for i in 0..cols {
            tmp[base + i] = (sr / wf, sg / wf, sb / wf);
            let add_i = (i + radius + 1).min(cols - 1);
            let sub_i = i.saturating_sub(radius);
            sr += src[base + add_i].0 - src[base + sub_i].0;
            sg += src[base + add_i].1 - src[base + sub_i].1;
            sb += src[base + add_i].2 - src[base + sub_i].2;
        }
    }
    for i in 0..cols {
        let (mut sr, mut sg, mut sb) = (0.0, 0.0, 0.0);
        for k in 0..w {
            let j = k.min(rows - 1);
            sr += tmp[j * cols + i].0;
            sg += tmp[j * cols + i].1;
            sb += tmp[j * cols + i].2;
        }
        for j in 0..rows {
            dst[j * cols + i] = (sr / wf, sg / wf, sb / wf);
            let add_j = (j + radius + 1).min(rows - 1);
            let sub_j = j.saturating_sub(radius);
            sr += tmp[add_j * cols + i].0 - tmp[sub_j * cols + i].0;
            sg += tmp[add_j * cols + i].1 - tmp[sub_j * cols + i].1;
            sb += tmp[add_j * cols + i].2 - tmp[sub_j * cols + i].2;
        }
    }
    dst
}

// ── 几何缓存：按 Spec 尺寸与圆角预计算一次，逐帧复用 ──

struct GeomTile {
    w: usize,
    h: usize,
    cov: Vec<f32>,
    nx: Vec<f32>,
    ny: Vec<f32>,
    edge: Vec<f32>,
    /// Snell 折射基础偏移（含厚度与向心聚拢，px）
    ox: Vec<f32>,
    oy: Vec<f32>,
    /// edge^2.8（色散包络）
    edge28: Vec<f32>,
    /// edge^4（方向亮边包络）
    edge4: Vec<f32>,
    /// 1px 细轮廓线遮罩
    outline: Vec<f32>,
    /// 内圈焦散亮环遮罩
    caustic: Vec<f32>,
    /// Fresnel 系数（0.04 + 0.96*(1-nz)^5）
    fresnel: Vec<f32>,
    /// 外部投影衰减遮罩（未乘强度）
    shadow: Vec<f32>,
    /// 斜向宽面反射遮罩（静态近似）
    broad: Vec<f32>,
    /// 背光侧暗边遮罩（光源固定左上，暗边固定右上，完全静态）
    dark_edge: Vec<f32>,
}

fn geom_cache_key(spec: &Spec) -> u64 {
    let q = |v: f32| (v * 100.0).round() as u64;
    q(spec.rect.w) ^ (q(spec.rect.h) << 12) ^ (q(spec.radius) << 24) ^ (q(spec.bevel) << 36)
        ^ ((spec.refraction.to_bits() as u64) << 50)
        ^ ((spec.kind as u64) << 46)
        ^ (q(spec.margin) << 58)
}

thread_local! {
    static GEOM_CACHE: RefCell<HashMap<u64, Rc<GeomTile>>> = RefCell::new(HashMap::new());
}

fn get_geom(spec: &Spec) -> Rc<GeomTile> {
    let key = geom_cache_key(spec);
    GEOM_CACHE.with(|c| {
        if let Some(g) = c.borrow().get(&key) {
            return g.clone();
        }
        let g = Rc::new(build_geom(spec));
        c.borrow_mut().insert(key, g.clone());
        g
    })
}

fn build_geom(spec: &Spec) -> GeomTile {
    let r = spec.rect;
    let m = spec.margin;
    let w = (r.w + 2.0 * m).round() as usize;
    let h = (r.h + 2.0 * m).round() as usize;
    let hw = r.w * 0.5;
    let hh = r.h * 0.5;
    let rad = spec.radius.min(hw).min(hh).max(0.5);

    let n = w * h;
    let mut cov = vec![0.0; n];
    let mut nx_v = vec![0.0; n];
    let mut ny_v = vec![0.0; n];
    let mut edge_v = vec![0.0; n];
    let mut ox_v = vec![0.0; n];
    let mut oy_v = vec![0.0; n];
    let mut edge28 = vec![0.0; n];
    let mut edge4 = vec![0.0; n];
    let mut outline = vec![0.0; n];
    let mut caustic = vec![0.0; n];
    let mut fresnel_v = vec![0.0; n];
    let mut shadow = vec![0.0; n];
    let mut broad_v = vec![0.0; n];
    let mut dark_edge_v = vec![0.0; n];

    let bevel = spec.bevel.min(hh).min(hw).max(2.0);
    let scale = (bevel / 19.0).max(0.4); // 以 Lens 的 19px bevel 为基准缩放
    let thickness = 75.0 * spec.refraction * scale;

    for j in 0..h {
        let ly = j as f32 + 0.5 - m;
        let py = ly - hh;
        for i in 0..w {
            let lx = i as f32 + 0.5 - m;
            let px = lx - hw;
            let d = sdf(px, py, hw, hh, rad);
            let idx = j * w + i;
            let c = 1.0 - smoothstep(-0.6, 0.6, d);
            cov[idx] = c;

            // 外部投影（向下偏移 5px 的 SDF，exp 柔化衰减，参考 Lens）
            let d_sh = sdf(px, py - 5.0, hw, hh, rad);
            let sh_fall = if d_sh < 28.0 { (-d_sh.max(0.0) / 7.5).exp() * smoothstep(-1.0, 2.0, d) } else { 0.0 };
            shadow[idx] = sh_fall;

            if d > 2.0 {
                continue;
            }

            let e = 0.7;
            let gx = sdf(px + e, py, hw, hh, rad) - sdf(px - e, py, hw, hh, rad);
            let gy = sdf(px, py + e, hw, hh, rad) - sdf(px, py - e, hw, hh, rad);
            let gl = (gx * gx + gy * gy).sqrt().max(1e-5);
            let n2x = gx / gl;
            let n2y = gy / gl;
            nx_v[idx] = n2x;
            ny_v[idx] = n2y;

            // 斜率与面法线（Lens 公式）
            let edge = (1.0 + d / bevel).clamp(0.0, 1.0);
            edge_v[idx] = edge;
            let slope = edge.powf(1.65) * 0.94;
            let inv_hw = 1.0 / hw.max(1.0);
            let inv_hh = 1.0 / hh.max(1.0);
            let fpx = (px * inv_hw).clamp(-1.0, 1.0) * 0.045 * (1.0 - edge);
            let fpy = (py * inv_hh).clamp(-1.0, 1.0) * 0.045 * (1.0 - edge);
            let mut nxy_x = n2x * slope + fpx;
            let mut nxy_y = n2y * slope + fpy;
            let nxy_len2 = nxy_x * nxy_x + nxy_y * nxy_y;
            if nxy_len2 > 0.99 {
                let s = 0.99 / nxy_len2.sqrt();
                nxy_x *= s;
                nxy_y *= s;
            }
            let nz = (1.0 - (nxy_x * nxy_x + nxy_y * nxy_y)).max(0.001).sqrt();

            // Snell 定律：空气 1.0 → 玻璃 1.45，I = (0,0,-1)，N = (nxy_x, nxy_y, nz)
            let eta = 1.0 / 1.45;
            let cosi = nz;
            let k = 1.0 - eta * eta * (1.0 - cosi * cosi);
            let sqrt_k = k.max(0.0).sqrt();
            // R = eta*I - (eta*cosi - sqrt_k)*N
            let coef = eta * cosi - sqrt_k;
            // 修正为标准 Snell：R = eta*I + (eta*cosi - sqrt(k))*N（此前负号写反导致斜面外散）
            let rx = coef * nxy_x;
            let ry = coef * nxy_y;
            let rz = -eta + coef * nz; // 负值（射入玻璃内部）
            let inv_rz = 1.0 / (-rz).max(0.05);
            // 透镜向心聚拢（中心也有一点放大率）
            let press_off_x = -px * 0.016;
            let press_off_y = -py * 0.016;
            ox_v[idx] = (rx * inv_rz * thickness) + press_off_x * spec.refraction;
            oy_v[idx] = (ry * inv_rz * thickness) + press_off_y * spec.refraction;

            let e2 = edge * edge;
            edge4[idx] = e2 * e2;
            edge28[idx] = edge.powf(2.8);

            outline[idx] = 1.0 - smoothstep(0.12 * scale, 1.1 * scale, (d + 0.65 * scale).abs());
            let cz = (d + 3.0 * scale) / (1.65 * scale);
            caustic[idx] = (-cz * cz).exp();

            let omz = 1.0 - nz;
            let omz5 = omz * omz * omz * omz * omz;
            fresnel_v[idx] = 0.04 + 0.96 * omz5;

            // 宽面反射（斜向柔和亮带，静态预计算）
            let face_x = (px / hw.max(1.0)).clamp(-1.0, 1.0);
            let face_y = (py / hh.max(1.0)).clamp(-1.0, 1.0);
            let br = (face_x * 0.55 + face_y * 0.8 + 0.18) * 1.6;
            broad_v[idx] = (-br * br).exp();

            // 背光侧暗边：e4*e4 * max(dot(n2, (0.45,-0.89)),0)^5 * 0.095
            let bdx = n2x * 0.45465 - n2y * 0.89062; // normalize(0.45, -0.89)
            let bdxp = bdx.max(0.0);
            let bd2 = bdxp * bdxp;
            dark_edge_v[idx] = edge4[idx] * edge4[idx] * bd2 * bd2 * bdxp * 0.095;
        }
    }

    GeomTile {
        w, h, cov, nx: nx_v, ny: ny_v, edge: edge_v, ox: ox_v, oy: oy_v,
        edge28, edge4, outline, caustic, fresnel: fresnel_v, shadow, broad: broad_v, dark_edge: dark_edge_v,
    }
}

/// 鼠标悬停与按压交互参数（mx/my 为相对控件左上角的局部坐标）
#[derive(Clone, Copy, Debug, Default)]
pub struct Hover {
    pub amount: f32,
    pub mx: f32,
    pub my: f32,
    /// 按压程度 0..1（驱动厚度折射与光强反馈）
    pub press: f32,
}

/// 背景场上下文（含深浅色与背景不透明度），每次背景更新构建一次，供全部 tile 共享采样
pub struct SceneField {
    dark: bool,
    bg_alpha: f32,
    field: BgField,
    modal_bg: Option<ModalBgField>,
}

impl SceneField {
    pub fn build(bg: &Background) -> Self {
        Self { dark: bg.dark, bg_alpha: bg.bg_alpha, field: BgField::build(bg), modal_bg: None }
    }

    /// 弹窗专用：折射底图优先取打开弹窗前抓取的【真实主界面像素快照】，
    /// 不再手绘任何模拟按钮/边框，确保弯折图案与真实界面位置、圆角完全对应。
    pub fn build_modal(bg: &Background) -> Self {
        Self { dark: bg.dark, bg_alpha: bg.bg_alpha, field: BgField::build(bg), modal_bg: Some(ModalBgField::build(bg)) }
    }
}

/// 主界面玻璃透镜采样（全局逻辑坐标，清晰背景场）
pub fn sample_scene_bg(ctx: &SceneField, x: f32, y: f32) -> (f32, f32, f32) {
    ctx.field.sample_mixed(x, y)
}

/// 设置弹窗玻璃透镜采样（优先真实主界面快照原图）
pub fn sample_modal_bg(ctx: &SceneField, x: f32, y: f32) -> (f32, f32, f32) {
    if let Some(ref mbg) = ctx.modal_bg {
        mbg.sample_sharp(x, y)
    } else {
        ctx.field.sample_mixed(x, y)
    }
}

/// 弹窗打开前抓取的窗口客户区真实像素快照（RGBA8）
pub struct ModalSnapshot {
    pub w: usize,
    pub h: usize,
    pub rgba: Vec<u8>,
}

static MODAL_SNAPSHOT: std::sync::OnceLock<
    std::sync::Mutex<Option<std::sync::Arc<ModalSnapshot>>>,
> = std::sync::OnceLock::new();

fn modal_snapshot_store() -> &'static std::sync::Mutex<Option<std::sync::Arc<ModalSnapshot>>> {
    MODAL_SNAPSHOT.get_or_init(|| std::sync::Mutex::new(None))
}

/// 在打开设置弹窗【之前】调用，保存无弹窗遮挡的真实主界面截图。
pub fn set_modal_snapshot(snap: Option<ModalSnapshot>) {
    if let Ok(mut g) = modal_snapshot_store().lock() {
        *g = snap.map(std::sync::Arc::new);
    }
}

/// 弹窗折射场：直接对真实主界面截图做双线性采样。
/// 仅在抓屏不可用的兜底场景使用纯背景渐变网格，绝不绘制虚假按钮或边框。
struct ModalBgField {
    x0: f32,
    y0: f32,
    step: f32,
    cols: usize,
    rows: usize,
    fallback: Vec<(f32, f32, f32)>,
    snap: Option<std::sync::Arc<ModalSnapshot>>,
}

impl ModalBgField {
    fn build(bg: &Background) -> Self {
        let snap = modal_snapshot_store().lock().ok().and_then(|g| g.clone());
        if let Some(ref s) = snap {
            if s.w > 0 && s.h > 0 && s.rgba.len() == s.w * s.h * 4 {
                return Self { x0: 0.0, y0: 0.0, step: 1.0, cols: 0, rows: 0, fallback: Vec::new(), snap: Some(s.clone()) };
            }
        }
        let x0 = -48.0_f32;
        let y0 = -48.0_f32;
        let step = 2.0_f32;
        let cols = ((DESIGN_W + 96.0) / step).round() as usize + 1;
        let rows = ((DESIGN_H + 96.0) / step).round() as usize + 1;
        let mut fallback = Vec::with_capacity(cols * rows);
        for j in 0..rows {
            let y = y0 + j as f32 * step;
            for i in 0..cols {
                let x = x0 + i as f32 * step;
                fallback.push(bg.color_scene(x, y));
            }
        }
        Self { x0, y0, step, cols, rows, fallback, snap: None }
    }

    #[inline]
    fn sample_sharp(&self, x: f32, y: f32) -> (f32, f32, f32) {
        if let Some(ref s) = self.snap {
            // 窗口逻辑坐标 (0..DESIGN_W, 0..DESIGN_H) -> 物理截图像素坐标
            let px = (x / DESIGN_W * s.w as f32 - 0.5).clamp(0.0, (s.w - 1) as f32);
            let py = (y / DESIGN_H * s.h as f32 - 0.5).clamp(0.0, (s.h - 1) as f32);
            let x0 = px.floor() as usize;
            let y0 = py.floor() as usize;
            let x1 = (x0 + 1).min(s.w - 1);
            let y1 = (y0 + 1).min(s.h - 1);
            let fx = px - x0 as f32;
            let fy = py - y0 as f32;
            let rd = &s.rgba;
            let i00 = (y0 * s.w + x0) * 4;
            let i10 = (y0 * s.w + x1) * 4;
            let i01 = (y1 * s.w + x0) * 4;
            let i11 = (y1 * s.w + x1) * 4;
            let mut out = (0.0, 0.0, 0.0);
            for c in 0..3 {
                let a = rd[i00 + c] as f32 * (1.0 - fx) + rd[i10 + c] as f32 * fx;
                let b = rd[i01 + c] as f32 * (1.0 - fx) + rd[i11 + c] as f32 * fx;
                let v = a * (1.0 - fy) + b * fy;
                if c == 0 { out.0 = v; } else if c == 1 { out.1 = v; } else { out.2 = v; }
            }
            out
        } else {
            BgField::sample_arr(&self.fallback, self.x0, self.y0, self.step, self.cols, self.rows, x, y)
        }
    }
}

fn render_ctx_tile(ctx: &SceneField, spec: &Spec, hover: Hover) -> SharedPixelBuffer<Rgba8Pixel> {
    let geom = get_geom(spec);
    render_ctx_pixels(ctx, &geom, spec, hover)
}

fn render_ctx_pixels(ctx: &SceneField, geom: &GeomTile, spec: &Spec, hover: Hover) -> SharedPixelBuffer<Rgba8Pixel> {
    let field = &ctx.field;
    let r = spec.rect;
    let m = spec.margin;
    let w = geom.w;
    let h = geom.h;
    let dark = ctx.dark;
    let bg_alpha = ctx.bg_alpha;

    // 玻璃本体填充 alpha：满背景不透明度时=1；背景透明时保留约 0.16~0.25 薄雾，让流光与亚克力模糊透进玻璃
    let glass_body_a = if bg_alpha >= 0.999 { 1.0 } else { 0.16 + 0.84 * bg_alpha };
    let body_a_base = match spec.kind {
        Kind::Glass => glass_body_a,
        Kind::ModalGlass => 1.0, // 弹窗玻璃透明度在像素级按 edge 计算
        _ => 1.0,
    };

    let (sh_rgb, sh_a) = match spec.kind {
        Kind::Glass if spec.interactive => {
            if dark { ((10.0, 14.0, 30.0), 72.0 / 255.0) } else { ((70.0, 95.0, 150.0), 22.0 / 255.0) }
        }
        Kind::Glass => {
            if dark { ((0.0, 0.0, 0.0), 42.0 / 255.0) } else { ((50.0, 80.0, 140.0), 20.0 / 255.0) }
        }
        Kind::ModalGlass => {
            if dark { ((0.0, 0.0, 0.0), 118.0 / 255.0) } else { ((22.0, 38.0, 80.0), 62.0 / 255.0) }
        }
        Kind::Solid => {
            if dark { ((15.0, 20.0, 40.0), 80.0 / 255.0) } else { ((40.0, 70.0, 130.0), 50.0 / 255.0) }
        }
        Kind::Main => {
            if dark { ((40.0, 120.0, 255.0), 72.0 / 255.0) } else { ((25.0, 105.0, 240.0), 62.0 / 255.0) }
        }
        Kind::MainRunning => {
            if dark { ((235.0, 80.0, 80.0), 76.0 / 255.0) } else { ((215.0, 70.0, 70.0), 62.0 / 255.0) }
        }
    };
    let sh_a = sh_a * (1.0 + 0.20 * hover.amount);

    let cursor_valid = hover.mx >= -r.w * 0.25 && hover.mx <= r.w * 1.25 && hover.my >= -r.h * 0.25 && hover.my <= r.h * 1.25;
    let (light_x, light_y) = if spec.interactive && hover.amount > 0.01 && cursor_valid {
        let dx = (hover.mx - r.w * 0.5) / r.w;
        let dy = (hover.my - r.h * 0.5) / r.h;
        let vx = -0.45 + dx * 1.6;
        let vy = -0.89 + dy * 1.8;
        let l = (vx * vx + vy * vy).sqrt().max(1e-4);
        (vx / l, vy / l)
    } else {
        let l = (0.45f32 * 0.45 + 0.89 * 0.89).sqrt();
        (-0.45 / l, -0.89 / l)
    };

    let (tint_col, tint_base, disp_k) = if dark {
        ((40.8, 61.2, 86.7), 0.112, 2.6)
    } else {
        ((247.35, 251.175, 255.0), 0.057, 2.2)
    };
    let tint_a = (tint_base * (1.0 - 0.35 * hover.amount)).min(0.25);


    let mx_t = hover.mx;
    let my_t = hover.my;
    let hover_on = spec.interactive && hover.amount > 0.01 && cursor_valid;
    let press = hover.press.clamp(0.0, 1.0);
    let bulge_k = if hover_on { hover.amount * 0.24 } else { 0.0 };
    let bulge_inv_r2 = 1.0 / 21000.0;
    let bulge_r2_max = 21000.0;

    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w as u32, h as u32);
    let pixels = buf.make_mut_bytes();

    for j in 0..h {
        let ly = j as f32 + 0.5 - m;
        let gy_base = r.y + ly;
        let main_t = (ly / r.h).clamp(0.0, 1.0);
        for i in 0..w {
            let lx = i as f32 + 0.5 - m;
            let gx_base = r.x + lx;
            let idx = j * w + i;
            let cov = geom.cov[idx];
            let sh_alpha = (sh_a * geom.shadow[idx]).min(0.85);
            let (shr, shg, shb) = sh_rgb;

            if cov <= 0.0005 {
                let o = idx * 4;
                if sh_alpha <= 1e-4 {
                    pixels[o] = 0; pixels[o + 1] = 0; pixels[o + 2] = 0; pixels[o + 3] = 0;
                } else {
                    pixels[o] = shr as u8; pixels[o + 1] = shg as u8; pixels[o + 2] = shb as u8;
                    pixels[o + 3] = (sh_alpha * 255.0) as u8;
                }
                continue;
            }

            let ((ic_r, ic_g, ic_b), hl) = match spec.kind {
                Kind::Glass => {
                    let nx = geom.nx[idx];
                    let ny = geom.ny[idx];
                    let edge = geom.edge[idx];
                    let pscale = 1.0 + press * 0.18;
                    let ox = geom.ox[idx] * pscale;
                    let oy = geom.oy[idx] * pscale;

                    let mut at_x = gx_base + ox;
                    let mut at_y = gy_base + oy;
                    if hover_on {
                        let dxm = lx - mx_t;
                        let dym = ly - my_t;
                        let r2 = dxm * dxm + dym * dym;
                        if r2 < bulge_r2_max {
                            let t = 1.0 - r2 * bulge_inv_r2;
                            let bk = bulge_k * t * t; // 平滑多项式凸透镜衰减（无 exp 调用）
                            at_x -= dxm * bk;
                            at_y -= dym * bk;
                        }
                    }

                    let mut c = field.sample_mixed(at_x, at_y);
                    let mut hl = 0.0_f32;
                    let sharp = c;

                    // 仅在色散位移达到可感知像素量时才做额外采样（内圈偏移 <0.35px 跳过）
                    if spec.dispersion > 0.0 && edge > 0.2 {
                        let ds = geom.edge28[idx] * spec.dispersion * disp_k * (1.0 + press * 0.2);
                        if ds > 0.35 {
                            let sr = field.sample_raw(at_x + nx * ds, at_y + ny * ds);
                            let sb = field.sample_raw(at_x - nx * ds, at_y - ny * ds);
                            c.0 += (sr.0 - sharp.0) * 0.85;
                            c.2 += (sb.2 - sharp.2) * 0.85;
                        }
                    }

                    let luma = 0.2126 * c.0 + 0.7152 * c.1 + 0.0722 * c.2;
                    c.0 = luma + (c.0 - luma) * 1.035;
                    c.1 = luma + (c.1 - luma) * 1.035;
                    c.2 = luma + (c.2 - luma) * 1.035;
                    c = over(c, tint_col, tint_a);

                    let ld = (nx * light_x + ny * light_y).max(0.0);
                    let od = (-(nx * light_x + ny * light_y)).max(0.0);
                    let ld2 = ld * ld;
                    let directional = ld2 * ld2 * ld2 * ld;
                    let od2 = od * od;
                    let opposite = od2 * od2 * od2 * od * 0.52;

                    let e4 = geom.edge4[idx];
                    let edge_light = (directional + opposite) * e4;
                    let fres = geom.fresnel[idx];
                    let spec_v = edge_light * 0.075 + geom.outline[idx] * (0.022 + directional * 0.42 + opposite * 0.16) + fres * 0.04;
                    // 鼠标跟随流光：光标附近轮廓亮边被点亮，表面掠过极淡柔光
                    let mut cursor_edge = 0.0_f32;
                    if hover_on {
                        let dxg = lx - mx_t;
                        let dyg = ly - my_t;
                        let r2g = dxg * dxg + dyg * dyg;
                        if r2g < 18225.0 {
                            let t = 1.0 - r2g * (1.0 / 18225.0);
                            cursor_edge = geom.outline[idx] * (t * t) * hover.amount * 0.24;
                        }
                    }

                    if fres > 0.16 {
                        let env = field.sample_raw(gx_base + nx * 34.0, gy_base + ny * 34.0);
                        let env_mix = fres * 0.12;
                        c.0 += (env.0 - c.0) * env_mix;
                        c.1 += (env.1 - c.1) * env_mix;
                        c.2 += (env.2 - c.2) * env_mix;
                    }

                    let spec_gain = spec_v * 1.2 + cursor_edge;
                    let caus = geom.caustic[idx] * (directional * 0.05 + opposite * 0.095 + hover.amount * 0.012);
                    // 方向亮边/焦散作为独立白色高光层，稍后按 alpha 叠加（不随玻璃底色变淡而消失）
                    hl += spec_gain + caus;

                    let broad = geom.broad[idx] * (0.034 + press * 0.045 + hover.amount * 0.016);
                    c = over(c, (255.0, 255.0, 255.0), broad);

                    if hover_on {
                        let dxm = lx - mx_t;
                        let dym = ly - my_t;
                        let r2 = dxm * dxm + dym * dym;
                        if r2 < 32400.0 {
                            let t = 1.0 - r2 * (1.0 / 32400.0);
                            hl += t * t * t * 0.065 * hover.amount;
                        }
                    }

                    let dark_edge = geom.dark_edge[idx] * 1.35;
                    c.0 -= 255.0 * dark_edge;
                    c.1 -= 255.0 * dark_edge;
                    c.2 -= 255.0 * dark_edge * 0.96;

                    if !dark {
                        let line_d = (edge - 0.92).abs();
                        if line_d < 0.08 {
                            let k = (1.0 - line_d / 0.08) * 0.06;
                            c = over(c, (128.0, 152.0, 198.0), k);
                        }
                    }
                    (c, hl)
                }
                Kind::ModalGlass => {
                    // Lens Thick 液态玻璃：折射位移按原版 Snell 透镜公式计算（斜面外沿可达 ~55px），
                    // 中心用 2.4px 九点模糊核透射下方真实色彩（轻雾 tint），斜面把几何轮廓弯折进玻璃。
                    let mbg = ctx.modal_bg.as_ref().expect("ModalGlass requires modal_bg");
                    let n2x = geom.nx[idx];
                    let n2y = geom.ny[idx];
                    let edge: f32 = geom.edge[idx];

                    let slope = edge.powf(1.65) * 0.94;
                    let fpx = ((lx - r.w * 0.5) / (r.w * 0.5).max(1.0)).clamp(-1.0, 1.0) * 0.012 * (1.0 - edge);
                    let fpy = ((ly - r.h * 0.5) / (r.h * 0.5).max(1.0)).clamp(-1.0, 1.0) * 0.012 * (1.0 - edge);
                    let nxy_x = n2x * slope + fpx;
                    let nxy_y = n2y * slope + fpy;
                    let nl2 = (nxy_x * nxy_x + nxy_y * nxy_y).min(0.99);
                    let nzz = (1.0 - nl2).max(0.001).sqrt();
                    let eta = 1.0 / 1.45_f32;
                    let cosi = nzz;
                    let kk = (1.0 - eta * eta * (1.0 - cosi * cosi)).max(0.0).sqrt();
                    let coef = eta * cosi - kk;
                    // 标准 Snell 折射向量：R = eta*I + (eta*cosi - sqrt(k))*N（I=(0,0,-1)）
                    let rxx = coef * nxy_x;
                    let ryy = coef * nxy_y;
                    let rzz = -eta + coef * nzz;
                    let refr_k = spec.refraction;
                    let thick = 18.0 + refr_k * 57.0;
                    let mut offx = rxx / (-rzz).max(0.05) * thick * refr_k;
                    let mut offy = ryy / (-rzz).max(0.05) * thick * refr_k;
                    // 按斜面斜率自然限制最大偏移在 56px，避免极端角落跳变
                    let off_len = (offx * offx + offy * offy).sqrt();
                    if off_len > 56.0 {
                        offx *= 56.0 / off_len;
                        offy *= 56.0 / off_len;
                    }
                    let at_x = gx_base + offx;
                    let at_y = gy_base + offy;

                    // 中心平坦区轻量采样，斜面用 Lens 九点模糊核（性能优化）
                    let mut c = if edge < 0.10 {
                        mbg.sample_sharp(at_x, at_y)
                    } else {
                        let blur_r = if spec.bevel > 30.0 && spec.bevel < 40.0 { 6.5 } else { 2.4 };
                        let s0 = mbg.sample_sharp(at_x, at_y);
                        let mut acc = (s0.0 * 0.24, s0.1 * 0.24, s0.2 * 0.24);
                        let samples8 = [
                            (blur_r, 0.0, 0.12), (-blur_r, 0.0, 0.12), (0.0, blur_r, 0.12), (0.0, -blur_r, 0.12),
                            (blur_r * 0.707, blur_r * 0.707, 0.07), (-blur_r * 0.707, blur_r * 0.707, 0.07),
                            (blur_r * 0.707, -blur_r * 0.707, 0.07), (-blur_r * 0.707, -blur_r * 0.707, 0.07),
                        ];
                        for (dx, dy, w) in samples8 {
                            let sc = mbg.sample_sharp(at_x + dx, at_y + dy);
                            acc.0 += sc.0 * w; acc.1 += sc.1 * w; acc.2 += sc.2 * w;
                        }
                        acc
                    };

                    // 色散 split = n2 * edge^2.8 * uDispersion(0.65) * 2.6
                    let split = edge.powf(2.8) * spec.dispersion * 2.6;
                    if split > 0.05 {
                        let sr = mbg.sample_sharp(at_x + n2x * split, at_y + n2y * split);
                        let sb = mbg.sample_sharp(at_x - n2x * split, at_y - n2y * split);
                        let base_sp = mbg.sample_sharp(at_x, at_y);
                        c.0 += (sr.0 - base_sp.0) * 0.8;
                        c.2 += (sb.2 - base_sp.2) * 0.8;
                    }

                    // 饱和度微提 1.035 + 自适应 tint（uTint 取 0.10，清透少白雾）
                    let luma = 0.2126 * c.0 + 0.7152 * c.1 + 0.0722 * c.2;
                    c.0 = luma + (c.0 - luma) * 1.035;
                    c.1 = luma + (c.1 - luma) * 1.035;
                    c.2 = luma + (c.2 - luma) * 1.035;
                    let tint_rgb = if dark { (40.0, 61.0, 86.0) } else { (247.35, 251.2, 255.0) };
                    let tint_k = if spec.bevel > 30.0 && spec.bevel < 40.0 { 0.22 } else { 0.10 };
                    c = over(c, tint_rgb, if dark { tint_k + 0.08 } else { tint_k });

                    // Lens 原版高光/反射/焦散/暗边（直接在透射色 c 上作色光运算，保持玻璃亮度层次）
                    let ld = (n2x * light_x + n2y * light_y).max(0.0);
                    let od = (-(n2x * light_x + n2y * light_y)).max(0.0);
                    let directional = ld.powi(7);
                    let opposite = od.powi(7) * 0.52;
                    let fres = 0.04 + 0.96 * (1.0 - nzz).powi(5);
                    let outline = geom.outline[idx];
                    let edge_light = (directional + opposite) * edge.powi(4);
                    let spec = edge_light * 0.075 + outline * (0.024 + directional * 0.48 + opposite * 0.20) + fres * 0.04;
                    let env = mbg.sample_sharp(gx_base + n2x * 34.0, gy_base + n2y * 34.0);
                    c = over(c, env, fres * 0.12);
                    // 高光带环境色（Lens: c += mix(1, env, .18) * spec）
                    c.0 += (255.0 * 0.82 + env.0 * 0.18) * spec * 2.2;
                    c.1 += (255.0 * 0.82 + env.1 * 0.18) * spec * 2.2;
                    c.2 += (255.0 * 0.82 + env.2 * 0.18) * spec * 2.2;
                    c.0 += geom.caustic[idx] * (opposite * 0.16 + 0.018);
                    c.1 += geom.caustic[idx] * (opposite * 0.16 + 0.018);
                    c.2 += geom.caustic[idx] * (opposite * 0.16 + 0.018);

                    // 宽面反射：ambient 采样中心偏左下，mix(c, ambient+38, broad*0.06)
                    let amb = mbg.sample_sharp(r.x + r.w * 0.3, r.y + r.h * 0.62);
                    let br_mix = geom.broad[idx] * 0.075;
                    c = over(c, ((amb.0 + 30.0).min(255.0), (amb.1 + 30.0).min(255.0), (amb.2 + 30.0).min(255.0)), br_mix);

                    // 背光暗边
                    let dark_e = edge.powi(8) * (n2x * 0.45 - n2y * 0.89).max(0.0) * 0.14;
                    c.0 -= 255.0 * dark_e;
                    c.1 -= 255.0 * dark_e;
                    c.2 -= 255.0 * dark_e * 0.96;
                    (c, 0.0) // 高光已并入 c，返回 hl=0，配合下方 ModalGlass body_a=1 不透明输出
                }
                Kind::Solid => {
                    let base = if dark { (251.0, 251.0, 253.0) } else { (255.0, 255.0, 255.0) };
                    let p2 = (1.0 - ly / (r.h * 0.5)).clamp(0.0, 1.0);
                    (over(base, (255.0, 255.0, 255.0), 50.0 / 255.0 * p2 + 0.03 * hover.amount), 0.0)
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
                    let rgb = (
                        (top.0 + (bot.0 - top.0) * t + boost).min(255.0),
                        (top.1 + (bot.1 - top.1) * t + boost).min(255.0),
                        (top.2 + (bot.2 - top.2) * t + boost).min(255.0),
                    );
                    (rgb, 0.0)
                }
            };

            let body_a = if spec.kind == Kind::ModalGlass { cov } else { body_a_base * cov };
            // 阴影强度随背景不透明度衰减（弹窗玻璃为独立浮层，阴影不衰减）
            let sh_eff = if spec.kind == Kind::ModalGlass || bg_alpha >= 0.999 { sh_alpha } else { sh_alpha * (0.3 + 0.7 * bg_alpha) };
            let a0 = body_a + sh_eff * (1.0 - body_a);
            let prem0_r = ic_r * body_a + shr * sh_eff * (1.0 - body_a);
            let prem0_g = ic_g * body_a + shg * sh_eff * (1.0 - body_a);
            let prem0_b = ic_b * body_a + shb * sh_eff * (1.0 - body_a);
            // 叠加独立高光层（亮边、焦散、光标流光），保持玻璃边缘折射与亮边始终清晰
            let hl_a = hl.clamp(0.0, 1.0) * cov;
            let a_out = hl_a + a0 * (1.0 - hl_a);
            let o = idx * 4;
            if a_out <= 1e-5 {
                pixels[o] = 0; pixels[o + 1] = 0; pixels[o + 2] = 0; pixels[o + 3] = 0;
            } else {
                let prem_r = 255.0 * hl_a + prem0_r * (1.0 - hl_a);
                let prem_g = 255.0 * hl_a + prem0_g * (1.0 - hl_a);
                let prem_b = 255.0 * hl_a + prem0_b * (1.0 - hl_a);
                pixels[o] = (prem_r / a_out).clamp(0.0, 255.0) as u8;
                pixels[o + 1] = (prem_g / a_out).clamp(0.0, 255.0) as u8;
                pixels[o + 2] = (prem_b / a_out).clamp(0.0, 255.0) as u8;
                pixels[o + 3] = (a_out.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            }
        }
    }
    buf
}

// ── 公开接口（供 app.rs 调用）──

pub fn chip_rect(i: usize) -> Rect {
    Rect { x: CHIP_X0 + i as f32 * (CHIP_W + CHIP_GAP), y: CHIP_Y, w: CHIP_W, h: CHIP_H }
}

// 大卡片：圆角约 22~24px、bevel 斜面 22px、边缘折射感强、色散适中
pub fn spec_card() -> Spec { Spec::glass(CARD, 23.0, 22.0, 0.34, 3.2, 24.0, true) }
// 按钮：50px 高、圆角块约 16px（非药丸）、斜面 12px
pub fn spec_chip(i: usize) -> Spec { Spec::glass(chip_rect(i), 16.0, 12.0, 0.30, 2.6, 14.0, false) }
pub fn spec_input() -> Spec { Spec::glass(INPUT, 11.0, 11.0, 0.22, 1.8, 14.0, false) }
pub fn spec_apply() -> Spec { Spec::glass(APPLY, 11.0, 11.0, 0.22, 1.8, 14.0, false) }
pub fn spec_launch() -> Spec { Spec::glass(LAUNCH, 13.0, 12.0, 0.22, 1.8, 14.0, false) }
pub fn spec_settings() -> Spec { Spec::glass(SETTINGS, 9.0, 7.0, 0.18, 1.2, 10.0, false) }
/// 设置弹窗玻璃：方案 2 宽斜面强透镜款（46px 宽斜面、高折射位移弯折背景轮廓）
pub fn spec_modal() -> Spec { Spec { kind: Kind::ModalGlass, ..Spec::glass(MODAL, 28.0, 46.0, 1.15, 0.85, 22.0, false) } }

pub fn spec_chip_selected() -> Spec {
    Spec { kind: Kind::Solid, ..spec_chip(0) }
}
pub fn spec_launch_hover() -> Spec {
    Spec { kind: Kind::Main, margin: 14.0, ..spec_launch() }
}
pub fn spec_main(running: bool) -> Spec {
    Spec { rect: MAIN, radius: 13.0, bevel: 0.0, refraction: 0.0, dispersion: 0.0, kind: if running { Kind::MainRunning } else { Kind::Main }, margin: 18.0, interactive: false }
}


/// 主题静态 tile（实色与 hover 预设，只在主题变化时重算）
pub struct StaticTiles {
    pub chip_selected: Image,
    pub chip_selected_hover: Image,
    pub chip_hover: [Image; 5],
    pub apply_hover: Image,
    pub launch_hover: Image,
    pub main: Image,
    pub main_hover: Image,
    pub main_run: Image,
    pub main_run_hover: Image,
    pub settings_hover: Image,
}

pub fn render_static(ctx: &SceneField) -> StaticTiles {
    let h0 = Hover::default();
    let h1c = |r: Rect| Hover { amount: 1.0, mx: r.w * 0.5, my: r.h * 0.5, press: 0.0 };
    StaticTiles {
        chip_selected: Image::from_rgba8(render_ctx_tile(ctx, &spec_chip_selected(), h0)),
        chip_selected_hover: Image::from_rgba8(render_ctx_tile(ctx, &spec_chip_selected(), h1c(spec_chip_selected().rect))),
        chip_hover: std::array::from_fn(|i| {
            tile_image(ctx, &spec_chip(i), h1c(spec_chip(i).rect))
        }),
        apply_hover: tile_image(ctx, &spec_apply(), h1c(spec_apply().rect)),
        launch_hover: Image::from_rgba8(render_ctx_tile(ctx, &spec_launch_hover(), h0)),
        main: Image::from_rgba8(render_ctx_tile(ctx, &spec_main(false), h0)),
        main_hover: Image::from_rgba8(render_ctx_tile(ctx, &spec_main(false), h1c(MAIN))),
        main_run: Image::from_rgba8(render_ctx_tile(ctx, &spec_main(true), h0)),
        main_run_hover: Image::from_rgba8(render_ctx_tile(ctx, &spec_main(true), h1c(MAIN))),
        settings_hover: tile_image(ctx, &spec_settings(), h1c(spec_settings().rect)),
    }
}

fn tile_image(ctx: &SceneField, spec: &Spec, hover: Hover) -> Image {
    Image::from_rgba8(render_ctx_tile(ctx, spec, hover))
}

pub fn render_modal(ctx: &SceneField) -> Image {
    tile_image(ctx, &spec_modal(), Hover::default())
}

pub fn render_card(ctx: &SceneField, card_hover: Hover) -> Image {
    tile_image(ctx, &spec_card(), card_hover)
}

pub fn render_chips_and_controls(ctx: &SceneField) -> (Vec<Image>, Image, Image, Image, Image) {
    let h0 = Hover::default();
    let chips = (0..5).map(|i| tile_image(ctx, &spec_chip(i), h0)).collect();
    (
        chips,
        tile_image(ctx, &spec_input(), h0),
        tile_image(ctx, &spec_apply(), h0),
        tile_image(ctx, &spec_launch(), h0),
        tile_image(ctx, &spec_settings(), h0),
    )
}

/// 斜向色带几何参数（角度 -24°，宽 170/190/130 逻辑像素，与 Slint 端 Rectangle 完全一致）
pub const BAND_ANGLE_DEG: f32 = -24.0;
pub const BAND_WIDTHS: [f32; 4] = [135.0, 150.0, 125.0, 110.0];

#[inline]
fn band_alpha_t(t: f32) -> f32 {
    // 0..20% 升、20%..80% 平台、80%..100% 降（对应渐变 stops 0/20%/80%/100%）
    if t <= 0.0 || t >= 1.0 { 0.0 }
    else if t < 0.20 { t / 0.20 }
    else if t > 0.80 { (1.0 - t) / 0.20 }
    else { 1.0 }
}

/// 返回 (边缘基色 c_base, 中心饱和脊色 c_mid, 峰值 alpha)
/// 色带中心带一条高饱和彩脊，让透镜在色带内部也能弯折出鲜明色彩流动
#[inline]
fn band_params(dark: bool, i: usize) -> ((f32, f32, f32), (f32, f32, f32), f32) {
    match (dark, i) {
        (false, 0) => ((255.0, 186.0, 214.0), (250.0, 116.0, 176.0), 0.60),
        (false, 1) => ((156.0, 208.0, 255.0), (64.0, 154.0, 255.0), 0.62),
        (false, 2) => ((214.0, 186.0, 255.0), (170.0, 118.0, 250.0), 0.58),
        (false, _) => ((255.0, 204.0, 190.0), (255.0, 156.0, 150.0), 0.56),
        (true, 0) => ((232.0, 110.0, 170.0), (248.0, 88.0, 164.0), 0.34),
        (true, 1) => ((80.0, 150.0, 250.0), (56.0, 150.0, 255.0), 0.36),
        (true, 2) => ((150.0, 104.0, 238.0), (168.0, 112.0, 255.0), 0.32),
        (true, _) => ((236.0, 120.0, 150.0), (248.0, 98.0, 138.0), 0.30),
    }
}

#[inline]
fn mix_rgb(a: (f32, f32, f32), b: (f32, f32, f32), u: f32) -> (f32, f32, f32) {
    (a.0 + (b.0 - a.0) * u, a.1 + (b.1 - a.1) * u, a.2 + (b.2 - a.2) * u)
}

/// 给定 Slint 旋转矩形（中心 bx,by、宽 w、角度 BAND_ANGLE_DEG）下某点的颜色叠加
pub fn sample_band(dark: bool, i: usize, x: f32, y: f32, bx: f32, by: f32, dst: (f32, f32, f32)) -> (f32, f32, f32) {
    let a = BAND_ANGLE_DEG.to_radians();
    let (sin_a, cos_a) = a.sin_cos();
    let dx = x - bx;
    let dy = y - by;
    let lx = dx * cos_a + dy * sin_a;
    let w = BAND_WIDTHS[i];
    let t = (lx + w * 0.5) / w;
    let k = band_alpha_t(t);
    if k <= 0.001 { return dst; }
    let (cb, cm, amax) = band_params(dark, i);
    // RGB 插值与 Slint @linear-gradient stops (0%, 20%, 50%, 80%, 100%) 严格一致
    let rgb = if t < 0.5 {
        mix_rgb(cb, cm, ((t - 0.2) / 0.3).clamp(0.0, 1.0))
    } else {
        mix_rgb(cm, cb, ((t - 0.5) / 0.3).clamp(0.0, 1.0))
    };
    over(dst, rgb, amax * k)
}
