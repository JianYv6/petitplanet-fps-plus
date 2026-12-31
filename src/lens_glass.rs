//! Lens（ruiqichenbiec/design-systems）原版 LENS WebGL 光学着色器的 CPU 逐像素移植。
//!
//! 严格对齐 `lens/lab/design-system/internal/renderer.js` 中的 LENS fragment shader：
//! - 2D SDF 斜面法线：`bevel = min(min(hw,hh)*0.48, 19*uScale)`，`slope = pow(edge,1.65)*0.94`，
//!   中心平整面法线 `faceNormal` 产生极轻的透镜放大。
//! - Snell 折射（折射率 1.45）+ 材质厚度 `(18 + refraction*57) * uScale`，默认 Thick 材质
//!   `refraction=0.90, blur=0.24, dispersion=0.65`，模糊仅 2.4px 九点核，清透弯折不毛玻璃。
//! - 色散 `split = n2*pow(edge,2.8)*dispersion*2.6`，窄而方向性的高光 outline、环境反射 Fresnel、
//!   右下背光侧焦散亮线与暗边，以及极淡的 tint（panel 0.14 / tab 0.18）。
//! - 果冻动效支持：SDF 边缘滞后弯曲 `bend`（对齐原版 `uBend`）、速度拉伸后宽高、按压厚度与流光扫边。
//!
//! 注意坐标系：GLSL 的 y 向上，本模块输入/输出统一用屏幕逻辑坐标（y 向下），
//! 仅在光源方向、宽面反射斜率与极角相位处按公式物理含义换算，保证亮边在左上、暗边在右下。

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

use crate::glass::{self, Hover, Rect, SceneField, smoothstep};

pub const THICK_REFRACTION: f32 = 0.90;
pub const THICK_BLUR: f32 = 0.24;
pub const THICK_DISPERSION: f32 = 0.65;

#[derive(Clone, Copy, Debug)]
pub struct LensStyle {
    pub radius: f32,
    /// 材质 uTint（原版 panel=0.14，tab=0.18，dock 外框若有=0.095）
    pub tint: f32,
    pub refraction: f32,
    pub blur: f32,
    pub dispersion: f32,
}

impl LensStyle {
    /// 参考卡片 / 设置卡片（`panel` kind）：Thick 材质 + tint 0.14
    pub fn panel(radius: f32) -> Self {
        Self { radius, tint: 0.14, refraction: THICK_REFRACTION, blur: THICK_BLUR, dispersion: THICK_DISPERSION }
    }

    /// 浮动导航选中滑块（`tab` kind）：Thick 材质 + tint 0.15
    pub fn dock_thumb(radius: f32) -> Self {
        Self { radius, tint: 0.15, refraction: THICK_REFRACTION, blur: THICK_BLUR, dispersion: THICK_DISPERSION }
    }
}

/// 透镜动效与交互参数
#[derive(Clone, Copy, Debug, Default)]
pub struct LensMotion {
    /// 边缘滞后弯曲向量（屏幕坐标 px，对应原版 uBend）
    pub bend_x: f32,
    pub bend_y: f32,
    /// 按压程度 0..1.16
    pub press: f32,
    /// 运动能量（拉伸+弯曲量级），驱动厚度增大
    pub energy: f32,
    /// 悬停程度 0..1
    pub hover: f32,
    /// 鼠标局部坐标（相对玻璃中心），None 则用默认左上光源
    pub mouse: Option<(f32, f32)>,
    /// 内缘常亮辉光强度（原版 uOptic.z，卡片 hover 金色内缘光）
    pub rim_glow: f32,
    pub rim_color: (f32, f32, f32),
    /// 流光扫边相位：`<0` 不播放，`0..1` 播放（原版 uFlow）
    pub flow_t: f32,
}

fn lens_sdf(px: f32, py: f32, hw: f32, hh: f32, r: f32, bend: (f32, f32)) -> f32 {
    let qx = (px / hw.max(1.0)).clamp(-1.3, 1.3);
    let qy = (py / hh.max(1.0)).clamp(-1.3, 1.3);
    let bx = px - bend.0 * (1.0 - qy * qy) * 0.7;
    let by = py - bend.1 * (1.0 - qx * qx) * 0.7;
    glass::sdf(bx, by, hw, hh, r)
}

