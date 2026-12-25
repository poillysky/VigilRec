//! 分片合并（`docs/3-专题/18-分片落盘与转移.md` §5.4）。
//!
//! 三条路径（显式选择，不存在自动降级）：
//!
//! 1. **单片组**：mp4 直接搬；非 mp4 用 `-c copy` 换封装（不重编码）。
//! 2. **零转码直拼**：先逐片 [`normalize_args`]（时间戳归零 + 统一 mp4），
//!    再用 concat demuxer `-c copy` 直拼；任何一步失败直接报错、保留源片。
//! 3. **显式重编**：仅当用户配置 `output.archive_merge_copy=false` 时走 concat
//!    filter（`setpts`/`aresample` + `libx264`）。这是全项目**唯一**允许转码的地方，
//!    必须显式调用并告警；直拼失败**不会**自动降级到这里。
//!
//! # concat list 必须写绝对路径
//!
//! concat demuxer 以 **list 文件所在目录** 为基准解析相对路径。若 list 里写
//! `media/staging/a.mp4`，而 list 自己在 `media/staging/`，ffmpeg 会去找
//! `media/staging/media/staging/a.mp4`——报错信息只说「No such file」，
//! 完全看不出是路径被拼了两次。所以 [`concat_list`] 里一律 `canonicalize`。
//!
//! # 时间戳为什么要归零
//!
//! 平台 CDN 的 FLV/TS 常带**绝对时间戳**（从某个纪元起算，动辄上千万毫秒）。
//! 两个 part 各自带着自己的绝对起点直拼，接缝处时间戳会跳变甚至倒退，播放器
//! 表现是「播到一半卡住」或「进度条乱跳」。`-avoid_negative_ts make_zero
//! -reset_timestamps 1` 让每片从 0 开始，拼起来才连续。

use std::path::{Path, PathBuf};

use crate::proc::{run_with_timeout, ProcError, ProcOutput};

/// 归零/统一封装用的视频时间基（90kHz 是 mp4 的常用时间基，兼容性最好）。
pub const VIDEO_TIMESCALE: u32 = 90_000;

/// 显式重编的目标帧率（CFR）。
pub const FALLBACK_FPS: u32 = 30;

/// 显式重编的 GOP（2 秒一个关键帧 @30fps）。
pub const FALLBACK_GOP: u32 = 60;

/// 显式重编的 CRF。
pub const FALLBACK_CRF: u32 = 18;

/// 显式重编的音频码率。
pub const FALLBACK_AUDIO_BITRATE: &str = "128k";

/// 显式重编的音频采样率。
pub const FALLBACK_AUDIO_RATE: &str = "48000";

/// 合并类 ffmpeg 操作的默认超时（秒）。
///
/// 直拼是 IO 密集的 `-c copy`，2 小时素材在机械盘上也就几分钟；给 30 分钟
/// 足够，同时避免卡死的 ffmpeg 永久占着进程槽。
pub const CONCAT_TIMEOUT_SECS: u64 = 1800;

/// 生成 concat demuxer 的 list 内容。
///
/// - 路径一律 `canonicalize`（绝对化 + 解符号链接）；失败则退回原路径的
///   `absolute` 形式，**绝不写相对路径**；
/// - 单引号按 ffmpeg 的转义规则写成 `'\''`（list 格式本身用单引号包裹路径，
///   路径里含 `'` 时只能这样断开再续）；
/// - 反斜杠统一成 `/`（Windows 路径 ffmpeg 也认）。
pub fn concat_list(paths: &[PathBuf]) -> String {
    concat_list_with_durations(paths, &[])
}

/// 带接缝时长的 concat list。
///
/// `durations[i]` 是第 i 片在 list 里的 `duration` 指令（作用于「下一片从哪
/// 开始」）。直拼空洞的根因是每片归一化后首帧仍带 B 帧合成偏移，concat 按
/// 容器时长推进就会多出一段空洞；用相邻两片的真实显示首尾 PTS 算出的
/// `duration` 可以把接缝压到一帧以内，且仍是 `-c copy`。
///
/// 最后一片不需要 `duration`；`None` 表示该接缝回退容器时长（探测失败时）。
pub fn concat_list_with_durations(paths: &[PathBuf], durations: &[Option<f64>]) -> String {
    let mut out = String::with_capacity(paths.len() * 96);
    for (i, p) in paths.iter().enumerate() {
        let abs = std::fs::canonicalize(p).unwrap_or_else(|_| absolutize(p));
        let text = abs.to_string_lossy().replace('\\', "/");
        out.push_str("file '");
        out.push_str(&text.replace('\'', "'\\''"));
        out.push_str("'\n");
        if i + 1 < paths.len() {
            if let Some(Some(d)) = durations.get(i) {
                if d.is_finite() && *d > 0.0 {
                    out.push_str(&format!("duration {d:.6}\n"));
                }
            }
        }
    }
    out
}

/// 接缝目标时长：让下一片的首帧接在上一片末帧后一个正常帧间隔。
///
/// `prev_max_pts` 是上一片最大显示 PTS，`next_min_pts` 是下一片最小显示 PTS，
/// `next_comp_offset` 是下一片首包的合成偏移（PTS-DTS）。减去它是为了抵消
/// concat/muxer 在下一片开头重新加上的那段偏移；再加上一个典型帧间隔，
/// 避免两片在接缝处出现 0ms 重叠帧（重叠会让播放器连丢/连显几帧）。
/// 返回 `None` 表示数据不可信，调用方应回退容器时长。
pub fn seam_duration(
    prev_max_pts: f64,
    next_min_pts: f64,
    next_comp_offset: f64,
    next_frame_interval: f64,
) -> Option<f64> {
    let d = prev_max_pts - next_min_pts - next_comp_offset.max(0.0) + next_frame_interval.max(0.0);
    if d.is_finite() && d > 0.0 {
        Some(d)
    } else {
        None
    }
}

fn absolutize(p: &Path) -> PathBuf {
    if p.is_absolute() {
        return p.to_path_buf();
    }
    match std::env::current_dir() {
        Ok(cwd) => cwd.join(p),
        Err(_) => p.to_path_buf(),
    }
}

/// 逐片归零 + 统一封装 mp4 的参数（`-c copy`，零转码）。
///
/// `-map 0:v:0 -map 0:a:0?` 只取主视频轨 + 可选主音频轨（对齐 girlscam
/// `normalize_part`）：把每个分片收敛成固定轨道形态，concat demuxer 才能 copy
/// 拼接。早期用 `-map 0`（全轨道）在多音轨/多字幕/数据轨的源上会因相邻分片
/// 轨道数不一致而 concat 失败；且漏掉 `-map` 会让 ffmpeg 只挑一条「最佳」视频
/// 轨、音频被静默丢弃。字幕/多音轨不属于录制归档必需物，弃之。
///
/// **输入侧 `-fflags +genpts`（对齐 girlscam `normalize_part`）**：必须放在
/// `-i` **之前**。平台 CDN 的 FLV/TS 常带从某纪元起算的绝对 PTS（动辄上千万
/// 毫秒）。只在输出侧加 `-fflags +genpts` 时，解码入口仍按原始绝对 PTS 组织
/// 时间轴，`-avoid_negative_ts make_zero` 只处理负值、处理不了「起点是巨大正数」
/// 的情况，直拼后总时长被撑大（实测 29.1s 的期望被撑成 35.0s → TooLong 误杀）。
/// 输入侧 genpts 让入口就按缺失/异常时间戳重新生成，输出侧再保留一份兜底。
pub fn normalize_args(input: &Path, output: &Path) -> Vec<String> {
    normalize_args_with_tag(input, output, None)
}

