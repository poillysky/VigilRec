//! L1-10 质量索引统一（对齐 05§3.5b）。
//!
//! 把各平台专有质量码统一映射到 OD/UHD/HD/SD/LD 五档（数字索引 0..4，越小越清晰），
//! 并实现「补到 5 档防越界」的选择逻辑。平台侧只需给出「专有码 → 档位」的映射。

/// 统一质量档（越小越清晰）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Quality {
    /// 原画。
    Od = 0,
    /// 超高清。
    Uhd = 1,
    /// 高清。
    Hd = 2,
    /// 标清。
    Sd = 3,
    /// 流畅。
    Ld = 4,
}

impl Quality {
    /// 名称映射表（`QUALITY_MAPPING`）。
    pub fn from_name(name: &str) -> Option<Quality> {
        match name.to_ascii_uppercase().as_str() {
            "OD" => Some(Quality::Od),
            "UHD" => Some(Quality::Uhd),
            "HD" => Some(Quality::Hd),
            "SD" => Some(Quality::Sd),
            "LD" => Some(Quality::Ld),
            _ => None,
        }
    }

    /// 数字索引 0..4 → 档位。
    pub fn from_index(i: usize) -> Option<Quality> {
        match i {
            0 => Some(Quality::Od),
            1 => Some(Quality::Uhd),
            2 => Some(Quality::Hd),
            3 => Some(Quality::Sd),
            4 => Some(Quality::Ld),
            _ => None,
        }
    }

    /// 解析用户输入：可传档名（"HD"）或数字索引（"2"）。
    pub fn parse(s: &str) -> Option<Quality> {
        let t = s.trim();
        if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) {
            t.parse::<usize>().ok().and_then(Quality::from_index)
        } else {
            Quality::from_name(t)
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Quality::Od => "OD",
            Quality::Uhd => "UHD",
            Quality::Hd => "HD",
            Quality::Sd => "SD",
            Quality::Ld => "LD",
        }
    }
}

/// 从播放清单按质量选一条（对齐 `get_stream_url`）：
/// 先把档位补到 5 档（不足则复制最后一条），再按索引取。
pub fn select_by_quality<T: Clone>(mut play_list: Vec<T>, quality: Quality) -> Option<T> {
    if play_list.is_empty() {
        return None;
    }
    while play_list.len() < 5 {
        // 补到最后一条（防越界）
        let last = play_list.last().cloned()?;
        play_list.push(last);
    }
    play_list.get(quality as usize).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_and_index() {
        assert_eq!(Quality::from_name("hd"), Some(Quality::Hd));
        assert_eq!(Quality::from_index(0), Some(Quality::Od));
        assert_eq!(Quality::from_index(7), None);
        assert_eq!(Quality::parse("UHD"), Some(Quality::Uhd));
        assert_eq!(Quality::parse("4"), Some(Quality::Ld));
        assert_eq!(Quality::parse("zzz"), None);
    }

    #[test]
    fn select_pads_to_five() {
        let list = vec!["a", "b"];
        // 索引 0/1 正常，索引 4 会取补出来的最后一条 "b"
        assert_eq!(select_by_quality(list.clone(), Quality::Od), Some("a"));
        assert_eq!(select_by_quality(list.clone(), Quality::Uhd), Some("b"));
        assert_eq!(select_by_quality(list.clone(), Quality::Ld), Some("b"));
        assert_eq!(select_by_quality(Vec::<&str>::new(), Quality::Od), None);
    }

    #[test]
    fn ordering_od_clearest() {
        assert!(Quality::Od < Quality::Ld);
    }
}
