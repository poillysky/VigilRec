//! 抖音 webcast 接口 a_bogus 签名（纯算法，无网络）。
//!
//! 逐函数对齐主参考 `refs/streamget/streamget/platforms/douyin/ab_sign.py`
//! （SM3 / 魔改 base64 s0-s4 / RC4 / gener_random / generate_rc4_bb_str / ab_sign），
//! 并已逐元素核对 bb 数组顺序（order[44]）与 b[72] 校验和。
//! 纯函数、只用标准运算；抖音风控算法升级时按新版本同步本文件。
//!
//! 固定参数（与参考一致，勿随意改）：window_env=`1920|1080|1920|1040|0|30|0|0|1872|92|1920|1040|1857|92|1|24|Win32`，
//! suffix=`cus`，arguments=`[0,1,14]`，pageId=`110624`，aid=`6383`，RC4 key=`chr(121)`，
//! 结果用 `s4` 表编码并补一个 `=`。

// ============================ RC4 ============================
fn rc4_encrypt(plaintext: &[u8], key: &[u8]) -> Vec<u8> {
    let mut s: [i32; 256] = [0; 256];
    for (i, v) in s.iter_mut().enumerate() {
        *v = i as i32;
    }
    let mut j: i32 = 0;
    for i in 0..256 {
        j = (j + s[i] + (key[i % key.len()] as i32)) % 256;
        s.swap(i, j as usize);
    }
    let mut i: i32 = 0;
    let mut j: i32 = 0;
    let mut out = Vec::with_capacity(plaintext.len());
    for &ch in plaintext {
        i = (i + 1) % 256;
        j = (j + s[i as usize]) % 256;
        s.swap(i as usize, j as usize);
        let t = (s[i as usize] + s[j as usize]) % 256;
        out.push((s[t as usize] ^ (ch as i32)) as u8);
    }
    out
}

// ============================ SM3 ============================
fn left_rotate(x: u32, n: u32) -> u32 {
    x.rotate_left(n % 32)
}

fn get_tj(j: u32) -> u32 {
    if j < 16 {
        2043430169
    } else if j < 64 {
        2055708042
    } else {
        0
    }
}

fn ff_j(j: u32, x: u32, y: u32, z: u32) -> u32 {
    if j < 16 {
        x ^ y ^ z
    } else if j < 64 {
        (x & y) | (x & z) | (y & z)
    } else {
        0
    }
}

fn gg_j(j: u32, x: u32, y: u32, z: u32) -> u32 {
    if j < 16 {
        x ^ y ^ z
    } else if j < 64 {
        (x & y) | (!x & z)
    } else {
        0
    }
}

fn sm3_compress(reg: &mut [u32; 8], data: &[u8]) {
    let mut w = [0u32; 68];
    for t in 0..16 {
        w[t] = ((data[4 * t] as u32) << 24)
            | ((data[4 * t + 1] as u32) << 16)
            | ((data[4 * t + 2] as u32) << 8)
            | (data[4 * t + 3] as u32);
    }
    for j in 16..68 {
        let a = w[j - 16] ^ w[j - 9] ^ left_rotate(w[j - 3], 15);
        let a = a ^ left_rotate(a, 15) ^ left_rotate(a, 23);
        w[j] = a ^ left_rotate(w[j - 13], 7) ^ w[j - 6];
    }
    let mut w68 = [0u32; 64];
    for j in 0..64 {
        w68[j] = w[j] ^ w[j + 4];
    }
    let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) = (
        reg[0], reg[1], reg[2], reg[3], reg[4], reg[5], reg[6], reg[7],
    );
    for j in 0..64u32 {
        let ss1 = left_rotate(
            left_rotate(a, 12)
                .wrapping_add(e)
                .wrapping_add(left_rotate(get_tj(j), j)),
            7,
        );
        let ss2 = ss1 ^ left_rotate(a, 12);
        let tt1 = ff_j(j, a, b, c)
            .wrapping_add(d)
            .wrapping_add(ss2)
            .wrapping_add(w68[j as usize]);
        let tt2 = gg_j(j, e, f, g)
            .wrapping_add(hh)
            .wrapping_add(ss1)
            .wrapping_add(w[j as usize]);
        d = c;
        c = left_rotate(b, 9);
        b = a;
        a = tt1;
        hh = g;
        g = left_rotate(f, 19);
        f = e;
        e = tt2 ^ left_rotate(tt2, 9) ^ left_rotate(tt2, 17);
    }
    reg[0] ^= a;
    reg[1] ^= b;
    reg[2] ^= c;
    reg[3] ^= d;
    reg[4] ^= e;
    reg[5] ^= f;
    reg[6] ^= g;
    reg[7] ^= hh;
}