/// 同 [`normalize_args`]，可指定视频 sample entry 标签。
///
/// HEVC 必须传 `Some("hvc1")`：ffmpeg 的 mp4 muxer 对 HEVC 默认写 `hev1`，
/// 而 Apple 生态（QuickTime / Finder / Safari）只认 `hvc1`，`hev1` 的产物
/// 双击就是「不可播放」。改标签仍是 `-c copy`，不动码流。
pub fn normalize_args_with_tag(
    input: &Path,
    output: &Path,
    video_tag: Option<&str>,
) -> Vec<String> {
    normalize_args_with_movflags(input, output, video_tag, "+faststart", true)
}

/// 纯视频归零参数（`-map 0:v:0`，不映射音频）：缺音轨降级直拼用。
pub fn normalize_args_video_only_with_tag(
    input: &Path,
    output: &Path,
    video_tag: Option<&str>,
) -> Vec<String> {
    normalize_args_with_movflags(input, output, video_tag, "+faststart", false)
}

/// 判断输入文件是不是 MPEG-TS 字节流（按魔数而不是扩展名）。
///
/// HLS staging 里常有「扩展名写成 `.mp4`、实际字节是 MPEG-TS」的分片；
/// 只有这种 ADTS AAC 才需要 `-bsf:a aac_adtstoasc`。反过来，WebRTC/Baoyu
/// 产物是真正的 MP4 + Opus，强行套 AAC bsf 会让 ffmpeg 直接报
/// `Codec 'opus' is not supported by the bitstream filter 'aac_adtstoasc'`，
/// 触发整段重编码甚至超时。TS 包固定 188 字节、同步字节 `0x47`。
fn looks_like_mpegts(path: &Path) -> bool {
    use std::io::Read;
    // 64KiB：ID3v2 前导可能大于 1KiB，只读 1KiB 会扫不到后面的 TS 同步字节。
    let mut buf = vec![0u8; 64 * 1024];
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let n = f.read(&mut buf).unwrap_or(0);
    if n < 188 {
        return false;
    }
    mpegts_start_index(&buf[..n]).is_some()
}

/// 找 MPEG-TS 起始偏移：跳过前导 ID3v2 标签，兼容 192 字节（每包前 4 字节时戳）格式。
fn mpegts_start_index(buf: &[u8]) -> Option<usize> {
    let n = buf.len();
    if n < 188 {
        return None;
    }
    let start = if n >= 10 && &buf[..3] == b"ID3" {
        let size = (usize::from(buf[6] & 0x7f) << 21)
            | (usize::from(buf[7] & 0x7f) << 14)
            | (usize::from(buf[8] & 0x7f) << 7)
            | usize::from(buf[9] & 0x7f);
        (10 + size + if buf[5] & 0x10 != 0 { 10 } else { 0 }).min(n)
    } else {
        0
    };
    (start..n.min(start + 192)).find(|&i| {
        buf[i] == 0x47
            && ((i + 188 >= n || buf[i + 188] == 0x47) && (i + 376 >= n || buf[i + 376] == 0x47)
                || (i + 192 < n && buf[i + 192] == 0x47 && (i + 384 >= n || buf[i + 384] == 0x47)))
    })
}

/// TS 包步长：188 标准；192（M2TS，每包前 4 字节时戳）按同步字节间距判定。
fn mpegts_stride(buf: &[u8], start: usize) -> usize {
    if start + 192 < buf.len() && buf[start + 192] == 0x47 {
        192
    } else {
        188
    }
}

/// TS 的音频轨是否需要 `aac_adtstoasc`（仅 ADTS AAC stream_type=0x0f）。
///
/// Agora 实时 TS 的音轨是 Opus（stream_type=0x06 + registration descriptor），
/// 强行套 `aac_adtstoasc` 会让 ffmpeg 直接报 codec 不支持、remux 失败。这里
/// 按 PAT/PMT 里的真实 stream_type 判断；找不到节目表时保守回落旧行为。
fn ts_audio_needs_adts_bsf(path: &Path) -> bool {
    use std::io::Read;
    if !looks_like_mpegts(path) {
        return false;
    }
    let mut buf = vec![0u8; 1024 * 1024];
    let Ok(mut f) = std::fs::File::open(path) else {
        return true;
    };
    let n = f.read(&mut buf).unwrap_or(0);
    let Some(start) = mpegts_start_index(&buf[..n]) else {
        return true;
    };
    let mut pmt_pid: Option<u16> = None;
    let stride = mpegts_stride(&buf[..n], start);
    let mut off = start;
    while off + 188 <= n {
        let pkt = &buf[off..off + 188];
        if pkt[0] != 0x47 {
            break;
        }
        let pid = (u16::from(pkt[1] & 0x1f) << 8) | u16::from(pkt[2]);
        let pusi = pkt[1] & 0x40 != 0;
        let afc = (pkt[3] >> 4) & 0x03;
        if pusi && (pid == 0 || Some(pid) == pmt_pid) && afc & 0x01 != 0 {
            let mut p = 4usize;
            if afc & 0x02 != 0 {
                if 4 + 1 > pkt.len() {
                    break;
                }
                p += 1 + usize::from(pkt[4]);
            }
            if p < pkt.len() {
                let pl = &pkt[p..];
                let pointer = usize::from(pl[0]);
                let sec_start = 1 + pointer;
                if sec_start < pl.len() {
                    let sec = &pl[sec_start..];
                    if pid == 0 && sec.len() >= 8 && sec[0] == 0x00 {
                        let section_len =
                            ((usize::from(sec[1] & 0x0f) << 8) | usize::from(sec[2])) + 3;
                        let end = section_len.min(sec.len());
                        let mut i = 8usize;
                        while i + 4 <= end.saturating_sub(4) {
                            let prog = (u16::from(sec[i]) << 8) | u16::from(sec[i + 1]);
                            let pid2 = (u16::from(sec[i + 2] & 0x1f) << 8) | u16::from(sec[i + 3]);
                            if prog != 0 {
                                pmt_pid = Some(pid2);
                                break;
                            }
                            i += 4;
                        }
                    } else if Some(pid) == pmt_pid && sec.len() >= 12 && sec[0] == 0x02 {
                        let section_len =
                            ((usize::from(sec[1] & 0x0f) << 8) | usize::from(sec[2])) + 3;
                        let end = section_len.min(sec.len());
                        let prog_info_len =
                            (usize::from(sec[10] & 0x0f) << 8) | usize::from(sec[11]);
                        let mut i = 12usize.saturating_add(prog_info_len);
                        let mut saw_non_aac_audio = false;
                        while i + 5 <= end.saturating_sub(4) {
                            let st = sec[i];
                            let es_len =
                                (usize::from(sec[i + 3] & 0x0f) << 8) | usize::from(sec[i + 4]);
                            let next = i.saturating_add(5).saturating_add(es_len);
                            if next > end.saturating_sub(4) {
                                break;
                            }
                            if st == 0x0f {
                                return true;
                            }
                            if st == 0x06 || st == 0x03 || st == 0x04 {
                                saw_non_aac_audio = true;
                            }
                            i = next;
                        }
                        if saw_non_aac_audio {
                            return false;
                        }
                        // PMT 已解析但没有 ADTS AAC 音频：无需 AAC bsf。
                        return false;
                    }
                }
            }
        }
        off += stride;
    }
    true
}

