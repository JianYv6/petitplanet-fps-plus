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

use crate::glass::{self, Hover, Rect, SceneField};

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

    /// 浮动导航选中滑块（`tab` kind）：Thick 材质 + tint 0.18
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

#[inline]
fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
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
/// - `(tw, th)` 与 `(cx_tile, cy_tile)`：tile 画布尺寸与玻璃形变中心在画布中的像素位置。
/// - `(gx_center, gy_center)`：玻璃中心在**窗口逻辑坐标**中的位置（滑块移动时按当前位置采样背景）。
/// - `(cur_w, cur_h)`：弹簧拉伸/压缩后的玻璃当前宽高。
#[allow(clippy::too_many_arguments)]
fn render_lens_buffer<F: Fn(f32, f32) -> (f32, f32, f32)>(
    sample: F,
    dark: bool,
    tw: usize,
    th: usize,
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
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(tw as u32, th as u32);
    let pixels = buf.make_mut_bytes();

    let hw = (cur_w * 0.5).max(4.0);
    let hh = (cur_h * 0.5).max(4.0);
    let rad = style.radius.min(hw).min(hh).max(1.0);
    let bevel = (hw.min(hh) * 0.48).min(19.0).max(2.0);
    let bend = (m.bend_x, m.bend_y);

    let blur_r = style.blur * 10.0;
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
    let mut blurred9 = |at_x: f32, at_y: f32| -> (f32, f32, f32) {
        if blur_k < 0.05 {
            return sample(at_x, at_y);
        }
        let d1 = blur_k;
        let d2 = blur_k * 0.7071;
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
    let _ = &mut blurred9;

    // 包围盒裁剪：只计算玻璃与阴影可能覆盖的像素（运动滑块小画布重算极快）
    let reach_x = (hw + bend.0.abs() * 0.8) + 34.0;
    let reach_y = (hh + bend.1.abs() * 0.8) + 34.0;
    let i_min = (cx_tile - reach_x).floor().max(0.0) as usize;
    let i_max = ((cx_tile + reach_x).ceil() as usize).min(tw);
    let j_min = (cy_tile - reach_y).floor().max(0.0) as usize;
    let j_max = ((cy_tile + reach_y).ceil() as usize).min(th);

    for j in j_min..j_max {
        let py_local = j as f32 + 0.5 - cy_tile;
        for i in i_min..i_max {
            let px_local = i as f32 + 0.5 - cx_tile;
            let d = lens_sdf(px_local, py_local, hw, hh, rad, bend);
            let cov = 1.0 - smoothstep(-0.55, 0.55, d);
            let o = (j * tw + i) * 4;

            if cov <= 0.001 {
                if d < 32.0 && shadow_alpha > 0.0 {
                    let d_sh = lens_sdf(px_local, py_local - 5.0, hw, hh, rad, bend);
                    let sh = (-d_sh.max(0.0) / 7.0).exp() * shadow_alpha * smoothstep(-0.5, 2.0, d);
                    if sh > 0.002 {
                        pixels[o] = 24;
                        pixels[o + 1] = 32;
                        pixels[o + 2] = 52;
                        pixels[o + 3] = (sh.min(1.0) * 255.0) as u8;
                        continue;
                    }
                }
                pixels[o] = 0;
                pixels[o + 1] = 0;
                pixels[o + 2] = 0;
                pixels[o + 3] = 0;
                continue;
            }

            // SDF 梯度 n2
            let e = 0.7_f32;
            let gx = lens_sdf(px_local + e, py_local, hw, hh, rad, bend) - lens_sdf(px_local - e, py_local, hw, hh, rad, bend);
            let gy = lens_sdf(px_local, py_local + e, hw, hh, rad, bend) - lens_sdf(px_local, py_local - e, hw, hh, rad, bend);
            let gl = (gx * gx + gy * gy).sqrt().max(1e-5);
            let n2x = gx / gl;
            let n2y = gy / gl;

            let edge = (1.0 + d / bevel).clamp(0.0, 1.0);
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
            let amb = sample(gx_center - hw * 0.6, gy_center - hh * 0.55);
            c = mix3(c, ((amb.0 + 38.25).min(255.0), (amb.1 + 38.25).min(255.0), (amb.2 + 38.25).min(255.0)), broad);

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
            let sh_a = if shadow_alpha > 0.0 { ((-d_sh.max(0.0) / 7.0).exp() * shadow_alpha) } else { 0.0 };
            let body_a = cov;
            let a_out = body_a + sh_a * (1.0 - body_a);
            if a_out <= 1e-5 {
                pixels[o] = 0; pixels[o + 1] = 0; pixels[o + 2] = 0; pixels[o + 3] = 0;
            } else {
                let r_out = (c.0.clamp(0.0, 255.0) * body_a + 24.0 * sh_a * (1.0 - body_a)) / a_out;
                let g_out = (c.1.clamp(0.0, 255.0) * body_a + 32.0 * sh_a * (1.0 - body_a)) / a_out;
                let b_out = (c.2.clamp(0.0, 255.0) * body_a + 52.0 * sh_a * (1.0 - body_a)) / a_out;
                pixels[o] = r_out as u8;
                pixels[o + 1] = g_out as u8;
                pixels[o + 2] = b_out as u8;
                pixels[o + 3] = (a_out.min(1.0) * 255.0 + 0.5) as u8;
            }
        }
    }
    buf
}

/// 带主题深浅标志的大卡片渲染
pub fn render_card(ctx: &SceneField, dark: bool, rect: Rect, style: LensStyle, margin: f32, hover: Hover, card_hover_amt: f32) -> Image {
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
        |x, y| glass::sample_scene_bg(ctx, x, y),
        dark,
        tw, th,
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

/// 设置弹窗透镜卡片（底图 = 打开弹窗前的真实主界面快照）
pub fn render_modal_card(ctx: &SceneField, dark: bool, rect: Rect, style: LensStyle, margin: f32) -> Image {
    let tw = (rect.w + 2.0 * margin).round() as usize;
    let th = (rect.h + 2.0 * margin).round() as usize;
    Image::from_rgba8(render_lens_buffer(
        |x, y| glass::sample_modal_bg(ctx, x, y),
        dark,
        tw, th,
        rect.w * 0.5 + margin,
        rect.h * 0.5 + margin,
        rect.x + rect.w * 0.5,
        rect.y + rect.h * 0.5,
        rect.w,
        rect.h,
        &style,
        &LensMotion::default(),
        0.18,
    ))
}

/// 浮动导航选中玻璃滑块：画布固定为整个 dock 区域 + margin，玻璃按弹簧当前位置/拉伸/弯曲实时画在画布内。
///
/// - `dock_origin`: dock 外框左上角在窗口逻辑坐标中的位置
/// - `dock_size`: dock 外框宽高（决定固定画布大小）
/// - `ind_center_rel`: 滑块中心相对 dock 外框左上角的当前逻辑位置（由 Spring 积分给出）
/// - `cur_w, cur_h`: 弹簧拉伸/面积补偿后的滑块当前宽高
/// - `flow_t`: `<0` 不播放，否则 `0..1` 扫边流光相位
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
        |x, y| glass::sample_scene_bg(ctx, x, y),
        dark,
        tw, th,
        cx_tile, cy_tile,
        dock_origin.0 + ind_center_rel.0,
        dock_origin.1 + ind_center_rel.1,
        cur_w, cur_h,
        &style,
        &m,
        0.20,
    ))
}