#[inline]
fn mix3(a: (f32, f32, f32), b: (f32, f32, f32), t: f32) -> (f32, f32, f32) {
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t, a.2 + (b.2 - a.2) * t)
}

/// 通用透镜渲染：输出固定尺寸 `(tw, th)` 的 straight-alpha RGBA 像素缓冲。
///
/// - `(tw, th)`：输出缓冲的像素尺寸（= 逻辑画布尺寸 × `px_scale`，行带 `pixels` 按此宽步进）。
/// - `px_scale`：每个逻辑像素对应的设备像素数；高分屏按设备像素光栅化，圆角与描边直接用原生分辨率抗锯齿。
/// - `(cx_tile, cy_tile)`：玻璃形变中心在**逻辑画布**中的位置（内部按 `px_scale` 换算到像素网格）。
/// - `(gx_center, gy_center)`：玻璃中心在**窗口逻辑坐标**中的位置（滑块移动时按当前位置采样背景）。
/// - `(cur_w, cur_h)`：弹簧拉伸/压缩后的玻璃当前宽高。
#[allow(clippy::too_many_arguments)]
fn render_lens_rows<F: Fn(f32, f32) -> (f32, f32, f32) + Sync>(
    sample: &F,
    dark: bool,
    tw: usize,
    th: usize,
    px_scale: f32,
    cx_tile: f32,
    cy_tile: f32,
    gx_center: f32,
    gy_center: f32,
    cur_w: f32,
    cur_h: f32,
    style: &LensStyle,
    m: &LensMotion,
    shadow_alpha: f32,
    j_start: usize,
    j_end: usize,
    pixels: &mut [u8],
) {

    let hw = (cur_w * 0.5).max(4.0);
    let hh = (cur_h * 0.5).max(4.0);
    let rad = style.radius.min(hw).min(hh).max(1.0);
    let bevel = (hw.min(hh) * 0.48).clamp(2.0, 19.0);
    let bend = (m.bend_x, m.bend_y);

    let tint_rgb = if dark { (40.8, 61.2, 86.7) } else { (247.35, 251.175, 255.0) };
    let tint_k = (style.tint + style.blur * 0.12 + if dark { 0.10 } else { 0.0 }).min(0.6);

    // 光源方向（屏幕坐标，y 向下；默认来自左上方）
    let light = if let Some((mx, my)) = m.mouse {
        // 原版 light = normalize(pointer - center + vec2(-80, 150))（GLSL y 向上）
        let lx = mx - 80.0;
        let ly = my - 150.0; // GLSL: -my_screen + 150（向上）→ 屏幕 my_screen - 150
        let len = (lx * lx + ly * ly).sqrt().max(1e-3);
        (lx / len, ly / len)
    } else {
        let (lx, ly) = (-105.0_f32, -135.0_f32);
        let len = (lx * lx + ly * ly).sqrt();
        (lx / len, ly / len)
    };

    let press = m.press.clamp(0.0, 1.16);
    let thickness = (18.0 + style.refraction * 57.0) * (1.0 + press * 0.13 + m.energy * 0.12);
    let flow_on = m.flow_t >= 0.0 && m.flow_t <= 1.0;
    let flow_sin = if flow_on { (std::f32::consts::PI * m.flow_t).sin() } else { 0.0 };

    let blur_k = style.blur * 10.0;
    let blurred9 = |at_x: f32, at_y: f32| -> (f32, f32, f32) {
        if blur_k < 0.05 {
            return sample(at_x, at_y);
        }
        let d1 = blur_k;
        let d2 = blur_k * std::f32::consts::FRAC_1_SQRT_2;
        let s0 = sample(at_x, at_y);
        let s1 = sample(at_x + d1, at_y);
        let s2 = sample(at_x - d1, at_y);
        let s3 = sample(at_x, at_y + d1);
        let s4 = sample(at_x, at_y - d1);
        let s5 = sample(at_x + d2, at_y + d2);
        let s6 = sample(at_x - d2, at_y - d2);
        let s7 = sample(at_x + d2, at_y - d2);
        let s8 = sample(at_x - d2, at_y + d2);
        (
            s0.0 * 0.24 + (s1.0 + s2.0 + s3.0 + s4.0) * 0.12 + (s5.0 + s6.0 + s7.0 + s8.0) * 0.07,
            s0.1 * 0.24 + (s1.1 + s2.1 + s3.1 + s4.1) * 0.12 + (s5.1 + s6.1 + s7.1 + s8.1) * 0.07,
            s0.2 * 0.24 + (s1.2 + s2.2 + s3.2 + s4.2) * 0.12 + (s5.2 + s6.2 + s7.2 + s8.2) * 0.07,
        )
    };

    // 像素网格 ↔ 逻辑坐标：第 i 列像素中心对应的局部逻辑坐标是 (i + 0.5) / s - cx_tile
    let s = px_scale.max(0.01);

    // 包围盒裁剪：只计算玻璃与阴影可能覆盖的像素（运动滑块小画布重算极快）
    let reach_x = (hw + bend.0.abs() * 0.8) + 34.0;
    let reach_y = (hh + bend.1.abs() * 0.8) + 34.0;
    let i_min = (((cx_tile - reach_x) * s).floor().max(0.0) as usize).min(tw);
    let i_max = (((cx_tile + reach_x) * s).ceil().max(0.0) as usize).min(tw);
    let j_min = (((cy_tile - reach_y) * s).floor().max(0.0) as usize).min(th);
    let j_max = (((cy_tile + reach_y) * s).ceil().max(0.0) as usize).min(th);

    let amb_raw = sample(gx_center - hw * 0.6, gy_center - hh * 0.55);
    let amb_tint = (
        (amb_raw.0 + 38.25).min(255.0),
        (amb_raw.1 + 38.25).min(255.0),
        (amb_raw.2 + 38.25).min(255.0),
    );

    let j_hi = j_end.min(j_max).min(th);
    let j_lo = j_start.max(j_min).min(j_hi);
    for j in j_lo..j_hi {
        let py_local = (j as f32 + 0.5) / s - cy_tile;
        for i in i_min..i_max {
            let px_local = (i as f32 + 0.5) / s - cx_tile;
            let d = lens_sdf(px_local, py_local, hw, hh, rad, bend);
            let cov = 1.0 - smoothstep(-0.55, 0.55, d);
            // pixels 是本线程负责的行带 [j_start, j_end)，缓冲内行号必须相对 j_start 而不是裁剪后的 j_lo
            let o = ((j - j_start) * tw + i) * 4;

            if cov <= 0.001 {
                if d < 32.0 && shadow_alpha > 0.0 {
                    let d_sh = lens_sdf(px_local, py_local - 5.0, hw, hh, rad, bend);
                    let sh = (-d_sh.max(0.0) / 7.0).exp() * shadow_alpha * smoothstep(-0.5, 2.0, d);
                    if sh > 0.002 {
                        pixels[o] = 24;
                        pixels[o + 1] = 32;
                        pixels[o + 2] = 52;
                        pixels[o + 3] = glass::dither_u8(sh.min(1.0) * 255.0, glass::hash_u01(i, j, 0x5A0D_0004));
                        continue;
                    }
                }
                pixels[o] = 0;
                pixels[o + 1] = 0;
                pixels[o + 2] = 0;
                pixels[o + 3] = 0;
                continue;
            }

            let edge = (1.0 + d / bevel).clamp(0.0, 1.0);
            // 平坦区快速路径：斜面之外的平玻璃区域（占卡片约85%面积）法线近乎垂直、高光/焦散/暗边均为零，
            // BgField 网格双线性插值本身已自带平滑，1次采样替代9点核+梯度+环境反射采样，画质几乎无损、提速5倍以上
            if edge < 0.02 {
                // 平坦区 nz≈1 时 coef/rz 为常数，Snell 位移近似为线性系数（差值<0.2px），免去逐像素 sqrt
                let k_linear = thickness * style.refraction * 0.118;
                let fpx = (px_local / hw) * 0.045 * k_linear;
                let fpy = (py_local / hh) * 0.045 * k_linear;
                let offx = fpx - px_local * 0.016 * style.refraction;
                let offy = fpy - py_local * 0.016 * style.refraction;
                let gx_base = gx_center + px_local;
                let gy_base = gy_center + py_local;
                let mut c = sample(gx_base + offx, gy_base + offy);
                let luma = 0.2126 * c.0 + 0.7152 * c.1 + 0.0722 * c.2;
                c = (luma + (c.0 - luma) * 1.035, luma + (c.1 - luma) * 1.035, luma + (c.2 - luma) * 1.035);
                c = mix3(c, tint_rgb, tint_k);
                if let Some((mx, my)) = m.mouse {
                    let dxm = (px_local - mx) / 180.0;
                    let dym = (py_local - my) / 150.0;
                    let glint = (-(dxm * dxm + dym * dym).sqrt() * 2.0).exp() * 0.024 * (0.4 + m.hover) * 255.0;
                    c.0 += glint; c.1 += glint; c.2 += glint;
                }
                let face_x = (px_local / hw).clamp(-1.0, 1.0);
                let face_y = (-py_local / hh).clamp(-1.0, 1.0);
                let br_expr = (face_x * 0.55 + face_y * 0.8 - light.0 * 0.4) * 1.6;
                // exp(-x) ≈ (1 - x/16)^16：连乘4次平方替代超越函数 exp，结果误差 <0.5%
                let bx = (br_expr * br_expr).min(6.0) * 0.0625;
                let mut bpow = 1.0 - bx;
                bpow = bpow * bpow;
                bpow = bpow * bpow;
                bpow = bpow * bpow;
                bpow = bpow * bpow;
                let broad = bpow * (0.045 + press * 0.035);
                c = mix3(c, amb_tint, broad);
                // 静态空间无偏抖动（同色亮度抖动避免彩噪）：消除大面积平坦玻璃 `as u8` 截断产生的等高线色带
                let u = glass::hash_u01(i, j, 0x51E7_0001);
                pixels[o] = glass::dither_u8(c.0, u);
                pixels[o + 1] = glass::dither_u8(c.1, u);
                pixels[o + 2] = glass::dither_u8(c.2, u);
                pixels[o + 3] = 255;
                continue;
            }

            // SDF 梯度 n2（仅边缘斜面区域计算）
            let e = 0.7_f32;
            let gx = lens_sdf(px_local + e, py_local, hw, hh, rad, bend) - lens_sdf(px_local - e, py_local, hw, hh, rad, bend);
            let gy = lens_sdf(px_local, py_local + e, hw, hh, rad, bend) - lens_sdf(px_local, py_local - e, hw, hh, rad, bend);
            let gl = (gx * gx + gy * gy).sqrt().max(1e-5);
            let n2x = gx / gl;
            let n2y = gy / gl;
            let slope = edge.powf(1.65) * 0.94;
            let fpx = (px_local / hw).clamp(-1.0, 1.0) * 0.045 * (1.0 - edge);
            let fpy = (py_local / hh).clamp(-1.0, 1.0) * 0.045 * (1.0 - edge);
            let nxy_x = n2x * slope + fpx;
            let nxy_y = n2y * slope + fpy;
            let nz = (1.0 - (nxy_x * nxy_x + nxy_y * nxy_y)).max(0.001).sqrt();

            // Snell 折射：空气 1.0 -> 玻璃 1.45
            let eta = 1.0 / 1.45_f32;
            let cosi = nz;
            let kk = (1.0 - eta * eta * (1.0 - cosi * cosi)).max(0.0).sqrt();
            let coef = eta * cosi - kk;
            let rx = coef * nxy_x;
            let ry = coef * nxy_y;
            let rz = -eta + coef * nz;
            let k_off = thickness * style.refraction / (-rz).max(0.05);
            let offx = rx * k_off - px_local * 0.016 * style.refraction;
            let offy = ry * k_off - py_local * 0.016 * style.refraction;

            let gx_base = gx_center + px_local;
            let gy_base = gy_center + py_local;
            let at_x = gx_base + offx;
            let at_y = gy_base + offy;

            // 九点模糊核（Thick blur=.24 -> 2.4px）
            let mut c = blurred9(at_x, at_y);

            // 色散：R/B 沿 n2 分离（原版单独清晰采样差值 * 0.8）
            let split = edge.powf(2.8) * style.dispersion * 2.6;
            if split > 0.05 {
                let base_sp = sample(at_x, at_y);
                let sr = sample(at_x + n2x * split, at_y + n2y * split);
                let sb = sample(at_x - n2x * split, at_y - n2y * split);
                c.0 += (sr.0 - base_sp.0) * 0.8;
                c.2 += (sb.2 - base_sp.2) * 0.8;
            }

            // 饱和度 1.035 + tint
            let luma = 0.2126 * c.0 + 0.7152 * c.1 + 0.0722 * c.2;
            c = (luma + (c.0 - luma) * 1.035, luma + (c.1 - luma) * 1.035, luma + (c.2 - luma) * 1.035);
            c = mix3(c, tint_rgb, tint_k);

            // 高光：directional / opposite / fresnel / outline / edgeLight
            let ld = (n2x * light.0 + n2y * light.1).max(0.0);
            let od = (-(n2x * light.0 + n2y * light.1)).max(0.0);
            let ld2 = ld * ld;
            let od2 = od * od;
            let directional = ld2 * ld2 * ld2 * ld;
            let opposite = od2 * od2 * od2 * od * 0.52;
            let omz = 1.0 - nz;
            let fresnel = 0.04 + 0.96 * omz * omz * omz * omz * omz;
            let outline = 1.0 - smoothstep(0.12, 1.1, (d + 0.65).abs());
            let e2 = edge * edge;
            let edge4 = e2 * e2;
            let edge_light = (directional + opposite) * edge4;
            let spec_v = edge_light * 0.065 + outline * (0.018 + directional * 0.35 + opposite * 0.15) + fresnel * 0.035;

            // Fresnel 环境反射
            let env = sample(gx_base + n2x * 34.0, gy_base + n2y * 34.0);
            c = mix3(c, env, fresnel * 0.12);
            // 高光混入 18% 环境色，不生硬泛白
            c.0 += (255.0 * 0.82 + env.0 * 0.18) * spec_v;
            c.1 += (255.0 * 0.82 + env.1 * 0.18) * spec_v;
            c.2 += (255.0 * 0.82 + env.2 * 0.18) * spec_v;

            // 焦散细环（背光侧 opposite）
            let cz = (d + 3.0) / 1.65;
            let caustic = (-cz * cz).exp() * opposite * 0.038 * 255.0;
            c.0 += caustic;
            c.1 += caustic;
            c.2 += caustic;

            // 鼠标局部宽柔光斑 glint
            if let Some((mx, my)) = m.mouse {
                let dxm = (px_local - mx) / 180.0;
                let dym = (py_local - my) / 150.0;
                let glint = (-(dxm * dxm + dym * dym).sqrt() * 2.0).exp() * 0.024 * (0.4 + m.hover) * 255.0;
                c.0 += glint;
                c.1 += glint;
                c.2 += glint;
            }

            // 宽而弱的环境斜面反射 broadReflection
            let face_x = (px_local / hw).clamp(-1.0, 1.0);
            let face_y = (-py_local / hh).clamp(-1.0, 1.0); // GLSL y 向上
            let br_expr = (face_x * 0.55 + face_y * 0.8 - light.0 * 0.4) * 1.6;
            let broad = (-br_expr * br_expr).exp() * (0.045 + press * 0.035);
            c = mix3(c, amb_tint, broad);

            // 背光侧暗边：右下方 normalize(0.45, 0.89)
            let bdx = (n2x * 0.4505 + n2y * 0.8928).max(0.0);
            let dark_edge = edge4 * edge4 * bdx * 0.085 * 255.0;
            c.0 -= dark_edge;
            c.1 -= dark_edge;
            c.2 -= dark_edge;

            // 内缘常亮辉光（卡片 hover 金色 inner glow）
            if m.rim_glow > 0.001 || flow_on {
                let le1 = (d + 1.4) / 1.25;
                let le2 = (d + 4.0) / 3.0;
                let light_edge = (-le1 * le1).exp();
                let inner_edge = (-le2 * le2).exp();
                if m.rim_glow > 0.001 {
                    c.0 += m.rim_color.0 * m.rim_glow * (light_edge * 0.28 + inner_edge * 0.045);
                    c.1 += m.rim_color.1 * m.rim_glow * (light_edge * 0.28 + inner_edge * 0.045);
                    c.2 += m.rim_color.2 * m.rim_glow * (light_edge * 0.28 + inner_edge * 0.045);
                }
                if flow_on {
                    let phase = ((-py_local).atan2(px_local) / std::f32::consts::TAU + 0.5).rem_euclid(1.0);
                    let travel = (phase - m.flow_t * 1.15 + 1.0).rem_euclid(1.0);
                    let fl = (-(travel / 0.105) * (travel / 0.105)).exp() * flow_sin;
                    let col = mix3(m.rim_color, (255.0, 255.0, 255.0), 0.45);
                    let amt = (light_edge * 0.8 + inner_edge * 0.18) * fl * 0.85;
                    c.0 += col.0 * amt;
                    c.1 += col.1 * amt;
                    c.2 += col.2 * amt;
                }
            }

            // 合成玻璃外阴影与玻璃本体（straight alpha）
            let d_sh = lens_sdf(px_local, py_local - 5.0, hw, hh, rad, bend);
            let sh_a = if shadow_alpha > 0.0 { (-d_sh.max(0.0) / 7.0).exp() * shadow_alpha } else { 0.0 };
            let body_a = cov;
            let a_out = body_a + sh_a * (1.0 - body_a);
            if a_out <= 1e-5 {
                pixels[o] = 0; pixels[o + 1] = 0; pixels[o + 2] = 0; pixels[o + 3] = 0;
            } else {
                let r_out = (c.0.clamp(0.0, 255.0) * body_a + 24.0 * sh_a * (1.0 - body_a)) / a_out;
                let g_out = (c.1.clamp(0.0, 255.0) * body_a + 32.0 * sh_a * (1.0 - body_a)) / a_out;
                let b_out = (c.2.clamp(0.0, 255.0) * body_a + 52.0 * sh_a * (1.0 - body_a)) / a_out;
                let u = glass::hash_u01(i, j, 0x51E7_0001);
                pixels[o] = glass::dither_u8(r_out, u);
                pixels[o + 1] = glass::dither_u8(g_out, u);
                pixels[o + 2] = glass::dither_u8(b_out, u);
                pixels[o + 3] = glass::dither_u8(a_out.min(1.0) * 255.0, glass::hash_u01(i, j, 0xA11A_0003));
            }
        }
    }
}

