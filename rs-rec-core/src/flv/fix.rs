//! FLV 时间戳修复：把跳变、回退的时间戳拉成「段内从 0 起、严格递增」。
//!
//! 录制时由 `session` 每帧调用；离线工具箱（修复 / 分析）也要用同一套逻辑，
//! 所以刻意放在 flv 模块里、只依赖 flv 的基本常量，不碰会话与网络。

use super::{TAG_SCRIPT, TAG_VIDEO};

/// 时间戳跳变阈值（毫秒）。与 C# `UpdateTimestampJumpRule` 的 JUMP_THRESHOLD 一致。
const JUMP_THRESHOLD: i64 = 500;
/// 视频一帧按 33ms 推进、音频一帧按 22ms 推进（同 C# 的 fallback 值）
const VIDEO_FRAME_MS: i64 = 33;
const AUDIO_FRAME_MS: i64 = 22;

/// 时间戳修复器。
///
/// B 站部分直播间（赛事、多路拼接）的 FLV 时间戳会突然跳几十万毫秒，
/// 或者回退，直接写进文件会让 ffprobe 报出 76 小时的时长，播放器也没法 seek。
///
/// 策略同 C#：原始时间戳与上一帧差超过 ±500ms 就认为跳变了，
/// 重算偏移量，把当前帧拉回"上一帧推算出的目标时间"，之后继续按帧时长推进。
#[derive(Debug)]
pub struct TsFixer {
    offset: i64,
    last_original: Option<i64>,
    target: i64,
    /// 已经写出去的最大时间戳。流时间戳来回抖时偏移量会把若干帧压成同一个值，
    /// 必须保证严格递增，否则 muxer 会报 non monotonically increasing dts。
    last_out: i64,
    /// 判定为跳变并重算偏移的次数，给离线修复的报告用（录制侧不关心）
    jumps: u32,
}

impl TsFixer {
    pub fn new() -> Self {
        Self {
            offset: 0,
            last_original: None,
            target: 0,
            last_out: -1,
            jumps: 0,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// 本次会话里发现并修正的时间戳跳变次数
    pub fn jumps(&self) -> u32 {
        self.jumps
    }

    /// 返回"段内从 0 起算、单调递增、无明显跳变"的时间戳
    pub fn fix(&mut self, tag_type: u8, original: u32) -> u32 {
        // script tag 的时间戳恒为 0，也不参与状态推进
        if tag_type == TAG_SCRIPT {
            return 0;
        }
        let curr = original as i64;
        match self.last_original {
            None => {
                // 每段第一个音视频 tag 平移到 0
                self.offset = curr;
                self.last_original = Some(curr);
                self.target = 0;
                self.last_out = 0;
                0
            }
            Some(prev) => {
                let diff = curr - prev;
                if diff < -JUMP_THRESHOLD || diff > JUMP_THRESHOLD {
                    // 跳变：把当前帧接到 target 上
                    self.offset = curr - self.target;
                    self.jumps += 1;
                }
                self.last_original = Some(curr);
                let raw = (curr - self.offset).max(0);
                // 严格递增兜底：只在撞车时补 1ms，正常帧不受影响，不会造成漂移累积
                let out = if raw <= self.last_out {
                    self.last_out + 1
                } else {
                    raw
                };
                self.last_out = out;
                self.target = out
                    + if tag_type == TAG_VIDEO {
                        VIDEO_FRAME_MS
                    } else {
                        AUDIO_FRAME_MS
                    };
                out as u32
            }
        }
    }
}

impl Default for TsFixer {
    fn default() -> Self {
        Self::new()
    }
}
