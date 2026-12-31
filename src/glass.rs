//! 液态玻璃折射渲染器（CPU 逐像素，零第三方运行时依赖）。
//!
//! 光学模型参考 Lens（design-systems/lens）实时透镜着色器与 Qyin Liquid Glass 规范移植：
//! - 斜面法线：SDF 梯度方向 n2 与 bevel 斜率 pow(edge,1.65) 叠加极轻表面曲率，中心平整清澈。
//! - Snell 折射：入射光线 (0,0,-1) 经折射率 1.45 介质折射，按厚度投影出采样偏移，并叠加
//!   轻微向中心聚拢的透镜放大效应（offset -= p * k）。
//! - 背景采样：全窗口 4px 网格构建一次清晰背景场，各透镜着色器按需做 9 点核模糊，避免逐 tile 重算。
//! - 边缘色散：R/B 通道沿法线反向微移（pow(edge,2.8) 包络，仅边缘出现彩虹色散）。
//! - 高光与厚度：窄而方向性的亮边（随鼠标位置改变光向）+ 焦散细环 + 环境反射（Fresnel）
//!   + 极淡鼠标柔光斑与局部凸透镜放大（跟随鼠标流动）+ 背光侧暗边撑出立体感（少泛白）。
//! - 颜色输出：统一标准 source-over 合成 straight-alpha 像素交给 `Image::from_rgba8`，
//!   不再出现半透明边缘颜色被预乘假设污染导致的接缝/灰边。
//!
//! 性能设计：
//! - 几何与法线、Snell 基础偏移、outline、caustic、fresnel 等静态量按控件规格缓存一次（FNV 精确 key）；
//! - 背景场每帧只算一次，所有玻璃 tile 共享；
//! - 与背景漂移同步的小玻璃 tile 由 app.rs 按帧分频刷新，大卡片每 2 帧刷新、鼠标悬停时逐帧刷新。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

pub const DESIGN_W: f32 = 900.0;
pub const DESIGN_H: f32 = 560.0;

// ── 布局常量（设计像素）：UI 侧用绝对定位保证与此处完全一致 ──
pub const CARD: Rect = Rect { x: 20.0, y: 44.0, w: 330.0, h: 496.0 };
/// 目标帧率进度条轨道（液态玻璃透镜，两端 14px 半圆；app.rs 与 ui/app.slint 共用此几何）
pub const PROGRESS_TRACK: Rect = Rect { x: 370.0, y: 164.0, w: 510.0, h: 28.0 };
pub const INPUT: Rect = Rect { x: 422.0, y: 204.0, w: 120.0, h: 36.0 };
pub const APPLY: Rect = Rect { x: 552.0, y: 204.0, w: 72.0, h: 36.0 };
pub const LAUNCH: Rect = Rect { x: 370.0, y: 458.0, w: 176.0, h: 48.0 };
pub const SETTINGS: Rect = Rect { x: 452.0, y: 520.0, w: 44.0, h: 20.0 };
/// 浮动导航（参考 Lens dock）：外框槽与选中玻璃滑块几何（逻辑像素）
pub const DOCK: Rect = Rect { x: 370.0, y: 90.0, w: 510.0, h: 66.0 };
pub const DOCK_THUMB_W: f32 = 100.4;
pub const DOCK_THUMB_H: f32 = 58.0;
pub const DOCK_THUMB_MARGIN: f32 = 24.0;
pub const CARD_LENS_MARGIN: f32 = 28.0;

/// 控件矩形（设计像素，绝对坐标）
#[derive(Clone, Copy, Debug)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// 一团柔光的当前参数（由 app.rs 的流光驱动每帧写入）。
/// cx/cy 为设计坐标归一化位置；rgb 为当前阶段插值后的直通色（0..255）；alpha 为该配色源 alpha（0..1）。
#[derive(Clone, Copy, Debug)]
pub struct GlowParam {
    pub cx: f32,
    pub cy: f32,
    pub scale: f32,
    pub alpha: f32,
    pub rgb: (f32, f32, f32),
}

impl Default for GlowParam {
    fn default() -> Self {
        Self { cx: 0.5, cy: 0.5, scale: 1.0, alpha: 1.0, rgb: (255.0, 220.0, 235.0) }
    }
}