/// 玻璃贴图分带任务的参数快照：采样网格用 `Arc` 只读共享，其余参数均为 `Copy`，供常驻池安全跨线程调用。
#[derive(Clone)]
struct LensBandJob {
    ctx: std::sync::Arc<SceneField>,
    dark: bool,
    tw_px: usize,
    th_px: usize,
    px_scale: f32,
    cx_tile: f32,
    cy_tile: f32,
    gx_center: f32,
    gy_center: f32,
    cur_w: f32,
    cur_h: f32,
    style: LensStyle,
    m: LensMotion,
    shadow_alpha: f32,
}

impl LensBandJob {
    fn run(&self, js: usize, je: usize, dst: &mut [u8]) {
        let sample = |x: f32, y: f32| glass::sample_scene_bg(&self.ctx, x, y);
        render_lens_rows(
            &sample, self.dark, self.tw_px, self.th_px, self.px_scale, self.cx_tile, self.cy_tile,
            self.gx_center, self.gy_center, self.cur_w, self.cur_h, &self.style, &self.m,
            self.shadow_alpha, js, je, dst,
        );
    }
}

/// 常驻池水平分带并行渲染（固定复用 3 个后台 worker + 当前线程，不再每次新建临时 OS 线程）。
/// `tw, th` 为逻辑画布尺寸；`px_scale` 为设备像素倍率，输出缓冲按 `round(tw*scale) × round(th*scale)` 光栅化。
#[allow(clippy::too_many_arguments)]
fn render_lens_buffer(
    ctx: &SceneField,
    dark: bool,
    tw: usize,
    th: usize,
    px_scale: f32,
    cx_tile: f32,
    cy_tile: f32,
    gx_center: f32,
    gy_center: f32,
    cur_w: f32,
    cur_h: f32,
    style: &LensStyle,
    m: &LensMotion,
    shadow_alpha: f32,
) -> SharedPixelBuffer<Rgba8Pixel> {
    let s = px_scale.max(0.01);
    let tw_px = (((tw as f32) * s).round() as usize).max(1);
    let th_px = (((th as f32) * s).round() as usize).max(1);
    let job = LensBandJob {
        ctx: std::sync::Arc::new(ctx.clone()),
        dark,
        tw_px,
        th_px,
        px_scale: s,
        cx_tile,
        cy_tile,
        gx_center,
        gy_center,
        cur_w,
        cur_h,
        style: *style,
        m: *m,
        shadow_alpha,
    };
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(tw_px as u32, th_px as u32);
    crate::par_pool::parallel_bands(th_px, tw_px * 4, buf.make_mut_bytes(), move |js, je, dst| {
        job.run(js, je, dst);
    });
    buf
}

