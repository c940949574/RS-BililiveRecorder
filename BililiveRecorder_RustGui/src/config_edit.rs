//! 配置字段编辑控件：布尔、数字、枚举、字符串。
use crate::FieldState;
use crate::config::{self, Kind};
use crate::theme::Theme;
use eframe::egui;
use serde_json::{Value, json};

/// 未覆盖默认值时，展示核心当前的默认值
pub(crate) fn field_preview(kind: Kind, value: &Value) -> String {
    match kind {
        Kind::Bool => config::bool_text(value).to_string(),
        Kind::UInt { unit, .. } => format!("{}{}", value.as_u64().unwrap_or(0), unit),
        Kind::Enum(_) => config::enum_text(kind, value),
        Kind::Text | Kind::Multiline => {
            let text = value.as_str().unwrap_or_default();
            if text.is_empty() {
                "（空）".to_string()
            } else {
                let first = text.lines().next().unwrap_or_default();
                let mut s: String = first.chars().take(48).collect();
                if first.chars().count() > 48 {
                    s.push('…');
                }
                s
            }
        }
    }
}

pub(crate) fn render_editor(ui: &mut egui::Ui, field: &config::Field, state: &mut FieldState) {
    match field.kind {
        Kind::Bool => {
            let mut value = state.value.as_bool().unwrap_or(false);
            if ui.checkbox(&mut value, "开启").changed() {
                state.value = json!(value);
            }
        }
        Kind::UInt {
            min,
            max,
            step,
            unit,
        } => {
            let mut value = state.value.as_u64().unwrap_or(min as u64) as u32;
            if ui
                .add(
                    egui::DragValue::new(&mut value)
                        .range(min..=max)
                        .speed(step.max(1) as f64)
                        .suffix(unit),
                )
                .changed()
            {
                state.value = json!(value);
            }
        }
        Kind::Text => {
            let mut text = state.value.as_str().unwrap_or_default().to_string();
            if ui
                .add(
                    egui::TextEdit::singleline(&mut text)
                        .desired_width(300.0)
                        .hint_text("留空使用默认"),
                )
                .changed()
            {
                state.value = json!(text);
            }
        }
        Kind::Multiline => {
            // 多行输入在下面单独占一行
        }
        Kind::Enum(options) => {
            let current = state.value.as_i64().unwrap_or(0);
            let label = options
                .iter()
                .find(|(_, v)| *v == current)
                .map(|(l, _)| *l)
                .unwrap_or("—");
            egui::ComboBox::from_id_salt(field.key)
                .selected_text(label)
                .width(190.0)
                .show_ui(ui, |ui| {
                    for (text, value) in options {
                        if ui.selectable_label(current == *value, *text).clicked() {
                            state.value = json!(value);
                        }
                    }
                });
        }
    }
}

pub(crate) fn render_field_row(
    ui: &mut egui::Ui,
    field: &config::Field,
    state: &mut FieldState,
    default: &Value,
    th: &Theme,
) {
    ui.horizontal(|ui| {
        let check = ui.checkbox(&mut state.enabled, "");
        check.on_hover_text("勾选后覆盖核心默认值");
        let label = egui::Label::new(egui::RichText::new(field.label)).truncate();
        let response = ui.add_sized([170.0, 18.0], label);
        if !field.hint.is_empty() {
            response.on_hover_text(field.hint);
        }
        if state.enabled {
            render_editor(ui, field, state);
        } else {
            ui.label(egui::RichText::new(field_preview(field.kind, default)).color(th.muted));
        }
    });

    if state.enabled && matches!(field.kind, Kind::Multiline) {
        let mut text = state.value.as_str().unwrap_or_default().to_string();
        let response = ui.add(
            egui::TextEdit::multiline(&mut text)
                .desired_width(f32::INFINITY)
                .desired_rows(3)
                .hint_text("留空使用默认"),
        );
        if response.changed() {
            state.value = json!(text);
        }
    }
}
