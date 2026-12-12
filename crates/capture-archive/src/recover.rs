//! 崩溃恢复（`docs/3-专题/18-分片落盘与转移.md` §6）。
//!
//! # 为什么必须在开录之前跑完
//!
//! 恢复会改写/搬动 staging 里的文件。如果先开录再恢复，新会话正在往同一个
//! 日期目录里追加字节，而恢复那边正按「截断尾部 → 读索引 → 算有效片数」处理
//! 同一个文件——两边同时动一个文件，截断会把刚写进去的字节砍掉。所以调用顺序
//! 是死的：`recover()` 返回之后才允许 `RoomActor` 进 `Probing`。
//!
//! # 恢复不猜产物
//!
//! 这里只做「能确定的事」：文件在不在、多长、索引里哪几片还完整、某个 session
//! 记录对应的文件是否消失。archive 反查对账依赖命名策略，放到收尾流程做——
//! 在启动阶段用命名规则反推「这个成品是哪个会话的」，一旦命名策略变过就会
//! 张冠李戴，把 A 房间的记录挂到 B 房间的文件上。
//!
//! # FLV 不做 box 截断
//!
//! mp4 有 box 结构，尾部半截 box 会让解复用器读空洞，必须 `trim_incomplete_tail`。
//! FLV 是 tag 流，没有容器级长度字段，尾部半截 tag 由读取方按 tag 头长度自然
//! 跳过——对它做「box 截断」等于把整个文件当垃圾砍掉。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use vigilrec_media::boxed::trim_incomplete_tail;
use vigilrec_media::flv::FLV_HEADER_SIZE;

use crate::finalize::move_to_damaged;
use vigilrec_capture_core::writer::{count_intact, read_index, FragmentMeta};

/// 扫描 staging 时的最大目录深度（platform / room / date 三层）。
pub const STAGING_DEPTH: usize = 3;

/// 媒体扩展名白名单（staging 产物全集：成品容器 + 裸流音视频）。
///
/// 直接从 `vigilrec_config::media_ext::MEDIA_ARTIFACTS` 派生，是「项目产出媒体
/// 后缀」的唯一真相源。历史上这里手写 `mp4,flv,h264,ogg` 漏了 `ts`，导致 HLS
/// 源产出的 `.ts` 在恢复扫描时被当垃圾无视。
pub const MEDIA_EXTENSIONS: &[&str] = vigilrec_config::media_ext::MEDIA_ARTIFACTS;

/// 索引文件扩展名。
pub const INDEX_EXTENSION: &str = "idx";

/// 会话状态（与状态库里的枚举同构，这里只带恢复需要区分的几态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// 已建会话记录但还没开始写。
    Starting,
    /// 正在写（进程被杀时最可能停在这个态）。
    Recording,
    /// 上次恢复已经标过中断。
    Interrupted,
    /// 已收尾归档。
    Finalized,
    /// 已判失败。
    Failed,
}

impl SessionState {
    /// 字符串形态（落库/日志用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Recording => "recording",
            Self::Interrupted => "interrupted",
            Self::Finalized => "finalized",
            Self::Failed => "failed",
        }
    }

    /// 是否需要恢复去处理（已收尾/已失败的不再动）。
    pub fn needs_attention(self) -> bool {
        matches!(self, Self::Starting | Self::Recording | Self::Interrupted)
    }
}

/// 状态库里的一条会话记录（恢复只需这几个字段）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownSession {
    /// 会话 id。
    pub session_id: u64,
    /// 媒体绝对路径。
    pub media_path: PathBuf,
    /// 索引绝对路径。
    pub index_path: PathBuf,
    /// 房间标识（`platform/host`），进 `damaged/` 时作前缀。
    pub room: String,
    /// 当前状态。
    pub state: SessionState,
}

/// staging 里扫到的一个媒体文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedFile {
    /// 绝对路径。
    pub path: PathBuf,
    /// 平台目录名。
    pub platform: String,
    /// 房间目录名。
    pub host: String,
    /// 日期目录名（`YYYYMMDD`）。
    pub date: String,
    /// 字节数（截断后）。
    pub bytes: u64,
    /// 索引里仍然完整的分片数。
    pub fragments: usize,
    /// 截掉的字节数（FLV 恒为 0）。
    pub trimmed_bytes: u64,
    /// 索引是否缺失。
    pub index_missing: bool,
    /// 尾部是否被截断过。
    pub truncated: bool,
}

