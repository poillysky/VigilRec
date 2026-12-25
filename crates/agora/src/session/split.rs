//! 切片面：part 命名与上报、封口规划、ffmpeg 收尾封装。

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::finalize::{
    check_streams, segment_fps, single_output_name, AudioMode, StreamCheck, MUX_TIMEOUT_SECS,
};
use vigilrec_contract::{MediaEnd, PartBoundary, PartRef, PartSealed, StreamEnd};
use vigilrec_state::layout::next_part_media_path;

use super::*;

use super::recv::{AudioSink, PartStat, SessionStat};

/// 分片的最终 mp4 路径（与 engine 的 part0 命名规则一致）。
///
/// 流式模式下必须在“封口时”就算出路径，且与之后登记台账用的路径完全相同，
/// 否则 `record_part_boundary` 找不到已打开的会话行。
pub(super) fn part_dest_from(part0: &Path, part_no: u32, started_ms: i64) -> PathBuf {
    if part_no == 0 || part0.as_os_str().is_empty() {
        return part0.to_path_buf();
    }
    // 文件名必须用这一片**真实开始时刻**，不能用 `part_no * max_segment_sec`
    // 推算：录制中断/长 GOP 等会让每片实际时长偏离阈值，推算出的时间会与
    // 真实录制时间越漂越远（实测偏移 40+ 分钟），按时间找文件/排序全乱。
    next_part_media_path(part0, started_ms, part_no)
}

pub(super) fn part_ref(job: &AgoraJob, part_no: u32, started_ms: i64) -> PartRef {
    let media_path = part_dest_from(&job.part0, part_no, started_ms);
    let index_path = media_path.with_extension("idx");
    PartRef {
        run_id: 0,
        part_no,
        media_path,
        index_path,
        started_ms,
        container: "mp4".to_string(),
    }
}

fn part_ref_from(part0: &Path, part_no: u32, started_ms: i64) -> PartRef {
    let media_path = part_dest_from(part0, part_no, started_ms);
    PartRef {
        run_id: 0,
        part_no,
        index_path: media_path.with_extension("idx"),
        media_path,
        started_ms,
        container: "mp4".to_string(),
    }
}

/// 后台顺序 mux 队列的一项任务。
pub(super) struct MuxRequest {
    pub(super) raw: ReadyPart,
    pub(super) audio_path: PathBuf,
    pub(super) final_seal: bool,
    pub(super) last_in_batch: bool,
}

pub(super) type MuxTx = tokio::sync::mpsc::UnboundedSender<MuxRequest>;
pub(super) type MuxDoneRx = tokio::sync::mpsc::UnboundedReceiver<Result<PartBoundary, DriveError>>;

/// 启动单消费者后台 mux 队列：ffmpeg 在 `spawn_blocking` 里跑，收流主循环
/// 只投递任务并异步接收 `PartBoundary`，绝不在收包循环里同步等 ffmpeg。
pub(super) fn spawn_mux_worker(
    part0: PathBuf,
    ffmpeg: String,
    audio_mode: AudioMode,
) -> (MuxTx, MuxDoneRx) {
    let (req_tx, mut req_rx) = tokio::sync::mpsc::unbounded_channel::<MuxRequest>();
    let (done_tx, done_rx) =
        tokio::sync::mpsc::unbounded_channel::<Result<PartBoundary, DriveError>>();
    vigilrec_task::TaskSet::process_global().spawn("agora-part-mux", async move {
        while let Some(req) = req_rx.recv().await {
            let part0 = part0.clone();
            let ffmpeg = ffmpeg.clone();
            let joined = tokio::task::spawn_blocking(move || {
                run_mux_request(&ffmpeg, audio_mode, &part0, req)
            })
            .await;
            let out = match joined {
                Ok(v) => v,
                Err(e) => Err(StreamEnd::infra(
                    MediaEnd::Fatal,
                    "agora.mux",
                    format!("分片封装后台任务异常：{e}"),
                )),
            };
            // 单片失败也把后续已投递分片继续封装完，避免队列里裸流/Ogg 被遗弃；
            // 主循环收到错误后自行决定终止录制，收尾仍会 drain 在途任务。
            if done_tx.send(out).is_err() {
                break;
            }
        }
    });
    (req_tx, done_rx)
}