/// 归零参数的可变部分只有 `-movflags`：`compressed` 口径要 `+faststart`（普通 mp4），
/// `preserved` 口径要自初始化 fMP4（`frag_keyframe+empty_moov+default_base_moof`，
/// 每片自带 moov + 多个 `moof/traf/tfdt`，供 [`normalize_all_frag`] 做 tfdt 平移）。
fn normalize_args_with_movflags(
    input: &Path,
    output: &Path,
    video_tag: Option<&str>,
    movflags: &str,
    with_audio: bool,
) -> Vec<String> {
    normalize_args_with_movflags_bsf(
        input,
        output,
        video_tag,
        movflags,
        with_audio && ts_audio_needs_adts_bsf(input),
        with_audio,
    )
}

/// 纯参数版本，`audio_bsf` / `with_audio` 显式传入便于单测覆盖 TS / MP4+Opus /
/// 纯视频降级三种输入。
fn normalize_args_with_movflags_bsf(
    input: &Path,
    output: &Path,
    video_tag: Option<&str>,
    movflags: &str,
    audio_bsf: bool,
    with_audio: bool,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-fflags".into(),
        "+genpts".into(),
        "-i".into(),
        input.to_string_lossy().into_owned(),
        // 只取主视频轨 + 主音频轨（音频可缺省），对齐 girlscam `normalize_part`
        // 的 `-map 0:v:0 -map 0:a:0?`。原 `-map 0`（全轨道）在多音轨/多字幕/
        // 数据轨的源上会让 concat demuxer 因「相邻分片轨道数不一致」直接失败；
        // 归一化阶段本就该把每个分片收敛成「首视频+首音频」这一种固定形态，
        // 后面的 concat 才能 copy 拼接。字幕/多音轨不属于录制归档必需物，弃之。
        // 缺音轨降级时 `with_audio=false`：只映射视频轨，不写音频映射与 bsf。
        "-map".into(),
        "0:v:0".into(),
    ];
    if with_audio {
        args.extend(["-map".into(), "0:a:0?".into()]);
    }
    args.extend([
        "-c".into(),
        "copy".into(),
        "-avoid_negative_ts".into(),
        "make_zero".into(),
        "-reset_timestamps".into(),
        "1".into(),
        "-video_track_timescale".into(),
        VIDEO_TIMESCALE.to_string(),
        "-fflags".into(),
        "+genpts".into(),
        "-movflags".into(),
        movflags.into(),
    ]);
    if audio_bsf {
        // HLS 的 staging 分片常是 MPEG-TS 字节（ADTS AAC）却以 `.mp4` 命名；
        // ffmpeg 5.1 的 mp4 muxer 对 `-c copy` 直接报 “Malformed AAC bitstream…
        // use aac_adtstoasc”。这是纯码流头转换，不触碰编码，补上后仍是零转码直拼。
        // 仅 TS 输入加：MP4+Opus 等非 AAC 音轨加它会直接失败。
        args.extend(["-bsf:a".into(), "aac_adtstoasc".into()]);
    }
    args.push(output.to_string_lossy().into_owned());
    if let Some(tag) = video_tag {
        // 放在输出路径之前；`-tag:v` 只改 sample entry 四字符码，不触碰码流。
        let out = args.pop().expect("输出路径必须在最后");
        args.extend(["-tag:v".into(), tag.into(), out]);
    }
    args
}

/// `preserved` 口径的逐片归一化参数：归零 + 自初始化 fMP4（保留 `moof/traf/tfdt`）。
///
/// 为什么必须先做成 fMP4：`preserved` 的时间轴基座是 `tfdt`，普通 mp4（moov + stts）
/// 里根本没有 `tfdt` 可平移；这一步仍是 `-c copy`，只换封装形态。
pub fn normalize_frag_args_with_tag(
    input: &Path,
    output: &Path,
    video_tag: Option<&str>,
) -> Vec<String> {
    normalize_args_with_movflags(input, output, video_tag, FRAG_MOVFLAGS, true)
}

/// `preserved` 口径的纯视频 fMP4 归一化参数（缺音轨降级直拼用）。
pub fn normalize_frag_args_video_only_with_tag(
    input: &Path,
    output: &Path,
    video_tag: Option<&str>,
) -> Vec<String> {
    normalize_args_with_movflags(input, output, video_tag, FRAG_MOVFLAGS, false)
}

/// 自初始化 fMP4 的 `-movflags`（对齐 refs 写分片的口径）。
///
/// - `empty_moov`：moov 里不带样本表，片段自带完整 trak 定义，单文件即可被解复用；
/// - `frag_keyframe`：按关键帧切 `moof`；
/// - `default_base_moof`：`base_data_offset` 用相对 `moof` 的写法（浏览器 MSE 兼容）。
pub const FRAG_MOVFLAGS: &str = "+frag_keyframe+empty_moov+default_base_moof";

/// concat demuxer 直拼参数（零转码）。
pub fn concat_copy_args(list: &Path, output: &Path) -> Vec<String> {
    concat_copy_args_with_tag(list, output, None)
}

/// 同 [`concat_copy_args`]，可指定视频 sample entry 标签（HEVC 传 `hvc1`）。
pub fn concat_copy_args_with_tag(
    list: &Path,
    output: &Path,
    video_tag: Option<&str>,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        list.to_string_lossy().into_owned(),
        "-c".into(),
        "copy".into(),
        // 同上：不钉 muxer 的话输入是 FLV/TS 时产物仍是原容器。
        "-f".into(),
        "mp4".into(),
        "-movflags".into(),
        "+faststart".into(),
        output.to_string_lossy().into_owned(),
    ];
    if let Some(tag) = video_tag {
        let out = args.pop().expect("输出路径必须在最后");
        args.extend(["-tag:v".into(), tag.into(), out]);
    }
    args
}

/// 重编码保底（concat filter）参数——**唯一允许转码的路径**。
///
/// 每片 `setpts/asetpts=PTS-STARTPTS` 归零、`fps` 强制 CFR、
/// `aresample=async=1:first_pts=0` 补齐音频起点，避免音画不同步。
pub fn concat_filter_args(inputs: &[PathBuf], output: &Path) -> Vec<String> {
    concat_filter_args_with_audio(inputs, output, true)
}

