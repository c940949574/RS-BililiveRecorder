//! 录制文件定位：把保存目录里的 flv 和房间号对上。
//!
//! 文件模板可能是「主播名-房间号」也可能是「房间号-主播名」，
//! 还可能是文件直接躺在保存目录根下，所以匹配和查找都放在这里。

use crate::api::Room;
use crate::series::Series;
use crate::App;
use std::path::{Path, PathBuf};

impl App {
    pub(crate) fn ma_last(&self, s: &Series, n: usize) -> f64 {
        s.last_n_avg(n)
    }

    // ---------- 播放正在录制的文件 ----------

    /// 名字里是否带这个房间号：默认模板是「主播名-房间号」，房间号在末尾；
    /// 也兼容「房间号-主播名」「房间号」以及主播名里就有连字符的情况，
    /// 所以按 - _ 空格切段，只要有一段正好等于房间号（或短号）就算命中。
    pub(crate) fn name_matches_room(name: &str, ids: &[String]) -> bool {
        let name = name.trim();
        if ids.iter().any(|id| name == id) { return true; }
        name.split(|c: char| c == '-' || c == '_' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .any(|seg| ids.iter().any(|id| seg == id))
    }

    /// 收集目录下的 flv：模板可能再带年/月子目录，最多下钻 3 层
    pub(crate) fn collect_flv(dir: &Path, depth: usize, out: &mut Vec<(std::time::SystemTime, u64, PathBuf)>) {
        if depth > 3 { return; }
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                Self::collect_flv(&path, depth + 1, out);
            } else if path.extension().map(|e| e.eq_ignore_ascii_case("flv")).unwrap_or(false) {
                if let Ok(mtime) = meta.modified() { out.push((mtime, meta.len(), path)); }
            }
        }
    }

    /// 在保存目录里找该房间正在写入的 FLV（30 秒内有改动）；没有则取最新一个有内容的。
    /// 刚开录的文件可能是 0 字节，这种不返回——播放器打不开，抽帧也拿不到东西。
    pub(crate) fn find_recording_file(&self, room: &Room) -> Option<PathBuf> {
        let root = self.record_root();
        let ids = [room.room_id.to_string(), room.short_id.to_string()];
        Self::find_recording_in(&root, &ids)
    }

    /// 查找逻辑本体，独立出来方便命令行排错和单元测试
    pub(crate) fn find_recording_in(root: &Path, ids: &[String]) -> Option<PathBuf> {
        let now = std::time::SystemTime::now();
        let mut found: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
        for top in std::fs::read_dir(root).ok()?.flatten() {
            let path = top.path();
            let Ok(meta) = top.metadata() else { continue };
            let name = top.file_name().to_string_lossy().to_string();
            if meta.is_dir() {
                if Self::name_matches_room(&name, ids) {
                    Self::collect_flv(&path, 0, &mut found);
                }
            } else if path.extension().map(|e| e.eq_ignore_ascii_case("flv")).unwrap_or(false)
                && Self::name_matches_room(&name, ids)
                && let Ok(mtime) = meta.modified()
            {
                // 模板里没放房间子目录时，文件直接躺在保存目录根下
                found.push((mtime, meta.len(), path));
            }
        }
        found.sort_by(|a, b| b.0.cmp(&a.0));
        found.iter()
            .find(|(mtime, len, _)| {
                *len > 0 && now.duration_since(*mtime).map(|d| d.as_secs() < 30).unwrap_or(false)
            })
            .or_else(|| found.iter().find(|(_, len, _)| *len > 0))
            .map(|(_, _, p)| p.clone())
    }
}
