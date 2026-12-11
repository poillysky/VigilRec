//! 文件监听热重载：watch `config.yml`，内容变更（Save）后触发回调去 reload。
//!
//! 设计（对齐 04§12.2）：
//! - 用 `notify` 监听配置文件所在目录（监听文件本身在某些编辑器「写临时文件再 rename」
//!   的方式下会失效，监听目录更稳）。
//! - 去抖：编辑器保存常连续触发多次事件，用 `debounce` 窗口合并。
//! - 回调只做「通知」，真正的解析/校验/替换由调用方在回调里跑 `ConfigStore::reload_from_file`，
//!   失败时自行保持旧快照。本模块不持有 ConfigStore，保持单一职责。

use notify::{
    Config as NotifyConfig, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// 去抖窗口（毫秒）：窗口内的连续事件合并为一次触发。
pub const DEBOUNCE_MS: u64 = 250;

/// 监听句柄：drop 时自动停止监听。
pub struct ConfigWatcher {
    _watcher: RecommendedWatcher,
}

impl ConfigWatcher {
    /// 监听 `config_path` 内容变更；命中即调用 `on_change`（带去抖）。
    ///
    /// `on_change` 在**独立后台线程**里执行，不阻塞 watcher 线程。回调应尽可能快，
    /// 重活（解析/校验/diff/广播）应投递到自己的运行时里做。
    pub fn spawn<F>(config_path: impl AsRef<Path>, on_change: F) -> notify::Result<Self>
    where
        F: Fn() + Send + 'static,
    {
        let config_path = config_path.as_ref().to_path_buf();
        let watch_dir = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let target_name = config_path.file_name().map(|n| n.to_os_string());

        let (tx, rx) = mpsc::channel::<()>();

        // 事件 → 去抖线程
        std::thread::Builder::new()
            .name("vigilrec-cfg-debounce".into())
            .spawn(move || {
                let window = Duration::from_millis(DEBOUNCE_MS);
                let mut last: Option<Instant> = None;
                loop {
                    match rx.recv_timeout(window) {
                        Ok(()) => {
                            // 收到事件：刷新时间戳，等窗口静默
                            last = Some(crate::clock::mono());
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if let Some(t) = last.take() {
                                if t.elapsed() >= window {
                                    on_change();
                                } else {
                                    last = Some(t);
                                }
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .map_err(|e| notify::Error::generic(&format!("spawn debounce thread: {e}")))?;

        let target_name_for_cb = target_name.clone();
        let mut watcher = RecommendedWatcher::new(
            move |res: notify::Result<Event>| {
                if let Ok(ev) = res {
                    if !is_relevant(&ev, target_name_for_cb.as_deref()) {
                        return;
                    }
                    let _ = tx.send(());
                }
            },
            NotifyConfig::default(),
        )?;

        watcher.watch(&watch_dir, RecursiveMode::NonRecursive)?;

        Ok(Self { _watcher: watcher })
    }
}

/// 判断事件是否与目标配置文件相关：写/创建/改名，且（若已知文件名）路径命中目标。
fn is_relevant(ev: &Event, target_name: Option<&std::ffi::OsStr>) -> bool {
    let kind_hit = matches!(
        ev.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Any
    );
    if !kind_hit {
        return false;
    }
    match target_name {
        None => true,
        Some(name) => ev.paths.iter().any(|p| p.file_name() == Some(name)),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn is_relevant_filters_by_name_and_kind() {
        use notify::event::ModifyKind;
        let ev = Event::new(EventKind::Modify(ModifyKind::Any))
            .add_path(PathBuf::from("/tmp/dir/config.yml"));
        assert!(is_relevant(&ev, Some(std::ffi::OsStr::new("config.yml"))));
        // 别的文件名不触发
        assert!(!is_relevant(&ev, Some(std::ffi::OsStr::new("other.yml"))));
        // 未知文件名（None）都触发
        assert!(is_relevant(&ev, None));
    }

    #[test]
    fn watcher_fires_on_write() {
        let dir = std::env::temp_dir().join("vigilrec_watch_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.yml");
        std::fs::write(&p, "rpc:\n  bind: :1\n").unwrap();

        let counter = Arc::new(AtomicUsize::new(0));
        let c2 = counter.clone();
        let _w = ConfigWatcher::spawn(&p, move || {
            c2.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();

        // 给 watcher 一点就绪时间，然后改文件
        std::thread::sleep(Duration::from_millis(150));
        std::fs::write(&p, "rpc:\n  bind: :2\n").unwrap();

        // 等去抖窗口 + 余量
        std::thread::sleep(Duration::from_millis(DEBOUNCE_MS + 600));
        assert!(
            counter.load(Ordering::SeqCst) >= 1,
            "文件写入应触发一次热重载回调"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