/// 同上，但可指定组内是否带音轨。
///
/// Agora 音视频分轨录制，个别分片可能没有音频流；此时 `[i:a:0]` 会让整个
/// filtergraph 报 `Stream specifier ':a:0' ... matches no streams`，整组
/// 合并失败、分片全留在 staging。缺音频时退化为纯视频 concat（出无声成片，
/// 由质量检查标记 warning），比整组丢掉强。
pub fn concat_filter_args_with_audio(
    inputs: &[PathBuf],
    output: &Path,
    with_audio: bool,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    for i in inputs {
        args.push("-i".into());
        args.push(i.to_string_lossy().into_owned());
    }
    let n = inputs.len();
    let mut filter = String::new();
    for i in 0..n {
        filter.push_str(&format!("[{i}:v:0]setpts=PTS-STARTPTS[v{i}];"));
    }
    if with_audio {
        for i in 0..n {
            filter.push_str(&format!("[{i}:a:0]asetpts=PTS-STARTPTS[a{i}];"));
        }
        for i in 0..n {
            filter.push_str(&format!("[v{i}][a{i}]"));
        }
        filter.push_str(&format!(
            "concat=n={n}:v=1:a=1[vc][ac];\
             [vc]fps={FALLBACK_FPS}[vout];\
             [ac]aresample=async=1:first_pts=0[aout]"
        ));
    } else {
        for i in 0..n {
            filter.push_str(&format!("[v{i}]"));
        }
        filter.push_str(&format!(
            "concat=n={n}:v=1:a=0[vc];\
             [vc]fps={FALLBACK_FPS}[vout]"
        ));
    }
    args.extend([
        "-filter_complex".into(),
        filter,
        "-map".into(),
        "[vout]".into(),
    ]);
    if with_audio {
        args.extend(["-map".into(), "[aout]".into()]);
    }
    args.extend([
        "-c:v".into(),
        "libx264".into(),
        "-preset".into(),
        "fast".into(),
        "-crf".into(),
        FALLBACK_CRF.to_string(),
        "-profile:v".into(),
        "high".into(),
        "-g".into(),
        FALLBACK_GOP.to_string(),
        "-fps_mode".into(),
        "cfr".into(),
    ]);
    if with_audio {
        args.extend([
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            FALLBACK_AUDIO_BITRATE.into(),
            "-ar".into(),
            FALLBACK_AUDIO_RATE.into(),
        ]);
    } else {
        args.push("-an".into());
    }
    args.extend([
        "-movflags".into(),
        "+faststart".into(),
        output.to_string_lossy().into_owned(),
    ]);
    args
}

/// 单片组：非 mp4 换封装（`-c copy`，不重编码）。
pub fn remux_args(input: &Path, output: &Path) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        // 输入侧 genpts：FLV/TS 源常带绝对时间戳，先补 PTS 才能 reset。
        "-fflags".into(),
        "+genpts".into(),
        "-i".into(),
        input.to_string_lossy().into_owned(),
        "-map".into(),
        "0:v:0".into(),
        "-map".into(),
        "0:a:0?".into(),
        "-c".into(),
        "copy".into(),
        "-avoid_negative_ts".into(),
        "make_zero".into(),
        "-reset_timestamps".into(),
        "1".into(),
        "-video_track_timescale".into(),
        VIDEO_TIMESCALE.to_string(),
    ];
    let out_ext = output
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if matches!(out_ext.as_str(), "mp4" | "mov") && ts_audio_needs_adts_bsf(input) {
        // 同 normalize：仅 TS/ADTS AAC 源 `-c copy` 进 mp4 需要转 ASC 头。
        args.extend(["-bsf:a".into(), "aac_adtstoasc".into()]);
    }
    if matches!(out_ext.as_str(), "mp4" | "mov") {
        // 归档成品统一 faststart：moov 前置、音视频索引正常，可直接快速起播。
        args.extend(["-movflags".into(), "+faststart".into()]);
    }
    // **必须显式钉 muxer**：只写 `-movflags +faststart` 时 ffmpeg 按**输入流**
    // 选封装，FLV 进 → FLV 出（`remux.mp4` 里装的还是 `FLV\x01`，播放器按 mp4
    // 解析直接打不开），`movflags` 也被静默忽略。扩名对，字节不对，等于没换封装。
    args.extend(muxer_args(output));
    args.push(output.to_string_lossy().into_owned());
    args
}

/// 按输出扩展名钉死 muxer。
///
/// 只有这三个容器会出现在归档/抽音轨路径上；其它扩展名（或缺扩展名）不钉，
/// 保持 ffmpeg 的默认推断。
fn muxer_args(output: &Path) -> Vec<String> {
    let ext = output
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let name = match ext.as_str() {
        "mp4" => "mp4",
        "mov" => "mov",
        "flv" => "flv",
        "ts" => "mpegts",
        _ => return Vec::new(),
    };
    vec!["-f".into(), name.into()]
}

/// 合并错误。
#[derive(Debug)]
pub enum ConcatError {
    /// ffmpeg 进程失败（含超时）。
    Proc(ProcError),
    /// 写 list 文件失败。
    List(std::io::Error),
    /// 输入不足（至少 1 个；0 个是调用方 bug）。
    NoInput,
    /// 归零失败（调用方据此决定是否降级重编码）。
    Normalize {
        /// 失败的片。
        input: PathBuf,
        /// 底层错误文本。
        detail: String,
    },
}

impl std::fmt::Display for ConcatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Proc(e) => write!(f, "ffmpeg 执行失败：{e}"),
            Self::List(e) => write!(f, "写 concat list 失败：{e}"),
            Self::NoInput => write!(f, "合并输入为空"),
            Self::Normalize { input, detail } => {
                write!(f, "归零失败（{}）：{detail}", input.display())
            }
        }
    }
}

impl std::error::Error for ConcatError {}

impl From<ProcError> for ConcatError {
    fn from(e: ProcError) -> Self {
        Self::Proc(e)
    }
}

fn run_ffmpeg(
    ffmpeg: &str,
    args: Vec<String>,
    timeout: std::time::Duration,
) -> Result<ProcOutput, ConcatError> {
    let mut cmd = std::process::Command::new(ffmpeg);
    cmd.args(&args);
    Ok(run_with_timeout(cmd, timeout)?)
}

/// 逐片归零（写到 `work_dir/normalized_NNN.mp4`），返回归零后的路径列表。
///
/// 任何一片失败立刻返回 [`ConcatError::Normalize`]——调用方应回退重编码，
/// 而不是拿「一半归零一半没归零」的列表去直拼（拼出来音画会错位）。
pub fn normalize_all(
    ffmpeg: &str,
    inputs: &[PathBuf],
    work_dir: &Path,
    timeout: std::time::Duration,
    video_tag: Option<&str>,
) -> Result<Vec<PathBuf>, ConcatError> {
    if inputs.is_empty() {
        return Err(ConcatError::NoInput);
    }
    std::fs::create_dir_all(work_dir).map_err(ConcatError::List)?;
    let mut out = Vec::with_capacity(inputs.len());
    for (i, src) in inputs.iter().enumerate() {
        let dst = work_dir.join(format!("normalized_{i:03}.mp4"));
        let args = normalize_args_with_tag(src, &dst, video_tag);
        match run_ffmpeg(ffmpeg, args, timeout) {
            Ok(_) if dst.exists() => out.push(dst),
            Ok(o) => {
                return Err(ConcatError::Normalize {
                    input: src.clone(),
                    detail: format!("输出未生成（stderr: {}）", o.stderr_tail),
                })
            }
            Err(e) => {
                return Err(ConcatError::Normalize {
                    input: src.clone(),
                    detail: e.to_string(),
                })
            }
        }
    }
    Ok(out)
}

/// 逐片归零（纯视频轨，不映射音频），供缺音轨降级直拼使用。
pub fn normalize_all_video_only(
    ffmpeg: &str,
    inputs: &[PathBuf],
    work_dir: &Path,
    timeout: std::time::Duration,
    video_tag: Option<&str>,
) -> Result<Vec<PathBuf>, ConcatError> {
    if inputs.is_empty() {
        return Err(ConcatError::NoInput);
    }
    std::fs::create_dir_all(work_dir).map_err(ConcatError::List)?;
    let mut out = Vec::with_capacity(inputs.len());
    for (i, src) in inputs.iter().enumerate() {
        let dst = work_dir.join(format!("vonly_{i:03}.mp4"));
        let args = normalize_args_video_only_with_tag(src, &dst, video_tag);
        match run_ffmpeg(ffmpeg, args, timeout) {
            Ok(_) if dst.exists() => out.push(dst),
            Ok(o) => {
                return Err(ConcatError::Normalize {
                    input: src.clone(),
                    detail: format!("纯视频归零输出未生成（stderr: {}）", o.stderr_tail),
                })
            }
            Err(e) => {
                return Err(ConcatError::Normalize {
                    input: src.clone(),
                    detail: e.to_string(),
                })
            }
        }
    }
    Ok(out)
}