/// 背景状态：深浅色 + 四团柔光 + Perlin 丝绸雾时间相位。
/// 窗口背景贴图与玻璃折射场共用同一实例，里外严格同步；窗口固定完全不透明。
#[derive(Clone)]
pub struct Background {
    pub dark: bool,
    pub glows: [GlowParam; 4],
    /// 丝绸雾漂移时间（秒，单调递增，内部取周期模保证长期运行无精度退化）
    pub noise_time: f32,
}

/// 单团光幕预算后的紧凑参数：把半径倒数、光心像素坐标、预乘 alpha 的 RGB 与 sa 预先算好，
/// 避免在数十万像素的内层循环里重复计算浮点除法与 alpha 乘法。
#[derive(Clone, Copy)]
struct PreparedGlow {
    gx: f32,
    gy: f32,
    inv_rad: f32,
    r: f32,
    g: f32,
    b: f32,
    sa: f32,
}

/// 一帧内不变量的预算快照（纯 `Copy`，约 140 字节），供背景贴图与背景场网格共享同一套逐像素公式。
#[derive(Clone, Copy)]
struct PreparedBg {
    glows: [PreparedGlow; 4],
    dark: bool,
    drift: f32,
}

impl Background {
    pub fn new(dark: bool) -> Self {
        Self { dark, glows: [GlowParam::default(); 4], noise_time: 0.0 }
    }

    fn prepare(&self) -> PreparedBg {
        let drift = (self.noise_time * NOISE_DRIFT_SPEED).rem_euclid(256.0);
        let glows = self.glows.map(|g| {
            let sa = g.alpha.clamp(0.0, 1.0);
            let rad = GLOW_BASE_SIZE * g.scale;
            PreparedGlow {
                gx: g.cx * DESIGN_W,
                gy: g.cy * DESIGN_H,
                inv_rad: 1.0 / rad,
                r: g.rgb.0 * (1.0 / 255.0) * sa,
                g: g.rgb.1 * (1.0 / 255.0) * sa,
                b: g.rgb.2 * (1.0 / 255.0) * sa,
                sa,
            }
        });
        PreparedBg { glows, dark: self.dark, drift }
    }

    /// 单像素不透明背景直通色（0..255）。移植自小米 HyperOS OS3 流光 RuntimeShader（miuix `OS3_BG_FRAG`）：
    /// 1) 四团半径≈1 倍屏宽的光幕按 smoothstep 顺序 mix，再除以合成 alpha 归一化——颜色直接互混，不留白缝；
    /// 2) 低频 Perlin 噪声生成斜向漂移的丝绸柔雾：在局部降低饱和度并向明度收缩 + 提亮（代数恒等替换 rgb2hsv/hsv2rgb）。
    pub fn color_rgb(&self, x: f32, y: f32) -> (f32, f32, f32) {
        self.prepare().color_at(x, y)
    }
}

impl PreparedBg {
    /// 单像素公式（无分支 clamp 形式，标量/向量化器均友好）。`color_x4` 与 `BgField` 共用同一公式保证里外一致。
    #[inline(always)]
    fn color_at(&self, x: f32, y: f32) -> (f32, f32, f32) {
        let mut pr = 0.0f32;
        let mut pg = 0.0f32;
        let mut pb = 0.0f32;
        let mut pa = 0.0f32;
        for g in &self.glows {
            let dx = x - g.gx;
            let dy = y - g.gy;
            let d = (dx * dx + dy * dy).sqrt();
            let t = (1.0 - d * g.inv_rad).clamp(0.0, 1.0);
            let pct = t * t * (3.0 - 2.0 * t);
            pr += (g.r - pr) * pct;
            pg += (g.g - pg) * pct;
            pb += (g.b - pb) * pct;
            pa += (g.sa - pa) * pct;
        }
        let inv_a = if pa > 1e-4 { 1.0 / pa } else { 1.0 };
        let (mut cr, mut cg, mut cb) = (pr * inv_a, pg * inv_a, pb * inv_a);

        let nx = (x / DESIGN_W) * NOISE_SCALE - self.drift;
        let ny = (y / DESIGN_W) * NOISE_SCALE - self.drift;
        let nv = perlin_noise(nx, ny).clamp(0.0, 1.0);
        let opposite = nv * nv * (3.0 - 2.0 * nv);
        let sat_off = if self.dark { 0.17 } else { 0.2 };
        let light_off = if self.dark { 0.0 } else { 0.1 };
        let k = opposite * sat_off;
        let l = opposite * light_off;
        let v = cr.max(cg).max(cb);
        cr = (cr + (v - cr) * k + l).clamp(0.0, 1.0);
        cg = (cg + (v - cg) * k + l).clamp(0.0, 1.0);
        cb = (cb + (v - cb) * k + l).clamp(0.0, 1.0);
        (cr * 255.0, cg * 255.0, cb * 255.0)
    }

