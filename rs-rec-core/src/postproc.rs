//! 录制后处理钩子。
//!
//! **和 C# 的 `userScript` 不是一回事**：C# 那边内置 Jint（JS 引擎），脚本可在
//! `recorderEvents.onFetchStreamUrl` / `onDanmaku` / `onDanmakuHandshake` 等处回调改行为。
//! Rust 核心不内置 JS 运行时（离线也装不到可用的引擎 crate），所以这里走**外部命令**：
//! 每段录完、或整轮录制结束时，把文件信息通过占位符拼进命令行，交给系统去跑。
//!
//! 配置：`global.postProcessCommand`（空 = 关闭）。可用占位符：
//! `{file}` 绝对路径、`{filename}` 文件名、`{dir}` 目录、`{roomId}`、`{name}`、`{title}`、
//! `{duration}` 秒、`{size}` 字节、`{event}` = `segment` / `session`。
//!
//! 命令同样走独立线程 + 队列，绝不阻塞录制主循环。

use std::path::PathBuf;
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;

/// 一次后处理要用的全部信息
#[derive(Clone)]
pub struct JobInfo {
    pub file: PathBuf,
    pub room_id: i64,
    pub name: String,
    pub title: String,
    pub duration: f64,
    pub size: u64,
    /// `segment` 或 `session`
    pub event: &'static str,
}

struct Job {
    cmd: String,
    info: JobInfo,
}

pub struct PostProc {
    tx: Option<Sender<Job>>,
    template: String,
}

impl Clone for PostProc {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            template: self.template.clone(),
        }
    }
}

fn expand(template: &str, info: &JobInfo) -> String {
    let file = info.file.to_string_lossy().to_string();
    let filename = info
        .file
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let dir = info
        .file
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    template
        .replace("{file}", &file)
        .replace("{filename}", &filename)
        .replace("{dir}", &dir)
        .replace("{roomId}", &info.room_id.to_string())
        .replace("{name}", &info.name)
        .replace("{title}", &info.title)
        .replace("{duration}", &format!("{:.3}", info.duration))
        .replace("{size}", &info.size.to_string())
        .replace("{event}", info.event)
}

impl PostProc {
    pub fn new(template: &str, log: Arc<dyn Fn(String) + Send + Sync>) -> Self {
        let template = template.trim().to_string();
        if template.is_empty() {
            return Self { tx: None, template };
        }
        let (tx, rx) = channel::<Job>();
        let spawned = std::thread::Builder::new()
            .name("postproc".to_string())
            .spawn(move || {
                for job in rx {
                    run_one(&job, &log);
                }
            })
            .is_ok();
        Self {
            tx: if spawned { Some(tx) } else { None },
            template,
        }
    }

    pub fn enabled(&self) -> bool {
        self.tx.is_some()
    }

    pub fn cmd_preview(&self) -> &str {
        &self.template
    }

    /// 投递一条后处理任务（不等待执行结果）
    pub fn fire(&self, info: JobInfo) {
        let Some(tx) = &self.tx else { return };
        let cmd = expand(&self.template, &info);
        let _ = tx.send(Job { cmd, info });
    }
}

fn run_one(job: &Job, log: &Arc<dyn Fn(String) + Send + Sync>) {
    let started = std::time::Instant::now();

    #[cfg(windows)]
    let out = {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW：别每段弹一个黑框
        std::process::Command::new("cmd")
            .arg("/C")
            .arg(&job.cmd)
            .creation_flags(0x0800_0000)
            .output()
    };
    #[cfg(not(windows))]
    let out = {
        std::process::Command::new("sh")
            .arg("-c")
            .arg(&job.cmd)
            .output()
    };

    match out {
        Ok(o) if o.status.success() => log(format!(
            "后处理完成（{}，{:.2}s）：{}",
            job.info.event,
            started.elapsed().as_secs_f64(),
            job.cmd
        )),
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr);
            let tail: String = err
                .chars()
                .rev()
                .take(300)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            log(format!(
                "后处理退出码 {}（{}）：{} | stderr: {}",
                o.status.code().unwrap_or(-1),
                job.info.event,
                job.cmd,
                tail.trim()
            ));
        }
        Err(e) => log(format!(
            "后处理启不来（{}）：{} | {}",
            job.info.event, job.cmd, e
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_placeholders() {
        let info = JobInfo {
            file: PathBuf::from("D:/rec/a-1/x.flv"),
            room_id: 1,
            name: "主播".into(),
            title: "标题".into(),
            duration: 12.5,
            size: 1024,
            event: "segment",
        };
        let cmd = expand(
            "ffmpeg -i {file} {dir}/{filename}.mp3 # {roomId} {event} {duration}",
            &info,
        );
        assert!(cmd.contains("D:/rec/a-1/x.flv"));
        assert!(cmd.contains("D:/rec/a-1"));
        assert!(cmd.contains("# 1 segment 12.500"));
    }

    #[test]
    fn empty_template_disables() {
        let p = PostProc::new("   ", Arc::new(|_m: String| {}));
        assert!(!p.enabled());
    }
}
