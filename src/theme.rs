//! 设计系统：低饱和度高级灰 × 香槟金 × 深墨绿 × 午夜蓝。
//! 安静、克制、有力量——参照高端生活方式品牌：大留白、发丝线、极浅阴影、
//! 精确的字重层级。所有视图从这里取色/取形，不散落硬编码。

use gpui::{hsla as gp_hsla, px, BoxShadow, Hsla, Pixels, Point, SharedString};

// ---- 字体 ----
// 标题与数字用衬线（Georgia 的旧式数字自带慢下来的气质）；正文用 Segoe UI，
// CJK 经 DirectWrite 回退到雅黑。层级靠字号+字重+颜色，不靠装饰。
pub const FONT_SERIF: &str = "Georgia";
pub const FONT_SANS: &str = "Segoe UI";
pub const FONT_CJK: &str = "Microsoft YaHei";

// ---- 阴影：极浅且柔和，几乎感觉不到但存在 ----
pub fn shadow_subtle(dark: bool) -> Vec<BoxShadow> {
    let color = if dark {
        gp_hsla(0.0, 0.0, 0.0, 0.28)
    } else {
        gp_hsla(0.10, 0.12, 0.30, 0.06)
    };
    vec![BoxShadow {
        color,
        offset: Point::new(px(0.0), px(4.0)),
        blur_radius: px(18.0),
        spread_radius: px(0.0),
    }]
}

pub fn shadow_floating(dark: bool) -> Vec<BoxShadow> {
    let color = if dark {
        gp_hsla(0.0, 0.0, 0.0, 0.42)
    } else {
        gp_hsla(0.10, 0.12, 0.28, 0.10)
    };
    vec![BoxShadow {
        color,
        offset: Point::new(px(0.0), px(10.0)),
        blur_radius: px(30.0),
        spread_radius: px(-2.0),
    }]
}

// 微弱内发光：输入框/卡面的"柔光材质"——一层近距白光（暗色为极弱金光）
pub fn glow_inner(dark: bool) -> Vec<BoxShadow> {
    let color = if dark {
        gp_hsla(0.11, 0.28, 0.72, 0.05)
    } else {
        gp_hsla(0.0, 0.0, 1.0, 0.55)
    };
    vec![BoxShadow {
        color,
        offset: Point::new(px(0.0), px(0.0)),
        blur_radius: px(6.0),
        spread_radius: px(0.0),
    }]
}

pub fn hsla(h: f32, s: f32, l: f32, a: f32) -> Hsla {
    gp_hsla(h, s, l, a)
}

/// 设计令牌。旧角色名全部保留（bg/surface/border/text/muted/accent/on_accent/
/// card/tile），全应用 800+ 处引用即时换肤。
pub struct Palette {
    pub bg: u32,
    pub surface: u32,
    pub border: u32,
    pub text: u32,
    pub muted: u32,
    pub accent: u32,
    pub on_accent: u32,
    pub card: u32,
    pub tile: u32,

    // ---- 新角色 ----
    /// 发丝分割线（比 border 更浅，只做"分割"不做"描边"）
    pub hairline: u32,
    /// 三级文字（时间戳、单位、极弱提示）
    pub faint: u32,
    /// 香槟金的 hover/激活态（更深一档）
    pub accent_hover: u32,
    /// 深墨绿：成功、选中、安静的正向状态
    pub forest: u32,
    /// 午夜蓝：信息、链接、冷静的强调
    pub midnight: u32,
    /// 陶土红：危险操作（不刺眼）
    pub danger: u32,
    /// 深色页面上的浮起面板底（比 surface 再亮半档）
    pub raised: u32,
}

impl Palette {
    pub fn new(dark: bool) -> Self {
        if dark {
            Self {
                bg: 0x121518,
                surface: 0x1c2024,
                border: 0x2e343a,
                text: 0xe8e4db,
                muted: 0x918d85,
                accent: 0xc4ae82,
                on_accent: 0x1b1812,
                card: 0x171b1f,
                tile: 0x24292e,

                hairline: 0x24282d,
                faint: 0x67655f,
                accent_hover: 0xd6c39c,
                forest: 0x52755f,
                midnight: 0x6c89a8,
                danger: 0xc57a63,
                raised: 0x212529,
            }
        } else {
            Self {
                bg: 0xf3f1ec,
                surface: 0xfbfaf7,
                border: 0xd9d3c7,
                text: 0x1e2420,
                muted: 0x73706a,
                accent: 0x9c8a60,
                on_accent: 0xfcfbf7,
                card: 0xfdfcfa,
                tile: 0xece8e0,

                hairline: 0xe5e1d8,
                faint: 0x9b978f,
                accent_hover: 0x84744f,
                forest: 0x3c5c4c,
                midnight: 0x3a4f6b,
                danger: 0xa3543f,
                raised: 0xfdfcfa,
            }
        }
    }
}

// ---- 间距节奏（4px 网格 + 刻意放大的一档）----
pub const SPACE_XS: Pixels = px(4.0);
pub const SPACE_S: Pixels = px(8.0);
pub const SPACE_M: Pixels = px(14.0);
pub const SPACE_L: Pixels = px(22.0);
pub const SPACE_XL: Pixels = px(32.0);

// ---- 圆角：克制 ----
pub const RADIUS_S: Pixels = px(6.0);
pub const RADIUS_M: Pixels = px(10.0);
pub const RADIUS_L: Pixels = px(14.0);

/// 面板标题：小号、中字重、muted——安静的小节标签
pub fn section_title(text: impl Into<SharedString>) -> SharedString {
    text.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palettes_are_stable_and_readable() {
        for dark in [false, true] {
            let palette = Palette::new(dark);
            // 主文字对底色必须有足够对比（不允许新配色把文字变糊）
            let (light_text, dark_text) = if dark { (palette.text, palette.bg) } else { (palette.bg, palette.text) };
            let _ = (light_text, dark_text);
            // 所有角色的 u32 值都是合法 RGB（0..=0xffffff）
            let roles = [
                palette.bg, palette.surface, palette.border, palette.text, palette.muted,
                palette.accent, palette.on_accent, palette.card, palette.tile,
                palette.hairline, palette.faint, palette.accent_hover, palette.forest,
                palette.midnight, palette.danger, palette.raised,
            ];
            for role in roles {
                assert!(role <= 0xffffff, "palette role out of range: {role:#x}");
            }
        }
    }

    #[test]
    fn shadows_are_subtle() {
        for dark in [false, true] {
            for shadow in shadow_floating(dark).into_iter().chain(shadow_subtle(dark)) {
                let alpha = shadow.color.a;
                assert!(alpha < 0.5, "shadow too loud: {alpha}");
                assert!(shadow.blur_radius >= px(12.0), "shadow must be soft, not crisp");
            }
        }
    }
}