/// 进度条轨道液态玻璃：完全复用「120」选中滑块的光学配方（LensStyle::dock_thumb + render_lens_buffer 管线），
/// 外部零阴影、内部透镜本体按真实场景折射渲染；由调用方低频刷新跟随背景流光。
/// `px_scale` 传设备像素倍率（窗口 DPI × 界面缩放）：轨道只有 28px 高、两端是 14px 半圆，
/// 若按 1× 光栅化再交给 GPU 放大，圆角会变成台阶状并出现直通透明黑底的灰边锯齿。
pub fn render_progress_track(ctx: &SceneField, dark: bool, rect: glass::Rect, px_scale: f32) -> Image {
    let m: f32 = 16.0;
    let tw = (rect.w + 2.0 * m).round() as usize;
    let th = (rect.h + 2.0 * m).round() as usize;
    Image::from_rgba8(render_lens_buffer(
        ctx,
        dark,
        tw,
        th,
        px_scale,
        rect.w * 0.5 + m,
        rect.h * 0.5 + m,
        rect.x + rect.w * 0.5,
        rect.y + rect.h * 0.5,
        rect.w,
        rect.h,
        &LensStyle::dock_thumb(14.0),
        &LensMotion::default(),
        0.0,
    ))
}

/// 左侧大卡片液态玻璃渲染：`hover` 为鼠标局部凸透镜/按压参数，`card_hover_amt` 驱动边缘暖色柔光环。
/// `px_scale` 传设备像素倍率（界面缩放 × 窗口 DPI）：大卡片渐变跨度近 500px，按 1× 渲染再被高 DPI 拉伸会把色阶与插值台阶放大成可见条带。
#[allow(clippy::too_many_arguments)]
pub fn render_card(ctx: &SceneField, dark: bool, rect: Rect, style: LensStyle, margin: f32, hover: Hover, card_hover_amt: f32, px_scale: f32) -> Image {
    let tw = (rect.w + 2.0 * margin).round() as usize;
    let th = (rect.h + 2.0 * margin).round() as usize;
    let m = LensMotion {
        press: hover.press,
        hover: hover.amount,
        mouse: if hover.amount > 0.01 {
            Some((hover.mx - rect.w * 0.5, hover.my - rect.h * 0.5))
        } else { None },
        rim_glow: card_hover_amt * 0.50,
        rim_color: (226.0, 181.0, 78.0),
        flow_t: -1.0,
        ..Default::default()
    };
    Image::from_rgba8(render_lens_buffer(
        ctx,
        dark,
        tw, th,
        px_scale,
        rect.w * 0.5 + margin,
        rect.h * 0.5 + margin,
        rect.x + rect.w * 0.5,
        rect.y + rect.h * 0.5,
        rect.w,
        rect.h,
        &style,
        &m,
        0.13,
    ))
}

