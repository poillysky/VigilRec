//! 实测探针：把一条真实 FLV 按网络分块喂给 `FlvSplicer`，定位错位点。
//!
//! 用法：`cargo run -p vigilrec-media --example flv_probe -- /tmp/flv_long.bin [chunk_kb]`

use std::fs;

use vigilrec_media::flv::{next_tag, FlvHeader, FlvSplicer};

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .unwrap_or_else(|| "/tmp/flv_long.bin".to_string());
    let chunk_kb: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(64);

    let data = fs::read(&path).expect("读文件失败");
    println!(
        "文件 {} 共 {} 字节，块大小 {}KB",
        path,
        data.len(),
        chunk_kb
    );

    // ---- 基线：整段直接按 tag 走，确认源流本身自洽 ----
    let header = FlvHeader::parse(&data[..9]).expect("文件头");
    let mut off = header.data_offset as usize + 4;
    let mut n = 0u64;
    let mut max_size = 0u32;
    while let Some(tag) = next_tag(&data, off).expect("基线解析") {
        max_size = max_size.max(tag.data_size());
        off += tag.total_len;
        n += 1;
    }
    println!(
        "基线：{} 个 tag，最大 data_size={}，尾部残留 {} 字节，data_offset={}",
        n,
        max_size,
        data.len() - off,
        header.data_offset
    );

    // ---- 场景 A：模拟正常连接，按块喂 ----
    let step = chunk_kb * 1024;
    let mut sp = FlvSplicer::new();
    let mut out_total = 0usize;
    let mut idx = 0usize;
    let mut chunks = 0u64;
    while idx < data.len() {
        let end = (idx + step).min(data.len());
        match sp.feed(&data[idx..end]) {
            Ok(v) => out_total += v.len(),
            Err(e) => {
                println!(
                    "场景A 第 {} 块（输入偏移 {}..{}）解析失败：{e}",
                    chunks, idx, end
                );
                return;
            }
        }
        idx = end;
        chunks += 1;
    }
    println!("场景A：{} 块全部通过，输出 {} 字节", chunks, out_total);

    // ---- 场景 B：中途断连重连（模拟 CDN 重连，新连接从头发文件头）----
    let cut = data.len() / 2;
    let mut sp = FlvSplicer::new();
    let mut idx = 0usize;
    while idx < cut {
        let end = (idx + step).min(cut);
        if let Err(e) = sp.feed(&data[idx..end]) {
            println!("场景B 前半段偏移 {idx}..{end} 失败：{e}");
            return;
        }
        idx = end;
    }
    println!("场景B：前半段写完，last_ts={}", sp.last_ts());
    // 断连：残留字节丢弃，标记续接
    let tail = sp.take_pending();
    println!(
        "场景B：断连时拼接器残留 {} 字节（真实网络里这就是半个 tag）",
        tail.len()
    );
    sp.begin_reconnect(1000);

    // 新连接：CDN 从文件头重新发
    let mut idx = 0usize;
    let mut rewritten = 0u64;
    while idx < data.len() {
        let end = (idx + step).min(data.len());
        let before = sp.rewritten();
        if let Err(e) = sp.feed(&data[idx..end]) {
            println!("场景B 续接块（输入偏移 {}..{}）失败：{e}", idx, end);
            return;
        }
        rewritten += sp.rewritten() - before;
        idx = end;
    }
    println!(
        "场景B：续接完成，改写时间戳 {} 个 tag，last_ts={}",
        rewritten,
        sp.last_ts()
    );
}