/// SM3 摘要（32 字节）。
fn sm3_sum(data: &[u8]) -> Vec<u8> {
    let mut reg: [u32; 8] = [
        1937774191, 1226093241, 388252375, 3666478592, 2842636476, 372324522, 3817729613,
        2969243214,
    ];
    // 填充
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks(64) {
        sm3_compress(&mut reg, chunk);
    }
    let mut out = Vec::with_capacity(32);
    for &c in &reg {
        out.extend_from_slice(&c.to_be_bytes());
    }
    out
}

fn sm3_twice(data: &[u8]) -> Vec<u8> {
    sm3_sum(&sm3_sum(data))
}

// ============================ 魔改 base64 ============================
fn encoding_table(name: &str) -> &'static [u8] {
    match name {
        "s0" => b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/=",
        "s1" => b"Dkdpgh4ZKsQB80/Mfvw36XI1R25+WUAlEi7NLboqYTOPuzmFjJnryx9HVGcaStCe=",
        "s2" => b"Dkdpgh4ZKsQB80/Mfvw36XI1R25-WUAlEi7NLboqYTOPuzmFjJnryx9HVGcaStCe=",
        "s3" => b"ckdp1h4ZKsUB80/Mfvw36XIgR25+WQAlEi7NLboqYTOPuzmFjJnryx9HVGDaStCe",
        "s4" => b"Dkdpgh2ZmsQB80/MfvV36XI1R45-WUAlEixNLwoqYTOPuzKFjJnry79HbGcaStCe",
        _ => b"",
    }
}

fn get_long_int(round: usize, long: &[u8]) -> u32 {
    let base = round * 3;
    let c1 = if base < long.len() {
        long[base] as u32
    } else {
        0
    };
    let c2 = if base + 1 < long.len() {
        long[base + 1] as u32
    } else {
        0
    };
    let c3 = if base + 2 < long.len() {
        long[base + 2] as u32
    } else {
        0
    };
    (c1 << 16) | (c2 << 8) | c3
}

fn result_encrypt(long: &[u8], num: &str) -> Vec<u8> {
    let masks: [u32; 4] = [16515072, 258048, 4032, 63];
    let shifts: [u32; 4] = [18, 12, 6, 0];
    let table = encoding_table(num);
    let total = (long.len() as f64 / 3.0 * 4.0).ceil() as usize;
    let mut out = Vec::with_capacity(total);
    let mut round = 0usize;
    let mut long_int = get_long_int(round, long);
    for i in 0..total {
        if i / 4 != round {
            round += 1;
            long_int = get_long_int(round, long);
        }
        let index = i % 4;
        let char_index = ((long_int & masks[index]) >> shifts[index]) as usize;
        out.push(table[char_index]);
    }
    out
}

// ============================ 随机串 & 主体 ============================
fn gener_random(random_num: i32, option: [i32; 2]) -> [u8; 4] {
    let byte1 = random_num & 255;
    let byte2 = (random_num >> 8) & 255;
    [
        ((byte1 & 170) | (option[0] & 85)) as u8,
        ((byte1 & 85) | (option[0] & 170)) as u8,
        ((byte2 & 170) | (option[1] & 85)) as u8,
        ((byte2 & 85) | (option[1] & 170)) as u8,
    ]
}

