//! 卡片上的通用按钮与文字样式。
use crate::theme::Theme;
use eframe::egui;

/// 富文本小工具：弱化文字
pub fn weak_text(th: &Theme, s: &str) -> egui::RichText {
    egui::RichText::new(s.to_string()).color(th.muted)
}

/// 把内置的彩色 🎥 图标解码成纹理
pub fn load_auto_icon(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let bytes = include_bytes!("../assets/auto_record.png");
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    let color = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], img.as_raw());
    Some(ctx.load_texture("auto_record", color, egui::TextureOptions::LINEAR))
}

/// 卡片里的图标按钮（34×26 细边框方块，图形几何居中）
pub fn card_icon_btn(
    ui: &mut egui::Ui,
    glyph: &str,
    on: bool,
    th: &Theme,
    enabled: bool,
    icon: Option<&egui::TextureHandle>,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(34.0, 26.0), egui::Sense::click());
    let fill = if on {
        th.pill
    } else {
        egui::Color32::TRANSPARENT
    };
    let bd = if on {
        th.up.gamma_multiply(0.55)
    } else {
        th.line
    };
    let color = if !enabled {
        th.line
    } else if on {
        th.up_soft
    } else {
        th.muted
    };
    let p = ui.painter();
    p.rect(
        rect,
        egui::CornerRadius::same(6),
        fill,
        egui::Stroke::new(1.0_f32, bd),
        egui::StrokeKind::Inside,
    );
    if let Some(tex) = icon {
        let r = egui::Rect::from_center_size(rect.center(), egui::vec2(18.0, 18.0));
        p.image(
            tex.id(),
            r,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
    } else {
        p.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            glyph,
            egui::FontId::proportional(16.0),
            color,
        );
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// 录制按钮：录制中是方块、空闲是圆点，全部用 painter 画，绝对居中
pub fn card_rec_btn(ui: &mut egui::Ui, recording: bool, th: &Theme) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(34.0, 26.0), egui::Sense::click());
    let p = ui.painter();
    p.rect(
        rect,
        egui::CornerRadius::same(6),
        egui::Color32::TRANSPARENT,
        egui::Stroke::new(1.0_f32, th.line),
        egui::StrokeKind::Inside,
    );
    let c = rect.center();
    if recording {
        p.rect_filled(
            egui::Rect::from_center_size(c, egui::vec2(11.0, 11.0)),
            egui::CornerRadius::same(2),
            th.up,
        );
    } else {
        p.circle_filled(c, 6.5, th.up);
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// 图例：一段彩色短线 + 灰色文字
#[allow(dead_code)] // 留作图例组件，当前曲线没挂图
pub fn card_legend(ui: &mut egui::Ui, label: &str, color: egui::Color32, th: &Theme) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(40.0, 10.0), egui::Sense::hover());
    let cy = rect.center().y;
    let p = ui.painter();
    p.line_segment(
        [
            egui::pos2(rect.left(), cy),
            egui::pos2(rect.left() + 9.0, cy),
        ],
        egui::Stroke::new(2.0_f32, color),
    );
    p.text(
        egui::pos2(rect.left() + 12.0, cy),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(8.5),
        th.muted,
    );
}

pub fn card_ghost_btn(
    ui: &mut egui::Ui,
    text: &str,
    w: f32,
    size: f32,
    th: &Theme,
    enabled: bool,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 26.0), egui::Sense::click());
    let color = if enabled { th.text } else { th.line };
    let p = ui.painter();
    p.rect(
        rect,
        egui::CornerRadius::same(5),
        egui::Color32::TRANSPARENT,
        egui::Stroke::new(1.0_f32, th.line),
        egui::StrokeKind::Inside,
    );
    p.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        egui::FontId::proportional(size),
        color,
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}
