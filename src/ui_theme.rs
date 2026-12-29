//! 设计令牌与全局主题。
//!
//! 目标是给整个应用一套统一的字体、字号、间距、圆角与配色，
//! 业务代码只引用这里的 token，不再到处写 `size(12.0)` 或硬编码颜色。

#![allow(dead_code)] // 组件会随页面改造逐步接入

use std::collections::BTreeMap;

use egui::{
    Color32, FontData, FontDefinitions, FontFamily, FontId, Rounding, Stroke, TextStyle, Visuals,
};

// ── 间距（4 的倍数）──────────────────────────────────────────────────────────
pub const SPACE_1: f32 = 4.0;
pub const SPACE_2: f32 = 8.0;
pub const SPACE_3: f32 = 12.0;
pub const SPACE_4: f32 = 16.0;
pub const SPACE_6: f32 = 24.0;
pub const SPACE_8: f32 = 32.0;

// ── 圆角 ────────────────────────────────────────────────────────────────────
pub const RADIUS_CARD: f32 = 12.0;
pub const RADIUS_CONTROL: f32 = 8.0;

// ── 尺寸 ────────────────────────────────────────────────────────────────────
pub const TOP_BAR_HEIGHT: f32 = 56.0;
pub const STATUS_BAR_HEIGHT: f32 = 28.0;
pub const CONTROL_HEIGHT: f32 = 34.0;
pub const CONTENT_MAX_WIDTH: f32 = 960.0;

/// 语义色板
#[derive(Clone, Copy)]
pub struct Palette {
    pub bg: Color32,
    pub surface: Color32,
    pub surface_hover: Color32,
    pub border: Color32,
    pub text: Color32,
    pub text_secondary: Color32,
    pub text_tertiary: Color32,
    pub accent: Color32,
    pub success: Color32,
    pub warning: Color32,
    pub danger: Color32,
}

pub fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            bg: Color32::from_rgb(0x12, 0x13, 0x16),
            surface: Color32::from_rgb(0x1B, 0x1D, 0x21),
            surface_hover: Color32::from_rgb(0x23, 0x26, 0x2B),
            border: Color32::from_rgb(0x2C, 0x30, 0x36),
            text: Color32::from_rgb(0xE8, 0xEA, 0xED),
            text_secondary: Color32::from_rgb(0xA0, 0xA6, 0xB0),
            text_tertiary: Color32::from_rgb(0x6F, 0x76, 0x81),
            accent: Color32::from_rgb(0x5B, 0x8D, 0xEF),
            success: Color32::from_rgb(0x34, 0xD3, 0x99),
            warning: Color32::from_rgb(0xFB, 0xBF, 0x24),
            danger: Color32::from_rgb(0xF8, 0x71, 0x71),
        }
    } else {
        Palette {
            bg: Color32::from_rgb(0xF7, 0xF8, 0xFA),
            surface: Color32::from_rgb(0xFF, 0xFF, 0xFF),
            surface_hover: Color32::from_rgb(0xF1, 0xF3, 0xF6),
            border: Color32::from_rgb(0xE3, 0xE6, 0xEB),
            text: Color32::from_rgb(0x1A, 0x1C, 0x1F),
            text_secondary: Color32::from_rgb(0x5B, 0x62, 0x70),
            text_tertiary: Color32::from_rgb(0x8A, 0x91, 0x9E),
            accent: Color32::from_rgb(0x25, 0x63, 0xEB),
            success: Color32::from_rgb(0x16, 0xA3, 0x4A),
            warning: Color32::from_rgb(0xD9, 0x77, 0x06),
            danger: Color32::from_rgb(0xDC, 0x26, 0x26),
        }
    }
}