impl StagedFile {
    /// 空文件（截断后 0 字节）——没有任何内容可归档。
    pub fn is_empty(&self) -> bool {
        self.bytes == 0
    }

    /// `platform/host` 形态的房间标识。
    pub fn room(&self) -> String {
        format!("{}/{}", self.platform, self.host)
    }
}

/// 恢复动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryAction {
    /// 有会话记录、文件还在 → 更新字节数/片数；原 `Recording` 的顺带改成
    /// `Interrupted`（调用方据此再走收尾归档）。
    Updated {
        /// 会话 id。
        session_id: u64,
        /// 字节数。
        bytes: u64,
        /// 有效分片数。
        fragments: usize,
        /// 是否要把状态改成 `Interrupted`。
        mark_interrupted: bool,
    },
    /// 没有会话记录 → 孤儿，移进 `damaged/`。
    Orphaned {
        /// 原路径。
        from: PathBuf,
        /// 新路径。
        to: PathBuf,
    },
    /// 会话记录在、文件消失 → 判 `Failed`。
    Missing {
        /// 会话 id。
        session_id: u64,
        /// 期望路径。
        path: PathBuf,
    },
    /// 文件存在但 0 字节 → 无可归档内容，移进 `damaged/` 留证。
    Empty {
        /// 原路径。
        from: PathBuf,
        /// 新路径。
        to: PathBuf,
    },
}

/// 恢复报告。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RecoveryReport {
    /// 扫到的媒体文件。
    pub scanned: usize,
    /// 截断过尾部的文件数。
    pub truncated: usize,
    /// 截掉的总字节数。
    pub trimmed_bytes: u64,
    /// 更新的会话数。
    pub updated: usize,
    /// 判中断的会话数。
    pub interrupted: usize,
    /// 孤儿数。
    pub orphans: usize,
    /// 文件消失的会话数。
    pub missing: usize,
    /// 空文件数。
    pub empty: usize,
    /// 搬动失败（记下来继续处理其它文件，不让一个坏文件阻断整个恢复）。
    pub errors: Vec<String>,
}

impl RecoveryReport {
    /// 是否需要人工看一眼。
    pub fn has_problems(&self) -> bool {
        !self.errors.is_empty() || self.orphans > 0 || self.missing > 0 || self.empty > 0
    }
}

/// 扫 staging（`platform/room/date` 三层）里的媒体文件。
///
/// 跳过 `.` 开头的目录与文件（`.direct` 分块目录、`.DS_Store`）；只收
/// [`MEDIA_EXTENSIONS`] 里的后缀；日期目录下允许平铺多个文件。
pub fn scan_staging(staging: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let level1 = match std::fs::read_dir(staging) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e),
    };
    for platform in level1.flatten() {
        if !is_plain_dir(&platform) {
            continue;
        }
        for host in std::fs::read_dir(platform.path())?.flatten() {
            if !is_plain_dir(&host) {
                continue;
            }
            for date in std::fs::read_dir(host.path())?.flatten() {
                if !is_plain_dir(&date) {
                    continue;
                }
                for f in std::fs::read_dir(date.path())?.flatten() {
                    if !is_plain_file(&f) || !is_media(&f.path()) {
                        continue;
                    }
                    out.push(f.path());
                }
            }
        }
    }
    out.sort();
    Ok(out)
}

fn is_plain_dir(e: &std::fs::DirEntry) -> bool {
    !e.file_name().to_string_lossy().starts_with('.')
        && e.file_type().map(|t| t.is_dir()).unwrap_or(false)
}

fn is_plain_file(e: &std::fs::DirEntry) -> bool {
    !e.file_name().to_string_lossy().starts_with('.')
        && e.file_type().map(|t| t.is_file()).unwrap_or(false)
}

/// 是否媒体文件（按扩展名，大小写不敏感）。
pub fn is_media(path: &Path) -> bool {
    path.extension()
        .map(|e| {
            let s = e.to_string_lossy().to_ascii_lowercase();
            MEDIA_EXTENSIONS.contains(&s.as_str())
        })
        .unwrap_or(false)
}

