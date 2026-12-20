//! 序号台账：重排缓冲。把乱序完成的下载还原成严格递增的写出序列。

use std::collections::BTreeMap;

/// 重排缓冲：把乱序完成的下载还原成严格递增的写出序列。
///
/// # 为什么需要 `expect`
///
/// 光有「下一个该写谁」不够：源序号可能跳（`#EXT-X-MEDIA-SEQUENCE` 一次跳 3 条
/// 很常见），也可能某片永久失效。两者在缓冲里长得一样——**该序号不会再来**。
/// 分不清就会死等：一个永久失效片卡住水位线，后面所有片永远出不了队。
///
/// 所以调用方必须先 [`Self::expect_all`] 声明本轮真正会到的序号：
/// - 在 `expected` 里 → 还在路上，**等**；
/// - 不在 `expected` 里也没进 `ready` → 源上不存在，**直接推进**；
/// - 进了 `skipped` → 已判永久失效，**直接推进**。
#[derive(Debug, Default)]
pub struct ReorderBuffer {
    ready: BTreeMap<u64, Vec<u8>>,
    /// 下一个应当写出的序号；`None` 表示还没见过任何分片。
    next: Option<u64>,
    /// 本轮声明会到的序号。
    expected: std::collections::BTreeSet<u64>,
    /// 已判永久失效的序号。
    skipped: std::collections::BTreeSet<u64>,
    dropped_old: u64,
}

impl ReorderBuffer {
    /// 空缓冲。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设定起点（断点续录时用已写序号 + 1）。
    pub fn start_at(&mut self, seq: u64) {
        self.next = Some(seq);
    }

    /// 声明本轮会到的序号。
    pub fn expect(&mut self, seq: u64) {
        self.expected.insert(seq);
    }

    /// 批量声明。
    pub fn expect_all(&mut self, seqs: &[u64]) {
        for s in seqs {
            self.expected.insert(*s);
        }
    }

    /// 下一个待写序号。
    pub fn next_seq(&self) -> Option<u64> {
        self.next
    }

    /// 已到但被前面卡住的片数。
    pub fn waiting(&self) -> usize {
        self.ready.len()
    }

    /// 丢弃的回退片数。
    pub fn dropped_old(&self) -> u64 {
        self.dropped_old
    }

    /// 放入一片的字节。
    ///
    /// **早于水位线的片直接丢弃**：它要么是重复下载，要么断点续录后回放的旧片，
    /// 写进去会让时间轴倒退。
    pub fn push(&mut self, seq: u64, bytes: Vec<u8>) {
        match self.next {
            None => self.next = Some(seq),
            Some(n) if seq < n => {
                self.dropped_old += 1;
                return;
            }
            _ => {}
        }
        self.ready.insert(seq, bytes);
    }

    /// 顶掉一个**永远不会到**的序号（永久失效片）。
    ///
    /// 不顶的话后面的片永远等它，整段录制卡死。
    ///
    /// **已有数据在缓冲里的序号绝不判失效**：弱网下分片下载耗时超过清单窗口
    /// 寿命时，片已下载完成、却已经滑出清单窗口；若把它记进 `skipped`，排水
    /// 时会直接跳过它，数据永远留在 `ready` 里不写盘（只涨内存、文件零增长），
    /// 直到退出兜底才乱序补写。已到数据一定按序写出。
    pub fn skip(&mut self, seq: u64) {
        if let Some(n) = self.next {
            if seq < n {
                return;
            }
        }
        if self.ready.contains_key(&seq) {
            return;
        }
        self.expected.remove(&seq);
        self.skipped.insert(seq);
    }

    /// 把一片塞回队首（写盘队列满时用）。
    ///
    /// 调用前该片必须刚从 [`Self::drain_ready`] 里取出来——`next` 已推到它之后，
    /// 这里把水位线拨回来并重新插入。
    pub fn requeue(&mut self, seq: u64, bytes: Vec<u8>) {
        self.ready.insert(seq, bytes);
        self.next = Some(seq);
    }