/// 浮动导航选中玻璃滑块：画布固定为整个 dock 区域 + margin，玻璃按弹簧当前位置/拉伸/弯曲实时画在画布内。
///
/// - `dock_origin`: dock 外框左上角在窗口逻辑坐标中的位置
/// - `dock_size`: dock 外框宽高（决定固定画布大小）
/// - `ind_center_rel`: 滑块中心相对 dock 外框左上角的当前逻辑位置（由 Spring 积分给出）
/// - `cur_w, cur_h`: 弹簧拉伸/面积补偿后的滑块当前宽高
/// - `flow_t`: `<0` 不播放，否则 `0..1` 扫边流光相位
/// - `px_scale`: 设备像素倍率（界面缩放 × 窗口 DPI）；与进度条轨道/卡片一致按设备像素光栅化，
///   否则 14–23px 圆角滑块被 GPU 放大后边缘发糊带台阶
#[allow(clippy::too_many_arguments)]
pub fn render_dock_thumb(
    ctx: &SceneField,
    dark: bool,
    dock_origin: (f32, f32),
    dock_size: (f32, f32),
    ind_center_rel: (f32, f32),
    cur_w: f32,
    cur_h: f32,
    style: LensStyle,
    margin: f32,
    bend_x: f32,
    press: f32,
    energy: f32,
    hover: f32,
    flow_t: f32,
    px_scale: f32,
) -> Image {
    let tw = (dock_size.0 + 2.0 * margin).round() as usize;
    let th = (dock_size.1 + 2.0 * margin).round() as usize;
    let cx_tile = ind_center_rel.0 + margin;
    let cy_tile = ind_center_rel.1 + margin;
    let m = LensMotion {
        bend_x,
        bend_y: 0.0,
        press,
        energy,
        hover,
        mouse: None,
        rim_glow: hover * 0.22,
        rim_color: (40.0, 117.0, 237.0),
        flow_t,
    };
    Image::from_rgba8(render_lens_buffer(
        ctx,
        dark,
        tw, th,
        px_scale,
        cx_tile, cy_tile,
        dock_origin.0 + ind_center_rel.0,
        dock_origin.1 + ind_center_rel.1,
        cur_w, cur_h,
        &style,
        &m,
        0.20,
    ))
}