/// 是否 mp4（决定要不要做 box 截断）。
pub fn is_mp4(path: &Path) -> bool {
    path.extension()
        .map(|e| e.eq_ignore_ascii_case("mp4"))
        .unwrap_or(false)
}

/// 由媒体路径推出同目录的索引路径（`<stem>.idx`）。
pub fn index_path_for(media: &Path) -> PathBuf {
    vigilrec_config::paths::index_path(media)
}

/// 检查单个文件：截断（仅 mp4）→ 读索引 → 数有效片。
///
/// **截断是就地改写**，所以调用方必须确保此刻没有别人在写这个文件
/// （即恢复跑在任何房间开录之前）。
pub fn inspect_file(path: &Path) -> std::io::Result<StagedFile> {
    let (platform, host, date) = split_room_path(path);
    let idx = index_path_for(path);
    let index_missing = !idx.exists();
    let meta: Vec<FragmentMeta> = if index_missing {
        Vec::new()
    } else {
        read_index(&idx).unwrap_or_default()
    };

    let mut bytes = std::fs::metadata(path)?.len();
    let mut trimmed_bytes = 0u64;
    let mut truncated = false;

    if is_mp4(path) {
        let mut buf = std::fs::read(path)?;
        // 先记原始长度：`trim_incomplete_tail` 会就地 truncate，之后再读 buf.len()
        // 拿到的已经是截断后的值，差值恒为 0。
        let original = buf.len() as u64;
        let check = trim_incomplete_tail(&mut buf);
        if check.needs_trim() {
            let new_len = check.valid_len as u64;
            trimmed_bytes = original.saturating_sub(new_len);
            truncated = true;
            std::fs::write(path, &buf)?;
            bytes = new_len;
        }
    } else {
        // FLV 不截断，但至少要够一个文件头，否则是残骸
        if bytes > 0 && bytes < FLV_HEADER_SIZE as u64 {
            truncated = true;
            trimmed_bytes = bytes;
        }
    }

    let fragments = count_intact(&meta, bytes);

    Ok(StagedFile {
        path: path.to_path_buf(),
        platform,
        host,
        date,
        bytes,
        fragments,
        trimmed_bytes,
        index_missing,
        truncated,
    })
}

/// 从媒体路径取 `(platform, host, date)`：路径形态固定为
/// `<staging>/<platform>/<host>/<date>/<file>`，所以从文件所在目录往上数三层。
fn split_room_path(path: &Path) -> (String, String, String) {
    let mut names: Vec<String> = Vec::with_capacity(3);
    let mut cur = path.parent();
    while let Some(dir) = cur {
        match dir.file_name() {
            Some(name) => names.push(name.to_string_lossy().into_owned()),
            None => break,
        }
        if names.len() == 3 {
            break;
        }
        cur = dir.parent();
    }
    // names 收集顺序是「由内向外」= [date, host, platform]；reverse 后变成
    // [platform, host, date]，所以 pop 要从尾部取：先 date，最后 platform。
    names.reverse();
    let date = names.pop().unwrap_or_default();
    let host = names.pop().unwrap_or_default();
    let platform = names.pop().unwrap_or_default();
    (platform, host, date)
}

