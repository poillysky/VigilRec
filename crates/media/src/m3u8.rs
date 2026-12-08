//! 自研最小 m3u8 解析器（对齐 `docs/2-分层设计/11-媒体面.md` §6.2、
//! `docs/3-专题/21-收流协议规范总表.md` §2.1/§2.3、`docs/2-分层设计/09-L2.5收流协议适配层.md` §6.3）。
//!
//! 为什么自研而不用 `m3u8-rs`：它忽略 `EXT-X-KEY`（加密分片无法处理），也不认
//! `EXT-X-MOUFLON` 私有标签。本模块只做**纯文本解析**，不发任何网络请求。
//!
//! 三个职责：
//! 1. media playlist → 归一化分片列表（`seq` 单调递增，跨协议统一序号空间）；
//! 2. master playlist → 变体列表 + 按策略选一个变体；
//! 3. MOUFLON 私有加密：`#EXT-X-MOUFLON:PSCH` 取 pkey，`#EXT-X-MOUFLON:URI` 的分片名解密后回填。

use std::collections::HashMap;

use base64::Engine;

/// 解析错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum M3u8Error {
    /// 不是 m3u8（缺 `#EXTM3U`）。
    #[error("不是 m3u8：缺少 #EXTM3U 首行")]
    NotPlaylist,
    /// 同一份清单里混用了 master 变体与 media 分片。
    #[error("清单混用 master 变体与 media 分片")]
    MixedPlaylist,
    /// 标签值非法。
    #[error("标签值非法：{0}")]
    BadTag(String),
    /// URL 非法（非 http(s)、空 host 或带 userinfo）。
    #[error("URL 非法：{0}")]
    BadUrl(String),
    /// master 清单里没有可用变体。
    #[error("master 清单没有可用变体")]
    NoVariant,
    /// MOUFLON 密钥缺失或解密失败。
    #[error("MOUFLON 解密失败：{0}")]
    Mouflon(String),
}

/// 清单上限：单份播放列表最大字节数（1 MiB，防止恶意超长清单）。
pub const MAX_PLAYLIST_BYTES: usize = 1 << 20;
/// master 嵌套重定向最大层数。
pub const MAX_MASTER_DEPTH: u8 = 4;
/// keystream 最短字节数（短于加密串长度会解出乱码；参考脚本同样要求 ≥16）。
pub const MIN_KEYSTREAM_BYTES: usize = 16;

// ---------------------------------------------------------------------------
// MOUFLON 密钥与解密
// ---------------------------------------------------------------------------

/// 密钥表条目（只读视图，`GET /api/mouflon/keys` 用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MouflonEntry {
    /// 分片 URL 里的 `pkey`。
    pub pkey: String,
    /// `pdkey` 原文；只有 keystream 没有 pdkey 时为 `None`。
    pub pdkey: Option<String>,
    /// 是否已有恢复出的 keystream（同步服务从已知明文反推，优先于 `sha256(pdkey)`）。
    pub has_keystream: bool,
    /// 是否出厂内置的兜底条目。
    pub builtin: bool,
}

/// MOUFLON 密钥表（pkey → 密钥材料）。
///
/// 两种形式，`pdkey` 优先：
/// - `pdkey`：解密密钥本体，keystream = `SHA-256(pdkey)`（32 字节完整）；
/// - `keystream`：已恢复的密钥流（同步服务从已知明文反推），可能只是前缀。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MouflonKeys {
    pdkeys: HashMap<String, String>,
    keystreams: HashMap<String, Vec<u8>>,
}

impl MouflonKeys {
    /// 空表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 插入 pdkey（优先使用）。
    pub fn insert_pdkey(&mut self, pkey: impl Into<String>, pdkey: impl Into<String>) {
        self.pdkeys.insert(pkey.into(), pdkey.into());
    }

    /// 插入已恢复的 keystream（hex）。
    pub fn insert_keystream_hex(
        &mut self,
        pkey: impl Into<String>,
        hex: &str,
    ) -> Result<(), String> {
        let ks = parse_keystream_hex(hex)?;
        self.keystreams.insert(pkey.into(), ks);
        Ok(())
    }

    /// 该 pkey 是否有可用密钥材料。
    pub fn contains(&self, pkey: &str) -> bool {
        self.pdkeys.contains_key(pkey) || self.keystreams.get(pkey).is_some_and(|ks| !ks.is_empty())
    }

    /// 取 keystream：**已恢复的 keystream 优先**，否则 `SHA-256(pdkey)`。
    ///
    /// 优先级与 `refs/girlcams/app/internal/live/mouflon.go:218-228` 的
    /// `decryptMouflonWith` 一致（`len(ks) > 0` 时直接用它）。反过来的话，
    /// 同步服务辛苦从已知明文反推出的 keystream 永远用不上，只剩
    /// `sha256(pdkey)` 一条路——而 pdkey 恰恰是我们最常缺的那个。
    pub fn key_stream(&self, pkey: &str) -> Option<Vec<u8>> {
        if let Some(ks) = self.keystreams.get(pkey).filter(|ks| !ks.is_empty()) {
            return Some(ks.clone());
        }
        self.pdkeys.get(pkey).map(|pdkey| sha256(pdkey.as_bytes()))
    }

    /// 合并另一张表：**只补本地缺的，已有的永不覆盖**。
    ///
    /// 语义与 `refs/girlcams/app/internal/live/mouflon.go:181-203` 一致：同步服务
    /// 每轮都会推全量密钥表，本地手动补过的那条（用户从控制台粘贴的）不能被
    /// 服务端旧值冲掉——冲掉的表现是「本来能录的台突然解不开了」，且下一轮
    /// 同步又会把它冲回来，日志里只看到密钥表在反复变。
    ///
    /// 返回新增条目数（同一条 pkey 同时带 pdkey 与 keystream 时算一次）。
    pub fn merge_missing(&mut self, other: &Self) -> usize {
        let mut added = 0;
        for (pkey, pdkey) in &other.pdkeys {
            if !self.pdkeys.contains_key(pkey) && !self.has_keystream(pkey) {
                self.pdkeys.insert(pkey.clone(), pdkey.clone());
                added += 1;
            }
        }
        for (pkey, ks) in &other.keystreams {
            if ks.is_empty() || self.has_keystream(pkey) {
                continue;
            }
            // 只有 pdkey 而没有 keystream 时仍然补：keystream 优先级更高，
            // 它是从已知明文反推出来的真实密钥流，比 sha256(pdkey) 更可信。
            if !self.pdkeys.contains_key(pkey) {
                added += 1;
            }
            self.keystreams.insert(pkey.clone(), ks.clone());
        }
        added
    }

    /// 是否已有该 pkey 的 keystream（空表不算）。
    fn has_keystream(&self, pkey: &str) -> bool {
        self.keystreams.get(pkey).is_some_and(|ks| !ks.is_empty())
    }

    /// 表内条目数（pdkey 与 keystream 合并计数，同一 pkey 只算一次）。
    pub fn len(&self) -> usize {
        let mut n = self.pdkeys.len();
        for pkey in self.keystreams.keys() {
            if !self.pdkeys.contains_key(pkey) {
                n += 1;
            }
        }
        n
    }