/// 逐片归零并输出**自初始化 fMP4**（`-c copy`，零转码），`preserved` 口径的基座。
///
/// 与 [`normalize_all`] 的唯一区别是 `-movflags`：产物保留 `moof/traf/tfdt`，
/// 调用方（`capture-archive` 的合并层）随后逐片平移 `tfdt` 到清单累计位置，
/// 成品时间轴就等于原始直播时间轴。命名用 `.frag.mp4` 避免与 `compressed` 口径的
/// 中间产物撞名。
pub fn normalize_all_frag(
    ffmpeg: &str,
    inputs: &[PathBuf],
    work_dir: &Path,
    timeout: std::time::Duration,
    video_tag: Option<&str>,
) -> Result<Vec<PathBuf>, ConcatError> {
    if inputs.is_empty() {
        return Err(ConcatError::NoInput);
    }
    std::fs::create_dir_all(work_dir).map_err(ConcatError::List)?;
    let mut out = Vec::with_capacity(inputs.len());
    for (i, src) in inputs.iter().enumerate() {
        let dst = work_dir.join(format!("frag_{i:03}.mp4"));
        let args = normalize_frag_args_with_tag(src, &dst, video_tag);
        match run_ffmpeg(ffmpeg, args, timeout) {
            Ok(_) if dst.exists() => out.push(dst),
            Ok(o) => {
                return Err(ConcatError::Normalize {
                    input: src.clone(),
                    detail: format!("fMP4 输出未生成（stderr: {}）", o.stderr_tail),
                })
            }
            Err(e) => {
                return Err(ConcatError::Normalize {
                    input: src.clone(),
                    detail: e.to_string(),
                })
            }
        }
    }
    Ok(out)
}

/// 逐片归零并输出**纯视频自初始化 fMP4**（缺音轨降级直拼，`preserved` 口径）。
pub fn normalize_all_frag_video_only(
    ffmpeg: &str,
    inputs: &[PathBuf],
    work_dir: &Path,
    timeout: std::time::Duration,
    video_tag: Option<&str>,
) -> Result<Vec<PathBuf>, ConcatError> {
    if inputs.is_empty() {
        return Err(ConcatError::NoInput);
    }
    std::fs::create_dir_all(work_dir).map_err(ConcatError::List)?;
    let mut out = Vec::with_capacity(inputs.len());
    for (i, src) in inputs.iter().enumerate() {
        let dst = work_dir.join(format!("vonly_frag_{i:03}.mp4"));
        let args = normalize_frag_args_video_only_with_tag(src, &dst, video_tag);
        match run_ffmpeg(ffmpeg, args, timeout) {
            Ok(_) if dst.exists() => out.push(dst),
            Ok(o) => {
                return Err(ConcatError::Normalize {
                    input: src.clone(),
                    detail: format!("纯视频 fMP4 输出未生成（stderr: {}）", o.stderr_tail),
                })
            }
            Err(e) => {
                return Err(ConcatError::Normalize {
                    input: src.clone(),
                    detail: e.to_string(),
                })
            }
        }
    }
    Ok(out)
}

/// 逐片归零并统一成 **MPEG-TS**（`-c copy`，零转码）。
///
/// 用于「同编码、同画幅、但分辨率不同」的分片：MP4 的 sample entry 只能锁定
/// 首片参数，直接把 720p/540p 拼进一个 mp4 会让时间轴错乱；先各自转成 TS
/// （TS 允许流内 SPS 变化）再 concat，音视频时长保持一致，接缝处画面正常切换。
///
/// 与 [`normalize_all`] 的区别只在输出容器：TS muxer 不认识 `-movflags` /
/// `-video_track_timescale`，必须用独立参数集，不能复用 mp4 那套。
pub fn normalize_all_ts(
    ffmpeg: &str,
    inputs: &[PathBuf],
    work_dir: &Path,
    timeout: std::time::Duration,
) -> Result<Vec<PathBuf>, ConcatError> {
    if inputs.is_empty() {
        return Err(ConcatError::NoInput);
    }
    std::fs::create_dir_all(work_dir).map_err(ConcatError::List)?;
    let mut out = Vec::with_capacity(inputs.len());
    for (i, src) in inputs.iter().enumerate() {
        let dst = work_dir.join(format!("normalized_{i:03}.ts"));
        let args = normalize_ts_args(src, &dst);
        match run_ffmpeg(ffmpeg, args, timeout) {
            Ok(_) if dst.exists() => out.push(dst),
            Ok(o) => {
                return Err(ConcatError::Normalize {
                    input: src.clone(),
                    detail: format!("TS 输出未生成（stderr: {}）", o.stderr_tail),
                })
            }
            Err(e) => {
                return Err(ConcatError::Normalize {
                    input: src.clone(),
                    detail: e.to_string(),
                })
            }
        }
    }
    Ok(out)
}

/// 归零 + 转 MPEG-TS 的参数（纯函数，便于单测）。
pub fn normalize_ts_args(input: &Path, output: &Path) -> Vec<String> {
    vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-fflags".into(),
        "+genpts".into(),
        "-i".into(),
        input.to_string_lossy().into_owned(),
        "-map".into(),
        "0:v:0".into(),
        "-map".into(),
        "0:a:0?".into(),
        "-c".into(),
        "copy".into(),
        "-avoid_negative_ts".into(),
        "make_zero".into(),
        "-reset_timestamps".into(),
        "1".into(),
        "-f".into(),
        "mpegts".into(),
        output.to_string_lossy().into_owned(),
    ]
}

/// concat demuxer 直拼（零转码）。
pub fn concat_copy(
    ffmpeg: &str,
    inputs: &[PathBuf],
    list_path: &Path,
    output: &Path,
    timeout: std::time::Duration,
) -> Result<ProcOutput, ConcatError> {
    concat_copy_with_durations(ffmpeg, inputs, &[], list_path, output, timeout, None)
}

/// 带接缝时长的零转码直拼（见 [`concat_list_with_durations`]）。
pub fn concat_copy_with_durations(
    ffmpeg: &str,
    inputs: &[PathBuf],
    durations: &[Option<f64>],
    list_path: &Path,
    output: &Path,
    timeout: std::time::Duration,
    video_tag: Option<&str>,
) -> Result<ProcOutput, ConcatError> {
    if inputs.is_empty() {
        return Err(ConcatError::NoInput);
    }
    std::fs::write(list_path, concat_list_with_durations(inputs, durations))
        .map_err(ConcatError::List)?;
    let args = concat_copy_args_with_tag(list_path, output, video_tag);
    run_ffmpeg(ffmpeg, args, timeout)
}

