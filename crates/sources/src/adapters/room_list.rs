//! 在线房间列表的通用条目（跨平台）。
//!
//! 适配器只负责把各自上游的房间列表归一成 [`RoomSummary`]，HTTP 层与前端
//! 只认这一种形状；新增一个「有列表接口」的平台不需要再复制一套响应结构。
//!
//! 没有列表接口的平台（如 fc2 / 长尾站点）不实现 `list_rooms`，
//! 由 `supports_room_list` 显式声明，HTTP 层据此返回明确错误而不是空列表。

/// 一条在线房间摘要。
#[derive(Debug, Clone, serde::Serialize)]
pub struct RoomSummary {
    /// 平台内的稳定 id（主播名 / 房间号），前端用作选择键。
    pub id: String,
    /// 展示名（主播名）。
    pub name: String,
    /// 房间标题。
    pub title: String,
    /// 封面原图 URL（可为空）。
    pub cover: Option<String>,
    /// 用于建房间的规范 URL。
    pub url: String,
    /// 当前人气（没有该字段的平台填 0）。
    pub viewers: u64,
    /// 平台原始状态串（`public` / `private` / …）。
    ///
    /// 这是**可录性**，不是在线与否：私秀（`private`）的主播依然在线。
    pub status: String,
    /// 主播是否在线。
    ///
    /// 列表接口本身就只返回在线房间，所以恒为 `true`；显式给出是为了让前端
    /// 不必拿 `status == "public"` 猜在线（那会把私秀误标成离线）。
    pub online: bool,
    /// 是否分级（成人）房间，前端据此在封面右上角打 19+ 角标。
    ///
    /// 对齐 pandatv APK：列表项 `isAdult=true` 或 `category="adt"` 即置真
    /// （成人认证账号下这类房间才会进榜）。其他平台的列表接口没有等价字段，
    /// 一律填 `false`，不按「站点性质」猜。
    pub adult: bool,
    /// 是否服务端**置顶推广位**（pandatv 列表项 `promotionYN="Y"`）。
    ///
    /// 这类房间被服务端强制排在头部，观看人数可能远低于后面的房间；不标记
    /// 的话前端「观看量排序」看起来像排错了。其他平台一律 `false`。
    pub promoted: bool,
}

/// 该平台是否提供在线房间列表接口。
///
/// 只列**已有参考实现并落到代码**的平台：Chaturbate（联盟 onlinerooms）、
/// Cam4（directoryCams）、CamSoda（browse/react）、Amateur.tv（filteredcams）、
/// Pandatv（`/v1/live`，原 WinkTV）。
pub fn supports_room_list(platform: &str) -> bool {
    matches!(
        platform,
        "chaturbate" | "cam4" | "camsoda" | "amateurtv" | "pandatv" | "soop"
    )
}