    /// 4 像素一组同构计算：显式展开 4 个独立像素通道，便于 `-Oz` 下的 SLP 指令级并行打包。
    #[inline]
    fn color_x4(&self, x: [f32; 4], y: f32) -> [(f32, f32, f32); 4] {
        [
            self.color_at(x[0], y),
            self.color_at(x[1], y),
            self.color_at(x[2], y),
            self.color_at(x[3], y),
        ]
    }
}

const NOISE_SCALE: f32 = 1.5;
const NOISE_DRIFT_SPEED: f32 = 0.45;

/// 周期 256×256 格的 Perlin 哈希查找表（65,536 项 = 256KB f32，进程内只初始化一次）。
/// 原哈希值域完全固定，查表结果与逐像素整数哈希逐位一致，省去每像素 4 次乘法雪崩哈希。
static PNOISE_LUT: OnceLock<Box<[f32; 65536]>> = OnceLock::new();

fn pnoise_lut() -> &'static [f32; 65536] {
    PNOISE_LUT.get_or_init(|| {
        let mut lut = Box::new([0.0f32; 65536]);
        for y in 0..256u32 {
            for x in 0..256u32 {
                let mut n = x.wrapping_mul(0x8DA6_B343) ^ y.wrapping_mul(0xD816_3841);
                n = (n ^ (n >> 15)).wrapping_mul(0x85EB_CA6B);
                n ^= n >> 13;
                lut[y as usize * 256 + x as usize] = (n & 0x00FF_FFFF) as f32 * (1.0 / 16_777_216.0);
            }
        }
        lut
    })
}

#[inline(always)]
fn pnoise_hash(ix: i64, iy: i64) -> f32 {
    // 周期 256：对任意正负整数 `(ix & 255)` 恒等于 `ix.rem_euclid(256)`
    pnoise_lut()[(((iy & 255) << 8) | (ix & 255)) as usize]
}

#[inline(always)]
fn perlin_noise(x: f32, y: f32) -> f32 {
    let ix = x.floor() as i64;
    let iy = y.floor() as i64;
    let fx = x - ix as f32;
    let fy = y - iy as f32;
    let a = pnoise_hash(ix, iy);
    let b = pnoise_hash(ix + 1, iy);
    let c = pnoise_hash(ix, iy + 1);
    let d = pnoise_hash(ix + 1, iy + 1);
    let ux = fx * fx * (3.0 - 2.0 * fx);
    let uy = fy * fy * (3.0 - 2.0 * fy);
    a + (b - a) * ux + (c - a) * uy + (a - b - c + d) * ux * uy
}

/// 空间静态均匀噪声（0..1，2D 整数雪崩哈希）：无 IGN 那种低幅度斜向周期纹理，也不随时间跳动（固定胶片颗粒不闪）。
#[inline]
pub fn hash_u01(x: usize, y: usize, salt: u32) -> f32 {
    let mut v = (x as u32).wrapping_mul(0x9E37_79B1) ^ (y as u32).wrapping_mul(0x85EB_CA77) ^ salt.wrapping_mul(0xC2B2_AE3D);
    v ^= v >> 16;
    v = v.wrapping_mul(0x7feb_352d);
    v ^= v >> 15;
    v = v.wrapping_mul(0x846c_a68b);
    v ^= v >> 16;
    (v >> 8) as f32 * (1.0 / 16_777_216.0)
}

/// 无偏抖动量化到 0..255：u ∈ [0,1) 均匀分布时 E[dither_u8(v, u)] = clamp(v, 0, 255)。
/// 替代 `v as u8`（截断既丢精度又自带 -0.5 偏移，且无任何抖动 → 平滑渐变直接出等高线色带）。
#[inline]
pub fn dither_u8(v: f32, u: f32) -> u8 {
    (v.clamp(0.0, 255.0) + u) as u8
}

/// 背景贴图的静态空间抖动噪声缓存（CPU 浮点直算 + 逐像素抖动替代 GPU 低精度渐变 LUT，消除色彩断层）
struct BgNoiseCache {
    w: usize,
    h: usize,
    noise: Arc<Vec<f32>>,
    xs: Arc<Vec<f32>>,
}