/// 恢复主流程：扫 → 检查 → 对账 → 搬孤儿。
///
/// `known` 是状态库里的全部会话记录；`damaged` 是异常文件目录。返回
/// `(动作列表, 报告)`，**动作由调用方落库**（本函数只碰文件系统，不写 DB——
/// 文件先动、记录后写，这个顺序与收尾归档一致）。
pub fn recover(
    staging: &Path,
    damaged: &Path,
    known: &[KnownSession],
) -> std::io::Result<(Vec<RecoveryAction>, RecoveryReport)> {
    let mut report = RecoveryReport::default();
    let mut actions = Vec::new();

    let by_path: HashMap<PathBuf, &KnownSession> = known
        .iter()
        .map(|k| (normalize(&k.media_path), k))
        .collect();

    let files = scan_staging(staging)?;
    report.scanned = files.len();

    let mut seen: HashSet<PathBuf> = HashSet::new();

    for path in files {
        let key = normalize(&path);
        seen.insert(key.clone());
        let inspected = match inspect_file(&path) {
            Ok(f) => f,
            Err(e) => {
                report.errors.push(format!("{}: {e}", path.display()));
                continue;
            }
        };
        if inspected.truncated {
            report.truncated += 1;
            report.trimmed_bytes += inspected.trimmed_bytes;
        }

        match by_path.get(&key) {
            Some(sess) => {
                if inspected.is_empty() {
                    report.empty += 1;
                    match move_to_damaged(damaged, &sess.room, &path) {
                        Ok(to) => actions.push(RecoveryAction::Empty { from: path, to }),
                        Err(e) => report.errors.push(format!("{}: {e}", path.display())),
                    }
                    continue;
                }
                let mark_interrupted =
                    matches!(sess.state, SessionState::Starting | SessionState::Recording);
                if mark_interrupted {
                    report.interrupted += 1;
                }
                report.updated += 1;
                actions.push(RecoveryAction::Updated {
                    session_id: sess.session_id,
                    bytes: inspected.bytes,
                    fragments: inspected.fragments,
                    mark_interrupted,
                });
            }
            None => {
                report.orphans += 1;
                match move_to_damaged(damaged, &inspected.room(), &path) {
                    Ok(to) => actions.push(RecoveryAction::Orphaned { from: path, to }),
                    Err(e) => report.errors.push(format!("{}: {e}", path.display())),
                }
            }
        }
    }

    // 会话记录在、文件不见了 → Failed
    for sess in known {
        if !sess.state.needs_attention() {
            continue;
        }
        let key = normalize(&sess.media_path);
        if !seen.contains(&key) {
            report.missing += 1;
            actions.push(RecoveryAction::Missing {
                session_id: sess.session_id,
                path: sess.media_path.clone(),
            });
        }
    }

    Ok((actions, report))
}

/// 把路径归一成「可比较」的形态：能 canonicalize 就 canonicalize，否则原样。
///
/// staging 里既有相对也有绝对来源（配置写 `./media` 还是 `/data/media`），
/// 直接按字符串比对会漏掉「同一个文件两种写法」，进而把活跃会话的文件当孤儿
/// 搬进 `damaged/`——那是最坏的一种恢复事故。
pub fn normalize(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// 恢复后清掉 staging 里的空目录（自底向上，保留 staging 根本身）。
///
/// 不能直接调 `prune_empty_dirs(staging, staging)`：那个函数 `start == stop_at`
/// 时循环立刻 break（它假设自己从某个深层目录往上爬）。这里从每个叶子目录
/// 逐级向上删，删到 staging 根就停。
pub fn prune_staging(staging: &Path) -> std::io::Result<usize> {
    let mut removed = 0usize;
    let mut dirs: Vec<PathBuf> = Vec::new();
    collect_dirs(staging, &mut dirs)?;
    // 深的先删
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for dir in dirs {
        if dir == staging {
            continue;
        }
        let _ = remove_junk_in(&dir);
        if std::fs::remove_dir(&dir).is_ok() {
            removed += 1;
        }
    }
    let _ = remove_junk_in(staging);
    Ok(removed)
}

fn collect_dirs(root: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let rd = match std::fs::read_dir(root) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for e in rd.flatten() {
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            let p = e.path();
            out.push(p.clone());
            collect_dirs(&p, out)?;
        }
    }
    Ok(())
}