    /// 排空当前可写的连续前缀。
    ///
    /// **必须有上界**：`expected` 与 `ready` 都空时，光判「不在 expected 里就推进」
    /// 会一路把 `next` 加到 `u64::MAX`（死循环）。所以先把「最后一个可能相关的
    /// 序号」算出来，越过它就停。
    pub fn drain_ready(&mut self) -> Vec<(u64, Vec<u8>)> {
        let mut out = Vec::new();
        let horizon = self
            .ready
            .keys()
            .chain(self.expected.iter())
            .chain(self.skipped.iter())
            .copied()
            .max();
        let Some(horizon) = horizon else { return out };
        while let Some(n) = self.next {
            if n > horizon {
                break;
            }
            // **已到数据优先于失效标记**：同一序号既在 `ready` 又在 `skipped`
            //（先 push 后被误标失效的历史状态）时，数据必须写出，不能被跳过
            // 后永远滞留在缓冲里。
            if let Some(bytes) = self.ready.remove(&n) {
                self.expected.remove(&n);
                self.skipped.remove(&n);
                out.push((n, bytes));
                self.next = Some(n + 1);
                continue;
            }
            if self.skipped.remove(&n) {
                self.expected.remove(&n);
                self.next = Some(n + 1);
                continue;
            }
            if self.expected.contains(&n) {
                // 还在路上，等
                break;
            }
            // 源上本来就没有这个序号：直接推进
            self.next = Some(n + 1);
        }
        out
    }

    /// 退出收尾：无视缺口，按序号升序取出所有已到的分片。
    ///
    /// 正常写出只用 [`Self::drain_ready`] 排空连续前缀；会话退出时不会再有
    /// 缺失序号补进来，必须把已下载但被缺口卡住的片全部取出交给写线程，
    /// 否则它们会随 runner 一起丢掉。
    pub fn drain_all(&mut self) -> Vec<(u64, Vec<u8>)> {
        self.expected.clear();
        self.skipped.clear();
        let ready = std::mem::take(&mut self.ready);
        if let Some(last) = ready.keys().next_back() {
            self.next = Some(last.saturating_add(1));
        }
        ready.into_iter().collect()
    }

    /// 校准期望集合：把「不会再到的序号」顶掉。
    ///
    /// 尾片 404 后若该序号滑出清单窗口，就再也不会被派发；此时它还躺在
    /// `expected` 里会让 `drain_ready` 在它处 `break`，后面的分片全部只进内存
    /// 不写盘，45s 后判 Stall。参考实现在任务内 3 次退避后直接 `Evicted`，
    /// 从不挂全局期望——这里用「清单已无 + 不在飞/待派」作为等价的放弃条件。
    ///
    /// **已到数据（`ready` 里有该序号）不算「不会再到的序号」**：慢速单连接
    /// 下载超过清单窗口寿命时，片在滑出窗口后才收割入缓冲；若这里把它顶掉，
    /// 数据会被跳过而永远不落盘。只要数据已到，就必须留给 `drain_ready` 写出。
    ///
    /// 返回被顶掉的条数。
    pub fn retain_expected(&mut self, keep: impl Fn(u64) -> bool) -> usize {
        let stale: Vec<u64> = self
            .expected
            .iter()
            .copied()
            .filter(|seq| !keep(*seq) && !self.ready.contains_key(seq))
            .collect();
        for seq in &stale {
            self.skip(*seq);
        }
        stale.len()
    }

    /// 源换编号且新编号回退：丢弃旧期望/已到缓冲，从新清单首片重新起算。
    ///
    /// 对齐参考「URL 换了，seq 编号可能重排」：新清单最大 seq 小于当前水位线时，
    /// 不重定基会让所有新片被当成「早于水位线的旧片」直接丢弃，整段录制停摆。
    pub fn rebaseline(&mut self, first_seq: u64) {
        self.ready.clear();
        self.expected.clear();
        self.skipped.clear();
        self.next = Some(first_seq);
    }

    /// 批量塞回队首（写队列满 / init 未就绪时用）。
    ///
    /// 必须批量：逐片 `requeue` 会把 `next` 设成**最后一次**的序号，
    /// 后面的片反而全部卡死。
    pub fn requeue_batch(&mut self, items: impl IntoIterator<Item = (u64, Vec<u8>)>) {
        let items: Vec<(u64, Vec<u8>)> = items.into_iter().collect();
        let Some(min) = items.iter().map(|(s, _)| *s).min() else {
            return;
        };
        for (seq, bytes) in items {
            self.ready.insert(seq, bytes);
        }
        self.next = Some(min);
    }

    /// 清空。
    pub fn clear(&mut self) {
        self.ready.clear();
        self.expected.clear();
        self.skipped.clear();
        self.next = None;
        self.dropped_old = 0;
    }
}