/// 2 字母国家码 → 大区（大小写不敏感）。
///
/// 只用于「列表项自带国家码」的平台做本地地区筛选（Chaturbate / CamSoda）。
/// 未知非空国家码归 `other`；空码返回空串（不归任何具体地区）。
pub(crate) fn region_of_country_code(code: &str) -> &'static str {
    const NORTH_AMERICA: &[&str] = &[
        "US", "CA", "MX", "PR", "DO", "GT", "CR", "PA", "CU", "HT", "JM", "TT", "BS", "BB", "BZ",
        "SV", "HN", "NI", "AG", "DM", "GD", "KN", "LC", "VC", "AI", "AW", "BM", "BQ", "CW", "SX",
        "MS", "TC", "VG", "KY", "VI", "GL", "PM",
    ];
    const SOUTH_AMERICA: &[&str] = &[
        "BR", "CO", "AR", "PE", "VE", "CL", "EC", "BO", "PY", "UY", "GY", "SR", "GF", "FK",
    ];
    const EUROPE_RUSSIA: &[&str] = &[
        "AL", "AD", "AT", "BY", "BE", "BA", "BG", "HR", "CY", "CZ", "DK", "EE", "FI", "FR", "DE",
        "GR", "HU", "IS", "IE", "IT", "XK", "LV", "LI", "LT", "LU", "MT", "MD", "MC", "ME", "NL",
        "MK", "NO", "PL", "PT", "RO", "RU", "SM", "RS", "SK", "SI", "ES", "SE", "CH", "UA", "GB",
        "VA",
    ];
    const ASIA: &[&str] = &[
        "CN", "HK", "TW", "JP", "KR", "KP", "MN", "IN", "PK", "BD", "LK", "NP", "BT", "MV", "AF",
        "MM", "TH", "VN", "LA", "KH", "MY", "SG", "ID", "PH", "BN", "TL", "KZ", "UZ", "KG", "TJ",
        "TM", "AE", "SA", "QA", "BH", "KW", "OM", "YE", "IQ", "IR", "IL", "JO", "LB", "SY", "PS",
        "TR", "GE", "AM", "AZ",
    ];
    const AFRICA: &[&str] = &[
        "DZ", "AO", "BJ", "BW", "BF", "BI", "CM", "CV", "CF", "TD", "KM", "CG", "CD", "CI", "DJ",
        "EG", "GQ", "ER", "SZ", "ET", "GA", "GM", "GH", "GN", "GW", "KE", "LS", "LR", "LY", "MG",
        "MW", "ML", "MR", "MU", "MA", "MZ", "NA", "NE", "NG", "RW", "ST", "SN", "SC", "SL", "SO",
        "ZA", "SS", "SD", "TZ", "TG", "TN", "UG", "ZM", "ZW", "EH",
    ];
    const OCEANIA: &[&str] = &[
        "AU", "NZ", "FJ", "PG", "SB", "VU", "NC", "PF", "WS", "TO", "KI", "FM", "MH", "PW", "TV",
        "NR", "GU", "AS", "MP",
    ];
    let c = code.trim().to_ascii_uppercase();
    if c.is_empty() {
        return "";
    }
    let c = c.as_str();
    if NORTH_AMERICA.contains(&c) {
        "northamerica"
    } else if SOUTH_AMERICA.contains(&c) {
        "southamerica"
    } else if EUROPE_RUSSIA.contains(&c) {
        "europe_russia"
    } else if ASIA.contains(&c) {
        "asia"
    } else if AFRICA.contains(&c) {
        "africa"
    } else if OCEANIA.contains(&c) {
        "oceania"
    } else {
        "other"
    }
}