/// 删掉目录里的系统垃圾文件（否则 macOS 上目录永远「非空」删不掉）。
fn remove_junk_in(dir: &Path) -> std::io::Result<()> {
    const JUNK: [&str; 3] = [".DS_Store", "Thumbs.db", "desktop.ini"];
    for name in JUNK {
        let p = dir.join(name);
        if p.exists() {
            let _ = std::fs::remove_file(p);
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn touch(path: &Path, bytes: &[u8]) {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
    }

    fn mp4_box(kind: &[u8; 4], body: usize) -> Vec<u8> {
        let size = 8 + body;
        let mut v = Vec::new();
        v.extend_from_slice(&(size as u32).to_be_bytes());
        v.extend_from_slice(kind);
        v.extend(std::iter::repeat_n(0u8, body));
        v
    }

    #[test]
    fn scans_three_levels_and_ignores_junk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("staging");
        touch(&root.join("douyin/room1/20261204/a.mp4"), b"x");
        touch(&root.join("douyin/room1/20261204/a.idx"), b"");
        touch(&root.join("douyin/room1/20261204/b.flv"), b"x");
        touch(&root.join("douyin/room1/20261204/.DS_Store"), b"junk");
        touch(&root.join("douyin/room1/20261204/notes.txt"), b"junk");
        // `.direct` 分块目录里的 .part 不该被当成媒体
        touch(
            &root.join("douyin/room1/20261204/.direct/00000000.part"),
            b"x",
        );
        let files = scan_staging(&root).unwrap();
        assert_eq!(files.len(), 2);
        assert!(files.iter().any(|p| p.ends_with("a.mp4")));
        assert!(files.iter().any(|p| p.ends_with("b.flv")));
    }

    #[test]
    fn missing_staging_root_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(scan_staging(&dir.path().join("nope")).unwrap().is_empty());
    }

    #[test]
    fn media_detection_is_case_insensitive() {
        assert!(is_media(Path::new("a.MP4")));
        assert!(is_media(Path::new("a.Flv")));
        // ts 是容器产物（sources::Container::Ts / ContainerKind::as_str），恢复扫描
        // 必须认它——历史上这里被漏掉，.ts 孤儿被当垃圾无视。
        assert!(is_media(Path::new("a.ts")));
        assert!(is_media(Path::new("a.H264")));
        assert!(is_media(Path::new("a.OGG")));
        assert!(!is_media(Path::new("a.txt")));
        assert!(!is_media(Path::new("a")));
    }

    #[test]
    fn mp4_tail_is_trimmed_and_counted() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("staging/douyin/room/20261204/x.mp4");
        let mut data = mp4_box(b"ftyp", 8);
        data.extend(mp4_box(b"moov", 16));
        data.extend(mp4_box(b"moof", 4));
        data.extend_from_slice(&[0, 0, 0, 40, b'm', b'd']); // 半截 mdat
        touch(&p, &data);
        let f = inspect_file(&p).unwrap();
        assert!(f.truncated);
        assert!(f.trimmed_bytes > 0);
        assert_eq!(f.bytes, std::fs::metadata(&p).unwrap().len());
        assert_eq!(f.platform, "douyin");
        assert_eq!(f.host, "room");
        assert_eq!(f.date, "20261204");
    }

    #[test]
    fn flv_is_never_box_trimmed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("staging/x/room/20261204/x.flv");
        let mut data = b"FLV\x01\x05\x00\x00\x00\x09".to_vec();
        data.extend_from_slice(&[0u8; 20]);
        touch(&p, &data);
        let f = inspect_file(&p).unwrap();
        assert!(!f.truncated);
        assert_eq!(f.trimmed_bytes, 0);
        assert_eq!(f.bytes, data.len() as u64);
    }

    #[test]
    fn fragments_only_count_intact_index_rows() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("staging/x/room/20261204/x.mp4");
        let data = mp4_box(b"ftyp", 8);
        touch(&p, &data);
        let idx = index_path_for(&p);
        let len = data.len() as u64;
        let rows = [
            FragmentMeta {
                seq: 1,
                offset: 0,
                len,
                base_time: None,
                tfdt_patched: false,
                timeline_start_ms: None,
            },
            FragmentMeta {
                seq: 2,
                offset: len,
                len: 100, // 超出媒体长度 → 不算
                base_time: None,
                tfdt_patched: false,
                timeline_start_ms: None,
            },
        ];
        let text: String = rows
            .iter()
            .map(|r| format!("{}\n", serde_json::to_string(r).unwrap()))
            .collect();
        touch(&idx, text.as_bytes());
        let f = inspect_file(&p).unwrap();
        assert_eq!(f.fragments, 1);
        assert!(!f.index_missing);
    }

    #[test]
    fn missing_index_is_reported_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("staging/x/room/20261204/x.flv");
        touch(&p, b"FLV\x01\x05\x00\x00\x00\x09");
        let f = inspect_file(&p).unwrap();
        assert!(f.index_missing);
        assert_eq!(f.fragments, 0);
    }

    #[test]
    fn known_session_gets_updated_and_marked_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let p = staging.join("douyin/room/20261204/x.flv");
        touch(&p, b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00");
        let known = vec![KnownSession {
            session_id: 7,
            media_path: p.clone(),
            index_path: index_path_for(&p),
            room: "douyin/room".into(),
            state: SessionState::Recording,
        }];
        let (actions, report) = recover(&staging, &dir.path().join("damaged"), &known).unwrap();
        assert_eq!(report.updated, 1);
        assert_eq!(report.interrupted, 1);
        assert!(matches!(
            actions[0],
            RecoveryAction::Updated {
                session_id: 7,
                mark_interrupted: true,
                ..
            }
        ));
        assert!(p.exists(), "有记录的会话文件不能被搬走");
    }

    #[test]
    fn already_finalized_session_is_not_marked() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let p = staging.join("x/room/20261204/x.flv");
        touch(&p, b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00");
        let known = vec![KnownSession {
            session_id: 9,
            media_path: p.clone(),
            index_path: index_path_for(&p),
            room: "x/room".into(),
            state: SessionState::Interrupted,
        }];
        let (actions, report) = recover(&staging, &dir.path().join("damaged"), &known).unwrap();
        assert_eq!(report.interrupted, 0);
        assert!(matches!(
            actions[0],
            RecoveryAction::Updated {
                mark_interrupted: false,
                ..
            }
        ));
    }

    #[test]
    fn unregistered_file_becomes_orphan_in_damaged() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let damaged = dir.path().join("damaged");
        let p = staging.join("x/room/20261204/ghost.flv");
        touch(&p, b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00");
        let (actions, report) = recover(&staging, &damaged, &[]).unwrap();
        assert_eq!(report.orphans, 1);
        match &actions[0] {
            RecoveryAction::Orphaned { from, to } => {
                assert_eq!(from, &p);
                assert!(to.exists());
                assert!(to
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("x_room-"));
            }
            other => panic!("期望 Orphaned，得到 {other:?}"),
        }
        assert!(!p.exists());
    }

    #[test]
    fn zero_byte_file_goes_to_damaged_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let p = staging.join("x/room/20261204/zero.flv");
        touch(&p, b"");
        let known = vec![KnownSession {
            session_id: 1,
            media_path: p.clone(),
            index_path: index_path_for(&p),
            room: "x/room".into(),
            state: SessionState::Recording,
        }];
        let (actions, report) = recover(&staging, &dir.path().join("damaged"), &known).unwrap();
        assert_eq!(report.empty, 1);
        assert!(matches!(actions[0], RecoveryAction::Empty { .. }));
    }

    #[test]
    fn vanished_file_marks_session_missing() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        std::fs::create_dir_all(&staging).unwrap();
        let known = vec![KnownSession {
            session_id: 42,
            media_path: staging.join("x/room/20261204/gone.flv"),
            index_path: staging.join("x/room/20261204/gone.idx"),
            room: "x/room".into(),
            state: SessionState::Recording,
        }];
        let (actions, report) = recover(&staging, &dir.path().join("damaged"), &known).unwrap();
        assert_eq!(report.missing, 1);
        assert!(matches!(
            actions[0],
            RecoveryAction::Missing { session_id: 42, .. }
        ));
    }

    #[test]
    fn report_flags_problems() {
        let mut r = RecoveryReport::default();
        assert!(!r.has_problems());
        r.orphans = 1;
        assert!(r.has_problems());
    }

    #[test]
    fn session_state_predicates() {
        assert!(SessionState::Recording.needs_attention());
        assert!(SessionState::Interrupted.needs_attention());
        assert!(!SessionState::Finalized.needs_attention());
        assert!(!SessionState::Failed.needs_attention());
        assert_eq!(SessionState::Starting.as_str(), "starting");
    }

    #[test]
    fn staged_file_helpers() {
        let f = StagedFile {
            path: PathBuf::from("/a"),
            platform: "p".into(),
            host: "h".into(),
            date: "20261204".into(),
            bytes: 0,
            fragments: 0,
            trimmed_bytes: 0,
            index_missing: false,
            truncated: false,
        };
        assert!(f.is_empty());
        assert_eq!(f.room(), "p/h");
    }

    #[test]
    fn normalize_resolves_existing_paths() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a");
        std::fs::write(&p, b"x").unwrap();
        assert!(normalize(&p).is_absolute());
        let missing = dir.path().join("missing");
        assert_eq!(normalize(&missing), missing);
    }

    #[test]
    fn prune_staging_removes_empty_date_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let date = staging.join("x/room/20261204");
        std::fs::create_dir_all(&date).unwrap();
        assert!(prune_staging(&staging).is_ok());
        assert!(!date.exists());
    }
}
