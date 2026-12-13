//! 命令行参数解析。
//!
//! main.rs 以前是一长串 `args.iter().any(...)` / `position(...)`，既难读也难测；
//! 这里把「哪条命令 + 它的参数」解析成一个 `Command`，main 只负责执行。
//!
//! 保持原有行为：未知参数一律忽略（照旧开界面），`--minimized` 可以和任何命令共存。

use std::path::PathBuf;

pub const HELP: &str = "\
RS录播姬
  --minimized            启动后最小化到任务栏（录制核心照常在后台运行）
  --dump-settings        读取当前核心的录制设置并回写一遍（排错用，不开窗口）
  --dump-room <号>       读取/回写某个房间的设置（排错用）
  --api <地址>           配合 --dump-settings / --dump-room / --add-room 指定核心地址
  --import-config <文件> 把旧的 config.json 复制到 data 目录（先备份现有的），然后退出
  --probe-room <号>      不开界面，校验房间号是否有效
  --find-recording <号>  不开界面，按保存目录找这个房间该播的文件（可配 --dir <目录>）
  --add-room <号>        不开界面，走一遍「添加房间」请求
环境变量：BLR_CLI_PATH 指定录制核心 CLI 的路径（默认在程序同目录的 cli 文件夹里找）";

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// 正常开界面
    Run { minimized: bool },
    /// 打印用法后退出
    Help,
    /// 整份导入旧配置
    ImportConfig(PathBuf),
    /// 读一遍全局设置再回写
    DumpSettings { api: Option<String> },
    /// 读一个房间的设置再回写
    DumpRoom { room_id: i64, api: Option<String> },
    /// 校验房间号
    ProbeRoom(i64),
    /// 找正在录的文件
    FindRecording { room_id: i64, dir: Option<PathBuf> },
    /// 添加房间
    AddRoom { room_id: i64, api: Option<String> },
    /// 参数不合法：附带用法提示，调用方按退出码 2 处理
    Bad(&'static str),
}

/// 取 `--flag` 后面那个值
fn value_after(args: &[String], flag: &str) -> Option<String> {
    let i = args.iter().position(|a| a == flag)?;
    args.get(i + 1).cloned()
}

/// 取 `--flag` 后面的数字参数
fn number_after(args: &[String], flag: &str) -> Option<i64> {
    value_after(args, flag).and_then(|s| s.parse::<i64>().ok())
}

fn has(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

/// 按优先级解析；顺序和原来 main() 里的判断顺序一致
pub fn parse(args: &[String]) -> Command {
    if has(args, "-h") || has(args, "--help") {
        return Command::Help;
    }
    if has(args, "--import-config") {
        return match value_after(args, "--import-config") {
            Some(p) => Command::ImportConfig(PathBuf::from(p)),
            None => Command::Bad("用法：RS录播姬.exe --import-config <旧的 config.json>"),
        };
    }
    if has(args, "--dump-settings") {
        return Command::DumpSettings {
            api: value_after(args, "--api"),
        };
    }
    if has(args, "--probe-room") {
        return match number_after(args, "--probe-room") {
            Some(id) => Command::ProbeRoom(id),
            None => Command::Bad("用法：--probe-room <房间号>"),
        };
    }
    if has(args, "--find-recording") {
        return match number_after(args, "--find-recording") {
            Some(id) => Command::FindRecording {
                room_id: id,
                dir: value_after(args, "--dir").map(PathBuf::from),
            },
            None => Command::Bad("用法：--find-recording <房间号> [--dir <保存目录>]"),
        };
    }
    if has(args, "--dump-room") {
        return match number_after(args, "--dump-room") {
            Some(id) => Command::DumpRoom {
                room_id: id,
                api: value_after(args, "--api"),
            },
            None => Command::Bad("用法：--dump-room <房间号> [--api <地址>]"),
        };
    }
    if has(args, "--add-room") {
        return match number_after(args, "--add-room") {
            Some(id) => Command::AddRoom {
                room_id: id,
                api: value_after(args, "--api"),
            },
            None => Command::Bad("用法：--add-room <房间号> [--api <地址>]"),
        };
    }
    Command::Run {
        minimized: has(args, "--minimized"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn help_is_recognised_first() {
        assert_eq!(parse(&args(&["-h"])), Command::Help);
        assert_eq!(parse(&args(&["--help"])), Command::Help);
        // 和其它参数混在一起也先走帮助
        assert_eq!(parse(&args(&["--help", "--dump-settings"])), Command::Help);
    }

    #[test]
    fn no_args_means_run_windowed() {
        assert_eq!(parse(&args(&[])), Command::Run { minimized: false });
        assert_eq!(
            parse(&args(&["--minimized"])),
            Command::Run { minimized: true }
        );
        // 不认识的参数忽略，照旧开界面
        assert_eq!(
            parse(&args(&["--whatever"])),
            Command::Run { minimized: false }
        );
    }

    #[test]
    fn import_config_needs_a_path() {
        assert_eq!(
            parse(&args(&["--import-config", r"D:\old\config.json"])),
            Command::ImportConfig(PathBuf::from(r"D:\old\config.json"))
        );
        assert!(matches!(
            parse(&args(&["--import-config"])),
            Command::Bad(_)
        ));
    }

    #[test]
    fn room_commands_take_numbers_and_optional_api() {
        assert_eq!(
            parse(&args(&["--probe-room", "12345"])),
            Command::ProbeRoom(12345)
        );
        assert!(matches!(
            parse(&args(&["--probe-room", "abc"])),
            Command::Bad(_)
        ));
        assert!(matches!(parse(&args(&["--probe-room"])), Command::Bad(_)));

        assert_eq!(
            parse(&args(&["--dump-settings"])),
            Command::DumpSettings { api: None }
        );
        assert_eq!(
            parse(&args(&[
                "--dump-settings",
                "--api",
                "http://localhost:2356"
            ])),
            Command::DumpSettings {
                api: Some("http://localhost:2356".into())
            }
        );
        assert_eq!(
            parse(&args(&["--dump-room", "777", "--api", "http://x:1"])),
            Command::DumpRoom {
                room_id: 777,
                api: Some("http://x:1".into())
            }
        );
        assert_eq!(
            parse(&args(&["--add-room", "888"])),
            Command::AddRoom {
                room_id: 888,
                api: None
            }
        );
    }

    #[test]
    fn find_recording_accepts_dir() {
        assert_eq!(
            parse(&args(&["--find-recording", "42"])),
            Command::FindRecording {
                room_id: 42,
                dir: None
            }
        );
        assert_eq!(
            parse(&args(&["--find-recording", "42", "--dir", r"D:\录播姬"])),
            Command::FindRecording {
                room_id: 42,
                dir: Some(PathBuf::from(r"D:\录播姬"))
            }
        );
    }

    #[test]
    fn help_text_mentions_every_command() {
        // 防止加了命令忘了写进 --help
        for flag in [
            "--minimized",
            "--dump-settings",
            "--dump-room",
            "--api",
            "--import-config",
            "--probe-room",
            "--find-recording",
            "--add-room",
        ] {
            assert!(HELP.contains(flag), "帮助里缺 {flag}");
        }
    }
}
