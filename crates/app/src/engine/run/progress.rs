//! 录制进度采样：每秒把写盘账本/落盘大小写进运行态。

use super::super::helpers::*;
use super::super::*;

use vigilrec_task::TaskSet;

pub(super) fn spawn_recorder_progress(
    engine: Arc<Engine>,
    room_id: String,
    media: ProgressMedia,
    started_ms: i64,
    session_id: u64,
    progress: Option<vigilrec_capture::flv_driver::ProgressSlot>,
    finished_bytes: Option<Arc<std::sync::atomic::AtomicU64>>,
) -> tokio::task::JoinHandle<()> {
    TaskSet::process_global().spawn(format!("recorder-progress:{room_id}"), async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if engine.runtime.get(&room_id).state != RoomPhase::Recording {
                break;
            }
            let (mut bytes, mut segments, mut gaps) = (0u64, 0u64, 0u64);
            let mut have_counter = false;
            if let Some(slot) = &progress {
                if let Some(p) = slot.lock().ok().and_then(|g| g.clone()) {
                    let s = p.snapshot();
                    bytes = s.bytes;
                    segments = s.fragments;
                    gaps = s.gaps;
                    have_counter = true;
                }
            }
            // FLV 每次轮转都会换写线程账本；把已封口分片的字节累加进来，
            // 否则「正在录制」每到接缝就掉回 0。
            if let Some(base) = &finished_bytes {
                bytes = base
                    .load(std::sync::atomic::Ordering::Relaxed)
                    .saturating_add(bytes);
            }
            if !have_counter {
                // 没有写线程账本（WebRTC/Direct 等）时直接看落盘大小：
                // 文件取 len，目录递归求和。WebRTC 用 `Current` 只量当前片，
                // 已封口片由 `finished_bytes` 累加，不会被「转移走」清零。
                let p = match &media {
                    ProgressMedia::Fixed(p) => Some(p.clone()),
                    ProgressMedia::Current(m) => m.lock().ok().map(|g| g.clone()),
                };
                if let Some(p) = p {
                    bytes = bytes.saturating_add(
                        tokio::task::spawn_blocking(move || media_bytes(&p))
                            .await
                            .unwrap_or(0),
                    );
                }
            }
            // 「已录制」一律按 run 墙钟：FLV 的 tag 时间是绝对流时间，
            // 写线程的 duration 会累加成天文数字；HLS 的时长也会在重连后跳变。
            let duration_ms =
                u64::try_from(Engine::ts_ms().saturating_sub(started_ms)).unwrap_or(0);
            engine.runtime.update(&room_id, |v: &mut RoomRuntimeView| {
                // 采样期间任务可能已收尾把 state 打回 Idle，此时不能再把
                // recorder 写回去（否则残留会一直挂在总速度上）。
                if v.state == RoomPhase::Recording {
                    v.recorder = Some(RecorderProgressView {
                        session_id,
                        bytes,
                        segments,
                        gaps,
                        duration_ms,
                    });
                }
            });
        }
    })
}