    /// 是否为空表。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 密钥表只读快照（按 pkey 升序）。
    ///
    /// `pdkey` 原样返回**不脱敏**：脱敏是接入层的职责（`crates/config/src/mask.rs`
    /// 的判据是「key 名像凭据」，只有 HTTP 层知道哪些字段要遮）。在媒体层遮掉，
    /// 接入层就再也拿不到原文去判「前端提交回来的是不是掩码」。
    pub fn entries(&self) -> Vec<MouflonEntry> {
        let mut out: Vec<MouflonEntry> = Vec::with_capacity(self.len());
        for (pkey, pdkey) in &self.pdkeys {
            out.push(MouflonEntry {
                pkey: pkey.clone(),
                pdkey: Some(pdkey.clone()),
                has_keystream: self.has_keystream(pkey),
                builtin: BUILTIN_KEYS.iter().any(|(k, _)| k == pkey),
            });
        }
        for (pkey, ks) in &self.keystreams {
            if self.pdkeys.contains_key(pkey) {
                continue;
            }
            out.push(MouflonEntry {
                pkey: pkey.clone(),
                pdkey: None,
                has_keystream: !ks.is_empty(),
                builtin: BUILTIN_KEYS.iter().any(|(k, _)| k == pkey),
            });
        }
        out.sort_by(|a, b| a.pkey.cmp(&b.pkey));
        out
    }

    /// 删除一条密钥（pdkey 与 keystream 一起删），返回是否真的删掉了。
    ///
    /// 内置条目也允许删：线上换 pkey 后旧内置条目会一直「匹配成功但解不开」，
    /// 用户必须能手动清掉。删了只是本次进程内不生效，重启后 `builtin()` 会再灌回来。
    pub fn remove(&mut self, pkey: &str) -> bool {
        let a = self.pdkeys.remove(pkey).is_some();
        let b = self.keystreams.remove(pkey).is_some();
        a || b
    }

    /// 内置兜底 4 条密钥（覆盖当前线上）。
    ///
    /// 表来自 `refs/girlcams/app/internal/live/mouflon.go:41-48`，是 **pkey → pdkey**
    /// 的配对而不是同一个字符串：`keystream = SHA-256(pdkey)`，把 pkey 当 pdkey
    /// 用会解出乱码，而且「解出来不是 UTF-8」与「密钥真的不对」表现完全一样，
    /// 排查时极难定位。
    pub fn builtin() -> Self {
        let mut keys = Self::default();
        for (pkey, pdkey) in BUILTIN_KEYS {
            keys.insert_pdkey(pkey, pdkey);
        }
        keys
    }
}

/// 内置兜底密钥表 `(pkey, pdkey)`（`refs/girlcams/app/internal/live/mouflon.go:41-48`）。
pub const BUILTIN_KEYS: [(&str, &str); 4] = [
    ("Zeechoej4aleeshi", "ubahjae7goPoodi6"),
    ("Zokee2OhPh9kugh4", "Quean4cai9boJa5a"),
    ("Ook7quaiNgiyuhai", "EQueeGh2kaewa3ch"),
    ("Fq6m2TO2ZeBkRPm9", "xb6di1NF9EFXHUwb"),
];

/// 内置兜底 pkey 列表（只关心「有哪些钥匙」时用）。
pub const BUILTIN_PKEYS: [&str; 4] = [
    BUILTIN_KEYS[0].0,
    BUILTIN_KEYS[1].0,
    BUILTIN_KEYS[2].0,
    BUILTIN_KEYS[3].0,
];

/// 解析 hex keystream：偶数长度且 ≥ [`MIN_KEYSTREAM_BYTES`]。
pub fn parse_keystream_hex(hex: &str) -> Result<Vec<u8>, String> {
    let h = hex.trim();
    if !h.len().is_multiple_of(2) {
        return Err("keystream hex 长度须为偶数".into());
    }
    let bytes = (0..h.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&h[i..i + 2], 16).map_err(|e| e.to_string()))
        .collect::<Result<Vec<u8>, String>>()?;
    if bytes.len() < MIN_KEYSTREAM_BYTES {
        return Err(format!("keystream 太短(<{MIN_KEYSTREAM_BYTES} 字节)"));
    }
    Ok(bytes)
}

/// SHA-256（32 字节）。
pub fn sha256(data: &[u8]) -> Vec<u8> {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(data);
    h.finalize().to_vec()
}

/// 分片加密串提取正则：`_([^_]+)_(\d+(?:_part\d+)?)\.mp4(?:[?#].*)?`。
fn segment_regex() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"_([^_]+)_(\d+(?:_part\d+)?)\.mp4(?:[?#].*)?").expect("seg regex")
    })
}

/// 从加密 URL 提取加密串（`_<token>_<seq>.mp4` 里的 token）。
pub fn extract_encrypted(url: &str) -> Option<String> {
    segment_regex().captures(url).map(|c| c[1].to_string())
}

/// 单次解码：`token`（可选先反转）→ 补 `=` 到 4 倍数 → Base64 标准解码 →
/// 逐字节 XOR keystream（循环）→ UTF-8 校验。
fn decode_inner(token: &str, key_stream: &[u8], reverse_first: bool) -> Result<String, String> {
    if key_stream.is_empty() {
        return Err("空 keystream".into());
    }
    let mut t: String = if reverse_first {
        token.chars().rev().collect()
    } else {
        token.to_string()
    };
    while !t.len().is_multiple_of(4) {
        t.push('=');
    }
    let raw = base64::engine::general_purpose::STANDARD
        .decode(t.as_bytes())
        .map_err(|e| format!("base64: {e}"))?;
    let out: Vec<u8> = raw
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ key_stream[i % key_stream.len()])
        .collect();
    String::from_utf8(out).map_err(|_| "非合法 UTF-8（密钥不对）".to_string())
}

/// MOUFLON 解密：**先反转、失败回落正序**（兼容新旧格式），以 UTF-8 合法性判成功。
pub fn decode_mouflon(token: &str, key_stream: &[u8]) -> Result<String, String> {
    if let Ok(s) = decode_inner(token, key_stream, true) {
        return Ok(s);
    }
    decode_inner(token, key_stream, false)
}

/// 把 MOUFLON 加密的分片 URL 解密回明文 URL（只替换 token 段，query 保留）。
pub fn decrypt_segment_url(encoded_url: &str, key_stream: &[u8]) -> Result<String, String> {
    let enc = extract_encrypted(encoded_url).ok_or_else(|| "无法从 URL 提取加密串".to_string())?;
    let plain = decode_mouflon(&enc, key_stream)?;
    Ok(encoded_url.replace(&enc, &plain))
}

// ---------------------------------------------------------------------------
// 通用结构
// ---------------------------------------------------------------------------

/// 分片字节范围（`EXT-X-BYTERANGE`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    /// 长度。
    pub length: u64,
    /// 起始偏移；`None` 表示紧接上一段。
    pub offset: Option<u64>,
}

impl ByteRange {
    /// 生成 `Range: bytes=a-b` 头值（`offset` 缺省按 0 处理，由调用方回填上一段末尾）。
    pub fn range_header(&self, resolved_offset: u64) -> String {
        let start = self.offset.unwrap_or(resolved_offset);
        format!("bytes={}-{}", start, start + self.length.saturating_sub(1))
    }
}

/// key 加密方法。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyMethod {
    /// 未加密。
    None,
    /// AES-128/192/256-CBC（按 key 长度定强度）。
    Aes128,
    /// SAMPLE-AES（首版不支持，判为不可录）。
    SampleAes,
    /// 其它未知方法。
    Other(String),
}

/// `EXT-X-KEY` 解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsKey {
    /// 方法。
    pub method: KeyMethod,
    /// key 的 URI（已按清单基准解析为绝对 URL）。
    pub uri: Option<String>,
    /// `IV=0x...` 显式 IV（右对齐 16 字节）。
    pub iv: Option<[u8; 16]>,
    /// `KEYFORMAT`（空表示标准 identity）。
    pub key_format: Option<String>,
}

