//! 「导入旧配置」的界面流程：读文件 → 识别是核心配置还是界面设置 → 预览 → 落盘。
//! 纯文件操作在 import.rs，这里只管预览状态和用户确认后的动作。

use crate::*;
use serde_json::Value;
use std::path::PathBuf;

impl App {
    // ---------- 导入旧设置 ----------

    /// 选中文件后先解析一遍，认出是核心配置还是界面设置，只做预览不落盘
    pub(crate) fn begin_import(&mut self, path: PathBuf) {
        self.import_preview = None;
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                self.status = format!("读取 {} 失败：{e}", path.display());
                return;
            }
        };
        let value: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => {
                self.status = format!(
                    "{} 不是合法的 JSON：{e}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                );
                return;
            }
        };

        let kind = if value.get("Global").is_some()
            || value.get("Rooms").is_some()
            || value.get("global").is_some()
            || value.get("rooms").is_some()
        {
            ImportKind::Core
        } else if value.get("baseUrl").is_some()
            || value.get("themeMode").is_some()
            || value.get("pollMs").is_some()
            || value.get("minimizeOnClose").is_some()
        {
            ImportKind::Gui
        } else {
            self.status = "这个文件既不像核心的 config.json，也不像界面的 gui-settings.json".into();
            return;
        };

        let summary = match kind {
            ImportKind::Core => {
                let rooms = value
                    .get("Rooms")
                    .or_else(|| value.get("rooms"))
                    .and_then(|r| r.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                let globals = value
                    .get("Global")
                    .or_else(|| value.get("global"))
                    .and_then(|g| g.as_object())
                    .map(|o| o.len())
                    .unwrap_or(0);
                format!(
                    "核心配置：{rooms} 个房间、{globals} 项全局设置；导入后会覆盖 data\\config.json 并重启录制核心"
                )
            }
            ImportKind::Gui => {
                let keys = value.as_object().map(|o| o.len()).unwrap_or(0);
                format!("界面设置：{keys} 项（连接、配色、播放器、保存目录等）；导入后立即生效")
            }
        };

        let file_name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        self.import_preview = Some(ImportPreview {
            path,
            file_name,
            kind,
            summary,
            restart_core: true,
        });
    }

    /// 真正执行导入：先备份现有文件，再覆盖，必要时重启核心。
    /// `rooms_only` 只对核心配置有意义：只把房间合并进来，保留现有的全局设置。
    pub(crate) fn apply_import(&mut self, rooms_only: bool) {
        let Some(p) = self.import_preview.take() else {
            return;
        };
        let data_dir = self.data_dir();
        if let Err(e) = std::fs::create_dir_all(&data_dir) {
            self.status = format!("创建 {} 失败：{e}", data_dir.display());
            return;
        }

        if p.kind == ImportKind::Core && rooms_only {
            let target = self.core_config_file();
            let (added, skipped, backup) = match import_core_rooms(&p.path, &target) {
                Ok(v) => v,
                Err(e) => {
                    self.status = format!("导入失败：{e}");
                    return;
                }
            };
            if added == 0 {
                self.status = format!("没有新房间可导入（{skipped} 个已存在或无法识别）");
                return;
            }
            let backup_note = backup
                .as_ref()
                .and_then(|b| b.file_name().map(|n| n.to_string_lossy().to_string()))
                .map(|n| format!("，原文件已备份为 {n}"))
                .unwrap_or_default();
            let running = self.launcher.pid().is_some();
            if running && p.restart_core {
                self.launcher.stop();
                self.launcher.reset();
            }
            self.last_poll = Instant::now() - Duration::from_secs(10);
            self.status = format!(
                "已从 {} 导入 {added} 个房间（跳过 {skipped} 个）{}{}",
                p.file_name,
                backup_note,
                if running {
                    "，录制核心正在重启…"
                } else {
                    ""
                }
            );
            return;
        }

        match p.kind {
            ImportKind::Core => {
                let target = self.core_config_file();
                let backup = match import_core_config(&p.path, &target) {
                    Ok(b) => b,
                    Err(e) => {
                        self.status = format!("导入失败：{e}");
                        return;
                    }
                };
                let backup_note = backup
                    .as_ref()
                    .and_then(|b| b.file_name().map(|n| n.to_string_lossy().to_string()))
                    .map(|n| format!("，原文件已备份为 {n}"))
                    .unwrap_or_default();
                let running = self.launcher.pid().is_some();
                if running && p.restart_core {
                    self.launcher.stop();
                    self.launcher.reset();
                }
                self.settings = SettingsState::default();
                self.last_poll = Instant::now() - Duration::from_secs(10);
                self.status = format!(
                    "已导入 {}：{}{}{}",
                    p.file_name,
                    p.summary,
                    backup_note,
                    if running {
                        "，录制核心正在重启…"
                    } else {
                        ""
                    }
                );
            }
            ImportKind::Gui => {
                let text = match std::fs::read_to_string(&p.path) {
                    Ok(t) => t,
                    Err(e) => {
                        self.status = format!("读取失败：{e}");
                        return;
                    }
                };
                let imported: Config = match serde_json::from_str(&text) {
                    Ok(c) => c,
                    Err(e) => {
                        self.status = format!("解析界面设置失败：{e}");
                        return;
                    }
                };
                let old_wd = self.cfg.work_dir.clone();
                let old_url = self.cfg.base_url.clone();
                self.cfg = imported;
                self.work_dir_str = self.cfg.work_dir.clone();
                self.th = Theme::new(theme_dark_for(&self.cfg.theme_mode));
                self.last_theme_check = Instant::now();
                match self.save_settings() {
                    Ok(()) => self.status = format!("已导入界面设置：{}", p.summary),
                    Err(e) => self.status = format!("导入后保存失败：{e}"),
                }
                if old_url != self.cfg.base_url {
                    self.reconnect();
                }
                if old_wd != self.cfg.work_dir && self.launcher.pid().is_some() {
                    self.launcher.stop();
                    self.launcher.reset();
                }
            }
        }
    }
}