/// 剪掉比视频更长的音频尾巴（`-c copy`，不转码）。
///
/// BIGO 原生断流时音频轨常比视频多出数秒，直拼后容器时长被音频拉长，
/// 播放器会看到「画面结束但还在响」。
///
/// **不能用 `-shortest`**：`-c copy` 下音视频包交错，`-shortest` 只会在
/// 收到视频 EOF 后停止复用，实测 24s 的音频尾只剪到 14s；必须显式按视频
/// 时长 `-t` 截断，容器时长才会与画面一致。
pub fn trim_to_duration(
    ffmpeg: &str,
    input: &Path,
    output: &Path,
    seconds: f64,
    timeout: std::time::Duration,
) -> Result<ProcOutput, ConcatError> {
    let args = trim_duration_args(input, output, seconds);
    run_ffmpeg(ffmpeg, args, timeout)
}

/// `trim_to_duration` 的参数（纯函数，便于单测校验 `-t` 确实生效）。
pub fn trim_duration_args(input: &Path, output: &Path, seconds: f64) -> Vec<String> {
    vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-i".into(),
        input.to_string_lossy().into_owned(),
        "-map".into(),
        "0".into(),
        "-c".into(),
        "copy".into(),
        "-t".into(),
        format!("{seconds:.3}"),
        output.to_string_lossy().into_owned(),
    ]
}

/// 重编码（用户显式选择 `output.archive_merge_copy=false` 时的合并路径）。
pub fn concat_reencode(
    ffmpeg: &str,
    inputs: &[PathBuf],
    output: &Path,
    timeout: std::time::Duration,
) -> Result<ProcOutput, ConcatError> {
    concat_reencode_with_audio(ffmpeg, inputs, output, true, timeout)
}

/// 同 [`concat_reencode`]，可指定组内是否带音轨（缺音频时出无声成片）。
pub fn concat_reencode_with_audio(
    ffmpeg: &str,
    inputs: &[PathBuf],
    output: &Path,
    with_audio: bool,
    timeout: std::time::Duration,
) -> Result<ProcOutput, ConcatError> {
    if inputs.is_empty() {
        return Err(ConcatError::NoInput);
    }
    let args = concat_filter_args_with_audio(inputs, output, with_audio);
    run_ffmpeg(ffmpeg, args, timeout)
}

/// 单片换封装（`-c copy`）。
pub fn remux(
    ffmpeg: &str,
    input: &Path,
    output: &Path,
    timeout: std::time::Duration,
) -> Result<ProcOutput, ConcatError> {
    let args = remux_args(input, output);
    run_ffmpeg(ffmpeg, args, timeout)
}

/// 仅保留音轨的参数（`recorder.audio_only`）：先 `-c:a copy`，不碰音频编码。
pub fn extract_audio_args(input: &Path, output: &Path) -> Vec<String> {
    vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-i".into(),
        input.to_string_lossy().into_owned(),
        "-vn".into(),
        "-c:a".into(),
        "copy".into(),
        "-f".into(),
        "mp4".into(),
        "-movflags".into(),
        "+faststart".into(),
        output.to_string_lossy().into_owned(),
    ]
}

/// copy 装不进 mp4 时的退路：显式转 AAC（与旧录制核 `-vn -c:a aac` 一致）。
pub fn extract_audio_aac_args(input: &Path, output: &Path) -> Vec<String> {
    vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-i".into(),
        input.to_string_lossy().into_owned(),
        "-vn".into(),
        "-c:a".into(),
        "aac".into(),
        "-b:a".into(),
        FALLBACK_AUDIO_BITRATE.into(),
        "-f".into(),
        "mp4".into(),
        "-movflags".into(),
        "+faststart".into(),
        output.to_string_lossy().into_owned(),
    ]
}