impl HlsKey {
    /// 是否加密。
    pub fn is_encrypted(&self) -> bool {
        !matches!(self.method, KeyMethod::None)
    }
}

/// 归一化后的分片描述（跨协议统一序号空间，对齐 09§6.3）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsSegment {
    /// 归一化序号 = `MEDIA-SEQUENCE + 清单内偏移`，单调递增。
    pub seq: u64,
    /// 分片绝对 URL（MOUFLON 已解密）。
    pub url: String,
    /// `EXTINF` 时长（毫秒，未知为 0）。
    pub duration_ms: u64,
    /// `EXT-X-BYTERANGE`。
    pub byte_range: Option<ByteRange>,
    /// 该分片前有 `EXT-X-DISCONTINUITY`。
    pub discontinuity: bool,
    /// 该分片对应的 init 段绝对 URL；**仅在 init 发生变化时**为 `Some`，
    /// `None` 表示沿用上一分片的 init。
    pub init: Option<String>,
    /// 该分片适用的 key（`None` 表示不加密）。
    pub key: Option<HlsKey>,
    /// 该分片适用的 BIGO 保护头 seed（`#EXT-X-BIGO-WEB-PROTECTION:VERSION=1,SEED=N`）。
    ///
    /// `Some(seed)` 表示前两个 188 字节 TS 包、每包前 16 字节被 xorshift
    /// 掩码 XOR 过，下载后必须调用 [`restore_bigo_web_protection`] 还原；
    /// `None` 表示普通分片。
    pub bigo_web_protection: Option<u32>,
}

/// media playlist 解析结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaPlaylist {
    /// `EXT-X-VERSION`。
    pub version: Option<u32>,
    /// `EXT-X-TARGETDURATION`（毫秒）；缺省时按最长分片兜底。
    pub target_duration_ms: u64,
    /// `EXT-X-MEDIA-SEQUENCE`。
    pub media_sequence: u64,
    /// `EXT-X-DISCONTINUITY-SEQUENCE`。
    pub discontinuity_sequence: Option<u64>,
    /// 分片列表（按清单顺序）。
    pub segments: Vec<HlsSegment>,
    /// 是否出现 `EXT-X-ENDLIST`（点播/结束）。
    pub end_list: bool,
    /// `EXT-X-PLAYLIST-TYPE`（VOD/EVENT）。
    pub playlist_type: Option<String>,
}

impl MediaPlaylist {
    /// 最后一片的结束序号（`seq` 为闭区间末值；空清单返回 `media_sequence`）。
    pub fn last_seq(&self) -> u64 {
        self.segments
            .last()
            .map(|s| s.seq)
            .unwrap_or(self.media_sequence)
    }

    /// 取 `seq > after` 的分片（差集，喂 L3 缺口账本）。
    pub fn segments_after(&self, after: u64) -> impl Iterator<Item = &HlsSegment> {
        self.segments.iter().filter(move |s| s.seq > after)
    }
}

/// master 清单里的一个变体。
#[derive(Debug, Clone, PartialEq)]
pub struct Variant {
    /// 变体 media playlist 绝对 URL。
    pub url: String,
    /// `BANDWIDTH`。
    pub bandwidth: u64,
    /// `AVERAGE-BANDWIDTH`。
    pub average_bandwidth: Option<u64>,
    /// `RESOLUTION=WxH`。
    pub resolution: Option<(u32, u32)>,
    /// `CODECS`（原样，可能含逗号）。
    pub codecs: Option<String>,
    /// `FRAME-RATE`。
    pub frame_rate: Option<f64>,
}

impl Variant {
    /// 短边像素（无 `RESOLUTION` 为 `None`）；选清晰度时用它对齐竖屏/横屏。
    pub fn short_side(&self) -> Option<u32> {
        self.resolution.map(|(w, h)| w.min(h))
    }
}

/// 变体选择策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VariantPolicy {
    /// 最高带宽。
    HighestBitrate,
    /// 清单里第一个。
    First,
    /// 最接近该短边像素（无 `RESOLUTION` 的变体不参与，全无则退回最高带宽）。
    MaxHeight(u32),
}

/// master 清单解析结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MasterPlaylist {
    /// 变体列表（按清单顺序）。
    pub variants: Vec<Variant>,
    /// `#EXT-X-MOUFLON:PSCH:<scheme>:<pkey>` 的全部参数对。
    pub mouflon_pairs: Vec<(String, String)>,
}

// ---------------------------------------------------------------------------
// 解析入口
// ---------------------------------------------------------------------------

/// 清单类型。
#[derive(Debug, Clone, PartialEq)]
pub enum Playlist {
    /// master（含 `EXT-X-STREAM-INF`）。
    Master(MasterPlaylist),
    /// media（含 `EXTINF`）。
    Media(MediaPlaylist),
}

impl Playlist {
    /// 取 media（master 返回 `None`）。
    pub fn as_media(&self) -> Option<&MediaPlaylist> {
        match self {
            Playlist::Media(m) => Some(m),
            Playlist::Master(_) => None,
        }
    }

    /// 取 master（media 返回 `None`）。
    pub fn as_master(&self) -> Option<&MasterPlaylist> {
        match self {
            Playlist::Master(m) => Some(m),
            Playlist::Media(_) => None,
        }
    }
}

/// 解析任意清单（自动判 master / media）。
///
/// - `base_url`：清单自身的绝对 URL，用于把相对分片/变体路径解析成绝对地址；
/// - `keys`：MOUFLON 密钥表，`None` 时加密分片 URL 保持原样（由调用方判不可录）。
pub fn parse_playlist(
    text: &str,
    base_url: &str,
    keys: Option<&MouflonKeys>,
) -> Result<Playlist, M3u8Error> {
    if text.len() > MAX_PLAYLIST_BYTES {
        return Err(M3u8Error::BadTag(format!(
            "清单超过 {MAX_PLAYLIST_BYTES} 字节"
        )));
    }
    let lines = normalize_lines(text);
    if !lines.first().is_some_and(|l| l == "#EXTM3U") {
        return Err(M3u8Error::NotPlaylist);
    }
    let has_master = lines.iter().any(|l| l.starts_with("#EXT-X-STREAM-INF:"));
    let has_media = lines.iter().any(|l| l.starts_with("#EXTINF:"));
    match (has_master, has_media) {
        (true, true) => Err(M3u8Error::MixedPlaylist),
        (true, false) => parse_master(&lines, base_url).map(Playlist::Master),
        (false, _) => parse_media(&lines, base_url, keys).map(Playlist::Media),
    }
}

/// 解析 media playlist。
pub fn parse_media_playlist(
    text: &str,
    base_url: &str,
    keys: Option<&MouflonKeys>,
) -> Result<MediaPlaylist, M3u8Error> {
    let lines = normalize_lines(text);
    if !lines.first().is_some_and(|l| l == "#EXTM3U") {
        return Err(M3u8Error::NotPlaylist);
    }
    parse_media(&lines, base_url, keys)
}

/// 解析 master playlist。
pub fn parse_master_playlist(text: &str, base_url: &str) -> Result<MasterPlaylist, M3u8Error> {
    let lines = normalize_lines(text);
    if !lines.first().is_some_and(|l| l == "#EXTM3U") {
        return Err(M3u8Error::NotPlaylist);
    }
    parse_master(&lines, base_url)
}