thread_local! {
    /// 静态空间噪声缓存：只与像素坐标 `(i, j)` 有关、不随帧变化，按分辨率预计算一次（Arc 共享给常驻工作线程零拷贝）
    static BG_NOISE_CACHE: RefCell<Option<BgNoiseCache>> = const { RefCell::new(None) };
}

/// 释放运行时贴图派生缓存（背景静态噪声表 + 控件几何缓存）。
/// 最小化或收进托盘时调用以缩减驻留内存；恢复显示前由上层重建流程重新填充。
pub fn clear_tile_caches() {
    BG_NOISE_CACHE.with(|c| *c.borrow_mut() = None);
    GEOM_CACHE.with(|c| c.borrow_mut().clear());
}

/// 将背景行区间 `[js, je)` 渲染进 `dst`（长度恰为 `(je - js) * w * 4`），4 像素一组无分支展开。
fn render_bg_rows(pre: &PreparedBg, w: usize, h: usize, range: std::ops::Range<usize>, dst: &mut [u8], xs: &[f32], noise: &[f32]) {
    debug_assert_eq!(dst.len(), (range.end - range.start) * w * 4);
    let inv_h = DESIGN_H / h as f32;
    for (local_j, row) in dst.chunks_exact_mut(w * 4).enumerate() {
        let j = range.start + local_j;
        let y = (j as f32 + 0.5) * inv_h;
        let n_row = &noise[j * w..(j + 1) * w];
        let mut i = 0;
        while i + 4 <= w {
            let cols = pre.color_x4([xs[i], xs[i + 1], xs[i + 2], xs[i + 3]], y);
            for k in 0..4 {
                let up = n_row[i + k];
                let o = (i + k) * 4;
                row[o] = dither_u8(cols[k].0, up);
                row[o + 1] = dither_u8(cols[k].1, up);
                row[o + 2] = dither_u8(cols[k].2, up);
                row[o + 3] = 255;
            }
            i += 4;
        }
        while i < w {
            let (r, g, b) = pre.color_at(xs[i], y);
            let up = n_row[i];
            let o = i * 4;
            row[o] = dither_u8(r, up);
            row[o + 1] = dither_u8(g, up);
            row[o + 2] = dither_u8(b, up);
            row[o + 3] = 255;
            i += 1;
        }
    }
}

/// 整张不透明窗口背景贴图：由 `Background::color_rgb` 同源公式合成，常驻池 4 路并行渲染。
/// 同一亮度型无偏抖动同时作用于 RGB 三通道，避免平滑渐变出现等高线色带且不引入彩色噪点。
pub fn render_background_tile(bg: &Background, w_px: usize, h_px: usize) -> Image {
    let w = w_px.max(1);
    let h = h_px.max(1);

    BG_NOISE_CACHE.with(|cell| {
        let (noise, xs) = {
            let mut cache_borrow = cell.borrow_mut();
            if cache_borrow.as_ref().map(|c| (c.w, c.h)) != Some((w, h)) {
                let mut noise = Vec::with_capacity(w * h);
                for j in 0..h {
                    for i in 0..w {
                        noise.push(hash_u01(i, j, 0xB22B_0002));
                    }
                }
                let inv_w = DESIGN_W / w as f32;
                let xs: Vec<f32> = (0..w).map(|i| (i as f32 + 0.5) * inv_w).collect();
                *cache_borrow = Some(BgNoiseCache { w, h, noise: Arc::new(noise), xs: Arc::new(xs) });
            }
            let c = cache_borrow.as_ref().expect("noise cache just initialized");
            (Arc::clone(&c.noise), Arc::clone(&c.xs))
        };
        let pre = Arc::new(bg.prepare());
        let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w as u32, h as u32);
        let pixels = buf.make_mut_bytes();
        crate::par_pool::parallel_bands(h, w * 4, pixels, move |js, je, dst| {
            render_bg_rows(&pre, w, h, js..je, dst, &xs, &noise);
        });
        Image::from_rgba8(buf)
    })
}