/// 抽音轨（仅当 `recorder.audio_only` 为真时调用）。
///
/// 先 `-c:a copy`：AAC 源零转码；源音频是 Opus/PCM 等 mp4 不认的编码时
/// copy 会失败，再退回 AAC 128k。**第一次失败不一定意味着源坏**，所以必须
/// 有第二次尝试，否则 audio_only 在 Opus 平台上会直接没有产物。
pub fn extract_audio(
    ffmpeg: &str,
    input: &Path,
    output: &Path,
    timeout: std::time::Duration,
) -> Result<ProcOutput, ConcatError> {
    match run_ffmpeg(ffmpeg, extract_audio_args(input, output), timeout) {
        Ok(out) => Ok(out),
        Err(first) => {
            let _ = std::fs::remove_file(output);
            match run_ffmpeg(ffmpeg, extract_audio_aac_args(input, output), timeout) {
                Ok(out) => Ok(out),
                Err(_) => Err(first),
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn contains_pair(args: &[String], a: &str, b: &str) -> bool {
        args.windows(2).any(|w| w[0] == a && w[1] == b)
    }

    /// 写一个只有 MPEG-TS 同步字节的假输入文件，供参数判定测试使用。
    fn ts_stub(dir: &Path) -> PathBuf {
        let p = dir.join("stub.ts");
        let mut bytes = vec![0u8; 188 * 3];
        bytes[0] = 0x47;
        bytes[188] = 0x47;
        bytes[376] = 0x47;
        std::fs::write(&p, bytes).unwrap();
        p
    }

    /// 写一个 MP4 头（ftyp）的假输入，模拟 WebRTC/Baoyu 的 MP4+Opus 分片。
    fn mp4_stub(dir: &Path) -> PathBuf {
        let p = dir.join("stub.mp4");
        std::fs::write(&p, b"\0\0\0\x18ftypisom\0\0\0\0isom").unwrap();
        p
    }

    #[test]
    fn trim_args_cut_by_explicit_duration() {
        // `-shortest` 在 `-c copy` 下剪不干净，必须显式 `-t`。
        let args = trim_duration_args(Path::new("in.mp4"), Path::new("out.mp4"), 70.5);
        assert!(contains_pair(&args, "-t", "70.500"), "{args:?}");
        assert!(!args.iter().any(|a| a == "-shortest"));
    }

    #[test]
    fn concat_list_uses_absolute_paths() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("a.mp4");
        std::fs::write(&f, b"x").unwrap();
        let list = concat_list(std::slice::from_ref(&f));
        let expect = std::fs::canonicalize(&f).unwrap();
        assert!(
            list.contains(&expect.to_string_lossy().into_owned()),
            "必须是绝对路径：{list}"
        );
        assert!(list.starts_with("file '"));
        assert!(list.ends_with("'\n"));
    }

    #[test]
    fn concat_list_escapes_single_quotes() {
        let list = concat_list(&[PathBuf::from("/tmp/it's here.mp4")]);
        assert!(list.contains("'\\''"), "单引号必须转义：{list}");
    }

    #[test]
    fn concat_list_normalizes_backslashes() {
        let list = concat_list(&[PathBuf::from(r"C:\videos\a.mp4")]);
        assert!(!list.contains('\\'), "反斜杠要转成 /：{list}");
    }

    #[test]
    fn concat_list_writes_duration_only_between_parts() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.mp4");
        let b = dir.path().join("b.mp4");
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&b, b"x").unwrap();
        let list = concat_list_with_durations(&[a.clone(), b], &[Some(11.852), Some(99.0)]);
        assert!(list.contains("duration 11.852000"), "{list}");
        assert!(
            !list.contains("duration 99.000000"),
            "最后一片不该写 duration"
        );
    }

    #[test]
    fn seam_duration_aligns_real_junction() {
        // 实测接缝：上一片末帧 12.048s，下一片首帧 0.098s、合成偏移 0.098s。
        let d = seam_duration(12.048, 0.098, 0.098, 0.045).unwrap();
        assert!((d - 11.897).abs() < 1e-9);
        assert_eq!(
            seam_duration(0.5, 0.6, 0.0, 0.045),
            None,
            "倒挂回退容器时长"
        );
    }

    #[test]
    fn normalize_args_zeroes_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let ts = ts_stub(dir.path());
        let args = normalize_args(&ts, Path::new("out.mp4"));
        assert!(contains_pair(&args, "-avoid_negative_ts", "make_zero"));
        assert!(contains_pair(&args, "-reset_timestamps", "1"));
        assert!(contains_pair(
            &args,
            "-video_track_timescale",
            &VIDEO_TIMESCALE.to_string()
        ));
        assert!(contains_pair(&args, "-c", "copy"), "归零不能转码");
        // 对齐 girlscam `normalize_part`：只取首视频 + 可选首音频，收敛成固定
        // 轨道形态，避免 concat demuxer 因分歧道数失败。
        assert!(
            contains_pair(&args, "-map", "0:v:0"),
            "只取主视频轨（对齐参考）"
        );
        assert!(
            contains_pair(&args, "-map", "0:a:0?"),
            "只取可选主音频轨（对齐参考）"
        );
        assert!(
            !contains_pair(&args, "-map", "0"),
            "不应再用 -map 0 全轨道（会致 concat 失败）"
        );
        // MPEG-TS（ADTS AAC）分片 copy 进 mp4 必须带 aac_adtstoasc，
        // 否则 ffmpeg 5.1 直接报 Malformed AAC bitstream 并触发重编码保底。
        assert!(
            contains_pair(&args, "-bsf:a", "aac_adtstoasc"),
            "TS（ADTS AAC）归一化 copy 必须带 aac_adtstoasc：{args:?}"
        );
    }

    /// MP4+Opus（WebRTC/Baoyu）不能套 `aac_adtstoasc`，否则 ffmpeg 直接失败。
    #[test]
    fn normalize_args_skip_aac_bsf_for_non_ts_input() {
        let dir = tempfile::tempdir().unwrap();
        let mp4 = mp4_stub(dir.path());
        let args = normalize_args(&mp4, Path::new("out.mp4"));
        assert!(
            !contains_pair(&args, "-bsf:a", "aac_adtstoasc"),
            "MP4/Opus 归一化不能带 AAC bsf：{args:?}"
        );
    }

    #[test]
    fn ts_audio_bsf_only_for_adts_aac_not_opus() {
        fn packet(pid: u16, payload: &[u8]) -> Vec<u8> {
            let mut p = vec![0xffu8; 188];
            p[0] = 0x47;
            p[1] = ((pid >> 8) as u8 & 0x1f) | 0x40;
            p[2] = pid as u8;
            p[3] = 0x10;
            p[4..4 + payload.len()].copy_from_slice(payload);
            p
        }
        let pat = [
            0u8, 0x00, 0xb0, 0x0d, 0x00, 0x01, 0xc1, 0x00, 0x00, 0x00, 0x01, 0xf0, 0x00, 0, 0, 0, 0,
        ];
        let build = |stream_type: u8| -> Vec<u8> {
            let mut pmt = vec![
                0u8,
                0x02,
                0xb0,
                0x12,
                0x00,
                0x01,
                0xc1,
                0x00,
                0x00,
                0xe1,
                0x00,
                0xf0,
                0x00,
                stream_type,
                0xe1,
                0x01,
                0xf0,
                0x00,
                0,
                0,
                0,
                0,
            ];
            let _ = &mut pmt;
            let mut out = packet(0, &pat);
            out.extend_from_slice(&packet(0x1000, &pmt));
            out
        };
        let dir = tempfile::tempdir().unwrap();
        let aac = dir.path().join("aac.ts");
        std::fs::write(&aac, build(0x0f)).unwrap();
        assert!(ts_audio_needs_adts_bsf(&aac), "ADTS AAC 仍需 aac_adtstoasc");
        let opus = dir.path().join("opus.ts");
        std::fs::write(&opus, build(0x06)).unwrap();
        assert!(
            !ts_audio_needs_adts_bsf(&opus),
            "TS+Opus 绝不能套 aac_adtstoasc"
        );
    }

    #[test]
    fn looks_like_mpegts_skips_id3_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("id3.ts");
        let mut bytes = b"ID3\x04\x00\x00\x00\x00\x00\x00".to_vec();
        let mut ts = vec![0u8; 188 * 3];
        ts[0] = 0x47;
        ts[188] = 0x47;
        ts[376] = 0x47;
        bytes.extend_from_slice(&ts);
        std::fs::write(&p, bytes).unwrap();
        assert!(looks_like_mpegts(&p), "ID3 前导的 TS 也要认出来");
        let args = normalize_args(&p, Path::new("out.mp4"));
        assert!(contains_pair(&args, "-bsf:a", "aac_adtstoasc"));
    }

    /// 缺音轨降级：纯视频归一化只映射视频轨、不映射音频、不带 AAC bsf。
    #[test]
    fn normalize_args_video_only_drops_audio_mapping() {
        let dir = tempfile::tempdir().unwrap();
        let ts = ts_stub(dir.path());
        let args = normalize_args_video_only_with_tag(&ts, Path::new("out.mp4"), Some("hvc1"));
        assert!(contains_pair(&args, "-map", "0:v:0"));
        assert!(
            !contains_pair(&args, "-map", "0:a:0?"),
            "纯视频降级不应映射音频：{args:?}"
        );
        assert!(
            !contains_pair(&args, "-bsf:a", "aac_adtstoasc"),
            "无音频映射不应带 AAC bsf：{args:?}"
        );
        assert!(contains_pair(&args, "-c", "copy"), "仍必须零转码");
        assert!(contains_pair(&args, "-tag:v", "hvc1"));
    }

    /// 输入侧 `-fflags +genpts` 必须出现在 `-i` 之前（对齐 girlscam
    /// `normalize_part`）。放在 `-i` 之前才作用于解码入口的绝对 PTS。
    #[test]
    fn normalize_args_genpts_precedes_input() {
        let args = normalize_args(Path::new("in.flv"), Path::new("out.mp4"));
        let i_pos = args.iter().position(|a| a == "-i").expect("must have -i");
        let input_genpts = args[..i_pos]
            .windows(2)
            .any(|w| w[0] == "-fflags" && w[1] == "+genpts");
        assert!(
            input_genpts,
            "输入侧（-i 之前）必须有 -fflags +genpts：{args:?}"
        );
        // 输出侧仍保留一份兜底
        let output_genpts = args[i_pos..]
            .windows(2)
            .any(|w| w[0] == "-fflags" && w[1] == "+genpts");
        assert!(output_genpts, "输出侧保留 -fflags +genpts：{args:?}");
    }

    #[test]
    fn concat_copy_args_use_demuxer_without_reencode() {
        let args = concat_copy_args(Path::new("/tmp/l.txt"), Path::new("/tmp/o.mp4"));
        assert!(contains_pair(&args, "-f", "concat"));
        assert!(contains_pair(&args, "-safe", "0"));
        assert!(contains_pair(&args, "-c", "copy"));
        assert!(!args.iter().any(|a| a == "libx264"), "直拼绝不能带编码器");
    }

    /// HEVC 必须显式落 `hvc1`，否则 Apple 生态播不了；H.264 不带该参数。
    #[test]
    fn hevc_gets_hvc1_tag_in_copy_paths() {
        for (args, out) in [
            (
                normalize_args_with_tag(Path::new("in.flv"), Path::new("out.mp4"), Some("hvc1")),
                "out.mp4",
            ),
            (
                concat_copy_args_with_tag(
                    Path::new("/tmp/l.txt"),
                    Path::new("/tmp/o.mp4"),
                    Some("hvc1"),
                ),
                "/tmp/o.mp4",
            ),
        ] {
            assert!(contains_pair(&args, "-tag:v", "hvc1"), "{args:?}");
            assert_eq!(
                args.last().map(String::as_str),
                Some(out),
                "输出路径必须在最后"
            );
        }
        for args in [
            normalize_args_with_tag(Path::new("in.flv"), Path::new("out.mp4"), None),
            concat_copy_args_with_tag(Path::new("/tmp/l.txt"), Path::new("/tmp/o.mp4"), None),
        ] {
            assert!(!args.iter().any(|a| a == "-tag:v"), "{args:?}");
        }
    }

    #[test]
    fn concat_filter_args_are_the_only_transcode_path() {
        let inputs = vec![PathBuf::from("a.mp4"), PathBuf::from("b.mp4")];
        let args = concat_filter_args(&inputs, Path::new("out.mp4"));
        let filter = args
            .windows(2)
            .find(|w| w[0] == "-filter_complex")
            .map(|w| w[1].clone())
            .unwrap();
        assert!(filter.contains("concat=n=2:v=1:a=1"), "{filter}");
        assert!(filter.contains("setpts=PTS-STARTPTS"), "{filter}");
        assert!(filter.contains("asetpts=PTS-STARTPTS"), "{filter}");
        assert!(filter.contains("aresample=async=1:first_pts=0"), "{filter}");
        assert!(filter.contains(&format!("fps={FALLBACK_FPS}")), "{filter}");
        assert!(contains_pair(&args, "-c:v", "libx264"));
        assert!(contains_pair(&args, "-fps_mode", "cfr"));
        assert!(contains_pair(&args, "-c:a", "aac"));
        // 每个输入都要有 -i
        assert_eq!(args.iter().filter(|a| *a == "-i").count(), 2);
    }

    #[test]
    fn concat_filter_maps_both_outputs() {
        let args = concat_filter_args(&[PathBuf::from("a.mp4")], Path::new("o.mp4"));
        assert!(contains_pair(&args, "-map", "[vout]"));
        assert!(contains_pair(&args, "-map", "[aout]"));
    }

    #[test]
    fn remux_args_copy_all_streams() {
        let args = remux_args(Path::new("a.flv"), Path::new("a.mp4"));
        assert!(contains_pair(&args, "-c", "copy"));
        // 只映射一路视频 + 可选音频（多流输入如 FLV 的 onMetaData/字幕流
        // 直接进 mp4 会让 muxer 报错），不是 `-map 0` 全量。
        assert!(contains_pair(&args, "-map", "0:v:0"));
        assert!(contains_pair(&args, "-map", "0:a:0?"));
        assert!(!args.iter().any(|a| a == "libx264"));
    }

    #[test]
    fn extract_audio_copy_is_lossless_and_drops_video() {
        let args = extract_audio_args(Path::new("a.mp4"), Path::new("a.audio.mp4"));
        assert!(contains_pair(&args, "-c:a", "copy"));
        assert!(args.iter().any(|a| a == "-vn"));
        assert!(args.iter().any(|a| a == "+faststart"));
        assert!(!args.iter().any(|a| a == "aac"), "copy 通路不该出现 aac");
    }

    #[test]
    fn extract_audio_aac_fallback_is_explicit() {
        let args = extract_audio_aac_args(Path::new("a.mp4"), Path::new("a.audio.mp4"));
        assert!(contains_pair(&args, "-c:a", "aac"));
        assert!(contains_pair(&args, "-b:a", FALLBACK_AUDIO_BITRATE));
        assert!(args.iter().any(|a| a == "-vn"));
    }

    #[test]
    fn remux_args_pin_output_muxer() {
        let dir = tempfile::tempdir().unwrap();
        let ts = ts_stub(dir.path());
        let args = remux_args(&ts, Path::new("out.mp4"));
        // 不钉 muxer 就会「扩名对、字节还是 FLV」——这是 archive 不是 mp4 的根因。
        assert!(contains_pair(&args, "-f", "mp4"), "{args:?}");
        assert!(contains_pair(&args, "-c", "copy"), "换封装不能转码");
        assert!(contains_pair(&args, "-avoid_negative_ts", "make_zero"));
        assert!(contains_pair(&args, "-reset_timestamps", "1"));
        assert!(
            contains_pair(&args, "-bsf:a", "aac_adtstoasc"),
            "TS/ADTS 换封装必须带 aac_adtstoasc：{args:?}"
        );
        let mp4 = mp4_stub(dir.path());
        let args_mp4 = remux_args(&mp4, Path::new("out.mp4"));
        assert!(
            !contains_pair(&args_mp4, "-bsf:a", "aac_adtstoasc"),
            "非 TS 输入不强制 AAC bsf：{args_mp4:?}"
        );
        assert!(!args.iter().any(|a| a == "libx264"), "换封装绝不能带编码器");
        let mov = remux_args(Path::new("in.flv"), Path::new("out.mov"));
        assert!(contains_pair(&mov, "-f", "mov"), "{mov:?}");
        let odd = remux_args(Path::new("in.flv"), Path::new("out.bin"));
        assert!(!odd.iter().any(|a| a == "-f"), "未知扩展名不钉 muxer");
    }

    #[test]
    fn concat_copy_and_extract_pin_mp4_muxer() {
        let args = concat_copy_args(Path::new("/tmp/l.txt"), Path::new("/tmp/o.mp4"));
        assert!(contains_pair(&args, "-f", "mp4"), "{args:?}");
        let audio = extract_audio_args(Path::new("a.flv"), Path::new("a.audio.mp4"));
        assert!(contains_pair(&audio, "-f", "mp4"), "{audio:?}");
        let audio_aac = extract_audio_aac_args(Path::new("a.flv"), Path::new("a.audio.mp4"));
        assert!(contains_pair(&audio_aac, "-f", "mp4"), "{audio_aac:?}");
    }

    #[test]
    fn empty_input_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let err = concat_copy(
            "ffmpeg",
            &[],
            &dir.path().join("l.txt"),
            &dir.path().join("o.mp4"),
            std::time::Duration::from_secs(1),
        )
        .unwrap_err();
        assert!(matches!(err, ConcatError::NoInput));
        assert!(err.to_string().contains("为空"));
        assert!(matches!(
            normalize_all(
                "ffmpeg",
                &[],
                dir.path(),
                std::time::Duration::from_secs(1),
                None,
            )
            .unwrap_err(),
            ConcatError::NoInput
        ));
    }

    #[test]
    fn missing_ffmpeg_reports_proc_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = remux(
            "/nonexistent/ffmpeg-xyz",
            &dir.path().join("a.flv"),
            &dir.path().join("a.mp4"),
            std::time::Duration::from_secs(1),
        )
        .unwrap_err();
        assert!(matches!(err, ConcatError::Proc(ProcError::NotFound(_))));
    }

    #[test]
    fn timeout_is_bounded() {
        const { assert!(CONCAT_TIMEOUT_SECS >= 60) };
        const { assert!(CONCAT_TIMEOUT_SECS <= 7200) };
    }
}