/// 统一换行 + 去行首尾空白 + 去 BOM + 去空行。
///
/// 返回 owned `String`：换行归一化会产生临时串，借用出去活不过函数体。
fn normalize_lines(text: &str) -> Vec<String> {
    text.trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// 引号感知的属性切分：`CODECS="avc1,aac"` 的值内含逗号，不能按逗号裸切。
pub fn attributes(raw: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut quoted = false;
    let bytes = raw.as_bytes();
    for i in 0..=bytes.len() {
        if i < bytes.len() && bytes[i] == b'"' {
            quoted = !quoted;
        }
        if i == bytes.len() || (bytes[i] == b',' && !quoted) {
            if let Some((k, v)) = raw[start..i].split_once('=') {
                let v = v.trim();
                let v = v.trim_matches('"');
                out.push((k.trim().to_string(), v.to_string()));
            }
            start = i + 1;
        }
    }
    out
}

/// 取属性值。
fn attr<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

/// 把清单里的相对地址解析成绝对 URL，并拒绝非 http(s)、空 host、带 userinfo 的地址
/// （对齐 21§1.4「静态地址抓取安全」）。
pub fn resolve_url(base_url: &str, raw: &str) -> Result<String, M3u8Error> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(M3u8Error::BadUrl("空地址".into()));
    }
    let base =
        url::Url::parse(base_url).map_err(|e| M3u8Error::BadUrl(format!("{base_url}: {e}")))?;
    let joined = base
        .join(raw)
        .map_err(|e| M3u8Error::BadUrl(format!("{raw}: {e}")))?;
    if !matches!(joined.scheme(), "http" | "https") {
        return Err(M3u8Error::BadUrl(format!("{raw}: 仅允许 http(s)")));
    }
    if joined.host_str().is_none_or(str::is_empty) {
        return Err(M3u8Error::BadUrl(format!("{raw}: 缺 host")));
    }
    if !joined.username().is_empty() || joined.password().is_some() {
        return Err(M3u8Error::BadUrl(format!("{raw}: 不允许内嵌凭据")));
    }
    Ok(joined.to_string())
}

/// 解析 `EXTINF` 时长文本（`6.00000,` / `6`）→ 毫秒。
fn parse_extinf_ms(raw: &str) -> u64 {
    let v = raw.split(',').next().unwrap_or("").trim();
    v.parse::<f64>()
        .map(|secs| (secs.max(0.0) * 1000.0).round() as u64)
        .unwrap_or(0)
}

/// 解析 `IV=0x...` 十六进制，**右对齐**到 16 字节（左侧补 0）。
pub fn parse_iv_hex(raw: &str) -> Option<[u8; 16]> {
    let h = raw.trim().trim_start_matches("0x").trim_start_matches("0X");
    if h.is_empty() || !h.len().is_multiple_of(2) {
        return None;
    }
    let bytes: Vec<u8> = (0..h.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&h[i..i + 2], 16))
        .collect::<Result<_, _>>()
        .ok()?;
    let mut iv = [0u8; 16];
    let take = bytes.len().min(16);
    iv[16 - take..].copy_from_slice(&bytes[bytes.len() - take..]);
    Some(iv)
}

/// 解析 `EXT-X-BYTERANGE:<len>[@<offset>]`。
fn parse_byte_range(raw: &str) -> Option<ByteRange> {
    let raw = raw.trim();
    match raw.split_once('@') {
        Some((len, off)) => Some(ByteRange {
            length: len.trim().parse().ok()?,
            offset: Some(off.trim().parse().ok()?),
        }),
        None => Some(ByteRange {
            length: raw.parse().ok()?,
            offset: None,
        }),
    }
}

/// 还原 BIGO `#EXT-X-BIGO-WEB-PROTECTION:VERSION=1` 的分片头。
///
/// 精确对齐 `refs/bigo-live-recorder/internal/bigo/hls.go:374-391`
///（`restoreBigoHeaders`）：每段**前两个 188 字节 TS 包、每包前 16 字节**各用
/// 一套 xorshift 状态做 XOR：
///
/// ```text
/// state = seed ^ ((packet + 1) * 2654435769)
/// state == 0 → 1831565813
/// 每字节：state ^= state << 13; state ^= state >> 17; state ^= state << 5
///         mask = state as u8; mask == 0 → 165
/// ```
///
/// `prefix` 允许短于 `2 * 188`：只处理完整存在的包头，绝不 panic。
pub fn restore_bigo_web_protection(prefix: &mut [u8], seed: u32) {
    for packet in 0u32..2 {
        let start = packet as usize * 188;
        if prefix.len() < start + 16 {
            break;
        }
        let mut state = seed ^ (packet + 1).wrapping_mul(2_654_435_769);
        if state == 0 {
            state = 1_831_565_813;
        }
        for offset in 0..16 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let mut mask = state as u8;
            if mask == 0 {
                mask = 165;
            }
            prefix[start + offset] ^= mask;
        }
    }
}