fn generate_random_str() -> Vec<u8> {
    let mut bytes = Vec::new();
    for b in gener_random((0.123456789_f64 * 10000.0) as i32, [3, 45]) {
        bytes.push(b);
    }
    for b in gener_random((0.987654321_f64 * 10000.0) as i32, [1, 0]) {
        bytes.push(b);
    }
    for b in gener_random((0.555555555_f64 * 10000.0) as i32, [1, 5]) {
        bytes.push(b);
    }
    bytes
}

fn split_to_bytes(num: u32) -> [u32; 4] {
    [
        (num >> 24) & 255,
        (num >> 16) & 255,
        (num >> 8) & 255,
        num & 255,
    ]
}

fn generate_rc4_bb_str(
    url_search_params: &str,
    user_agent: &str,
    window_env_str: &str,
    suffix: &str,
    arguments: [u32; 3],
) -> Vec<u8> {
    let url_list = sm3_twice(format!("{url_search_params}{suffix}").as_bytes());
    let cus = sm3_twice(suffix.as_bytes());
    let ua_key = [0u8, 1u8, 14u8];
    let ua_rc4 = rc4_encrypt(user_agent.as_bytes(), &ua_key);
    let ua_b64 = result_encrypt(&ua_rc4, "s3");
    let ua = sm3_sum(&ua_b64);

    let start_time: u32 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u32)
        .unwrap_or(0);
    let end_time = start_time + 100;

    let mut b: [u32; 73] = [0; 73];
    b[8] = 3;
    b[10] = end_time;
    b[16] = start_time;
    b[18] = 44;

    let page_id: u32 = 110624;
    let aid: u32 = 6383;

    let stb = split_to_bytes(b[16]);
    b[20] = stb[0];
    b[21] = stb[1];
    b[22] = stb[2];
    b[23] = stb[3];
    b[24] = (b[16] / 256 / 256 / 256 / 256) & 255;
    b[25] = (b[16] / 256 / 256 / 256 / 256 / 256) & 255;

    let arg0 = split_to_bytes(arguments[0]);
    b[26] = arg0[0];
    b[27] = arg0[1];
    b[28] = arg0[2];
    b[29] = arg0[3];

    b[30] = (arguments[1] / 256) & 255;
    b[31] = arguments[1] % 256;

    let arg1 = split_to_bytes(arguments[1]);
    b[32] = arg1[0];
    b[33] = arg1[1];

    let arg2 = split_to_bytes(arguments[2]);
    b[34] = arg2[0];
    b[35] = arg2[1];
    b[36] = arg2[2];
    b[37] = arg2[3];

    b[38] = url_list[21] as u32;
    b[39] = url_list[22] as u32;
    b[40] = cus[21] as u32;
    b[41] = cus[22] as u32;
    b[42] = ua[23] as u32;
    b[43] = ua[24] as u32;

    let etb = split_to_bytes(b[10]);
    b[44] = etb[0];
    b[45] = etb[1];
    b[46] = etb[2];
    b[47] = etb[3];
    b[48] = b[8];
    b[49] = (b[10] / 256 / 256 / 256 / 256) & 255;
    b[50] = (b[10] / 256 / 256 / 256 / 256 / 256) & 255;

    b[51] = page_id;
    let pib = split_to_bytes(page_id);
    b[52] = pib[0];
    b[53] = pib[1];
    b[54] = pib[2];
    b[55] = pib[3];
    b[56] = aid;
    b[57] = aid & 255;
    b[58] = (aid >> 8) & 255;
    b[59] = (aid >> 16) & 255;
    b[60] = (aid >> 24) & 255;

    let win_env = window_env_str.as_bytes();
    b[64] = win_env.len() as u32;
    b[65] = b[64] & 255;
    b[66] = (b[64] >> 8) & 255;
    b[69] = 0;
    b[70] = 0;
    b[71] = 0;

    b[72] = b[18]
        ^ b[20]
        ^ b[26]
        ^ b[30]
        ^ b[38]
        ^ b[40]
        ^ b[42]
        ^ b[21]
        ^ b[27]
        ^ b[31]
        ^ b[35]
        ^ b[39]
        ^ b[41]
        ^ b[43]
        ^ b[22]
        ^ b[28]
        ^ b[32]
        ^ b[36]
        ^ b[23]
        ^ b[29]
        ^ b[33]
        ^ b[37]
        ^ b[44]
        ^ b[45]
        ^ b[46]
        ^ b[47]
        ^ b[48]
        ^ b[49]
        ^ b[50]
        ^ b[24]
        ^ b[25]
        ^ b[52]
        ^ b[53]
        ^ b[54]
        ^ b[55]
        ^ b[57]
        ^ b[58]
        ^ b[59]
        ^ b[60]
        ^ b[65]
        ^ b[66]
        ^ b[70]
        ^ b[71];

    let order: [usize; 44] = [
        18, 20, 52, 26, 30, 34, 58, 38, 40, 53, 42, 21, 27, 54, 55, 31, 35, 57, 39, 41, 43, 22, 28,
        32, 60, 36, 23, 29, 33, 37, 44, 45, 59, 46, 47, 48, 49, 50, 24, 25, 65, 66, 70, 71,
    ];
    let mut bb: Vec<u8> = Vec::with_capacity(order.len() + win_env.len() + 1);
    for &k in &order {
        bb.push(b[k] as u8);
    }
    bb.extend_from_slice(win_env);
    bb.push(b[72] as u8);

    rc4_encrypt(&bb, &[121u8])
}