pub(super) fn run_mux_request(
    ffmpeg: &str,
    audio_mode: AudioMode,
    part0: &Path,
    req: MuxRequest,
) -> Result<PartBoundary, DriveError> {
    let raw = req.raw;
    let audio_path = req.audio_path;
    let mut dest = part_dest_from(part0, raw.part_no, raw.started_ms);
    if let Some(parent) = dest.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // 先封装到同目录隐藏临时文件，成功后再原子 rename 到正式 part 路径：
    // 滚动合并不会读到半成品；失败只删临时文件，源 .h264/.ogg 完整保留可重建。
    let stem = dest
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "part".to_string());
    let tmp = dest.with_file_name(format!(".{stem}.muxtmp-{}.mp4", raw.part_no));
    let fps = segment_fps(
        raw.stat.frames,
        raw.stat.wall_span_secs(),
        raw.stat.rtp_first,
        raw.stat.rtp_last,
    );
    if let Err(e) = mux_part(ffmpeg, audio_mode, &raw.path, Some(&audio_path), &tmp, fps) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if std::fs::rename(&tmp, &dest).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return Err(StreamEnd::infra(
            MediaEnd::Transient,
            "agora.mux",
            format!("封装成品落位失败：{} -> {}", tmp.display(), dest.display()),
        ));
    }
    // 关闭合并时 part0 走单片模板（无 `-P` 后缀）：一旦还要继续出下一片，
    // 先把 part0 改名 `-P01`，否则续片会出现 `-P02` 空档。
    if raw.part_no == 0 && !req.final_seal {
        let (media, _index) =
            vigilrec_state::layout::promote_part0_files(&dest, &dest.with_extension("idx"));
        dest = media;
    }
    // 成品封装完成后立即清理裸流/Ogg，避免 staging 越堆越多。
    let _ = std::fs::remove_file(&raw.path);
    let _ = std::fs::remove_file(&audio_path);
    let sealed = PartSealed {
        run_id: 0,
        part_no: raw.part_no,
        media_path: dest.clone(),
        index_path: dest.with_extension("idx"),
        started_ms: raw.started_ms,
        ended_ms: raw.ended_ms,
        bytes: raw
            .bytes
            .max(std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0)),
        duration_ms: u64::try_from(raw.ended_ms.saturating_sub(raw.started_ms)).unwrap_or(0),
        container: "mp4".to_string(),
        split_reason: raw.split_reason,
    };
    if req.final_seal && req.last_in_batch {
        Ok(PartBoundary::final_seal(sealed))
    } else {
        let next_start = raw.ended_ms.saturating_add(1);
        Ok(PartBoundary::rotate(
            sealed,
            part_ref_from(part0, raw.part_no.saturating_add(1), next_start),
        ))
    }
}

/// 把已封口分片投递到后台 mux 队列（边录边合并，绝不阻塞收流循环）。
pub(super) fn enqueue_ready_parts(
    job: &AgoraJob,
    raws: Vec<ReadyPart>,
    audio: &mut AudioSink,
    final_seal: bool,
    tx: &MuxTx,
    pending: &mut usize,
) -> Result<(), DriveError> {
    if job.on_part.is_none() || raws.is_empty() {
        return Ok(());
    }
    // 整批预检：任一片缺有效音频 Ogg 时整批都不投递、不删任何源文件，避免投一半
    // 失败一半、或已 take 出的 Ogg 留在局部 Vec 里失去归属。
    if let Some(missing) = raws
        .iter()
        .find(|raw| !audio.has_audio_part(raw.part_no.saturating_add(1)))
    {
        return Err(StreamEnd::infra(
            MediaEnd::Transient,
            "agora.missing_audio",
            format!(
                "Agora 分片 {} 缺少音频轨，拒绝产出无音频文件（源文件已保留）",
                missing.part_no
            ),
        ));
    }
    let total = raws.len();
    for (i, raw) in raws.into_iter().enumerate() {
        // 上面整批预检已过，这里必然 Some；兜底仍走不删源错误。
        let Some(audio_path) = audio.take_path_for(raw.part_no.saturating_add(1)) else {
            return Err(StreamEnd::infra(
                MediaEnd::Transient,
                "agora.missing_audio",
                format!(
                    "Agora 分片 {} 音频分片取回失败（源文件已保留）",
                    raw.part_no
                ),
            ));
        };
        let request = MuxRequest {
            raw,
            audio_path,
            final_seal,
            last_in_batch: i + 1 == total,
        };
        tx.send(request).map_err(|_| {
            StreamEnd::infra(
                MediaEnd::Fatal,
                "agora.mux",
                "分片封装后台队列已关闭".to_string(),
            )
        })?;
        *pending = pending.saturating_add(1);
    }
    Ok(())
}

