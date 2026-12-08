//! 事件流水与通知的本地落盘（`data/events.jsonl` / `data/notifications.json`）。
//!
//! # 为什么分成两份文件
//!
//! 事件流水是**只增日志**，量级大、更新频繁，按行追加；通知带已读态，量级小
//! （≤ `NOTIFY_KEEP`）、只在「新通知 / 标已读 / 清空」时变化，整体原子重写更简单。
//! 混成一份文件会让「标记已读」重写整份事件日志。
//!
//! # 失败策略
//!
//! 落盘失败**不影响内存状态**：录制线程不能因为磁盘写不进去就停下来。所有 IO
//! 错误由调用方记 warn 后继续；下次成功写入自然恢复。

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use crate::events::{BusEvent, Notification, EVENT_BUFFER_CAP, NOTIFY_KEEP};

/// 事件流水文件名（JSON Lines，一行一条 `BusEvent`）。
pub const EVENTS_FILE: &str = "events.jsonl";
/// 通知文件名（一条 JSON 数组，含已读态）。
pub const NOTIFICATIONS_FILE: &str = "notifications.json";

const EVENTS_TMP: &str = "events.jsonl.tmp";
const NOTIFICATIONS_TMP: &str = "notifications.json.tmp";

/// 事件/通知落盘句柄。
#[derive(Debug)]
pub struct EventStore {
    dir: PathBuf,
    events: File,
    /// 自上次重写后追加的条数——到 `EVENT_BUFFER_CAP` 就整体重写，控制文件大小。
    appended: usize,
}

impl EventStore {
    /// 打开（目录不存在则创建，文件不存在则建空文件）。
    pub fn open(dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let events = Self::open_append(&dir.join(EVENTS_FILE))?;
        Ok(Self {
            dir: dir.to_path_buf(),
            events,
            appended: 0,
        })
    }

    fn open_append(path: &Path) -> io::Result<File> {
        OpenOptions::new().create(true).append(true).open(path)
    }

    /// 读取事件历史，只保留最后 `capacity` 条；坏行跳过（进程崩溃可能留下半行）。
    pub fn load_events(&self, capacity: usize) -> VecDeque<BusEvent> {
        let path = self.dir.join(EVENTS_FILE);
        let Ok(file) = File::open(&path) else {
            return VecDeque::new();
        };
        let mut out = VecDeque::new();
        for line in BufReader::new(file).lines() {
            let Ok(line) = line else {
                break;
            };
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<BusEvent>(&line) {
                Ok(ev) => {
                    if out.len() >= capacity {
                        out.pop_front();
                    }
                    out.push_back(ev);
                }
                Err(e) => tracing::warn!("事件日志行解析失败（已跳过）：{e}"),
            }
        }
        out
    }

    /// 读取通知（含已读态），最多保留 `NOTIFY_KEEP` 条。
    pub fn load_notifications(&self) -> VecDeque<Notification> {
        let path = self.dir.join(NOTIFICATIONS_FILE);
        let Ok(raw) = fs::read_to_string(&path) else {
            return VecDeque::new();
        };
        if raw.trim().is_empty() {
            return VecDeque::new();
        }
        match serde_json::from_str::<Vec<Notification>>(&raw) {
            Ok(mut list) => {
                if list.len() > NOTIFY_KEEP {
                    list.drain(..list.len() - NOTIFY_KEEP);
                }
                list.into_iter().collect()
            }
            Err(e) => {
                tracing::warn!("通知落盘解析失败（已忽略）：{e}");
                VecDeque::new()
            }
        }
    }

    /// 追加一条事件；累计追加满一个缓冲容量后整体重写，避免文件无限增长。
    pub fn append_event(&mut self, ev: &BusEvent, buffer: &VecDeque<BusEvent>) -> io::Result<()> {
        serde_json::to_writer(&mut self.events, ev)?;
        self.events.write_all(b"\n")?;
        self.appended += 1;
        if self.appended >= EVENT_BUFFER_CAP {
            self.rewrite_events(buffer)?;
        }
        Ok(())
    }

    /// 用当前缓冲整体重写事件文件（临时文件 + rename，避免读到半份日志）。
    pub fn rewrite_events(&mut self, buffer: &VecDeque<BusEvent>) -> io::Result<()> {
        let tmp = self.dir.join(EVENTS_TMP);
        {
            let mut f = File::create(&tmp)?;
            for ev in buffer {
                serde_json::to_writer(&mut f, ev)?;
                f.write_all(b"\n")?;
            }
            f.flush()?;
        }
        fs::rename(&tmp, self.dir.join(EVENTS_FILE))?;
        self.events = Self::open_append(&self.dir.join(EVENTS_FILE))?;
        self.appended = 0;
        Ok(())
    }

    /// 清空事件文件（`POST /api/events/clear`）。
    pub fn truncate_events(&mut self) -> io::Result<()> {
        let path = self.dir.join(EVENTS_FILE);
        {
            let _ = OpenOptions::new()
                .write(true)
                .truncate(true)
                .create(true)
                .open(&path)?;
        }
        self.events = Self::open_append(&path)?;
        self.appended = 0;
        Ok(())
    }

    /// 整体重写通知（≤ `NOTIFY_KEEP` 条，只在变更时调用）。
    pub fn save_notifications(&self, list: &VecDeque<Notification>) -> io::Result<()> {
        let tmp = self.dir.join(NOTIFICATIONS_TMP);
        {
            let mut f = File::create(&tmp)?;
            serde_json::to_writer(&mut f, list)?;
            f.write_all(b"\n")?;
            f.flush()?;
        }
        fs::rename(&tmp, self.dir.join(NOTIFICATIONS_FILE))
    }
}