/// 四团超大光幕的基准直径尺度（1.0 倍设计窗口宽度 900px，对齐 HyperOS OS3 `uPoints` 的 `radius=1.0`）。
/// 窗口背景贴图与玻璃折射背景场均引用此常量，保证里外一致。
pub const GLOW_BASE_SIZE: f32 = DESIGN_W;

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
pub fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// 滑动窗口一维盒式模糊（两端夹边延拓，长度不变）。控件阴影掩码与主按钮投影共用同一实现。
fn box_blur_1d(v: &[f32], radius: usize) -> Vec<f32> {
    let len = v.len();
    let mut out = vec![0.0f32; len];
    if len == 0 {
        return out;
    }
    let norm = 1.0 / (2 * radius + 1) as f32;
    let mut acc: f32 = v[0] * (radius as f32 + 1.0);
    for &val in v.iter().take(radius + 1).skip(1) {
        acc += val;
    }
    for i in 0..len {
        let add = if i + radius < len { v[i + radius] } else { v[len - 1] };
        let sub = if i > radius { v[i - radius - 1] } else { v[0] };
        if i > 0 {
            acc += add - sub;
        }
        out[i] = acc * norm;
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// 液态玻璃控件（输入框、应用、启动游戏、设置、进度条等）
    Glass,
    /// 蓝实色 hover 填充（应用/启动游戏 hover 贴图）
    Main,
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

const FIELD_STEP: f32 = 4.0;
const FIELD_PAD: f32 = 64.0;

#[derive(Clone)]
struct BgField {
    x0: f32,
    y0: f32,
    cols: usize,
    rows: usize,
    /// 4px 间距清晰背景采样网格（毛玻璃模糊与折射由透镜渲染端采样合成）
    colors: Vec<(f32, f32, f32)>,
}

impl BgField {
    fn build(bg: &Background) -> Self {
        let x0 = -FIELD_PAD;
        let y0 = -FIELD_PAD;
        let cols = ((DESIGN_W + 2.0 * FIELD_PAD) / FIELD_STEP).ceil() as usize + 1;
        let rows = ((DESIGN_H + 2.0 * FIELD_PAD) / FIELD_STEP).ceil() as usize + 1;
        let mut colors = Vec::with_capacity(cols * rows);
        for j in 0..rows {
            let y = y0 + j as f32 * FIELD_STEP;
            for i in 0..cols {
                colors.push(bg.color_rgb(x0 + i as f32 * FIELD_STEP, y));
            }
        }
        Self { x0, y0, cols, rows, colors }
    }

    #[inline]
    fn sample(&self, x: f32, y: f32) -> (f32, f32, f32) {
        let cols = self.cols;
        let rows = self.rows;
        let fx = ((x - self.x0) / FIELD_STEP).clamp(0.0, (cols - 1) as f32 - 0.001);
        let fy = ((y - self.y0) / FIELD_STEP).clamp(0.0, (rows - 1) as f32 - 0.001);
        let i0 = fx as usize;
        let j0 = fy as usize;
        // Catmull-Rom 双三次插值（C1 连续）：双线性在 4px 网格边界上一阶导数突变，经透镜放大后形成一圈圈网格折痕色带；
        // Catmull-Rom 一阶导数连续且精确复现线性函数，从根上消除网格台阶。
        // 边界用 saturating_sub 钳到第 0 行/列（不能用 wrapping_sub：i0=0 时会绕到 usize::MAX 再被 min 钳到最右列/最下行，拉入对面颜色）。
        let cr_w = |t: f32| -> [f32; 4] {
            let t2 = t * t;
            let t3 = t2 * t;
            [
                -0.5 * t + t2 - 0.5 * t3,
                1.0 - 2.5 * t2 + 1.5 * t3,
                0.5 * t + 2.0 * t2 - 1.5 * t3,
                -0.5 * t2 + 0.5 * t3,
            ]
        };
        let wx = cr_w(fx - i0 as f32);
        let wy = cr_w(fy - j0 as f32);
        let base_col = [i0.saturating_sub(1), i0, (i0 + 1).min(cols - 1), (i0 + 2).min(cols - 1)];
        let base_row = [j0.saturating_sub(1), j0, (j0 + 1).min(rows - 1), (j0 + 2).min(rows - 1)];
        let data = &self.colors;
        let mut out = [0.0f32; 3];
        for (m, &wy_m) in wy.iter().enumerate() {
            let row = base_row[m] * cols;
            let mut acc = [0.0f32; 3];
            for (n, &wx_n) in wx.iter().enumerate() {
                let c = data[row + base_col[n]];
                acc[0] += c.0 * wx_n;
                acc[1] += c.1 * wx_n;
                acc[2] += c.2 * wx_n;
            }
            out[0] += acc[0] * wy_m;
            out[1] += acc[1] * wy_m;
            out[2] += acc[2] * wy_m;
        }
        (out[0], out[1], out[2])
    }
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

/// 几何缓存 key：FNV-1a 混合所有影响几何的精确输入（不量化、不重叠位段，避免不同规格撞 key 复用错几何）
fn geom_cache_key(spec: &Spec) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |v: u64| {
        h ^= v;
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    };
    mix(spec.rect.w.to_bits() as u64);
    mix(spec.rect.h.to_bits() as u64);
    mix(spec.radius.to_bits() as u64);
    mix(spec.bevel.to_bits() as u64);
    mix(spec.refraction.to_bits() as u64);
    mix(spec.margin.to_bits() as u64);
    h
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

            // 实心圆角掩码（向下偏 3.5px），主循环后统一做高斯柔化，消除 smoothstep(-1,2,d) 在边缘外2px堆出的暗环
            let d_sh = sdf(px, py - 3.5, hw, hh, rad);
            shadow[idx] = 1.0 - smoothstep(-0.5, 0.5, d_sh);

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

    // 阴影掩码做 3 次盒式模糊近似高斯，再乘贴图边缘 5px 渐隐窗保证外边界严格归零（无方框裁切线、无紧贴黑环）
    {
        let mut buf_a = shadow.clone();
        let mut buf_b = vec![0.0f32; n];
        for _ in 0..3 {
            for y in 0..h {
                let bl = box_blur_1d(&buf_a[y * w..(y + 1) * w], 5);
                buf_b[y * w..(y + 1) * w].copy_from_slice(&bl);
            }
            for x in 0..w {
                let col: Vec<f32> = (0..h).map(|y| buf_b[y * w + x]).collect();
                let bl = box_blur_1d(&col, 5);
                for y in 0..h { buf_a[y * w + x] = bl[y]; }
            }
        }
        shadow = buf_a;
        for j in 0..h {
            let ly = j as f32 + 0.5 - m;
            let fy = smoothstep(0.0, 5.0, ly + m) * smoothstep(0.0, 5.0, r.h + m - ly);
            for i in 0..w {
                let lx = i as f32 + 0.5 - m;
                let fx = smoothstep(0.0, 5.0, lx + m) * smoothstep(0.0, 5.0, r.w + m - lx);
                shadow[j * w + i] *= fx * fy;
            }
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

/// 背景场上下文（含深浅色），每次背景更新构建一次，供全部 tile 共享采样
#[derive(Clone)]
pub struct SceneField {
    dark: bool,
    field: BgField,
}

impl SceneField {
    pub fn build(bg: &Background) -> Self {
        Self { dark: bg.dark, field: BgField::build(bg) }
    }
}

/// 主界面玻璃透镜采样（全局逻辑坐标，清晰背景场）
pub fn sample_scene_bg(ctx: &SceneField, x: f32, y: f32) -> (f32, f32, f32) {
    ctx.field.sample(x, y)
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

    let (sh_rgb, sh_a) = match spec.kind {
        Kind::Glass if spec.interactive => {
            if dark { ((10.0, 14.0, 30.0), 72.0 / 255.0) } else { ((70.0, 95.0, 150.0), 22.0 / 255.0) }
        }
        Kind::Glass => {
            if dark { ((0.0, 0.0, 0.0), 42.0 / 255.0) } else { ((50.0, 80.0, 140.0), 20.0 / 255.0) }
        }
        Kind::Main => {
            if dark { ((40.0, 120.0, 255.0), 72.0 / 255.0) } else { ((25.0, 105.0, 240.0), 62.0 / 255.0) }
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

                    let mut c = field.sample(at_x, at_y);
                    let mut hl = 0.0_f32;
                    let sharp = c;

                    // 仅在色散位移达到可感知像素量时才做额外采样（内圈偏移 <0.35px 跳过）
                    if spec.dispersion > 0.0 && edge > 0.2 {
                        let ds = geom.edge28[idx] * spec.dispersion * disp_k * (1.0 + press * 0.2);
                        if ds > 0.35 {
                            let sr = field.sample(at_x + nx * ds, at_y + ny * ds);
                            let sb = field.sample(at_x - nx * ds, at_y - ny * ds);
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
                        let env = field.sample(gx_base + nx * 34.0, gy_base + ny * 34.0);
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
                Kind::Main => {
                    let t = (ly / r.h).clamp(0.0, 1.0);
                    let (top, bot) = if dark {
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

            let body_a = cov;
            let a0 = body_a + sh_alpha * (1.0 - body_a);
            let prem0_r = ic_r * body_a + shr * sh_alpha * (1.0 - body_a);
            let prem0_g = ic_g * body_a + shg * sh_alpha * (1.0 - body_a);
            let prem0_b = ic_b * body_a + shb * sh_alpha * (1.0 - body_a);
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

pub fn spec_input() -> Spec { Spec::glass(INPUT, 11.0, 11.0, 0.22, 1.8, 14.0, false) }
pub fn spec_apply() -> Spec { Spec::glass(APPLY, 11.0, 11.0, 0.22, 1.8, 14.0, false) }
pub fn spec_launch() -> Spec { Spec::glass(LAUNCH, 13.0, 12.0, 0.22, 1.8, 14.0, false) }
pub fn spec_settings() -> Spec { Spec::glass(SETTINGS, 9.0, 7.0, 0.18, 1.2, 10.0, false) }

/// 应用按钮 hover：蓝实色（与主按钮同一填充，圆角/尺寸适配 APPLY），不再是只透玻璃底色
pub fn spec_apply_hover() -> Spec {
    Spec { rect: APPLY, radius: 11.0, bevel: 0.0, refraction: 0.0, dispersion: 0.0, kind: Kind::Main, margin: 14.0, interactive: false }
}
pub fn spec_launch_hover() -> Spec {
    Spec { kind: Kind::Main, margin: 14.0, ..spec_launch() }
}
/// 动态玻璃控件贴图（输入框、应用、启动游戏、设置）：随流光分频刷新
pub fn render_controls(ctx: &SceneField) -> (Image, Image, Image, Image) {
    let h0 = Hover::default();
    (
        tile_image(ctx, &spec_input(), h0),
        tile_image(ctx, &spec_apply(), h0),
        tile_image(ctx, &spec_launch(), h0),
        tile_image(ctx, &spec_settings(), h0),
    )
}

/// 主按钮（开始解锁，322×48、圆角 14px）专用静态外投影贴图：
/// 圆角实心掩码（下移 4px 模拟上方光源）经 3 次盒式模糊近似高斯（sigma≈7px），边缘平滑弯曲、
/// 无 exp 削峰造成的平顶脊线与分界黑线。画布 = 按钮 + 四周 26px margin，与 ui/app.slint 中 `x:-26px` 的摆放一致。
pub fn render_main_shadow(dark: bool) -> Image {
    let (w_px, h_px, m, rad) = (322.0f32, 48.0f32, 26.0f32, 14.0f32);
    let w = (w_px + 2.0 * m).round() as usize;
    let h = (h_px + 2.0 * m).round() as usize;
    let (hw, hh) = (w_px * 0.5, h_px * 0.5);
    let shadow_alpha = if dark { 0.34f32 } else { 0.20f32 };

    // 掩码向下偏移 4px（模拟光源在上方）
    let mut src = vec![0.0f32; w * h];
    for j in 0..h {
        let py = (j as f32 + 0.5 - m - 4.0) - hh;
        for i in 0..w {
            let px = (i as f32 + 0.5 - m) - hw;
            let d = sdf(px, py, hw, hh, rad);
            src[j * w + i] = 1.0 - smoothstep(-0.5, 0.5, d);
        }
    }

    // 3 次滑动窗口盒式模糊（横+纵），近似 sigma≈7px 的平滑高斯
    let mut tmp = vec![0.0f32; w * h];
    let mut dst = vec![0.0f32; w * h];
    dst.copy_from_slice(&src);
    for _ in 0..3 {
        for y in 0..h {
            let row = &dst[y * w..(y + 1) * w];
            let bl = box_blur_1d(row, 7);
            tmp[y * w..(y + 1) * w].copy_from_slice(&bl);
        }
        for x in 0..w {
            let col: Vec<f32> = (0..h).map(|y| tmp[y * w + x]).collect();
            let bl = box_blur_1d(&col, 7);
            for y in 0..h { dst[y * w + x] = bl[y]; }
        }
    }

    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w as u32, h as u32);
    let out = buf.make_mut_bytes();
    for k in 0..(w * h) {
        let a = (shadow_alpha * dst[k]).clamp(0.0, 1.0);
        out[k * 4] = 24;
        out[k * 4 + 1] = 32;
        out[k * 4 + 2] = 52;
        out[k * 4 + 3] = (a * 255.0 + 0.5) as u8;
    }
    Image::from_rgba8(buf)
}

pub struct StaticTiles {
    pub apply_hover: Image,
    pub launch_hover: Image,
    pub settings_hover: Image,
}

pub fn render_static(ctx: &SceneField) -> StaticTiles {
    let h0 = Hover::default();
    let h1c = |r: Rect| Hover { amount: 1.0, mx: r.w * 0.5, my: r.h * 0.5, press: 0.0 };
    StaticTiles {
        apply_hover: tile_image(ctx, &spec_apply_hover(), h0),
        launch_hover: Image::from_rgba8(render_ctx_tile(ctx, &spec_launch_hover(), h0)),
        settings_hover: tile_image(ctx, &spec_settings(), h1c(spec_settings().rect)),
    }
}

fn tile_image(ctx: &SceneField, spec: &Spec, hover: Hover) -> Image {
    Image::from_rgba8(render_ctx_tile(ctx, spec, hover))
}

#[cfg(test)]
mod pool_perf_tests {
    use super::*;

    fn legacy_pnoise_hash(ix: i64, iy: i64) -> f32 {
        let x = (ix.rem_euclid(256)) as u32;
        let y = (iy.rem_euclid(256)) as u32;
        let mut n = x.wrapping_mul(0x8DA6_B343) ^ y.wrapping_mul(0xD816_3841);
        n = (n ^ (n >> 15)).wrapping_mul(0x85EB_CA6B);
        n ^= n >> 13;
        (n & 0x00FF_FFFF) as f32 * (1.0 / 16_777_216.0)
    }

    #[test]
    fn pnoise_lut_is_bit_exact_with_legacy_hash() {
        for &y in &[-999i64, -257, -256, -1, 0, 1, 255, 256, 257, 65537] {
            for &x in &[-999i64, -257, -256, -1, 0, 1, 255, 256, 257, 65537] {
                assert_eq!(pnoise_hash(x, y).to_bits(), legacy_pnoise_hash(x, y).to_bits());
            }
        }
    }

    #[test]
    fn pooled_background_rows_match_color_rgb_formula() {
        for &dark in &[false, true] {
            let bg = Background {
                dark,
                glows: [
                    GlowParam { cx: 0.18, cy: 0.25, scale: 0.85, alpha: 0.72, rgb: (255.0, 146.0, 188.0) },
                    GlowParam { cx: 0.82, cy: 0.30, scale: 0.92, alpha: 0.65, rgb: (130.0, 170.0, 255.0) },
                    GlowParam { cx: 0.50, cy: 0.85, scale: 0.80, alpha: 0.60, rgb: (255.0, 196.0, 150.0) },
                    GlowParam { cx: 0.30, cy: 0.60, scale: 0.70, alpha: 0.50, rgb: (176.0, 150.0, 255.0) },
                ],
                noise_time: 3.75,
            };
            let (w, h) = (123usize, 79usize);
            let noise: Arc<Vec<f32>> = Arc::new((0..w * h).map(|k| hash_u01(k % w, k / w, 0xB22B_0002)).collect());
            let xs: Arc<Vec<f32>> = Arc::new((0..w).map(|i| (i as f32 + 0.5) * (DESIGN_W / w as f32)).collect());
            let pre = Arc::new(bg.prepare());
            let mut buf = vec![0u8; w * h * 4];
            let noise_c = Arc::clone(&noise);
            let xs_c = Arc::clone(&xs);
            crate::par_pool::parallel_bands(h, w * 4, &mut buf, move |js, je, dst| {
                render_bg_rows(&pre, w, h, js..je, dst, &xs_c, &noise_c);
            });
            let mut max_diff = 0i32;
            for j in 0..h {
                let y = (j as f32 + 0.5) * (DESIGN_H / h as f32);
                for i in 0..w {
                    let x = (i as f32 + 0.5) * (DESIGN_W / w as f32);
                    let (r, g, b) = bg.color_rgb(x, y);
                    let up = noise[j * w + i];
                    let exp = [dither_u8(r, up), dither_u8(g, up), dither_u8(b, up), 255u8];
                    for c in 0..4 {
                        let d = (buf[(j * w + i) * 4 + c] as i32 - exp[c] as i32).abs();
                        max_diff = max_diff.max(d);
                    }
                }
            }
            assert!(max_diff <= 1, "dark={dark} max pixel byte diff {max_diff} > 1");
        }
    }
}