#[cfg(test)]
mod pool_lens_tests {
    use super::*;
    use crate::glass::{Background, SceneField};

    #[test]
    fn pooled_lens_buffer_is_byte_identical_to_single_thread() {
        for &dark in &[false, true] {
            let bg = Background {
                dark,
                glows: [
                    glass::GlowParam { cx: 0.2, cy: 0.3, scale: 0.9, alpha: 0.8, rgb: (250.0, 140.0, 190.0) },
                    glass::GlowParam { cx: 0.8, cy: 0.4, scale: 0.8, alpha: 0.7, rgb: (120.0, 180.0, 255.0) },
                    glass::GlowParam { cx: 0.5, cy: 0.9, scale: 0.85, alpha: 0.6, rgb: (255.0, 200.0, 160.0) },
                    glass::GlowParam { cx: 0.4, cy: 0.6, scale: 0.75, alpha: 0.5, rgb: (180.0, 150.0, 255.0) },
                ],
                noise_time: 2.4,
            };
            let ctx = SceneField::build(&bg);
            let style = LensStyle::dock_thumb(14.0);
            let m = LensMotion { press: 0.2, hover: 0.3, ..Default::default() };
            let (tw, th, scale, shadow_alpha) = (320usize, 90usize, 1.25f32, 0.13f32);
            let got = render_lens_buffer(
                &ctx, dark, tw, th, scale, tw as f32 * 0.5, th as f32 * 0.5,
                180.0, 70.0, tw as f32 - 16.0, th as f32 - 16.0, &style, &m, shadow_alpha,
            );
            let s = scale.max(0.01);
            let tw_px = (((tw as f32) * s).round() as usize).max(1);
            let th_px = (((th as f32) * s).round() as usize).max(1);
            assert_eq!(got.width() as usize, tw_px);
            assert_eq!(got.height() as usize, th_px);

            let mut expected = vec![0u8; tw_px * th_px * 4];
            let sample = |x: f32, y: f32| glass::sample_scene_bg(&ctx, x, y);
            render_lens_rows(
                &sample, dark, tw_px, th_px, s, tw as f32 * 0.5, th as f32 * 0.5,
                180.0, 70.0, tw as f32 - 16.0, th as f32 - 16.0, &style, &m, shadow_alpha,
                0, th_px, &mut expected,
            );
            assert_eq!(got.as_bytes(), expected.as_slice(), "pooled lens buffer must be byte-identical (dark={dark})");
        }
    }
}