/// 注册一次字体（启动时调用）。
///
/// 中文优先 Microsoft YaHei UI，西文 Segoe UI，等宽 Cascadia Mono；
/// 找不到时逐级回退，最终仍能用系统默认字体显示。
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    let ui_candidates: &[&str] = if cfg!(windows) {
        &[
            r"C:\Windows\Fonts\msyh.ttc",
            r"C:\Windows\Fonts\segoeui.ttf",
            r"C:\Windows\Fonts\simhei.ttf",
        ]
    } else if cfg!(target_os = "macos") {
        &[
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
        ]
    } else {
        &[
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        ]
    };

    let bold_ui_candidates: &[&str] = if cfg!(windows) {
        &[r"C:\Windows\Fonts\msyhbd.ttc", r"C:\Windows\Fonts\segoeuib.ttf"]
    } else if cfg!(target_os = "macos") {
        &["/System/Library/Fonts/Supplemental/Arial Bold.ttf"]
    } else {
        &[
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        ]
    };

    if let Some(data) = ui_candidates.iter().find_map(|p| std::fs::read(p).ok()) {
        fonts
            .font_data
            .insert("ui".to_owned(), FontData::from_owned(data.clone()));
        let bold_data = bold_ui_candidates
            .iter()
            .find_map(|path| std::fs::read(path).ok())
            .unwrap_or(data);
        fonts
            .font_data
            .insert("ui-bold".to_owned(), FontData::from_owned(bold_data));
        fonts.families.insert(
            FontFamily::Name("ui-bold".into()),
            vec!["ui-bold".to_owned(), "ui".to_owned()],
        );
        if let Some(list) = fonts.families.get_mut(&FontFamily::Proportional) {
            list.insert(0, "ui".to_owned());
        }
        if let Some(list) = fonts.families.get_mut(&FontFamily::Monospace) {
            list.push("ui".to_owned());
        }
    }

    let mono_candidates: &[&str] = if cfg!(windows) {
        &[
            r"C:\Windows\Fonts\CascadiaMono.ttf",
            r"C:\Windows\Fonts\consola.ttf",
        ]
    } else if cfg!(target_os = "macos") {
        &["/System/Library/Fonts/Menlo.ttc"]
    } else {
        &["/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf"]
    };
    if let Some(data) = mono_candidates.iter().find_map(|p| std::fs::read(p).ok()) {
        fonts
            .font_data
            .insert("mono".to_owned(), FontData::from_owned(data));
        if let Some(list) = fonts.families.get_mut(&FontFamily::Monospace) {
            list.insert(0, "mono".to_owned());
        }
    }

    ctx.set_fonts(fonts);
}

/// 应用全局样式（每帧调用，开销很小）。
pub fn apply_style(ctx: &egui::Context, dark: bool) {
    let p = palette(dark);
    let mut style = (*ctx.style()).clone();

    // 字号阶梯
    let mut text_styles: BTreeMap<TextStyle, FontId> = BTreeMap::new();
    text_styles.insert(TextStyle::Heading, FontId::proportional(20.0));
    text_styles.insert(TextStyle::Body, FontId::proportional(14.0));
    text_styles.insert(TextStyle::Button, FontId::proportional(14.0));
    text_styles.insert(TextStyle::Small, FontId::proportional(13.0));
    text_styles.insert(TextStyle::Monospace, FontId::monospace(13.0));
    text_styles.insert(
        TextStyle::Name("Title".into()),
        FontId::proportional(20.0),
    );
    text_styles.insert(
        TextStyle::Name("Subtitle".into()),
        FontId::proportional(16.0),
    );
    text_styles.insert(
        TextStyle::Name("Caption".into()),
        FontId::proportional(12.0),
    );
    style.text_styles = text_styles;

    // 间距
    style.spacing.item_spacing = egui::vec2(SPACE_2, SPACE_2);
    style.spacing.button_padding = egui::vec2(12.0, 7.0);
    style.spacing.interact_size = egui::vec2(40.0, CONTROL_HEIGHT);
    style.spacing.menu_margin = egui::Margin::same(SPACE_2);
    style.spacing.window_margin = egui::Margin::same(SPACE_4);
    style.spacing.indent = SPACE_4;

    style.visuals = visuals(dark, &p);
    ctx.set_style(style);
}

