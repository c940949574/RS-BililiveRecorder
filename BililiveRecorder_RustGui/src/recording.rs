//! 录制文件定位：把保存目录里的录制文件和房间号对上。
//!
//! 两种引擎的产物扩展名不同：FLV 引擎写 `.flv`，HLS 引擎写 fMP4 的 `.mp4`
//! （core 的 recorder.rs 里 `ext = if is_hls { "mp4" } else { "flv" }`），
//! 这里必须都认，否则 HLS 录的场次在界面上根本点不到。
//!
//! 文件模板可能是「主播名-房间号」也可能是「房间号-主播名」，
//! 还可能是文件直接躺在保存目录根下，所以匹配和查找都放在这里。

use crate::App;
use crate::api::Room;
use crate::series::Series;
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
        if ids.iter().any(|id| name == id) {
            return true;
        }
        name.split(|c: char| c == '-' || c == '_' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .any(|seg| ids.iter().any(|id| seg == id))
    }

    /// 这个文件是不是录制产物：`.flv`（FLV 引擎）或 `.mp4`（HLS 引擎的 fMP4）
    pub(crate) fn is_record_file(path: &Path) -> bool {
        path.extension()
            .map(|e| e.eq_ignore_ascii_case("flv") || e.eq_ignore_ascii_case("mp4"))
            .unwrap_or(false)
    }

    /// 收集目录下的录制文件：模板可能再带年/月子目录，最多下钻 3 层
    pub(crate) fn collect_recordings(
        dir: &Path,
        depth: usize,
        out: &mut Vec<(std::time::SystemTime, u64, PathBuf)>,
    ) {
        if depth > 3 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                Self::collect_recordings(&path, depth + 1, out);
            } else if Self::is_record_file(&path) {
                if let Ok(mtime) = meta.modified() {
                    out.push((mtime, meta.len(), path));
                }
            }
        }
    }

    /// 在保存目录里找该房间正在写入的录制文件（30 秒内有改动）；没有则取最新一个有内容的。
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
                    Self::collect_recordings(&path, 0, &mut found);
                }
            } else if Self::is_record_file(&path)
                && Self::name_matches_room(&name, ids)
                && let Ok(mtime) = meta.modified()
            {
                // 模板里没放房间子目录时，文件直接躺在保存目录根下
                found.push((mtime, meta.len(), path));
            }
        }
        found.sort_by(|a, b| b.0.cmp(&a.0));
        found
            .iter()
            .find(|(mtime, len, _)| {
                *len > 0
                    && now
                        .duration_since(*mtime)
                        .map(|d| d.as_secs() < 30)
                        .unwrap_or(false)
            })
            .or_else(|| found.iter().find(|(_, len, _)| *len > 0))
            .map(|(_, _, p)| p.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("rs_rec_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn ids(n: &str) -> Vec<String> {
        vec![n.to_string()]
    }

    #[test]
    fn finds_mp4_in_room_subdir() {
        let root = tmp_root("mp4sub");
        let sub = root.join("主播名-12345");
        std::fs::create_dir_all(&sub).unwrap();
        let f = sub.join("主播名-12345_2026-12-07 20-00-00.mp4");
        std::fs::write(&f, b"fake fmp4 bytes").unwrap();
        assert_eq!(
            App::find_recording_in(&root, &ids("12345")).as_deref(),
            Some(f.as_path()),
            "HLS 引擎写出的 mp4 必须能被找到"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn finds_mp4_lying_in_root() {
        let root = tmp_root("mp4root");
        let f = root.join("12345_2026-12-07 20-00-00.mp4");
        std::fs::write(&f, b"fake").unwrap();
        assert_eq!(
            App::find_recording_in(&root, &ids("12345")).as_deref(),
            Some(f.as_path())
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ignores_other_extensions() {
        let root = tmp_root("mkv");
        let sub = root.join("主播-12345");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("主播-12345.mkv"), b"x").unwrap();
        std::fs::write(sub.join("主播-12345.txt"), b"x").unwrap();
        assert!(
            App::find_recording_in(&root, &ids("12345")).is_none(),
            "mkv / txt 不是录制产物"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn skips_zero_byte_file() {
        let root = tmp_root("zero");
        let sub = root.join("主播-99999");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("主播-99999_new.mp4"), b"").unwrap();
        assert!(App::find_recording_in(&root, &ids("99999")).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn flv_and_mp4_both_recognized() {
        let root = tmp_root("both");
        let sub = root.join("主播-77777");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("主播-77777_a.flv"), b"x").unwrap();
        std::fs::write(sub.join("主播-77777_b.mp4"), b"y").unwrap();
        let got = App::find_recording_in(&root, &ids("77777")).expect("至少命中一个");
        let e = got.extension().unwrap().to_string_lossy().to_lowercase();
        assert!(e == "flv" || e == "mp4");
        let _ = std::fs::remove_dir_all(&root);
    }
}