/// 完整国家名 → 大区（大小写不敏感）。
///
/// 只用于 Amateur.tv：`filteredcams` 的 `country` 是完整国家名（`Spain`），没有
/// 2 字母码。字段恰好给 2 字母码时直接走 [`region_of_country_code`]。
/// 未收录的非空国家名归 `other`；空串返回空串（不归任何具体地区）。
pub(crate) fn region_of_country_name(name: &str) -> &'static str {
    const NORTH_AMERICA: &[&str] = &[
        "united states",
        "united states of america",
        "usa",
        "canada",
        "mexico",
        "puerto rico",
        "dominican republic",
        "guatemala",
        "costa rica",
        "panama",
        "cuba",
        "haiti",
        "jamaica",
        "trinidad and tobago",
        "bahamas",
        "barbados",
        "belize",
        "el salvador",
        "honduras",
        "nicaragua",
        "greenland",
    ];
    const SOUTH_AMERICA: &[&str] = &[
        "brazil",
        "colombia",
        "argentina",
        "peru",
        "venezuela",
        "chile",
        "ecuador",
        "bolivia",
        "paraguay",
        "uruguay",
        "guyana",
        "suriname",
        "french guiana",
    ];
    const EUROPE_RUSSIA: &[&str] = &[
        "spain",
        "france",
        "germany",
        "italy",
        "portugal",
        "netherlands",
        "belgium",
        "switzerland",
        "austria",
        "poland",
        "czech republic",
        "czechia",
        "slovakia",
        "hungary",
        "romania",
        "bulgaria",
        "greece",
        "russia",
        "ukraine",
        "belarus",
        "sweden",
        "norway",
        "denmark",
        "finland",
        "iceland",
        "ireland",
        "united kingdom",
        "uk",
        "great britain",
        "england",
        "scotland",
        "wales",
        "northern ireland",
        "croatia",
        "serbia",
        "slovenia",
        "bosnia and herzegovina",
        "montenegro",
        "north macedonia",
        "albania",
        "moldova",
        "lithuania",
        "latvia",
        "estonia",
        "malta",
        "cyprus",
        "luxembourg",
        "andorra",
        "monaco",
        "san marino",
        "liechtenstein",
        "kosovo",
    ];
    const ASIA: &[&str] = &[
        "china",
        "hong kong",
        "taiwan",
        "japan",
        "south korea",
        "korea",
        "north korea",
        "mongolia",
        "india",
        "pakistan",
        "bangladesh",
        "sri lanka",
        "nepal",
        "bhutan",
        "maldives",
        "afghanistan",
        "myanmar",
        "thailand",
        "vietnam",
        "viet nam",
        "laos",
        "cambodia",
        "malaysia",
        "singapore",
        "indonesia",
        "philippines",
        "brunei",
        "timor-leste",
        "kazakhstan",
        "uzbekistan",
        "kyrgyzstan",
        "tajikistan",
        "turkmenistan",
        "united arab emirates",
        "saudi arabia",
        "qatar",
        "bahrain",
        "kuwait",
        "oman",
        "yemen",
        "iraq",
        "iran",
        "israel",
        "jordan",
        "lebanon",
        "syria",
        "palestine",
        "turkey",
        "georgia",
        "armenia",
        "azerbaijan",
    ];
    const AFRICA: &[&str] = &[
        "algeria",
        "angola",
        "benin",
        "botswana",
        "burkina faso",
        "burundi",
        "cameroon",
        "cape verde",
        "central african republic",
        "chad",
        "comoros",
        "congo",
        "democratic republic of the congo",
        "ivory coast",
        "cote d'ivoire",
        "djibouti",
        "egypt",
        "equatorial guinea",
        "eritrea",
        "eswatini",
        "ethiopia",
        "gabon",
        "gambia",
        "ghana",
        "guinea",
        "guinea-bissau",
        "kenya",
        "lesotho",
        "liberia",
        "libya",
        "madagascar",
        "malawi",
        "mali",
        "mauritania",
        "mauritius",
        "morocco",
        "mozambique",
        "namibia",
        "niger",
        "nigeria",
        "rwanda",
        "sao tome and principe",
        "senegal",
        "seychelles",
        "sierra leone",
        "somalia",
        "south africa",
        "south sudan",
        "sudan",
        "tanzania",
        "togo",
        "tunisia",
        "uganda",
        "zambia",
        "zimbabwe",
        "western sahara",
    ];
    const OCEANIA: &[&str] = &[
        "australia",
        "new zealand",
        "fiji",
        "papua new guinea",
        "solomon islands",
        "vanuatu",
        "new caledonia",
        "french polynesia",
        "samoa",
        "tonga",
        "kiribati",
        "micronesia",
        "marshall islands",
        "palau",
        "tuvalu",
        "nauru",
        "guam",
        "american samoa",
        "northern mariana islands",
    ];
    let n = name.trim().to_ascii_lowercase();
    if n.is_empty() {
        return "";
    }
    if n.len() == 2 && n.chars().all(|c| c.is_ascii_alphabetic()) {
        return region_of_country_code(&n);
    }
    let n = n.as_str();
    if NORTH_AMERICA.contains(&n) {
        "northamerica"
    } else if SOUTH_AMERICA.contains(&n) {
        "southamerica"
    } else if EUROPE_RUSSIA.contains(&n) {
        "europe_russia"
    } else if ASIA.contains(&n) {
        "asia"
    } else if AFRICA.contains(&n) {
        "africa"
    } else if OCEANIA.contains(&n) {
        "oceania"
    } else {
        "other"
    }
}

/// 地区筛选匹配。
///
/// `other` 兜住非洲/大洋洲这类平台不单列的区（Chaturbate 上游只有 5 个 region
/// 值）；平台自己声明了 `africa`/`oceania` 时也能精确命中。
pub(crate) fn region_matches(region: &str, actual: &str) -> bool {
    if region.is_empty() || region == "all" {
        return true;
    }
    if region == "other" {
        return matches!(actual, "other" | "africa" | "oceania");
    }
    region == actual
}