fn visuals(dark: bool, p: &Palette) -> Visuals {
    let mut v = if dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };

    v.panel_fill = p.bg;
    v.window_fill = p.surface;
    v.faint_bg_color = p.surface_hover;
    v.extreme_bg_color = if dark {
        Color32::from_rgb(0x10, 0x12, 0x15)
    } else {
        Color32::WHITE
    };
    v.hyperlink_color = p.accent;
    v.window_rounding = Rounding::same(RADIUS_CARD);
    v.menu_rounding = Rounding::same(RADIUS_CONTROL);
    v.window_stroke = Stroke::new(1.0, p.border);
    v.window_shadow.color = Color32::from_black_alpha(if dark { 64 } else { 24 });

    // 非交互（文本、分隔线、卡片底色）
    v.widgets.noninteractive.bg_fill = p.surface;
    v.widgets.noninteractive.weak_bg_fill = p.surface;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text);

    // 普通可交互控件
    v.widgets.inactive.bg_fill = p.surface;
    v.widgets.inactive.weak_bg_fill = p.surface_hover;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, p.border);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.inactive.rounding = Rounding::same(RADIUS_CONTROL);

    // 悬停
    v.widgets.hovered.bg_fill = p.surface_hover;
    v.widgets.hovered.weak_bg_fill = p.surface_hover;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, p.accent.gamma_multiply(0.6));
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.hovered.rounding = Rounding::same(RADIUS_CONTROL);

    // 按下 / 选中
    v.widgets.active.bg_fill = p.surface_hover;
    v.widgets.active.weak_bg_fill = p.surface_hover;
    v.widgets.active.bg_stroke = Stroke::new(1.0, p.accent);
    v.widgets.active.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.active.rounding = Rounding::same(RADIUS_CONTROL);

    // 选中态（页签、列表项）
    v.selection.bg_fill = if dark {
        p.accent.gamma_multiply(0.35)
    } else {
        p.accent.gamma_multiply(0.15)
    };
    v.selection.stroke = Stroke::new(1.0, p.accent);

    v
}

// ── 常用组件 ────────────────────────────────────────────────────────────────

/// 页面标题 + 说明，右侧放主操作
pub fn page_header(
    ui: &mut egui::Ui,
    title: &str,
    description: &str,
    actions: impl FnOnce(&mut egui::Ui),
) {
    ui.add_space(SPACE_2);
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(
                egui::RichText::new(title).text_style(TextStyle::Heading).strong(),
            );
            if !description.is_empty() {
                ui.label(
                    egui::RichText::new(description)
                        .text_style(TextStyle::Small)
                        .color(ui.visuals().weak_text_color()),
                );
            }
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), actions);
    });
    ui.add_space(SPACE_4);
}

/// 卡片容器：surface 背景 + 1px 边框 + 12 圆角 + 16 内边距
pub fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let p = palette(ui.visuals().dark_mode);
    egui::Frame::none()
        .fill(p.surface)
        .stroke(Stroke::new(1.0, p.border))
        .rounding(Rounding::same(RADIUS_CARD))
        .inner_margin(egui::Margin::same(SPACE_4))
        .show(ui, |ui| {
            // 卡片默认撑满可用宽度，避免按内容收缩导致宽度参差
            ui.set_min_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// 卡片内的小标题
pub fn section_title(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .font(FontId::new(15.0, FontFamily::Name("ui-bold".into())))
            .color(ui.visuals().text_color()),
    );
    ui.add_space(SPACE_2);
}

/// 说明性文字（13px，弱色）
pub fn hint(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .text_style(TextStyle::Small)
            .color(ui.visuals().weak_text_color()),
    );
}

/// 表单行：固定宽度标签 + 控件
pub fn form_row(ui: &mut egui::Ui, label: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        ui.add_sized(
            [120.0, CONTROL_HEIGHT],
            egui::Label::new(egui::RichText::new(label).text_style(TextStyle::Small)),
        );
        ui.vertical(|ui| add(ui));
    });
    ui.add_space(SPACE_2);
}

/// 主按钮
pub fn primary_button(text: &str) -> egui::Button<'static> {
    let p = palette(false);
    egui::Button::new(egui::RichText::new(text.to_owned()).color(Color32::WHITE))
        .fill(p.accent)
        .min_size(egui::vec2(0.0, CONTROL_HEIGHT))
}

/// 状态色文字
pub fn status_text(ui: &mut egui::Ui, text: &str, color: Color32) {
    ui.label(
        egui::RichText::new(text)
            .text_style(TextStyle::Small)
            .color(color),
    );
}