/// media playlist 主体解析。
fn parse_media(
    lines: &[String],
    base_url: &str,
    keys: Option<&MouflonKeys>,
) -> Result<MediaPlaylist, M3u8Error> {
    let mut out = MediaPlaylist::default();
    let mut seq: u64 = 0;
    let mut pending_duration_ms = 0u64;
    let mut pending_discontinuity = false;
    let mut pending_range: Option<ByteRange> = None;
    let mut current_key: Option<HlsKey> = None;
    let mut current_init: Option<String> = None;
    let mut last_pushed_init: Option<String> = None;
    let mut current_ks: Option<Vec<u8>> = None;
    let mut current_bigo_seed: Option<u32> = None;
    let mut pending_mouflon_uri: Option<String> = None;
    let mut max_duration_ms = 0u64;

    for line in lines {
        if let Some(rest) = line.strip_prefix("#EXT-X-VERSION:") {
            out.version = rest.trim().parse().ok();
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            let secs: u64 = rest
                .trim()
                .parse()
                .map_err(|_| M3u8Error::BadTag(format!("TARGETDURATION {rest}")))?;
            if secs == 0 {
                return Err(M3u8Error::BadTag("TARGETDURATION 为 0".into()));
            }
            out.target_duration_ms = secs * 1000;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            if !out.segments.is_empty() {
                return Err(M3u8Error::BadTag("MEDIA-SEQUENCE 出现在分片之后".into()));
            }
            out.media_sequence = rest
                .trim()
                .parse()
                .map_err(|_| M3u8Error::BadTag(format!("MEDIA-SEQUENCE {rest}")))?;
            seq = out.media_sequence;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-DISCONTINUITY-SEQUENCE:") {
            if !out.segments.is_empty() {
                return Err(M3u8Error::BadTag(
                    "DISCONTINUITY-SEQUENCE 出现在分片之后".into(),
                ));
            }
            out.discontinuity_sequence = rest.trim().parse().ok();
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-PLAYLIST-TYPE:") {
            out.playlist_type = Some(rest.trim().to_string());
            continue;
        }
        if line == "#EXT-X-DISCONTINUITY" {
            pending_discontinuity = true;
            continue;
        }
        if line == "#EXT-X-ENDLIST" {
            out.end_list = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            pending_duration_ms = parse_extinf_ms(rest);
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            pending_range = parse_byte_range(rest);
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            let attrs = attributes(rest);
            if let Some(uri) = attr(&attrs, "URI") {
                let resolved = resolve_url(base_url, uri)?;
                current_init = Some(resolved);
            }
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("#EXT-X-KEY:")
            .or_else(|| line.strip_prefix("#EXT-X-SESSION-KEY:"))
        {
            let attrs = attributes(rest);
            let method = match attr(&attrs, "METHOD").unwrap_or("NONE") {
                "NONE" => KeyMethod::None,
                m if m.eq_ignore_ascii_case("AES-128") => KeyMethod::Aes128,
                m if m.eq_ignore_ascii_case("SAMPLE-AES") => KeyMethod::SampleAes,
                other => KeyMethod::Other(other.to_string()),
            };
            if matches!(method, KeyMethod::None) {
                current_key = None;
            } else {
                let uri = match attr(&attrs, "URI") {
                    Some(u) => Some(resolve_url(base_url, u)?),
                    None => None,
                };
                current_key = Some(HlsKey {
                    method,
                    uri,
                    iv: attr(&attrs, "IV").and_then(parse_iv_hex),
                    key_format: attr(&attrs, "KEYFORMAT").map(str::to_string),
                });
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-BIGO-WEB-PROTECTION:") {
            // 对齐 bigo-live-recorder `hls.go:210-220`：只接受 VERSION=1，
            // 非法 SEED 直接判整份清单不可录（拿错 seed 解出来就是花屏）。
            let attrs = attributes(rest);
            if attr(&attrs, "VERSION") != Some("1") {
                return Err(M3u8Error::BadTag(format!(
                    "不支持的 BIGO 保护头版本: {rest}"
                )));
            }
            let seed = attr(&attrs, "SEED")
                .and_then(|v| v.trim().parse::<u32>().ok())
                .ok_or_else(|| M3u8Error::BadTag(format!("BIGO 保护头 SEED 非法: {rest}")))?;
            // seed 作用于后续分片，直到被新标记覆盖（对齐参考实现）。
            current_bigo_seed = Some(seed);
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MOUFLON:PSCH:") {
            // 形如 `v2:<pkey>`；pkey 取冒号后最后一段。
            if let Some((_scheme, pkey)) = rest.split_once(':') {
                current_ks = keys.and_then(|k| k.key_stream(pkey));
            }
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("#EXT-X-MOUFLON:URI:")
            .or_else(|| line.strip_prefix("#EXT-X-MOUFLON:FILE:"))
        {
            // 未知 pkey（或根本没有任何密钥）→ 该流不可录。绝不把密文 URL 直接拿去下，
            // 那样只会拿到 404 并浪费一整轮重试（21§2.3「未知 pkey = 告警停录」）。
            if current_ks.is_none() {
                return Err(M3u8Error::Mouflon(format!(
                    "缺少 pkey 密钥，无法解密分片名：{}",
                    rest.trim()
                )));
            }
            pending_mouflon_uri = Some(rest.trim().to_string());
            continue;
        }
        if line.starts_with('#') {
            continue;
        }

        // 普通分片行
        let raw_url = match pending_mouflon_uri.take() {
            Some(raw) => {
                let absolute = if raw.starts_with("http://") || raw.starts_with("https://") {
                    raw
                } else if raw.starts_with("//") {
                    format!("https:{raw}")
                } else {
                    format!("https://{raw}")
                };
                match current_ks.as_deref() {
                    Some(ks) => decrypt_segment_url(&absolute, ks)
                        .map_err(|e| M3u8Error::Mouflon(format!("{absolute}: {e}")))?,
                    None => absolute,
                }
            }
            None => resolve_url(base_url, line)?,
        };

        let init_changed = current_init != last_pushed_init;
        let seg_init = if init_changed {
            last_pushed_init.clone_from(&current_init);
            current_init.clone()
        } else {
            None
        };

        if pending_duration_ms > max_duration_ms {
            max_duration_ms = pending_duration_ms;
        }
        out.segments.push(HlsSegment {
            seq,
            url: raw_url,
            duration_ms: pending_duration_ms,
            byte_range: pending_range.take(),
            discontinuity: std::mem::take(&mut pending_discontinuity),
            init: seg_init,
            key: current_key.clone(),
            bigo_web_protection: current_bigo_seed,
        });
        seq = seq
            .checked_add(1)
            .ok_or_else(|| M3u8Error::BadTag("分片序号溢出".into()))?;
        pending_duration_ms = 0;
    }

    if out.target_duration_ms == 0 {
        out.target_duration_ms = max_duration_ms.max(1000);
    }
    Ok(out)
}

/// master playlist 主体解析。
fn parse_master(lines: &[String], base_url: &str) -> Result<MasterPlaylist, M3u8Error> {
    let mut out = MasterPlaylist::default();
    let mut pending: Option<Variant> = None;

    for line in lines {
        if let Some(rest) = line.strip_prefix("#EXT-X-MOUFLON:PSCH:") {
            if let Some((scheme, pkey)) = rest.split_once(':') {
                out.mouflon_pairs
                    .push((scheme.trim().to_string(), pkey.trim().to_string()));
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let attrs = attributes(rest);
            let bandwidth = attr(&attrs, "BANDWIDTH")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0u64);
            let resolution = attr(&attrs, "RESOLUTION").and_then(|v| {
                let (w, h) = v.split_once('x')?;
                Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
            });
            pending = Some(Variant {
                url: String::new(),
                bandwidth,
                average_bandwidth: attr(&attrs, "AVERAGE-BANDWIDTH").and_then(|v| v.parse().ok()),
                resolution,
                codecs: attr(&attrs, "CODECS").map(str::to_string),
                frame_rate: attr(&attrs, "FRAME-RATE").and_then(|v| v.parse().ok()),
            });
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        match pending.take() {
            Some(mut v) => {
                v.url = resolve_url(base_url, line)?;
                out.variants.push(v);
            }
            None => return Err(M3u8Error::BadTag(format!("变体行缺少 STREAM-INF：{line}"))),
        }
    }

    if let Some(_orphan) = pending {
        return Err(M3u8Error::BadTag("STREAM-INF 缺少变体 URL".into()));
    }
    if out.variants.is_empty() {
        return Err(M3u8Error::NoVariant);
    }
    Ok(out)
}

/// 按策略选变体。
///
/// `MaxHeight(h)` 语义（对齐 10§7.5.2 双向回退）：优先取短边 ≤ h 中最接近的；
/// 全部高于 h 时取最接近的；无任何 `RESOLUTION` 时退回最高带宽。
pub fn select_variant(master: &MasterPlaylist, policy: VariantPolicy) -> Option<&Variant> {
    let variants = &master.variants;
    if variants.is_empty() {
        return None;
    }
    match policy {
        VariantPolicy::First => variants.first(),
        VariantPolicy::HighestBitrate => variants.iter().max_by_key(|v| v.bandwidth),
        VariantPolicy::MaxHeight(target) => {
            let at_or_below = variants
                .iter()
                .filter(|v| v.short_side().is_some_and(|h| h <= target))
                .max_by_key(|v| (v.short_side().unwrap_or(0), v.bandwidth));
            let at_or_above = variants
                .iter()
                .filter(|v| v.short_side().is_some_and(|h| h >= target))
                .min_by(|a, b| {
                    a.short_side()
                        .cmp(&b.short_side())
                        .then_with(|| b.bandwidth.cmp(&a.bandwidth))
                });
            at_or_below
                .or(at_or_above)
                .or_else(|| variants.iter().max_by_key(|v| v.bandwidth))
        }
    }
}

/// master 清单是否提供指定编码族的变体（对齐 StripchatRecorder `master_playlist_offers_codec`）。
///
/// 只有「至少一个变体声明了 CODECS 且没有任何变体命中该编码族」才返回 `false`；
/// 完全没有 CODECS 声明（旧格式）无法判断，返回 `true` 以免误回退。
pub fn master_offers_codec(playlist: &str, codec: &str) -> bool {
    let prefixes: &[&str] = if codec.eq_ignore_ascii_case("AV1") {
        &["av01"]
    } else if codec.eq_ignore_ascii_case("H265") {
        &["hvc1", "hev1"]
    } else {
        &["avc1", "avc2", "avc3"]
    };
    let mut declared_any = false;
    for line in normalize_lines(playlist) {
        let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") else {
            continue;
        };
        // CODECS 值内含逗号（视频+音频），必须整体取值
        let Some(codecs) = attrs
            .find("CODECS=\"")
            .and_then(|start| attrs[start + "CODECS=\"".len()..].split('"').next())
        else {
            continue;
        };
        declared_any = true;
        if codecs
            .split(',')
            .map(str::trim)
            .any(|tok| prefixes.iter().any(|p| tok.starts_with(p)))
        {
            return true;
        }
    }
    !declared_any
}

/// 条目快照必须把 pdkey 与 keystream 两种来源都列出来，且内置标记正确。
#[test]
fn entries_cover_pdkey_and_keystream_sources() {
    let mut k = MouflonKeys::builtin();
    assert_eq!(k.entries().len(), 4, "内置 4 条");
    assert!(k.entries().iter().all(|e| e.builtin), "内置条目都要标记");

    k.insert_pdkey("manual", "pd-manual");
    k.insert_keystream_hex("ksonly", "00112233445566778899aabbccddeeff")
        .expect("合法 hex");
    let all = k.entries();
    assert_eq!(all.len(), 6);
    // 按 pkey 升序，且只有 keystream 的条目 pdkey 为 None
    let pkeys: Vec<&str> = all.iter().map(|e| e.pkey.as_str()).collect();
    let mut sorted = pkeys.clone();
    sorted.sort_unstable();
    assert_eq!(pkeys, sorted, "必须按 pkey 升序");
    let ks = all.iter().find(|e| e.pkey == "ksonly").expect("存在");
    assert_eq!(ks.pdkey, None);
    assert!(ks.has_keystream);
    assert!(!ks.builtin);
    let manual = all.iter().find(|e| e.pkey == "manual").expect("存在");
    assert_eq!(manual.pdkey.as_deref(), Some("pd-manual"));
    assert!(!manual.has_keystream, "只有 pdkey 时没有 keystream");
}

/// 删一条要同时清掉 pdkey 与 keystream，且内置条目也能删。
///
/// 内置能删是刻意的：线上换 pkey 后旧内置条目会「匹配成功但解不开」，
/// 用户必须能手动清掉。
#[test]
fn remove_drops_both_material_kinds() {
    let mut k = MouflonKeys::builtin();
    let first = BUILTIN_KEYS[0].0;
    assert!(k.remove(first), "内置条目也必须可删");
    assert!(!k.contains(first));
    assert_eq!(k.len(), 3);
    assert!(!k.remove(first), "重复删除返回 false");

    k.insert_pdkey("both", "pd");
    k.insert_keystream_hex("both", "00112233445566778899aabbccddeeff")
        .expect("合法");
    assert!(k.remove("both"));
    assert!(!k.contains("both"), "pdkey 与 keystream 要一起清掉");
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    const BASE: &str = "https://cdn.example/hls/room/master.m3u8";

    #[test]
    fn rejects_non_playlist() {
        assert_eq!(
            parse_playlist("<html>oops</html>", BASE, None),
            Err(M3u8Error::NotPlaylist)
        );
    }

    #[test]
    fn media_playlist_seq_is_normalized() {
        let text = "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:4\n\
                    #EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:3.5,\nseg100.ts\n\
                    #EXTINF:4.0,\nseg101.ts\n#EXT-X-ENDLIST\n";
        let p = parse_media_playlist(text, BASE, None).unwrap();
        assert_eq!(p.media_sequence, 100);
        assert_eq!(p.segments.len(), 2);
        assert_eq!(p.segments[0].seq, 100);
        assert_eq!(p.segments[1].seq, 101);
        assert_eq!(p.segments[0].duration_ms, 3500);
        assert_eq!(p.segments[1].url, "https://cdn.example/hls/room/seg101.ts");
        assert_eq!(p.target_duration_ms, 4000);
        assert!(p.end_list);
        assert_eq!(p.last_seq(), 101);
    }

    #[test]
    fn discontinuity_and_init_change_are_per_segment() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n\
                    #EXT-X-MAP:URI=\"init1.mp4\"\n#EXTINF:2,\na.m4s\n\
                    #EXTINF:2,\nb.m4s\n#EXT-X-DISCONTINUITY\n\
                    #EXT-X-MAP:URI=\"init2.mp4\"\n#EXTINF:2,\nc.m4s\n";
        let p = parse_media_playlist(text, BASE, None).unwrap();
        assert_eq!(
            p.segments[0].init.as_deref(),
            Some("https://cdn.example/hls/room/init1.mp4")
        );
        assert_eq!(p.segments[1].init, None, "init 未变不重复给");
        assert!(!p.segments[1].discontinuity);
        assert_eq!(
            p.segments[2].init.as_deref(),
            Some("https://cdn.example/hls/room/init2.mp4")
        );
        assert!(p.segments[2].discontinuity);
    }

    #[test]
    fn key_and_iv_are_parsed() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n\
                    #EXT-X-KEY:METHOD=AES-128,URI=\"https://k.example/key.bin\",IV=0x0102\n\
                    #EXTINF:6,\nenc.ts\n";
        let p = parse_media_playlist(text, BASE, None).unwrap();
        let key = p.segments[0].key.as_ref().unwrap();
        assert_eq!(key.method, KeyMethod::Aes128);
        assert_eq!(key.uri.as_deref(), Some("https://k.example/key.bin"));
        // IV 右对齐：0x0102 → 末两字节 01 02
        let iv = key.iv.unwrap();
        assert_eq!(&iv[..14], &[0u8; 14]);
        assert_eq!(&iv[14..], &[0x01, 0x02]);
    }

    #[test]
    fn key_method_none_clears_encryption() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n\
                    #EXT-X-KEY:METHOD=AES-128,URI=\"k.bin\"\n#EXTINF:6,\na.ts\n\
                    #EXT-X-KEY:METHOD=NONE\n#EXTINF:6,\nb.ts\n";
        let p = parse_media_playlist(text, BASE, None).unwrap();
        assert!(p.segments[0].key.is_some());
        assert!(p.segments[1].key.is_none());
    }

    #[test]
    fn byte_range_parsed_and_header() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n\
                    #EXTINF:6,\n#EXT-X-BYTERANGE:1024@512\nfile.mp4\n\
                    #EXTINF:6,\n#EXT-X-BYTERANGE:100\nfile.mp4\n";
        let p = parse_media_playlist(text, BASE, None).unwrap();
        let br = p.segments[0].byte_range.unwrap();
        assert_eq!(br.length, 1024);
        assert_eq!(br.range_header(0), "bytes=512-1535");
        let br2 = p.segments[1].byte_range.unwrap();
        assert_eq!(br2.offset, None);
        assert_eq!(br2.range_header(1536), "bytes=1536-1635");
    }

    #[test]
    fn master_variants_and_selection() {
        let text = "#EXTM3U\n\
                    #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\"\nlow.m3u8\n\
                    #EXT-X-STREAM-INF:BANDWIDTH=2400000,RESOLUTION=1280x720,CODECS=\"avc1.640028,mp4a.40.2\"\nmid.m3u8\n\
                    #EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=1920x1080,CODECS=\"avc1.64002a,mp4a.40.2\"\nhigh.m3u8\n";
        let m = parse_master_playlist(text, BASE).unwrap();
        assert_eq!(m.variants.len(), 3);
        assert_eq!(m.variants[0].url, "https://cdn.example/hls/room/low.m3u8");
        assert_eq!(m.variants[1].short_side(), Some(720));
        assert_eq!(
            select_variant(&m, VariantPolicy::HighestBitrate)
                .unwrap()
                .bandwidth,
            6_000_000
        );
        assert_eq!(
            select_variant(&m, VariantPolicy::First).unwrap().bandwidth,
            800_000
        );
        // 目标 720：命中 720
        assert_eq!(
            select_variant(&m, VariantPolicy::MaxHeight(720))
                .unwrap()
                .bandwidth,
            2_400_000
        );
        // 目标 500：向下取 360
        assert_eq!(
            select_variant(&m, VariantPolicy::MaxHeight(500))
                .unwrap()
                .bandwidth,
            800_000
        );
        // 目标 4000：全部低于目标 → 取最高的
        assert_eq!(
            select_variant(&m, VariantPolicy::MaxHeight(4000))
                .unwrap()
                .bandwidth,
            6_000_000
        );
    }

    #[test]
    fn master_without_resolution_falls_back_to_bandwidth() {
        let text = "#EXTM3U\n\
                    #EXT-X-STREAM-INF:BANDWIDTH=100\na.m3u8\n\
                    #EXT-X-STREAM-INF:BANDWIDTH=900\nb.m3u8\n";
        let m = parse_master_playlist(text, BASE).unwrap();
        assert_eq!(
            select_variant(&m, VariantPolicy::MaxHeight(720))
                .unwrap()
                .bandwidth,
            900
        );
    }

    #[test]
    fn attributes_handle_quoted_commas() {
        let a = attributes("BANDWIDTH=1,CODECS=\"avc1.4d401e,mp4a.40.2\",RESOLUTION=1x2");
        assert_eq!(attr(&a, "CODECS"), Some("avc1.4d401e,mp4a.40.2"));
        assert_eq!(attr(&a, "RESOLUTION"), Some("1x2"));
        assert_eq!(attr(&a, "BANDWIDTH"), Some("1"));
    }

    #[test]
    fn codec_offer_detection() {
        let master = |codecs: &str| {
            format!(
                "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720,CODECS=\"{codecs}\"\nv.m3u8\n"
            )
        };
        assert!(master_offers_codec(
            &master("av01.0.08M.08,mp4a.40.2"),
            "AV1"
        ));
        assert!(master_offers_codec(
            &master("hvc1.1.6.L120.90,mp4a.40.2"),
            "H265"
        ));
        assert!(master_offers_codec(
            &master("avc1.640028,mp4a.40.2"),
            "h264"
        ));
        assert!(!master_offers_codec(
            &master("avc1.640028,mp4a.40.2"),
            "AV1"
        ));
        assert!(!master_offers_codec(&master("av01.0.08M.08"), "h264"));
        // 无 CODECS 声明 → 无法判断，接受
        let legacy = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=3000000\nv.m3u8\n";
        assert!(master_offers_codec(legacy, "AV1"));
        // 仅音频 token 不算命中
        assert!(!master_offers_codec(&master("mp4a.40.2"), "h264"));
    }

    #[test]
    fn mixed_playlist_is_rejected() {
        let text = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\na.m3u8\n#EXTINF:2,\nb.ts\n";
        assert_eq!(
            parse_playlist(text, BASE, None),
            Err(M3u8Error::MixedPlaylist)
        );
    }

    #[test]
    fn url_resolution_rejects_unsafe() {
        assert!(resolve_url(BASE, "file:///etc/passwd").is_err());
        assert!(resolve_url(BASE, "http://user:pw@host/a.ts").is_err());
        assert_eq!(
            resolve_url(BASE, "//other.example/a.ts").unwrap(),
            "https://other.example/a.ts"
        );
        assert_eq!(
            resolve_url(BASE, "/root/a.ts").unwrap(),
            "https://cdn.example/root/a.ts"
        );
    }

    #[test]
    fn media_sequence_after_segments_is_rejected() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\na.ts\n#EXT-X-MEDIA-SEQUENCE:9\n";
        assert!(parse_media_playlist(text, BASE, None).is_err());
    }

    #[test]
    fn segments_after_returns_only_new() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n\
                    #EXTINF:2,\na.ts\n#EXTINF:2,\nb.ts\n#EXTINF:2,\nc.ts\n";
        let p = parse_media_playlist(text, BASE, None).unwrap();
        let got: Vec<u64> = p.segments_after(10).map(|s| s.seq).collect();
        assert_eq!(got, vec![11, 12]);
    }

    // ---- BIGO 保护头 ----

    #[test]
    fn bigo_protection_seed_scopes_following_segments() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n\
                    #EXTINF:2,\na.ts\n\
                    #EXT-X-BIGO-WEB-PROTECTION:VERSION=1,SEED=123\n\
                    #EXTINF:2,\nb.ts\n#EXTINF:2,\nc.ts\n\
                    #EXT-X-BIGO-WEB-PROTECTION:VERSION=1,SEED=456\n\
                    #EXTINF:2,\nd.ts\n";
        let p = parse_media_playlist(text, BASE, None).unwrap();
        assert_eq!(p.segments[0].bigo_web_protection, None);
        assert_eq!(p.segments[1].bigo_web_protection, Some(123));
        assert_eq!(p.segments[2].bigo_web_protection, Some(123));
        assert_eq!(p.segments[3].bigo_web_protection, Some(456));
    }

    #[test]
    fn bigo_protection_rejects_bad_version_and_seed() {
        let bad_version = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n\
                           #EXT-X-BIGO-WEB-PROTECTION:VERSION=2,SEED=1\n\
                           #EXTINF:2,\na.ts\n";
        assert!(matches!(
            parse_media_playlist(bad_version, BASE, None),
            Err(M3u8Error::BadTag(_))
        ));
        let bad_seed = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n\
                        #EXT-X-BIGO-WEB-PROTECTION:VERSION=1,SEED=nope\n\
                        #EXTINF:2,\na.ts\n";
        assert!(matches!(
            parse_media_playlist(bad_seed, BASE, None),
            Err(M3u8Error::BadTag(_))
        ));
    }

    #[test]
    fn bigo_restore_matches_reference_xorshift() {
        let mut prefix = vec![0u8; 2 * 188];
        restore_bigo_web_protection(&mut prefix, 1);
        // 由参考算法独立计算出的 seed=1 掩码（前 16 字节）。
        assert_eq!(
            &prefix[..16],
            &[
                0x38, 0x3f, 0xff, 0xfa, 0xce, 0xe7, 0xca, 0x0d, 0x1c, 0xcc, 0x25, 0x83, 0x59, 0x92,
                0x4d, 0xee
            ]
        );
        assert_eq!(
            &prefix[188..204],
            &[
                0x13, 0x5c, 0xdb, 0x59, 0xbc, 0xc9, 0xdb, 0xa6, 0x0c, 0x48, 0xf8, 0x3a, 0xeb, 0x67,
                0xe5, 0xa5
            ]
        );
        // 每包第 16 字节之后不动。
        assert!(prefix[16..188].iter().all(|b| *b == 0));
        assert!(prefix[204..].iter().all(|b| *b == 0));
    }

    #[test]
    fn bigo_restore_never_panics_on_short_prefix() {
        let mut short = [0u8; 16];
        restore_bigo_web_protection(&mut short, 42);
        assert!(short.iter().any(|b| *b != 0));
        let mut empty: [u8; 0] = [];
        restore_bigo_web_protection(&mut empty, 42);
    }

    // ---- MOUFLON ----

    /// 用给定 keystream 把明文 token 编码成 MOUFLON 密文（正序）：
    /// 明文逐字节 XOR keystream → base64 标准编码。与 [`decode_mouflon`] 严格互逆。
    fn encode_token(plain: &str, ks: &[u8]) -> String {
        let enc: Vec<u8> = plain
            .as_bytes()
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ ks[i % ks.len()])
            .collect();
        base64::engine::general_purpose::STANDARD.encode(&enc)
    }

    /// 已知向量：`refs/girlcams/app/internal/live/mouflon_test.go:11-26` 的线上样例。
    /// 内置表把 pkey 当 pdkey 用会解出乱码，这条测试是唯一能钉死配对表的断言。
    #[test]
    fn builtin_keys_match_reference_known_vector() {
        let keys = MouflonKeys::builtin();
        let ks = keys
            .key_stream("Fq6m2TO2ZeBkRPm9")
            .expect("内置表必须有该 pkey");
        let plain = decode_mouflon("Qv/Ebb8YVAHNFDRL4JLbgC", &ks).expect("已知向量必须能解");
        assert_eq!(plain, "i3YUnAH3ArJIE3Y4");
    }

    /// keystream 优先于 `sha256(pdkey)`（对齐 `mouflon.go:218-228`）。
    #[test]
    fn recovered_keystream_wins_over_pdkey() {
        let mut keys = MouflonKeys::new();
        keys.insert_pdkey("PK", "pdkey-value");
        let by_pdkey = keys.key_stream("PK").expect("有 pdkey");
        assert_eq!(by_pdkey, sha256(b"pdkey-value"));

        keys.insert_keystream_hex("PK", "00112233445566778899aabbccddeeff")
            .expect("合法 hex");
        let ks = keys.key_stream("PK").expect("有 keystream");
        assert_eq!(ks.len(), 16);
        assert_ne!(ks, by_pdkey, "keystream 必须覆盖 sha256(pdkey)");
    }

    /// 同步服务推全量密钥表时，本地已有条目不能被冲掉
    /// （`mouflon.go:181-203`「本地已有的（含手动）永不覆盖」）。
    #[test]
    fn merge_missing_never_overwrites_local_keys() {
        let mut local = MouflonKeys::new();
        local.insert_pdkey("Ook7quaiNgiyuhai", "manual-pdkey");

        let mut remote = MouflonKeys::new();
        remote.insert_pdkey("Ook7quaiNgiyuhai", "SHOULD_NOT_OVERWRITE");
        remote.insert_pdkey("newPkey1", "pd1");
        remote
            .insert_keystream_hex("newPkey2", "00112233445566778899aabbccddeeff")
            .expect("合法 hex");

        assert_eq!(local.merge_missing(&remote), 2, "只补两个新条目");
        assert_eq!(
            local.key_stream("Ook7quaiNgiyuhai"),
            Some(sha256(b"manual-pdkey")),
            "本地手动补的 pdkey 被覆盖了"
        );
        assert!(local.contains("newPkey1"));
        assert!(local.contains("newPkey2"));
        // 幂等：再合一次没有新增
        assert_eq!(local.merge_missing(&remote), 0);
    }

    /// keystream 比 pdkey 更可信：本地只有 pdkey 时要补上远端 keystream。
    #[test]
    fn merge_missing_upgrades_pdkey_with_keystream() {
        let mut local = MouflonKeys::new();
        local.insert_pdkey("PK", "pdkey-value");
        let mut remote = MouflonKeys::new();
        remote
            .insert_keystream_hex("PK", "ffeeddccbbaa99887766554433221100")
            .expect("合法 hex");

        assert_eq!(local.merge_missing(&remote), 0, "同一 pkey 不算新增条目");
        assert_eq!(
            local.key_stream("PK").map(|k| k.len()),
            Some(16),
            "keystream 必须盖过 sha256(pdkey) 的 32 字节"
        );
    }

    #[test]
    fn mouflon_keys_len_counts_each_pkey_once() {
        let mut keys = MouflonKeys::new();
        keys.insert_pdkey("A", "pd");
        keys.insert_keystream_hex("A", "00112233445566778899aabbccddeeff")
            .expect("合法 hex");
        keys.insert_pdkey("B", "pd");
        assert_eq!(keys.len(), 2);
        assert!(!keys.is_empty());
        assert!(MouflonKeys::new().is_empty());
    }

    #[test]
    fn mouflon_decode_tries_reversed_then_forward() {
        let ks = b"0123456789abcdef".to_vec();
        let token = encode_token("_abc_1.mp4", &ks);
        // 正序编码的 token：先反转会失败，回落正序应成功
        assert_eq!(decode_mouflon(&token, &ks).unwrap(), "_abc_1.mp4");
        // 反转编码的 token：先反转直接成功
        let reversed: String = token.chars().rev().collect();
        assert_eq!(decode_mouflon(&reversed, &ks).unwrap(), "_abc_1.mp4");
    }

    #[test]
    fn keystream_parse_requires_min_len() {
        assert!(parse_keystream_hex("00112233445566778899aabbccddeeff").is_ok());
        assert!(parse_keystream_hex("0011").is_err());
        assert!(parse_keystream_hex("abc").is_err());
    }

    #[test]
    fn builtin_keys_cover_four() {
        let keys = MouflonKeys::builtin();
        assert_eq!(BUILTIN_PKEYS.len(), 4);
        for pkey in BUILTIN_PKEYS {
            assert!(keys.contains(pkey));
            assert_eq!(keys.key_stream(pkey).unwrap().len(), 32, "SHA-256 长度");
        }
    }

    #[test]
    fn mouflon_uri_line_replaces_segment_url() {
        let ks = b"0123456789abcdef".to_vec();
        let enc = encode_token("_realtoken_7.mp4", &ks);
        let mut keys = MouflonKeys::new();
        keys.keystreams.insert("PK1".into(), ks.clone());
        let text = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MOUFLON:PSCH:v2:PK1\n\
             #EXT-X-MOUFLON:URI://cdn.example/hls/room/x_{enc}_7.mp4\n#EXTINF:2,\nplaceholder.m3u8\n"
        );
        let p = parse_media_playlist(&text, BASE, Some(&keys)).unwrap();
        assert_eq!(p.segments.len(), 1);
        assert!(
            p.segments[0].url.contains("_realtoken_7.mp4"),
            "实际 URL: {}",
            p.segments[0].url
        );
        assert!(p.segments[0].url.starts_with("https://cdn.example/"));
    }

    #[test]
    fn mouflon_without_key_is_an_error() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MOUFLON:PSCH:v2:UNKNOWN\n\
                    #EXT-X-MOUFLON:URI://cdn.example/x_abc_1.mp4\n#EXTINF:2,\nph.m3u8\n";
        assert!(matches!(
            parse_media_playlist(text, BASE, Some(&MouflonKeys::new())),
            Err(M3u8Error::Mouflon(_))
        ));
    }

    #[test]
    fn master_collects_mouflon_pairs() {
        let text = "#EXTM3U\n#EXT-X-MOUFLON:PSCH:v2:PKEY1\n\
                    #EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n";
        let m = parse_master_playlist(text, BASE).unwrap();
        assert_eq!(
            m.mouflon_pairs,
            vec![("v2".to_string(), "PKEY1".to_string())]
        );
    }
}
