//! 续录起点与换源落地。
//!
//! 续录（`resume_from`）必须关掉「首份清单跳到直播边缘」：那是在同一场里接
//! `last_seq` 往后录，跳到边缘会漏掉中间还没下的片。换源落地要同时作废缺口
//! 覆盖端点、重编号时间轴，并让响应式换源刷新一次停滞时钟。

use super::SessionRunner;

impl SessionRunner {
    /// 从已写序号断点续录。
    pub fn resume_from(mut self, last_seq: Option<u64>, duration_secs: f64) -> Self {
        // 续录是接着上一片往后写，不能再「跳回直播边缘」——那会漏掉
        // `last_seq` 与边缘之间尚未下载的片。
        self.first_playlist = false;
        self.ordered.resume_from(last_seq, duration_secs);
        if let Some(seq) = last_seq {
            self.reorder.start_at(seq + 1);
            // 时间轴也要接上：新 part 的首片若不是 `last_seq + 1`，差额按
            // `#EXT-X-TARGETDURATION` 补成空洞（合并侧要留出这段）。
            self.timeline_prev_seq = Some(seq);
        }
        self
    }

    /// 续录 part 继承上一 part 的清单时间轴基准（毫秒）。
    ///
    /// 缺了它，每个 part 的 `timeline_start_ms` 都从 0 起算，合并侧拿到的
    /// 「清单位置差」会把 part 之间的空洞全部算成 0，`preserved` 口径失效。
    pub fn with_timeline_base(mut self, base_ms: u64) -> Self {
        self.timeline_ms = base_ms;
        self
    }

    /// 续录 part 继承上一 part 的 init URL。
    ///
    /// HLS 的 `EXT-X-MAP` 是「变化点」标签：清单滑窗不保证每份快照都重复它，
    /// 切分后的新 part 若首份清单恰好没带该标签，会把 init 全丢掉 → 新 part
    /// 没有 moov，归档合并直接判「缺 moov」并丢弃整组（表现为缺 P02/P03）。
    /// run 层记住并在新 runner 上注入即可兜住这种滑窗竞态。
    pub fn with_init_url(mut self, url: Option<String>) -> Self {
        self.cur_init_url = url;
        self
    }

    /// 当前生效的 init URL（run 层跨 part 继承用）。
    pub fn init_url(&self) -> Option<&str> {
        self.cur_init_url.as_deref()
    }

    /// `re_resolve` 返回的 `url` 是否代表**真的换源**。
    ///
    /// 判据优先级：
    /// 1. 源提供 `current_url()`（master 基址）时，比它——这才是 `re_resolve`
    ///    解析所依据的地址。**不能用 `last_playlist_url`**：那个每轮 `fetch()`
    ///    之后会被写成选档后的**变体地址**（如 `/20/playlist`），与 master 基址
    ///    必然不同，否则每次 CDN 抖动都会被误判成「换到新清单」，陷入
    ///    fetch→失败→re_resolve(同一 master)→判为新 URL→再 fetch 的无限空转。
    /// 2. 源不提供时，回退到历史行为（与 `last_playlist_url` 比）。
    pub(super) fn is_new_source_url(&self, url: &str) -> bool {
        match self.source.current_url() {
            Some(cur) => cur != url,
            None => self.last_playlist_url.as_deref() != Some(url),
        }
    }

    /// 落地一次「换清单 URL」。
    ///
    /// 对齐参考：换 URL 后缺口覆盖端点作废（新清单可能换基线），序号时间轴
    /// 重编号；响应式换 URL 还刷新一次停滞时钟（参考在拉取失败路径同样这么
    /// 做），预热换 URL 不算进展。
    pub(super) fn apply_playlist_swap(&mut self, url: &str, clock: u64, reactive: bool) {
        self.source.set_url(url);
        self.last_playlist_url = Some(url.to_string());
        self.gaps.reset_coverage();
        self.ordered.renumber();
        self.renumber_pending = true;
        self.stops.on_playlist_swapped();
        if reactive {
            self.stops.on_written(clock);
        }
    }
}
