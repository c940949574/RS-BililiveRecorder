//! 录制设置与单个房间的设置：读核心 → 填进界面状态 → 用户改完打包回写。
//! 字段定义在 config.rs，界面渲染在 settings_panel.rs，这里只做「读/写/校验」。

use crate::*;
use serde_json::Value;

impl App {
    // ---------- 录制设置 ----------

    pub(crate) fn load_recording_settings(&mut self) {
        let cfg = match self.client.get_global_config() {
            Ok(v) => v,
            Err(e) => {
                self.settings.error = Some(format!("读取录制设置失败：{e}"));
                self.settings.loaded = false;
                return;
            }
        };
        let defaults = self.client.get_default_config().unwrap_or(Value::Null);

        let mut fields = std::collections::HashMap::new();
        let mut default_map = std::collections::HashMap::new();
        for f in config::FIELDS {
            let (enabled, value) = config::read_field(&cfg, f);
            let default = config::read_default(&defaults, f);
            // 没覆盖时直接拿默认值做初始值：既用于展示，用户勾上「覆盖」后也从默认值开始改
            let value = if enabled && !value.is_null() {
                value
            } else {
                default.clone()
            };
            fields.insert(f.key, FieldState { enabled, value });
            default_map.insert(f.default_key, default);
        }
        self.settings.fields = fields;
        self.settings.defaults = default_map;
        self.settings.loaded = true;
        self.settings.error = None;
        self.settings.note = None;
    }

    pub(crate) fn save_recording_settings(&mut self) {
        let mut items = Vec::new();
        for f in config::FIELDS {
            if let Some(st) = self.settings.fields.get(f.key) {
                items.push((f.key.to_string(), st.enabled, st.value.clone()));
            }
        }
        if items.is_empty() {
            self.settings.note = Some("还没有读到设置，先点「重新读取」".into());
            return;
        }
        let body = config::build_patch(&items);
        match self.client.set_global_config(&body) {
            Ok(_) => {
                self.load_recording_settings();
                self.settings.note = Some("已保存，录制核心立即生效".into());
                self.last_poll = Instant::now() - Duration::from_secs(10);
            }
            Err(e) => self.settings.note = Some(format!("保存失败：{e}")),
        }
    }

    // ---------- 房间设置 ----------

    pub(crate) fn open_room_settings(&mut self, room: &Room) {
        self.room_dialog = Some(RoomDialog {
            key: room.key(),
            room_id: room.room_id,
            name: room.display_name().to_string(),
            auto_record: room.auto_record,
            fields: std::collections::HashMap::new(),
            defaults: std::collections::HashMap::new(),
            loaded: false,
            error: None,
            note: None,
        });
        self.load_room_settings();
    }

    pub(crate) fn load_room_settings(&mut self) {
        let Some(room_id) = self.room_dialog.as_ref().map(|d| d.room_id) else {
            return;
        };
        let cfg = self.client.get_room_config(room_id);
        let global = self.client.get_global_config().unwrap_or(Value::Null);
        let defaults_raw = self.client.get_default_config().unwrap_or(Value::Null);

        let Some(dialog) = self.room_dialog.as_mut() else {
            return;
        };
        let cfg = match cfg {
            Ok(v) => v,
            Err(e) => {
                dialog.error = Some(format!("读取房间设置失败：{e}"));
                dialog.loaded = false;
                return;
            }
        };

        let mut fields = HashMap::new();
        let mut defaults = HashMap::new();
        for field in config::room_fields() {
            let (enabled, value) = config::read_field(&cfg, field);
            let inherited = config::effective_global(&global, &defaults_raw, field);
            let value = if enabled && !value.is_null() {
                value
            } else {
                inherited.clone()
            };
            fields.insert(field.key, FieldState { enabled, value });
            defaults.insert(field.key, inherited);
        }
        dialog.auto_record = cfg
            .get("autoRecord")
            .and_then(Value::as_bool)
            .unwrap_or(dialog.auto_record);
        dialog.fields = fields;
        dialog.defaults = defaults;
        dialog.loaded = true;
        dialog.error = None;
    }

    pub(crate) fn save_room_settings(&mut self) {
        let Some(dialog) = self.room_dialog.as_ref() else {
            return;
        };
        let mut items = Vec::new();
        for field in config::room_fields() {
            if let Some(state) = dialog.fields.get(field.key) {
                items.push((field.key.to_string(), state.enabled, state.value.clone()));
            }
        }
        if items.is_empty() {
            if let Some(dialog) = self.room_dialog.as_mut() {
                dialog.note = Some("还没读到设置".into());
            }
            return;
        }
        let mut body = config::build_patch(&items);
        if let Value::Object(map) = &mut body {
            map.insert("autoRecord".to_string(), Value::Bool(dialog.auto_record));
        }
        let room_id = dialog.room_id;
        match self.client.set_room_config(room_id, &body) {
            Ok(_) => {
                self.load_room_settings();
                if let Some(dialog) = self.room_dialog.as_mut() {
                    dialog.note = Some("已保存，立即生效".into());
                }
                self.last_poll = Instant::now() - Duration::from_secs(10);
            }
            Err(e) => {
                if let Some(dialog) = self.room_dialog.as_mut() {
                    dialog.note = Some(format!("保存失败：{e}"));
                }
            }
        }
    }
}