/// 消费一条后台 mux 完成事件；出错时返回给收流主循环统一收尾。
pub(super) fn handle_mux_done(
    msg: Option<Result<PartBoundary, DriveError>>,
    pending: &mut usize,
    on_part: Option<&PartHook>,
) -> Result<(), DriveError> {
    let Some(msg) = msg else {
        if *pending == 0 {
            return Ok(());
        }
        return Err(StreamEnd::infra(
            MediaEnd::Fatal,
            "agora.mux",
            "分片封装后台队列意外断开".to_string(),
        ));
    };
    *pending = pending.saturating_sub(1);
    let boundary = msg?;
    if let Some(hook) = on_part {
        hook(&boundary);
    }
    Ok(())
}

/// 收尾时等在途 mux 全部完成并上报 hook，避免 `record()` 返回后还有迟到回调。
/// 单片失败记录首错后继续排空队列，绝不提前返回让后台还在读输入时被删源文件。
pub(super) async fn drain_mux(
    pending: &mut usize,
    done_rx: &mut MuxDoneRx,
    on_part: Option<&PartHook>,
) -> Result<(), DriveError> {
    let timeout = Duration::from_secs(MUX_TIMEOUT_SECS.saturating_add(60));
    let mut first_err: Option<DriveError> = None;
    while *pending > 0 {
        match tokio::time::timeout(timeout, done_rx.recv()).await {
            Ok(msg) => {
                if msg.is_none() {
                    *pending = 0;
                    if first_err.is_none() {
                        first_err = Some(StreamEnd::infra(
                            MediaEnd::Fatal,
                            "agora.mux",
                            "分片封装后台队列意外断开".to_string(),
                        ));
                    }
                    break;
                }
                if let Err(e) = handle_mux_done(msg, pending, on_part) {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
            Err(_) => {
                return Err(StreamEnd::infra(
                    MediaEnd::Fatal,
                    "agora.mux",
                    "收尾等待分片后台封装超时".to_string(),
                ));
            }
        }
    }
    if let Some(e) = first_err {
        return Err(e);
    }
    Ok(())
}

/// 逐片封装（视频裸流 + 同序号 Ogg），返回与 `parts` 同序的 mp4 临时路径。
///
/// 对齐 Go 的 `muxTo`：每片用自己的帧率封 mp4。不能把所有 Ogg 直接拼起来——
/// ffmpeg 的 ogg demuxer 遇到连续逻辑流会报 `failed to create or replace
/// stream`，音轨只剩第一片。
pub(super) fn mux_all_parts(
    job: &AgoraJob,
    parts: &[PathBuf],
    stats: &[PartStat],
    audio_parts: &[(u32, PathBuf)],
    session: SessionStat,
) -> Result<Vec<PathBuf>, DriveError> {
    let global_fps = segment_fps(
        session.frames,
        session.wall_span,
        session.rtp_first.unwrap_or(0),
        session.rtp_last.unwrap_or(0),
    );
    let mut inputs = Vec::with_capacity(parts.len());
    for (i, raw) in parts.iter().enumerate() {
        let no = u32::try_from(i + 1).unwrap_or(u32::MAX);
        let tmp = job.work_dir.join(format!(".agora-part-{no}.mp4"));
        // 只有 Ogg 头、没有任何 Opus 包的空分片（126B 左右）不能交给 ffmpeg；
        // 全平台音轨闸门要求不产出无音频文件，缺音频直接报错而非按纯视频封装。
        let audio = audio_parts
            .iter()
            .find(|(idx, _)| *idx == no)
            .map(|(_, p)| p)
            .filter(|p| {
                let usable = std::fs::metadata(p).is_ok_and(|m| m.len() > 0);
                if !usable {
                    tracing::warn!(path = %p.display(), "音频分片无有效数据");
                    let _ = std::fs::remove_file(p);
                }
                usable
            });
        let Some(audio) = audio else {
            return Err(StreamEnd::infra(
                MediaEnd::Fatal,
                "agora.missing_audio",
                format!("Agora 分片 {no} 缺少音频轨，拒绝产出无音频文件"),
            ));
        };
        mux_part(
            &job.ffmpeg,
            job.audio_mode,
            raw,
            Some(audio),
            &tmp,
            part_fps(stats, i, global_fps),
        )?;
        inputs.push(tmp);
    }
    Ok(inputs)
}

/// 把逐片 mp4 落到会话 part 路径（离线/未挂 hook 时用）。
pub(super) fn place_segments(
    job: &AgoraJob,
    muxed: &[PathBuf],
) -> Result<Vec<PartRef>, DriveError> {
    let mut out = Vec::with_capacity(muxed.len());
    for (i, src) in muxed.iter().enumerate() {
        let part_no = u32::try_from(i).unwrap_or(u32::MAX);
        let offset_ms = i64::from(part_no)
            .saturating_mul(i64::try_from(job.max_segment_sec).unwrap_or(i64::MAX))
            .saturating_mul(1000);
        let started = job.started_ms.saturating_add(offset_ms);
        let mut dest = part_dest_from(&job.part0, part_no, started);
        if let Some(parent) = dest.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::rename(src, &dest).map_err(|e| {
            StreamEnd::infra(
                MediaEnd::Fatal,
                "agora.segment",
                format!("搬移分片失败 {} -> {}: {e}", src.display(), dest.display()),
            )
        })?;
        // 多片且 part0 未带 `-P` 后缀：补成 `-P01`，与后续 `-P02…` 连续编号。
        if part_no == 0 && muxed.len() > 1 {
            let (media, _) =
                vigilrec_state::layout::promote_part0_files(&dest, &dest.with_extension("idx"));
            dest = media;
        }
        out.push(PartRef {
            media_path: dest.clone(),
            index_path: dest.with_extension("idx"),
            ..part_ref(job, part_no, started)
        });
    }
    Ok(out)
}

/// 把逐片 mp4 零转码拼成整段，并做逐流校验。
pub(super) fn concat_muxed(
    job: &AgoraJob,
    muxed: &[PathBuf],
    first_raw: &Path,
) -> Result<PathBuf, DriveError> {
    let stem = first_raw
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "agora.mp4".to_string());
    let output = job.work_dir.join(single_output_name(&stem));
    let first = muxed.first().ok_or_else(|| {
        StreamEnd::infra(
            MediaEnd::StreamEnded,
            "agora.empty",
            "没有视频分片".to_string(),
        )
    })?;
    if muxed.len() == 1 {
        std::fs::rename(first, &output).map_err(|e| {
            StreamEnd::infra(
                MediaEnd::Fatal,
                "agora.mux",
                format!("搬移成品失败 {}: {e}", output.display()),
            )
        })?;
    } else {
        let list = job.work_dir.join(".agora-concat.txt");
        vigilrec_media_ffmpeg::concat_copy(
            &job.ffmpeg,
            muxed,
            &list,
            &output,
            Duration::from_secs(MUX_TIMEOUT_SECS),
        )
        .map_err(|e| StreamEnd::infra(MediaEnd::Fatal, "agora.mux", format!("合片失败：{e}")))?;
        for t in muxed {
            let _ = std::fs::remove_file(t);
        }
        let _ = std::fs::remove_file(&list);
    }
    if !output.exists() {
        return Err(StreamEnd::infra(
            MediaEnd::Fatal,
            "agora.mux",
            format!("ffmpeg 返回成功但没有产出 {}", output.display()),
        ));
    }
    // 逐流校验：只有视频没有音频时（主播没开麦）要能说清楚，而不是让用户
    // 打开一个没有声音的文件再回来问。
    let probe = vigilrec_media_ffmpeg::probe(&job.ffprobe, &output).map_err(|e| {
        StreamEnd::infra(
            MediaEnd::Fatal,
            "agora.verify",
            format!("校验成品失败：{e}"),
        )
    })?;
    let video_n = probe.streams.iter().filter(|s| s.is_video()).count() as u32;
    let audio_n = probe.streams.iter().filter(|s| s.is_audio()).count() as u32;
    match check_streams(&[("video", video_n), ("audio", audio_n)]) {
        StreamCheck::Complete => {}
        StreamCheck::MissingAudio => {
            return Err(StreamEnd::infra(
                MediaEnd::Fatal,
                StreamCheck::MissingAudio.code(),
                "Agora 成品缺少音频轨，拒绝产出无音频文件",
            ));
        }
        other => {
            tracing::warn!(code = other.code(), "Agora 成品流不完整");
        }
    }
    Ok(output)
}

/// 单片帧率：优先用本片统计，缺失时回退全场。
pub(super) fn part_fps(stats: &[PartStat], i: usize, fallback: Option<f64>) -> Option<f64> {
    stats
        .get(i)
        .and_then(|s| segment_fps(s.frames, s.wall_span_secs(), s.rtp_first, s.rtp_last))
        .or(fallback)
}

/// 把一片裸流（+ 同序号 Ogg）封成 mp4，`-c:v copy` 不动画面。
pub(super) fn mux_part(
    ffmpeg: &str,
    audio_mode: AudioMode,
    raw: &Path,
    audio: Option<&PathBuf>,
    out: &Path,
    fps: Option<f64>,
) -> Result<(), DriveError> {
    let mut args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    // 裸流没有时间戳，按本片统计出的帧率铺时间轴（`pionrec.go:1352-1382`）。
    if let Some(f) = fps {
        args.push("-r".into());
        args.push(format!("{f:.3}"));
    }
    args.push("-f".into());
    args.push("h264".into());
    args.push("-i".into());
    args.push(raw.to_string_lossy().into_owned());
    if let Some(a) = audio {
        args.push("-f".into());
        args.push("ogg".into());
        args.push("-i".into());
        args.push(a.to_string_lossy().into_owned());
        args.push("-map".into());
        args.push("0:v:0".into());
        args.push("-map".into());
        args.push("1:a:0".into());
    } else {
        args.push("-map".into());
        args.push("0:v:0".into());
    }
    args.push("-c:v".into());
    args.push("copy".into());
    if audio.is_some() {
        match audio_mode {
            AudioMode::Aac => {
                args.push("-c:a".into());
                args.push("aac".into());
                args.push("-b:a".into());
                args.push(crate::finalize::AAC_BITRATE.into());
            }
            AudioMode::Copy => {
                args.push("-c:a".into());
                args.push("copy".into());
            }
        }
    }
    // 分片是合并的中间产物，不写 `+faststart`：faststart 会把几百 MB 分片
    // 整文件重写一遍；后台顺序 mux 下也没必要拖慢封口节奏。归档成品由 merge
    // 阶段统一加 faststart。
    args.push(out.to_string_lossy().into_owned());
    run_ffmpeg(ffmpeg, &args)
}

pub(super) fn run_ffmpeg(ffmpeg: &str, args: &[String]) -> Result<(), DriveError> {
    use vigilrec_media_ffmpeg::{BoundaryGuard, FfmpegPurpose};
    let _guard: BoundaryGuard = vigilrec_media_ffmpeg::global_boundary()
        .enter(FfmpegPurpose::RemuxCopy, args)
        .map_err(|e| {
            StreamEnd::infra(
                MediaEnd::Fatal,
                "agora.mux",
                format!("ffmpeg 调用被边界守卫拒绝：{e}"),
            )
        })?;
    let mut cmd = std::process::Command::new(ffmpeg);
    cmd.args(args);
    let out = vigilrec_media_ffmpeg::run_with_timeout(cmd, Duration::from_secs(MUX_TIMEOUT_SECS))
        .map_err(|e| {
        StreamEnd::infra(
            MediaEnd::Fatal,
            "agora.mux",
            format!("ffmpeg 封装失败：{e}"),
        )
    })?;
    if !out.stderr_tail.trim().is_empty() {
        tracing::debug!(stderr = %out.stderr_tail, "ffmpeg 收尾 stderr");
    }
    Ok(())
}

#[cfg(test)]
mod drain_tests {
    use super::{drain_mux, PartHook};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use vigilrec_contract::{MediaEnd, PartBoundary, PartSealed, SplitReason, StreamEnd};

    #[tokio::test]
    async fn drain_mux_waits_all_even_after_failure() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(Err(StreamEnd::infra(
            MediaEnd::Transient,
            "agora.mux",
            "bad part".to_string(),
        )))
        .expect("send err");
        let sealed = PartSealed {
            run_id: 0,
            part_no: 1,
            media_path: "/tmp/unused.mp4".into(),
            index_path: "/tmp/unused.idx".into(),
            started_ms: 0,
            ended_ms: 1000,
            bytes: 100,
            duration_ms: 1000,
            container: "mp4".to_string(),
            split_reason: SplitReason::Threshold,
        };
        tx.send(Ok(PartBoundary::final_seal(sealed)))
            .expect("send ok");

        let calls = Arc::new(AtomicUsize::new(0));
        let c2 = Arc::clone(&calls);
        let hook: PartHook = Box::new(move |_| {
            c2.fetch_add(1, Ordering::Relaxed);
        });
        let hook_opt = Some(hook);
        let mut pending = 2usize;
        let res = drain_mux(&mut pending, &mut rx, hook_opt.as_ref()).await;
        assert!(res.is_err(), "返回首个错误");
        assert_eq!(pending, 0, "必须排空所有在途任务后才返回");
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "后续成功分片照常上报 hook"
        );
    }
}