/// 计算 a_bogus 签名（url_search_params 为 API query 串，不含 ?）。
pub fn ab_sign(url_search_params: &str, user_agent: &str) -> String {
    let window_env_str = "1920|1080|1920|1040|0|30|0|0|1872|92|1920|1040|1857|92|1|24|Win32";
    let body = generate_random_str();
    let mut body2 = generate_rc4_bb_str(
        url_search_params,
        user_agent,
        window_env_str,
        "cus",
        [0, 1, 14],
    );
    let mut combined = body;
    combined.append(&mut body2);
    let mut out = result_encrypt(&combined, "s4");
    out.push(b'=');
    String::from_utf8(out).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sm3_known_vector() {
        // SM3("abc") 标准测试向量
        let d = sm3_sum(b"abc");
        let hex: String = d.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "66c7f0f462eeedd9d1f2d46bdc10e4e24167c4875cf2f7a2297da02b8f4ba8e0"
        );
    }

    #[test]
    fn ab_sign_shape() {
        let s = ab_sign("aid=6383&app_name=douyin_web", "Mozilla/5.0");
        assert!(!s.is_empty());
        assert!(s.ends_with('='), "a_bogus 以 = 结尾");
        // 长度稳定（魔改 base64 对固定长度输入产出固定长度）
        assert_eq!(
            s.len(),
            ab_sign("aid=6383&app_name=douyin_web", "Mozilla/5.0").len()
        );
    }

    #[test]
    fn rc4_roundtrip_consistency() {
        // RC4 是可逆异或流：加密两次相同 key 得到原文
        let k = b"key";
        let p = b"hello world";
        let c1 = rc4_encrypt(p, k);
        let c2 = rc4_encrypt(&c1, k);
        assert_eq!(c2, p.to_vec());
    }

    #[test]
    fn rc4_matches_known_vector() {
        // 对齐 girlscam abogus.rs 的固定向量：证明 RC4 与参考逐字节一致，
        // 而非仅自洽（roundtrip 在错误实现上也能通过）。
        let hex: String = rc4_encrypt(b"Plaintext", b"Key")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(hex, "bbf316e8d940af0ad3");
    }

    #[test]
    fn result_encrypt_s0_is_base64_without_padding() {
        // 对齐 girlscam abogus.rs：s0 表即标准 base64 字母表且不补 "="。
        // "abc" 每 3 字节正好 4 字符 → "YWJj"；"a" 1 字节 → 2 字符 "YQ"。
        assert_eq!(result_encrypt(b"abc", "s0"), b"YWJj".to_vec());
        assert_eq!(result_encrypt(b"a", "s0"), b"YQ".to_vec());
    }
}
