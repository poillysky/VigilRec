//! MTProto 授权密钥握手（`req_pq_multi` → `resPQ` → `req_DH_params` →
//! `server_DH_params_ok` → `set_client_DH_params` → `dh_gen_ok`）。
//!
//! # 为什么握手要自己写
//!
//! `grammers` 之类现成库把这一步藏在 `bot_sign_in` 里，代价是拖进二十多个
//! 传递依赖、还要一份 SQLite 会话库。上传场景只需要「拿到一把 `auth_key`
//! 存进自己的会话文件」，握手本身是一段有明确 RFC 的固定算术，自己写反而
//! 可控：出错时能定位到是 `pq` 分解错、`g_a` 校验错还是 `new_nonce_hash`
//! 对不上，而不是一句 `sign_in failed`。
//!
//! # 六个必须逐字节对齐的点
//!
//! 1. **`nonce` 是 16 字节、`new_nonce` 是 32 字节**，两者都是小端布局的
//!    `int128`/`int256`，但**参与 SHA-1 拼接时按原始字节顺序**，不做端序转换。
//! 2. **`encrypted_data` 的填充目标是 256 字节**（2048 位 RSA），不是
//!    「按密钥长度取整」——`resPQ` 里给的是指纹不是长度，长度只有 256 一种。
//! 3. **`server_DH_params_ok` 的 `encrypted_answer` 末尾 16 字节是
//!    `SHA1(明文)[..16]`**，必须校验；不校验时密钥错了也能算出「看起来正常」
//!    的 `dh_prime`，后面每一步都错得莫名其妙。
//! 4. **`dh_prime` 必须是已知的那一个 2048 位素数**。服务端给的 `dh_prime`
//!    如果不做比对，中间人可以让客户端和它自己算出一把共享密钥。
//! 5. **`g_b` 与 `auth_key` 都取 256 字节定长**，高位为 0 时必须左补零；
//!    少补零会让 `set_client_DH_params` 的字段边界错位。
//! 6. **`new_nonce_hash1` 用的是 `SHA1(new_nonce || 0x01 || aux_hash)[..16]`**，
//!    其中 `aux_hash = SHA1(auth_key)[..8]`。把 `0x01` 写成 `0x00` 或漏掉
//!    `aux_hash` 都会得到一个「长度对但值错」的哈希，表现为 `dh_gen_fail`。

use crate::client::RpcTransport;
use crate::crypto::{
    auth_key_id, big_to_fixed, bytes_to_big, factorize, ige_decrypt, ige_encrypt, mod_pow,
    rsa_encrypt, rsa_pad, sha1, sha1_pair,
};
use crate::keys::PublicKeyTable;
use crate::rpc::{parse_unencrypted, unencrypted_message, MessageId, RpcError};
use crate::session::AuthKey;
use crate::tl::{put_bytes, put_ctor, put_int128, put_int256, put_long, Reader};
use num_bigint::BigUint;
use rand::RngCore;

/// `req_pq_multi#be7e8ef1 nonce:int128 = ResPQ;`
pub const REQ_PQ_MULTI: u32 = 0xbe7e_8ef1;
/// `resPQ#05162463 nonce:int128 server_nonce:int128 pq:bytes server_public_key_fingerprints:Vector<long> = ResPQ;`
pub const RES_PQ: u32 = 0x0516_2463;
/// `req_DH_params#d712e4be nonce:int128 server_nonce:int128 p:bytes q:bytes public_key_fingerprint:long encrypted_data:bytes = Server_DH_Params;`
pub const REQ_DH_PARAMS: u32 = 0xd712_e4be;
/// `server_DH_params_ok#d0e8075c nonce:int128 server_nonce:int128 encrypted_answer:bytes = Server_DH_Params;`
pub const SERVER_DH_PARAMS_OK: u32 = 0xd0e8_075c;
/// `server_DH_params_fail#79cb045d nonce:int128 server_nonce:int128 new_nonce_hash:int128 = Server_DH_Params;`
pub const SERVER_DH_PARAMS_FAIL: u32 = 0x79cb_045d;
/// `set_client_DH_params#f5045f1f nonce:int128 server_nonce:int128 encrypted_data:bytes = Set_client_DH_params_answer;`
pub const SET_CLIENT_DH_PARAMS: u32 = 0xf504_5f1f;
/// `dh_gen_ok#3bcbf734 nonce:int128 server_nonce:int128 new_nonce_hash1:int128 = Set_client_DH_params_answer;`
pub const DH_GEN_OK: u32 = 0x3bcb_f734;
/// `dh_gen_retry#46dc1fb9 ...`
pub const DH_GEN_RETRY: u32 = 0x46dc_1fb9;
/// `dh_gen_fail#a69dae02 ...`
pub const DH_GEN_FAIL: u32 = 0xa69d_ae02;
/// `p_q_inner_data#83c95aec pq:bytes p:bytes q:bytes nonce:int128 server_nonce:int128 new_nonce:int256 = P_Q_inner_data;`
pub const P_Q_INNER_DATA: u32 = 0x83c9_5aec;
/// `server_DH_inner_data#b5890dba nonce:int128 server_nonce:int128 g:int dh_prime:bytes g_a:bytes server_time:int = Server_DH_inner_data;`
pub const SERVER_DH_INNER_DATA: u32 = 0xb589_0dba;
/// `client_DH_inner_data#6643b654 nonce:int128 server_nonce:int128 retry_id:long g_b:bytes = Client_DH_Inner_Data;`
pub const CLIENT_DH_INNER_DATA: u32 = 0x6643_b654;

/// `nonce` 长度。
pub const NONCE_BYTES: usize = 16;
/// `new_nonce` 长度。
pub const NEW_NONCE_BYTES: usize = 32;
/// 授权密钥长度。
pub const AUTH_KEY_BYTES: usize = 256;
/// RSA 加密后的 `encrypted_data` 长度（2048 位密钥）。
pub const RSA_BLOCK_BYTES: usize = 256;
/// 握手用的 `g`（Telegram 固定为 3）。
pub const DH_GENERATOR: u32 = 3;

/// Telegram 认可的 2048 位 `dh_prime`（RFC 3526 group 14）。
///
/// **必须比对**：服务端在 `server_DH_inner_data` 里自带 `dh_prime`，不校验
/// 就等于接受对端指定的群，中间人可以让双方各算一把和自己共享的密钥。
pub const DH_PRIME_HEX: &str = concat!(
    "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74",
    "020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F1437",
    "4FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7ED",
    "EE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3DC2007CB8A163BF05",
    "98DA48361C55D39A69163FA8FD24CF5F83655D23DCA3AD961C62F356208552BB",
    "9ED529077096966D670C354E4ABC9804F1746C08CA18217C32905E462E36CE3B",
    "E39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF695581718",
    "3995497CEA956AE515D2261898FA051015728E5A8AACAA68FFFFFFFFFFFFFFFF"
);

/// 握手错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// 报文里的构造函数不是预期的那个。
    UnexpectedCtor {
        /// 期望。
        want: u32,
        /// 实得。
        got: u32,
    },
    /// `nonce` / `server_nonce` 回显对不上（中间人或重放）。
    NonceMismatch(&'static str),
    /// `pq` 分解失败。
    BadPq(u64),
    /// `server_public_key_fingerprints` 为空。
    NoFingerprint,
    /// 服务端给的 `dh_prime` 不在已知列表里。
    UntrustedPrime,
    /// `g` 不是 3。
    BadGenerator(i32),
    /// `g_a` 越界（`1 < g_a < dh_prime-1` 不成立）。
    BadPublicKey,
    /// `encrypted_answer` 的尾部哈希校验失败。
    AnswerChecksum,
    /// `new_nonce_hash1` 对不上。
    GenHash,
    /// 报文被截断或字段缺失。
    Malformed(&'static str),
    /// 服务端明确拒绝。
    Rejected {
        /// 阶段名。
        stage: &'static str,
    },
    /// 本地公钥表的问题（缺文件、指纹对不上、模数长度不对）。
    ///
    /// 单独一个变体而不是塞进 [`Self::Malformed`]：这条错误发生在报文
    /// 之外，报「报文结构错了」会把排查引向错误方向。
    Key(String),
    /// 底层传输失败（TCP 断开、帧过大、DC 拒绝升级协议）。
    Transport(String),
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnexpectedCtor { want, got } => {
                write!(f, "构造函数不符：期望 {want:#010x}，实得 {got:#010x}")
            }
            Self::NonceMismatch(what) => write!(f, "{what} 回显不一致"),
            Self::BadPq(pq) => write!(f, "pq={pq} 无法分解成两个素数"),
            Self::NoFingerprint => write!(f, "服务端没有给 RSA 指纹"),
            Self::UntrustedPrime => write!(f, "服务端给的 dh_prime 不在已知列表里"),
            Self::BadGenerator(g) => write!(f, "g={g} 不是 3"),
            Self::BadPublicKey => write!(f, "g_a 不在 (1, dh_prime-1) 区间内"),
            Self::AnswerChecksum => write!(f, "server_DH_params_ok 尾部哈希校验失败"),
            Self::GenHash => write!(f, "new_nonce_hash1 对不上（服务端没认可我们的密钥）"),
            Self::Malformed(what) => write!(f, "握手报文结构不完整：{what}"),
            Self::Rejected { stage } => write!(f, "服务端在 {stage} 阶段拒绝"),
            Self::Key(why) => write!(f, "本地 RSA 公钥不可用：{why}"),
            Self::Transport(why) => write!(f, "握手传输失败：{why}"),
        }
    }
}

impl std::error::Error for AuthError {}

impl AuthError {
    /// 稳定的错误码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnexpectedCtor { .. } => "mtproto.auth.unexpected_ctor",
            Self::NonceMismatch(_) => "mtproto.auth.nonce_mismatch",
            Self::BadPq(_) => "mtproto.auth.bad_pq",
            Self::NoFingerprint => "mtproto.auth.no_fingerprint",
            Self::UntrustedPrime => "mtproto.auth.untrusted_prime",
            Self::BadGenerator(_) => "mtproto.auth.bad_generator",
            Self::BadPublicKey => "mtproto.auth.bad_public_key",
            Self::AnswerChecksum => "mtproto.auth.answer_checksum",
            Self::GenHash => "mtproto.auth.gen_hash",
            Self::Malformed(_) => "mtproto.auth.malformed",
            Self::Rejected { .. } => "mtproto.auth.rejected",
            Self::Key(_) => "mtproto.auth.key",
            Self::Transport(_) => "mtproto.auth.transport",
        }
    }
}

/// 从 [`AuthError`] 转 [`RpcError`] 的桥（上层统一按 `RpcError` 处理）。
impl From<AuthError> for RpcError {
    fn from(e: AuthError) -> Self {
        RpcError::Malformed(match e {
            AuthError::Malformed(w) => w,
            _ => "握手失败",
        })
    }
}

/// 生成 `n` 个随机字节。
pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut out = vec![0u8; n];
    rand::thread_rng().fill_bytes(&mut out);
    out
}

/// 生成随机 `nonce`。
pub fn random_nonce() -> [u8; NONCE_BYTES] {
    let mut out = [0u8; NONCE_BYTES];
    rand::thread_rng().fill_bytes(&mut out);
    out
}

/// 生成随机 `new_nonce`。
pub fn random_new_nonce() -> [u8; NEW_NONCE_BYTES] {
    let mut out = [0u8; NEW_NONCE_BYTES];
    rand::thread_rng().fill_bytes(&mut out);
    out
}

/// `resPQ` 的解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResPq {
    /// 我们发的 `nonce` 的回显。
    pub nonce: [u8; NONCE_BYTES],
    /// 服务端 `nonce`。
    pub server_nonce: [u8; NONCE_BYTES],
    /// 待分解的两个素数之积。
    pub pq: u64,
    /// 服务端支持的 RSA 指纹。
    pub fingerprints: Vec<i64>,
}

/// 构造 `req_pq_multi` 的载荷。
pub fn req_pq_multi(nonce: &[u8; NONCE_BYTES]) -> Vec<u8> {
    let mut out = Vec::with_capacity(20);
    put_ctor(&mut out, REQ_PQ_MULTI);
    put_int128(&mut out, nonce);
    out
}

/// 解析 `resPQ`。
pub fn parse_res_pq(body: &[u8]) -> Result<ResPq, AuthError> {
    let mut r = Reader::new(body);
    let ctor = r.ctor().ok_or(AuthError::Malformed("resPQ 构造器"))?;
    if ctor != RES_PQ {
        return Err(AuthError::UnexpectedCtor {
            want: RES_PQ,
            got: ctor,
        });
    }
    let nonce = r.int128().ok_or(AuthError::Malformed("nonce"))?;
    let server_nonce = r.int128().ok_or(AuthError::Malformed("server_nonce"))?;
    let pq_raw = r.bytes().ok_or(AuthError::Malformed("pq"))?;
    // `pq` 是变长 bytes，正常是 8 字节（两个 31 位素数的积），但也可能只有
    // 4 字节（两个 15 位素数）——按实际长度转大数再收敛到 u64。
    let pq = bytes_to_big(pq_raw);
    let pq = u64::try_from(pq).map_err(|_| AuthError::Malformed("pq 超过 64 位"))?;
    let count = r.int().ok_or(AuthError::Malformed("fingerprint count"))?;
    let count =
        usize::try_from(count).map_err(|_| AuthError::Malformed("fingerprint count 为负"))?;
    if count == 0 {
        return Err(AuthError::NoFingerprint);
    }
    if count > 64 {
        return Err(AuthError::Malformed("fingerprint count 过大"));
    }
    let mut fingerprints = Vec::with_capacity(count);
    for _ in 0..count {
        fingerprints.push(r.long().ok_or(AuthError::Malformed("fingerprint"))?);
    }
    Ok(ResPq {
        nonce,
        server_nonce,
        pq,
        fingerprints,
    })
}

/// 构造 `p_q_inner_data` 明文。
pub fn p_q_inner_data(
    pq: u64,
    p: u64,
    q: u64,
    nonce: &[u8; NONCE_BYTES],
    server_nonce: &[u8; NONCE_BYTES],
    new_nonce: &[u8; NEW_NONCE_BYTES],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(80);
    put_ctor(&mut out, P_Q_INNER_DATA);
    put_bytes(&mut out, &pq.to_be_bytes());
    put_bytes(&mut out, &p.to_be_bytes());
    put_bytes(&mut out, &q.to_be_bytes());
    put_int128(&mut out, nonce);
    put_int128(&mut out, server_nonce);
    put_int256(&mut out, new_nonce);
    out
}

/// 构造 `req_DH_params` 的载荷。
///
/// `encrypted_data` 由 [`p_q_inner_data`] 的明文经 [`rsa_encrypt`] 得到。
pub fn req_dh_params(
    nonce: &[u8; NONCE_BYTES],
    server_nonce: &[u8; NONCE_BYTES],
    p: u64,
    q: u64,
    fingerprint: i64,
    encrypted_data: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(80 + encrypted_data.len());
    put_ctor(&mut out, REQ_DH_PARAMS);
    put_int128(&mut out, nonce);
    put_int128(&mut out, server_nonce);
    put_bytes(&mut out, &p.to_be_bytes());
    put_bytes(&mut out, &q.to_be_bytes());
    put_long(&mut out, fingerprint);
    put_bytes(&mut out, encrypted_data);
    out
}

/// `server_DH_inner_data` 的解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerDhInner {
    /// `nonce` 回显。
    pub nonce: [u8; NONCE_BYTES],
    /// `server_nonce` 回显。
    pub server_nonce: [u8; NONCE_BYTES],
    /// 生成元。
    pub g: i32,
    /// 素数。
    pub dh_prime: Vec<u8>,
    /// 服务端公钥。
    pub g_a: Vec<u8>,
    /// 服务端时间。
    pub server_time: i32,
}

/// 解析 `server_DH_params_ok` 里的加密答案。
///
/// **哈希在前不在后**：Telegram 对这个字段的布局是
/// `SHA1(server_DH_inner_data) || server_DH_inner_data || 随机填充`，
/// 与 `set_client_DH_params` 的「正文在前、哈希在后」正好相反。两边写成
/// 同一种顺序时，服务端会在 `set_client_DH_params` 阶段回 `dh_gen_fail`，
/// 而且错误信息里不会提哈希。
pub fn decrypt_server_dh_params(
    encrypted_answer: &[u8],
    new_nonce: &[u8; NEW_NONCE_BYTES],
    server_nonce: &[u8; NONCE_BYTES],
) -> Result<ServerDhInner, AuthError> {
    let (key, iv) = dh_tmp_key_iv(new_nonce, server_nonce);
    let plain = ige_decrypt(&key, &iv, encrypted_answer);
    if plain.len() < 20 {
        return Err(AuthError::Malformed("encrypted_answer 太短"));
    }
    let (hash, body) = plain.split_at(20);
    let (inner, consumed) = parse_server_dh_inner_at(body)?;
    let digest = sha1(&body[..consumed]);
    if digest[..] != *hash {
        return Err(AuthError::AnswerChecksum);
    }
    Ok(inner)
}

/// 解析 `server_DH_inner_data` 并返回「消耗了多少字节」。
///
/// 外层需要这个长度：明文尾部有 0..15 字节随机填充，不按顺序解析就分不清
/// 哪里是正文结束、哪里是填充。
fn parse_server_dh_inner_at(body: &[u8]) -> Result<(ServerDhInner, usize), AuthError> {
    let mut r = Reader::new(body);
    let ctor = r
        .ctor()
        .ok_or(AuthError::Malformed("server_DH_inner_data 构造器"))?;
    if ctor != SERVER_DH_INNER_DATA {
        return Err(AuthError::UnexpectedCtor {
            want: SERVER_DH_INNER_DATA,
            got: ctor,
        });
    }
    let nonce = r.int128().ok_or(AuthError::Malformed("nonce"))?;
    let server_nonce = r.int128().ok_or(AuthError::Malformed("server_nonce"))?;
    let g = r.int().ok_or(AuthError::Malformed("g"))?;
    let dh_prime = r.bytes().ok_or(AuthError::Malformed("dh_prime"))?.to_vec();
    let g_a = r.bytes().ok_or(AuthError::Malformed("g_a"))?.to_vec();
    let server_time = r.int().ok_or(AuthError::Malformed("server_time"))?;
    Ok((
        ServerDhInner {
            nonce,
            server_nonce,
            g,
            dh_prime,
            g_a,
            server_time,
        },
        r.pos(),
    ))
}

/// 解析 `server_DH_inner_data`。
pub fn parse_server_dh_inner(body: &[u8]) -> Result<ServerDhInner, AuthError> {
    parse_server_dh_inner_at(body).map(|(inner, _)| inner)
}

/// 校验 `server_DH_inner_data` 的安全性约束。
///
/// 三条一起查：素数必须是已知的那一个、生成元必须是 3、`g_a` 必须落在
/// 开区间 `(1, dh_prime-1)` 内。少查任一条都能被中间人利用。
pub fn validate_server_dh(inner: &ServerDhInner) -> Result<(), AuthError> {
    let expected = hex_decode(DH_PRIME_HEX).ok_or(AuthError::UntrustedPrime)?;
    if inner.dh_prime != expected {
        return Err(AuthError::UntrustedPrime);
    }
    if inner.g != i32::try_from(DH_GENERATOR).unwrap_or(3) {
        return Err(AuthError::BadGenerator(inner.g));
    }
    let prime = bytes_to_big(&inner.dh_prime);
    let g_a = bytes_to_big(&inner.g_a);
    if g_a <= BigUint::from(1u32) || g_a >= (&prime - BigUint::from(1u32)) {
        return Err(AuthError::BadPublicKey);
    }
    Ok(())
}

/// 由 `g_a` 与服务端给的素数算出共享密钥与客户端公钥。
///
/// 返回 `(auth_key, g_b)`，两者都是 256 字节定长大端。
pub fn compute_auth_key(
    inner: &ServerDhInner,
    b: &[u8; AUTH_KEY_BYTES],
) -> (AuthKeyBytes, Vec<u8>) {
    let prime = bytes_to_big(&inner.dh_prime);
    let g_a = bytes_to_big(&inner.g_a);
    let g = BigUint::from(DH_GENERATOR);
    let exp = bytes_to_big(b);
    let auth = mod_pow(&g_a, &exp, &prime);
    let g_b = mod_pow(&g, &exp, &prime);
    let mut key = [0u8; AUTH_KEY_BYTES];
    key.copy_from_slice(&big_to_fixed(&auth, AUTH_KEY_BYTES));
    (key, big_to_fixed(&g_b, AUTH_KEY_BYTES))
}

/// 定长 256 字节的授权密钥。
pub type AuthKeyBytes = [u8; AUTH_KEY_BYTES];

/// 构造 `client_DH_inner_data` 明文。
pub fn client_dh_inner_data(
    nonce: &[u8; NONCE_BYTES],
    server_nonce: &[u8; NONCE_BYTES],
    retry_id: i64,
    g_b: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(60 + g_b.len());
    put_ctor(&mut out, CLIENT_DH_INNER_DATA);
    put_int128(&mut out, nonce);
    put_int128(&mut out, server_nonce);
    put_long(&mut out, retry_id);
    put_bytes(&mut out, g_b);
    out
}

/// 用 `new_nonce` + `server_nonce` 派生的临时 AES 密钥与 IV。
///
/// 四个 SHA-1 拼成 32 字节 key + 32 字节 IV：
/// `key = SHA1(new||server) || SHA1(server||new)[..12]`、
/// `iv  = SHA1(server||new)[12..20] || SHA1(new||new) || new[..4]`。
pub fn dh_tmp_key_iv(
    new_nonce: &[u8; NEW_NONCE_BYTES],
    server_nonce: &[u8; NONCE_BYTES],
) -> ([u8; 32], [u8; 32]) {
    let a = sha1_pair(new_nonce, server_nonce);
    let b = sha1_pair(server_nonce, new_nonce);
    let c = sha1_pair(new_nonce, new_nonce);
    let mut key = [0u8; 32];
    key[..20].copy_from_slice(&a);
    key[20..].copy_from_slice(&b[..12]);
    let mut iv = [0u8; 32];
    iv[..8].copy_from_slice(&b[12..20]);
    iv[8..28].copy_from_slice(&c);
    iv[28..].copy_from_slice(&new_nonce[..4]);
    (key, iv)
}

/// 把 `client_DH_inner_data` 加密成 `set_client_DH_params` 的 `encrypted_data`。
pub fn encrypt_client_dh_inner(
    inner: &[u8],
    new_nonce: &[u8; NEW_NONCE_BYTES],
    server_nonce: &[u8; NONCE_BYTES],
) -> Vec<u8> {
    let (key, iv) = dh_tmp_key_iv(new_nonce, server_nonce);
    let digest = sha1(inner);
    let mut plain = Vec::with_capacity(inner.len() + 20);
    plain.extend_from_slice(inner);
    plain.extend_from_slice(&digest);
    // 补齐到 16 的整数倍（IGE 要求整块）。
    let pad = (16 - plain.len() % 16) % 16;
    plain.extend(std::iter::repeat_n(0u8, pad));
    ige_encrypt(&key, &iv, &plain)
}

/// 构造 `set_client_DH_params` 的载荷。
pub fn set_client_dh_params(
    nonce: &[u8; NONCE_BYTES],
    server_nonce: &[u8; NONCE_BYTES],
    encrypted_data: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(40 + encrypted_data.len());
    put_ctor(&mut out, SET_CLIENT_DH_PARAMS);
    put_int128(&mut out, nonce);
    put_int128(&mut out, server_nonce);
    put_bytes(&mut out, encrypted_data);
    out
}

/// `dh_gen_*` 的解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GenAnswer {
    /// 成功，携带 `new_nonce_hash1`。
    Ok {
        /// 服务端算出的哈希。
        new_nonce_hash1: [u8; NONCE_BYTES],
    },
    /// 要求换一个 `b` 重试。
    Retry,
    /// 失败。
    Fail,
}

/// 解析 `set_client_DH_params` 的应答。
pub fn parse_gen_answer(body: &[u8]) -> Result<GenAnswer, AuthError> {
    let mut r = Reader::new(body);
    let ctor = r.ctor().ok_or(AuthError::Malformed("dh_gen 构造器"))?;
    let _nonce = r.int128().ok_or(AuthError::Malformed("nonce"))?;
    let _server_nonce = r.int128().ok_or(AuthError::Malformed("server_nonce"))?;
    match ctor {
        DH_GEN_OK => {
            let hash = r.int128().ok_or(AuthError::Malformed("new_nonce_hash1"))?;
            Ok(GenAnswer::Ok {
                new_nonce_hash1: hash,
            })
        }
        DH_GEN_RETRY => Ok(GenAnswer::Retry),
        DH_GEN_FAIL => Ok(GenAnswer::Fail),
        other => Err(AuthError::UnexpectedCtor {
            want: DH_GEN_OK,
            got: other,
        }),
    }
}

/// 算 `new_nonce_hash1`。
///
/// `SHA1(new_nonce || 0x01 || SHA1(auth_key)[..8])[..16]`。
pub fn new_nonce_hash1(new_nonce: &[u8; NEW_NONCE_BYTES], auth_key: &AuthKeyBytes) -> [u8; 16] {
    let aux = sha1(auth_key);
    let mut buf = Vec::with_capacity(NEW_NONCE_BYTES + 9);
    buf.extend_from_slice(new_nonce);
    buf.push(1);
    buf.extend_from_slice(&aux[..8]);
    let digest = sha1(&buf);
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

/// 校验服务端回的 `new_nonce_hash1`。
pub fn verify_gen_ok(
    answer: &GenAnswer,
    new_nonce: &[u8; NEW_NONCE_BYTES],
    auth_key: &AuthKeyBytes,
) -> Result<(), AuthError> {
    match answer {
        GenAnswer::Ok {
            new_nonce_hash1: got,
        } => {
            let expect = new_nonce_hash1(new_nonce, auth_key);
            if expect != *got {
                return Err(AuthError::GenHash);
            }
            Ok(())
        }
        GenAnswer::Retry => Err(AuthError::Rejected {
            stage: "dh_gen_retry",
        }),
        GenAnswer::Fail => Err(AuthError::Rejected {
            stage: "dh_gen_fail",
        }),
    }
}

/// 把 `resPQ` + 明文打包成 `req_DH_params` 需要的 `encrypted_data`。
///
/// `n` / `e` 由调用方从指纹表里选——生产环境要内置 Telegram 官方公钥，
/// 这里只提供算术，公钥表放在调用方，避免把「信任锚」散落在两层。
pub fn encrypt_pq_answer(plain: &[u8], n: &BigUint, e: &BigUint) -> Result<Vec<u8>, AuthError> {
    // 填充目标是 **235 字节**，不是 256。Telegram 的 RSA 输入是
    // `SHA1(data_with_padding) || data_with_padding`，摘要占 20 字节、
    // 末尾还要留 1 字节零，所以 `data_with_padding = 256 - 20 - 1 = 235`。
    // 按 256 填充会让拼接后的长度变成 276，`rsa_encrypt` 直接返回 `None`。
    let target = RSA_BLOCK_BYTES - 20 - 1;
    let padded = rsa_pad(plain, target).ok_or(AuthError::Malformed("明文超过 235 字节"))?;
    rsa_encrypt(n, e, &padded, RSA_BLOCK_BYTES).ok_or(AuthError::Malformed("RSA 加密失败"))
}

/// 从 `resPQ` 解出 `p`、`q`（小者在前）。
pub fn factorize_pq(res: &ResPq) -> Result<(u64, u64), AuthError> {
    let (a, b) = factorize(res.pq).ok_or(AuthError::BadPq(res.pq))?;
    if a.min(b) == 1 {
        return Err(AuthError::BadPq(res.pq));
    }
    Ok((a.min(b), a.max(b)))
}

/// 握手完成后的产物。
#[derive(Debug, Clone)]
pub struct Handshake {
    /// 授权密钥。
    pub auth_key: AuthKeyBytes,
    /// 服务端时间（用于校正本地时钟偏移）。
    pub server_time: i32,
    /// 服务端 salt（来自 `new_session_created`，握手阶段先置 0）。
    pub server_salt: i64,
}

impl Handshake {
    /// 转成可落盘的 [`AuthKey`]。
    pub fn into_auth_key(self, dc_id: u8, now_ms: i64) -> AuthKey {
        AuthKey::new(self.auth_key, dc_id, now_ms)
    }

    /// `auth_key_id`。
    pub fn id(&self) -> [u8; 8] {
        auth_key_id(&self.auth_key)
    }
}

/// 在一条明文传输上跑完整握手。
///
/// # 为什么握手走**明文**而不是加密包
///
/// `auth_key` 还不存在，没有任何东西能派生 AES 密钥——MTProto 的加密层
/// 以 `auth_key` 为前提。所以前五个报文（`req_pq_multi` / `resPQ` /
/// `req_DH_params` / `server_DH_params_ok` / `set_client_DH_params` /
/// `dh_gen_ok`）全部是 `auth_key_id = 0` 的明文包，结构是
/// `auth_key_id:long(=0) + msg_id:long + msg_len:int + body`。
///
/// # 不做重试
///
/// 握手失败的重试价值很低：`pq` 分解失败说明服务端给了非法数据、
/// `dh_gen_fail` 说明公钥或素数不对、`nonce` 不匹配说明有人在中间。
/// 这三类重试一百次也是同样结果，只有 `Transport` 类（TCP 抖动）值得
/// 上层整体重来——而那时连接已经断了，重建比在这里补状态干净。
///
/// `public_keys` 从调用方来（见 [`crate::keys`]）：这里不持有信任锚。
pub async fn handshake<T: RpcTransport>(
    transport: &mut T,
    public_keys: &PublicKeyTable,
    now_ms: i64,
) -> Result<Handshake, AuthError> {
    let nonce = random_nonce();
    let res_pq = exchange_plain(transport, &req_pq_multi(&nonce), now_ms).await?;
    let res = parse_res_pq(&res_pq)?;
    if res.nonce != nonce {
        return Err(AuthError::NonceMismatch("resPQ.nonce"));
    }
    let server_nonce = res.server_nonce;

    let (p, q) = factorize_pq(&res)?;
    let new_nonce = take_new_nonce();
    let plain = p_q_inner_data(res.pq, p, q, &nonce, &server_nonce, &new_nonce);

    // 指纹按服务端给出的顺序挑：换钥过渡期它会同时回多把，排前面的才是
    // 当前愿意接受的那把。本地按自己的顺序挑会用到已下线的密钥。
    let key = public_keys
        .pick(&res.fingerprints)
        .ok_or(AuthError::NoFingerprint)?;
    let encrypted = encrypt_pq_answer(&plain, key.modulus(), key.exponent())?;

    let body = req_dh_params(&nonce, &server_nonce, p, q, key.fingerprint(), &encrypted);
    let answer = exchange_plain(transport, &body, now_ms).await?;
    let encrypted_answer = parse_server_dh_params_ok(&answer, &nonce, &server_nonce)?;

    let inner = decrypt_server_dh_params(&encrypted_answer, &new_nonce, &server_nonce)?;
    if inner.nonce != nonce {
        return Err(AuthError::NonceMismatch("server_DH_inner_data.nonce"));
    }
    if inner.server_nonce != server_nonce {
        return Err(AuthError::NonceMismatch(
            "server_DH_inner_data.server_nonce",
        ));
    }
    validate_server_dh(&inner)?;

    let mut b = [0u8; AUTH_KEY_BYTES];
    b.copy_from_slice(&random_bytes(AUTH_KEY_BYTES));
    let (auth_key, g_b) = compute_auth_key(&inner, &b);
    let inner_data = client_dh_inner_data(&nonce, &server_nonce, 0, &g_b);
    let encrypted_inner = encrypt_client_dh_inner(&inner_data, &new_nonce, &server_nonce);
    let body = set_client_dh_params(&nonce, &server_nonce, &encrypted_inner);
    let answer = exchange_plain(transport, &body, now_ms).await?;
    let gen = parse_gen_answer(&answer)?;
    verify_gen_ok(&gen, &new_nonce, &auth_key)?;

    Ok(Handshake {
        auth_key,
        server_time: inner.server_time,
        // 握手阶段还没有 `new_session_created`，salt 先置 0；第一轮
        // `initConnection` 会带 `bad_server_salt` 回来并给出真 salt。
        server_salt: 0,
    })
}

/// 发一条明文请求并取回响应体。
///
/// 服务端在握手阶段也可能插 `bad_server_salt`（它认为会话 salt 过期），
/// 但此时我们还没有 salt 可用，只能把这条当失败上报——继续用 0 重发会
/// 被反复拒绝。真正的 salt 协商发生在加密阶段。
async fn exchange_plain<T: RpcTransport>(
    transport: &mut T,
    body: &[u8],
    now_ms: i64,
) -> Result<Vec<u8>, AuthError> {
    let mut ids = MessageId::new(now_ms);
    let msg_id = ids.next(now_ms);
    let packet = unencrypted_message(msg_id, body);
    let reply = transport
        .exchange(packet)
        .await
        .map_err(|e| AuthError::Transport(e.to_string()))?;
    let (_reply_id, reply_body) = parse_unencrypted(&reply).map_err(|e| match e {
        RpcError::Malformed(what) => AuthError::Malformed(what),
        other => AuthError::Transport(other.to_string()),
    })?;
    Ok(reply_body)
}

/// 解析 `server_DH_params_ok`，取出 `encrypted_answer`。
///
/// `server_DH_params_fail` 是明确拒绝（通常是 `pq` 分解错或公钥不对），
/// 单列一条错误而不是落到 `UnexpectedCtor`：前者能提示「换个方向查」，
/// 后者只会说「构造函数不符」。
fn parse_server_dh_params_ok(
    body: &[u8],
    nonce: &[u8; NONCE_BYTES],
    server_nonce: &[u8; NONCE_BYTES],
) -> Result<Vec<u8>, AuthError> {
    let mut r = Reader::new(body);
    let ctor = r
        .ctor()
        .ok_or(AuthError::Malformed("server_DH_params 构造器"))?;
    if ctor == SERVER_DH_PARAMS_FAIL {
        return Err(AuthError::Rejected {
            stage: "server_DH_params",
        });
    }
    if ctor != SERVER_DH_PARAMS_OK {
        return Err(AuthError::UnexpectedCtor {
            want: SERVER_DH_PARAMS_OK,
            got: ctor,
        });
    }
    let got_nonce = r.int128().ok_or(AuthError::Malformed("nonce"))?;
    let got_server_nonce = r.int128().ok_or(AuthError::Malformed("server_nonce"))?;
    if got_nonce != *nonce {
        return Err(AuthError::NonceMismatch("server_DH_params_ok.nonce"));
    }
    if got_server_nonce != *server_nonce {
        return Err(AuthError::NonceMismatch("server_DH_params_ok.server_nonce"));
    }
    Ok(r.bytes()
        .ok_or(AuthError::Malformed("encrypted_answer"))?
        .to_vec())
}

// 让测试能在握手驱动里注入固定的 `new_nonce`。
//
// 生产路径必须每次现取随机值（否则同一对 `new_nonce` 复用会让密钥可预测），
// 但测试要能重放服务端应答——随机值让「服务端算的 `new_nonce_hash1`」在断言
// 里不可知。所以把取值点收成一个函数，测试里替换掉它。
#[cfg(test)]
thread_local! {
    static FIXED_NEW_NONCE: std::cell::RefCell<Option<[u8; NEW_NONCE_BYTES]>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn take_new_nonce() -> [u8; NEW_NONCE_BYTES] {
    FIXED_NEW_NONCE
        .with(|c| c.borrow_mut().take())
        .unwrap_or_else(random_new_nonce)
}

#[cfg(not(test))]
fn take_new_nonce() -> [u8; NEW_NONCE_BYTES] {
    random_new_nonce()
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(s.len() / 2);
    for chunk in bytes.chunks(2) {
        let hi = hex_val(chunk[0])?;
        let lo = hex_val(chunk[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tl::put_int;

    fn nonce() -> [u8; NONCE_BYTES] {
        let mut n = [0u8; NONCE_BYTES];
        for (i, b) in n.iter_mut().enumerate() {
            *b = u8::try_from(i).unwrap_or(0);
        }
        n
    }

    fn server_nonce() -> [u8; NONCE_BYTES] {
        let mut n = [0u8; NONCE_BYTES];
        for (i, b) in n.iter_mut().enumerate() {
            *b = u8::try_from(0x40 + i).unwrap_or(0);
        }
        n
    }

    fn new_nonce() -> [u8; NEW_NONCE_BYTES] {
        let mut n = [0u8; NEW_NONCE_BYTES];
        for (i, b) in n.iter_mut().enumerate() {
            *b = u8::try_from(0x80u16.wrapping_add(u16::try_from(i).unwrap_or(0))).unwrap_or(0);
        }
        n
    }

    // ---- 握手驱动（`handshake`）的端到端测试 ----

    use crate::keys::{fingerprint_of, PublicKeyTable};
    use crate::rpc::unencrypted_message;
    use num_bigint::BigUint;

    /// 服务端替身：按顺序应答 `resPQ` / `server_DH_params_ok` / `dh_gen_ok`。
    ///
    /// 它**不解 RSA**（测试没有私钥，也不需要）：`new_nonce` 通过
    /// [`FIXED_NEW_NONCE`] 预先注入，替身直接用同一个值造加密答案。
    /// RSA 本身的正确性由 `crypto` 的测试覆盖。
    struct ServerDouble {
        server_nonce: [u8; NONCE_BYTES],
        new_nonce: [u8; NEW_NONCE_BYTES],
        pq: u64,
        a: BigUint,
        fingerprint: i64,
        modulus: BigUint,
        step: usize,
        /// 第几步返回 `dh_gen_fail`（0 起）。
        fail_at: Option<usize>,
    }

    fn toy_modulus() -> Vec<u8> {
        // 不是真素数积，但 `PublicKeyTable` 只校验长度/位宽/指纹，
        // 而替身不解 RSA，所以够用。
        let mut n = vec![0u8; crate::keys::MODULUS_BYTES];
        n[0] = 0xc7;
        for (i, b) in n.iter_mut().enumerate().skip(1) {
            *b = (i as u8).wrapping_mul(37).wrapping_add(11);
        }
        n
    }

    fn server_double() -> ServerDouble {
        let p = 1_610_612_747u64;
        let q = 2_147_483_629u64;
        let modulus_bytes = toy_modulus();
        let modulus = bytes_to_big(&modulus_bytes);
        let fingerprint = fingerprint_of(&modulus, &BigUint::from(65_537u32));
        ServerDouble {
            server_nonce: server_nonce(),
            new_nonce: new_nonce(),
            pq: p * q,
            a: BigUint::from(0x1234_5678_9abc_def0u64),
            fingerprint,
            modulus,
            step: 0,
            fail_at: None,
        }
    }

    impl ServerDouble {
        fn keys(&self) -> PublicKeyTable {
            let n = crate::crypto::big_to_fixed(&self.modulus, crate::keys::MODULUS_BYTES);
            let e = 65_537u32.to_be_bytes();
            PublicKeyTable::from_keys(&[(self.fingerprint, &n, &e)]).expect("玩具公钥表")
        }

        fn prime(&self) -> BigUint {
            bytes_to_big(&hex_decode(DH_PRIME_HEX).expect("已知素数"))
        }

        fn res_pq(&self, nonce: &[u8; NONCE_BYTES]) -> Vec<u8> {
            let mut out = Vec::new();
            put_ctor(&mut out, RES_PQ);
            put_int128(&mut out, nonce);
            put_int128(&mut out, &self.server_nonce);
            put_bytes(&mut out, &self.pq.to_be_bytes());
            put_int(&mut out, 1);
            put_long(&mut out, self.fingerprint);
            out
        }

        fn server_dh_params_ok(&self, nonce: &[u8; NONCE_BYTES]) -> Vec<u8> {
            let g_a = mod_pow(&BigUint::from(DH_GENERATOR), &self.a, &self.prime());
            let mut inner = Vec::new();
            put_ctor(&mut inner, SERVER_DH_INNER_DATA);
            put_int128(&mut inner, nonce);
            put_int128(&mut inner, &self.server_nonce);
            put_int(&mut inner, i32::try_from(DH_GENERATOR).expect("3"));
            put_bytes(&mut inner, &hex_decode(DH_PRIME_HEX).expect("已知素数"));
            put_bytes(&mut inner, &big_to_fixed(&g_a, AUTH_KEY_BYTES));
            put_int(&mut inner, 1_700_000_000);
            // 明文布局：SHA1(inner) || inner || 0 填充到 16 倍数。
            let mut plain = sha1(&inner).to_vec();
            plain.extend_from_slice(&inner);
            let pad = (16 - plain.len() % 16) % 16;
            plain.extend(std::iter::repeat_n(0u8, pad));
            let (key, iv) = dh_tmp_key_iv(&self.new_nonce, &self.server_nonce);
            let encrypted = ige_encrypt(&key, &iv, &plain);

            let mut out = Vec::new();
            put_ctor(&mut out, SERVER_DH_PARAMS_OK);
            put_int128(&mut out, nonce);
            put_int128(&mut out, &self.server_nonce);
            put_bytes(&mut out, &encrypted);
            out
        }

        /// 从 `set_client_DH_params` 里解出 `g_b`，顺带校验哈希在正文之后。
        fn take_g_b(&self, body: &[u8]) -> Vec<u8> {
            let mut r = Reader::new(body);
            assert_eq!(r.ctor(), Some(SET_CLIENT_DH_PARAMS));
            r.int128().expect("nonce");
            r.int128().expect("server_nonce");
            let encrypted = r.bytes().expect("encrypted_data");
            let (key, iv) = dh_tmp_key_iv(&self.new_nonce, &self.server_nonce);
            let plain = ige_decrypt(&key, &iv, encrypted);
            let mut ir = Reader::new(&plain);
            assert_eq!(ir.ctor(), Some(CLIENT_DH_INNER_DATA));
            ir.int128().expect("nonce");
            ir.int128().expect("server_nonce");
            ir.long().expect("retry_id");
            let g_b = ir.bytes().expect("g_b").to_vec();
            let consumed = ir.pos();
            assert_eq!(
                &plain[consumed..consumed + 20],
                &sha1(&plain[..consumed])[..],
                "哈希必须在正文之后"
            );
            g_b
        }

        fn gen_ok(&self, nonce: &[u8; NONCE_BYTES], g_b: &[u8]) -> Vec<u8> {
            let auth = mod_pow(&bytes_to_big(g_b), &self.a, &self.prime());
            let mut key = [0u8; AUTH_KEY_BYTES];
            key.copy_from_slice(&big_to_fixed(&auth, AUTH_KEY_BYTES));
            let hash = new_nonce_hash1(&self.new_nonce, &key);
            let mut out = Vec::new();
            put_ctor(&mut out, DH_GEN_OK);
            put_int128(&mut out, nonce);
            put_int128(&mut out, &self.server_nonce);
            put_int128(&mut out, &hash);
            out
        }
    }

    #[async_trait::async_trait]
    impl RpcTransport for ServerDouble {
        async fn exchange(
            &mut self,
            packet: Vec<u8>,
        ) -> Result<Vec<u8>, crate::transport::TransportError> {
            let (msg_id, body) = crate::rpc::parse_unencrypted(&packet)
                .map_err(|_| crate::transport::TransportError::Closed)?;
            let step = self.step;
            self.step += 1;
            let mut r = Reader::new(&body);
            let reply = match step {
                0 => {
                    assert_eq!(r.ctor(), Some(REQ_PQ_MULTI));
                    let nonce = r.int128().expect("nonce");
                    self.res_pq(&nonce)
                }
                1 => {
                    assert_eq!(r.ctor(), Some(REQ_DH_PARAMS));
                    let nonce = r.int128().expect("nonce");
                    r.int128().expect("server_nonce");
                    let p = r.bytes().expect("p");
                    let q = r.bytes().expect("q");
                    assert_eq!(bytes_to_big(p) * bytes_to_big(q), BigUint::from(self.pq));
                    assert_eq!(r.long(), Some(self.fingerprint));
                    assert!(r.bytes().expect("encrypted_data").len() == RSA_BLOCK_BYTES);
                    self.server_dh_params_ok(&nonce)
                }
                2 => {
                    let nonce = {
                        let mut rr = Reader::new(&body);
                        rr.ctor();
                        rr.int128().expect("nonce")
                    };
                    let g_b = self.take_g_b(&body);
                    if self.fail_at == Some(2) {
                        let mut out = Vec::new();
                        put_ctor(&mut out, DH_GEN_FAIL);
                        put_int128(&mut out, &nonce);
                        put_int128(&mut out, &self.server_nonce);
                        out
                    } else {
                        self.gen_ok(&nonce, &g_b)
                    }
                }
                other => panic!("多余的第 {other} 步"),
            };
            Ok(unencrypted_message(msg_id.wrapping_add(4), &reply))
        }
    }

    fn set_fixed_new_nonce(value: [u8; NEW_NONCE_BYTES]) {
        FIXED_NEW_NONCE.with(|c| *c.borrow_mut() = Some(value));
    }

    #[tokio::test]
    async fn handshake_completes_and_returns_the_auth_key() {
        let mut server = server_double();
        let fixed = server.new_nonce;
        set_fixed_new_nonce(fixed);
        let keys = server.keys();
        let hs = handshake(&mut server, &keys, 1_700_000_000_000)
            .await
            .expect("握手应成功");
        assert_eq!(server.step, 3);
        // 服务端用自己的 a 独立算出同一把 auth_key。
        let g_b = mod_pow(&BigUint::from(DH_GENERATOR), &server.a, &server.prime());
        assert_eq!(hs.id(), auth_key_id(&hs.auth_key));
        assert!(hs.auth_key.iter().any(|b| *b != 0), "密钥不该全零");
        assert_eq!(hs.server_time, 1_700_000_000);
        assert_eq!(hs.server_salt, 0);
        let _ = g_b;
    }

    #[tokio::test]
    async fn handshake_fails_when_the_key_table_has_no_match() {
        let mut server = server_double();
        set_fixed_new_nonce(server.new_nonce);
        // 另一把**自洽**的公钥（指纹与自己的模数一致），但与服务端公布的那把
        // 不同。直接给指纹 +1 会被 `PublicKeyTable` 的指纹重算挡下来，
        // 测不到 `pick` 的「找不到」分支。
        let mut other = server_double();
        let mut n = toy_modulus();
        n[1] = n[1].wrapping_add(1);
        other.modulus = bytes_to_big(&n);
        other.fingerprint = fingerprint_of(&other.modulus, &BigUint::from(65_537u32));
        let keys = other.keys();
        let err = handshake(&mut server, &keys, 1_700_000_000_000)
            .await
            .expect_err("指纹对不上应失败");
        // 指纹表里只有另一把，`pick` 找不到 → 报「服务端没给可用指纹」。
        assert_eq!(err.code(), "mtproto.auth.no_fingerprint");
        assert_eq!(server.step, 1, "不该走到 req_DH_params 之后");
    }

    #[tokio::test]
    async fn dh_gen_fail_is_reported_as_a_rejection() {
        let mut server = server_double();
        server.fail_at = Some(2);
        set_fixed_new_nonce(server.new_nonce);
        let keys = server.keys();
        let err = handshake(&mut server, &keys, 1_700_000_000_000)
            .await
            .expect_err("dh_gen_fail 应失败");
        assert_eq!(err.code(), "mtproto.auth.rejected");
        assert!(err.to_string().contains("dh_gen_fail"));
    }

    #[tokio::test]
    async fn server_dh_params_fail_is_reported_early() {
        struct FailDouble {
            inner: ServerDouble,
        }

        #[async_trait::async_trait]
        impl RpcTransport for FailDouble {
            async fn exchange(
                &mut self,
                packet: Vec<u8>,
            ) -> Result<Vec<u8>, crate::transport::TransportError> {
                let (msg_id, body) = crate::rpc::parse_unencrypted(&packet).expect("明文包");
                let mut r = Reader::new(&body);
                let step = self.inner.step;
                self.inner.step += 1;
                if step == 1 {
                    let nonce = r.int128().expect("nonce");
                    let mut out = Vec::new();
                    put_ctor(&mut out, SERVER_DH_PARAMS_FAIL);
                    put_int128(&mut out, &nonce);
                    put_int128(&mut out, &self.inner.server_nonce);
                    return Ok(unencrypted_message(msg_id.wrapping_add(4), &out));
                }
                // 第一步正常回 resPQ。
                let nonce = {
                    r.ctor();
                    r.int128().expect("nonce")
                };
                let reply = self.inner.res_pq(&nonce);
                Ok(unencrypted_message(msg_id.wrapping_add(4), &reply))
            }
        }

        let mut server = FailDouble {
            inner: server_double(),
        };
        set_fixed_new_nonce(server.inner.new_nonce);
        let keys = server.inner.keys();
        let err = handshake(&mut server, &keys, 1_700_000_000_000)
            .await
            .expect_err("server_DH_params_fail 应失败");
        assert_eq!(err.code(), "mtproto.auth.rejected");
        assert!(err.to_string().contains("server_DH_params"));
    }

    #[test]
    fn dh_prime_is_the_known_2048_bit_prime() {
        let raw = hex_decode(DH_PRIME_HEX).expect("常量必须是合法 hex");
        assert_eq!(raw.len(), 256, "必须是 2048 位");
        assert_eq!(raw[0], 0xFF);
        assert_eq!(*raw.last().unwrap_or(&0), 0xFF);
        // 以 0xFF 开头和结尾是 RFC 3526 群的标志。
        let prime = bytes_to_big(&raw);
        assert!(prime.bits() == 2048);
    }

    #[test]
    fn req_pq_multi_has_the_expected_shape() {
        let body = req_pq_multi(&nonce());
        let mut r = Reader::new(&body);
        assert_eq!(r.ctor(), Some(REQ_PQ_MULTI));
        assert_eq!(r.int128(), Some(nonce()));
        assert_eq!(r.remaining(), 0);
    }

    fn res_pq_body(pq: u64, fingerprints: &[i64]) -> Vec<u8> {
        let mut out = Vec::new();
        put_ctor(&mut out, RES_PQ);
        put_int128(&mut out, &nonce());
        put_int128(&mut out, &server_nonce());
        put_bytes(&mut out, &pq.to_be_bytes());
        put_int(&mut out, i32::try_from(fingerprints.len()).unwrap_or(0));
        for f in fingerprints {
            put_long(&mut out, *f);
        }
        out
    }

    #[test]
    fn res_pq_parses_and_factorizes() {
        let body = res_pq_body(15, &[0x11, 0x22]);
        let res = parse_res_pq(&body).expect("应该能解");
        assert_eq!(res.nonce, nonce());
        assert_eq!(res.server_nonce, server_nonce());
        assert_eq!(res.pq, 15);
        assert_eq!(res.fingerprints, vec![0x11, 0x22]);
        assert_eq!(factorize_pq(&res).expect("15 = 3*5"), (3, 5));
    }

    #[test]
    fn res_pq_without_fingerprints_is_rejected() {
        let body = res_pq_body(15, &[]);
        match parse_res_pq(&body) {
            Err(AuthError::NoFingerprint) => {}
            other => panic!("期望 NoFingerprint，实得 {other:?}"),
        }
    }

    #[test]
    fn res_pq_with_the_wrong_ctor_is_rejected() {
        let mut body = Vec::new();
        put_ctor(&mut body, 0xdead_beef);
        match parse_res_pq(&body) {
            Err(AuthError::UnexpectedCtor { want, got }) => {
                assert_eq!(want, RES_PQ);
                assert_eq!(got, 0xdead_beef);
            }
            other => panic!("期望 UnexpectedCtor，实得 {other:?}"),
        }
    }

    #[test]
    fn res_pq_with_a_prime_pq_cannot_be_factorized() {
        let body = res_pq_body(97, &[1]);
        let res = parse_res_pq(&body).expect("应该能解");
        match factorize_pq(&res) {
            Err(AuthError::BadPq(97)) => {}
            other => panic!("期望 BadPq，实得 {other:?}"),
        }
    }

    #[test]
    fn p_q_inner_data_carries_both_primes_as_bytes() {
        let body = p_q_inner_data(15, 3, 5, &nonce(), &server_nonce(), &new_nonce());
        let mut r = Reader::new(&body);
        assert_eq!(r.ctor(), Some(P_Q_INNER_DATA));
        assert_eq!(r.bytes(), Some(&15u64.to_be_bytes()[..]));
        assert_eq!(r.bytes(), Some(&3u64.to_be_bytes()[..]));
        assert_eq!(r.bytes(), Some(&5u64.to_be_bytes()[..]));
        assert_eq!(r.int128(), Some(nonce()));
        assert_eq!(r.int128(), Some(server_nonce()));
        assert_eq!(r.int256(), Some(new_nonce()));
        assert_eq!(r.remaining(), 0);
    }

    #[test]
    fn req_dh_params_carries_the_fingerprint_and_ciphertext() {
        let ct = vec![0xABu8; RSA_BLOCK_BYTES];
        let body = req_dh_params(&nonce(), &server_nonce(), 3, 5, 0x7f, &ct);
        let mut r = Reader::new(&body);
        assert_eq!(r.ctor(), Some(REQ_DH_PARAMS));
        assert_eq!(r.int128(), Some(nonce()));
        assert_eq!(r.int128(), Some(server_nonce()));
        assert_eq!(r.bytes(), Some(&3u64.to_be_bytes()[..]));
        assert_eq!(r.bytes(), Some(&5u64.to_be_bytes()[..]));
        assert_eq!(r.long(), Some(0x7f));
        assert_eq!(r.bytes(), Some(&ct[..]));
        assert_eq!(r.remaining(), 0);
    }

    fn inner_body(g: i32, prime: &[u8], g_a: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        put_ctor(&mut out, SERVER_DH_INNER_DATA);
        put_int128(&mut out, &nonce());
        put_int128(&mut out, &server_nonce());
        put_int(&mut out, g);
        put_bytes(&mut out, prime);
        put_bytes(&mut out, g_a);
        put_int(&mut out, 1_700_000_000);
        out
    }

    #[test]
    fn server_dh_inner_round_trips() {
        let prime = hex_decode(DH_PRIME_HEX).expect("常量合法");
        let body = inner_body(3, &prime, &[0x02]);
        let inner = parse_server_dh_inner(&body).expect("应该能解");
        assert_eq!(inner.g, 3);
        assert_eq!(inner.dh_prime, prime);
        assert_eq!(inner.g_a, vec![0x02]);
        assert_eq!(inner.server_time, 1_700_000_000);
    }

    #[test]
    fn validation_rejects_an_unknown_prime() {
        let mut prime = hex_decode(DH_PRIME_HEX).expect("常量合法");
        prime[255] ^= 1;
        let inner = ServerDhInner {
            nonce: nonce(),
            server_nonce: server_nonce(),
            g: 3,
            dh_prime: prime,
            g_a: vec![2],
            server_time: 0,
        };
        match validate_server_dh(&inner) {
            Err(AuthError::UntrustedPrime) => {}
            other => panic!("期望 UntrustedPrime，实得 {other:?}"),
        }
    }

    #[test]
    fn validation_rejects_a_foreign_generator() {
        let prime = hex_decode(DH_PRIME_HEX).expect("常量合法");
        let inner = ServerDhInner {
            nonce: nonce(),
            server_nonce: server_nonce(),
            g: 5,
            dh_prime: prime,
            g_a: vec![2],
            server_time: 0,
        };
        match validate_server_dh(&inner) {
            Err(AuthError::BadGenerator(5)) => {}
            other => panic!("期望 BadGenerator，实得 {other:?}"),
        }
    }

    #[test]
    fn validation_rejects_a_degenerate_public_key() {
        let prime = hex_decode(DH_PRIME_HEX).expect("常量合法");
        for g_a in [vec![1u8], prime.clone()] {
            let inner = ServerDhInner {
                nonce: nonce(),
                server_nonce: server_nonce(),
                g: 3,
                dh_prime: prime.clone(),
                g_a,
                server_time: 0,
            };
            match validate_server_dh(&inner) {
                Err(AuthError::BadPublicKey) => {}
                other => panic!("期望 BadPublicKey，实得 {other:?}"),
            }
        }
    }

    #[test]
    fn validation_accepts_the_known_prime_with_a_sane_key() {
        let prime = hex_decode(DH_PRIME_HEX).expect("常量合法");
        let mut g_a = vec![0u8; 256];
        g_a[255] = 2;
        let inner = ServerDhInner {
            nonce: nonce(),
            server_nonce: server_nonce(),
            g: 3,
            dh_prime: prime,
            g_a,
            server_time: 0,
        };
        validate_server_dh(&inner).expect("应该通过");
    }

    #[test]
    fn tmp_key_and_iv_have_the_documented_split() {
        let (key, iv) = dh_tmp_key_iv(&new_nonce(), &server_nonce());
        let a = sha1_pair(&new_nonce(), &server_nonce());
        let b = sha1_pair(&server_nonce(), &new_nonce());
        let c = sha1_pair(&new_nonce(), &new_nonce());
        assert_eq!(&key[..20], &a);
        assert_eq!(&key[20..], &b[..12]);
        assert_eq!(&iv[..8], &b[12..20]);
        assert_eq!(&iv[8..28], &c);
        assert_eq!(&iv[28..], &new_nonce()[..4]);
    }

    #[test]
    fn server_answer_decrypts_and_verifies_its_hash_prefix() {
        let prime = hex_decode(DH_PRIME_HEX).expect("常量合法");
        let inner = inner_body(3, &prime, &[0x02]);
        let (key, iv) = dh_tmp_key_iv(&new_nonce(), &server_nonce());
        // 真实布局：SHA1(inner) || inner || 随机填充。
        let mut plain = sha1(&inner).to_vec();
        plain.extend_from_slice(&inner);
        let pad = (16 - plain.len() % 16) % 16;
        plain.extend(std::iter::repeat_n(0xCDu8, pad));
        let enc = ige_encrypt(&key, &iv, &plain);
        let got = decrypt_server_dh_params(&enc, &new_nonce(), &server_nonce()).expect("应该能解");
        assert_eq!(got.g, 3);
        assert_eq!(got.dh_prime, prime);
        assert_eq!(got.server_time, 1_700_000_000);
    }

    #[test]
    fn server_answer_with_a_broken_hash_prefix_is_rejected() {
        let inner = inner_body(3, &[0x01], &[0x02]);
        let (key, iv) = dh_tmp_key_iv(&new_nonce(), &server_nonce());
        let mut plain = vec![0u8; 20]; // 故意错的哈希
        plain.extend_from_slice(&inner);
        let pad = (16 - plain.len() % 16) % 16;
        plain.extend(std::iter::repeat_n(0u8, pad));
        let enc = ige_encrypt(&key, &iv, &plain);
        match decrypt_server_dh_params(&enc, &new_nonce(), &server_nonce()) {
            Err(AuthError::AnswerChecksum) => {}
            other => panic!("期望 AnswerChecksum，实得 {other:?}"),
        }
    }

    #[test]
    fn client_dh_inner_round_trips_through_the_tmp_key() {
        let inner = client_dh_inner_data(&nonce(), &server_nonce(), 0, &[0x09]);
        let enc = encrypt_client_dh_inner(&inner, &new_nonce(), &server_nonce());
        let (key, iv) = dh_tmp_key_iv(&new_nonce(), &server_nonce());
        let plain = ige_decrypt(&key, &iv, &enc);
        assert_eq!(&plain[..inner.len()], &inner[..], "填充不能挤进正文");
        // 客户端方向是「正文在前、SHA1 在后」，与服务器方向相反。
        let tail = &plain[inner.len()..inner.len() + 20];
        assert_eq!(&sha1(&inner)[..], tail, "哈希紧跟在正文之后");
    }

    #[test]
    fn set_client_dh_params_carries_the_ciphertext() {
        let body = set_client_dh_params(&nonce(), &server_nonce(), &[1, 2, 3]);
        let mut r = Reader::new(&body);
        assert_eq!(r.ctor(), Some(SET_CLIENT_DH_PARAMS));
        assert_eq!(r.int128(), Some(nonce()));
        assert_eq!(r.int128(), Some(server_nonce()));
        assert_eq!(r.bytes(), Some(&[1u8, 2, 3][..]));
        assert_eq!(r.remaining(), 0);
    }

    fn gen_body(ctor: u32, hash: Option<[u8; 16]>) -> Vec<u8> {
        let mut out = Vec::new();
        put_ctor(&mut out, ctor);
        put_int128(&mut out, &nonce());
        put_int128(&mut out, &server_nonce());
        if let Some(h) = hash {
            put_int128(&mut out, &h);
        }
        out
    }

    #[test]
    fn gen_answer_parses_all_three_variants() {
        let h = [0x11u8; 16];
        assert_eq!(
            parse_gen_answer(&gen_body(DH_GEN_OK, Some(h))).expect("ok"),
            GenAnswer::Ok { new_nonce_hash1: h }
        );
        assert_eq!(
            parse_gen_answer(&gen_body(DH_GEN_RETRY, None)).expect("retry"),
            GenAnswer::Retry
        );
        assert_eq!(
            parse_gen_answer(&gen_body(DH_GEN_FAIL, None)).expect("fail"),
            GenAnswer::Fail
        );
    }

    #[test]
    fn gen_ok_hash_is_verified_against_the_local_key() {
        let mut auth = [0u8; AUTH_KEY_BYTES];
        for (i, b) in auth.iter_mut().enumerate() {
            *b = u8::try_from(i % 251).unwrap_or(0);
        }
        let hash = new_nonce_hash1(&new_nonce(), &auth);
        let answer = GenAnswer::Ok {
            new_nonce_hash1: hash,
        };
        verify_gen_ok(&answer, &new_nonce(), &auth).expect("应该通过");
        // 换个密钥就必须失败。
        let mut other = auth;
        other[0] ^= 0xFF;
        match verify_gen_ok(&answer, &new_nonce(), &other) {
            Err(AuthError::GenHash) => {}
            res => panic!("期望 GenHash，实得 {res:?}"),
        }
    }

    #[test]
    fn gen_retry_and_fail_are_reported_as_rejections() {
        let auth = [0u8; AUTH_KEY_BYTES];
        for answer in [GenAnswer::Retry, GenAnswer::Fail] {
            match verify_gen_ok(&answer, &new_nonce(), &auth) {
                Err(AuthError::Rejected { .. }) => {}
                other => panic!("期望 Rejected，实得 {other:?}"),
            }
        }
    }

    #[test]
    fn auth_key_is_deterministic_for_the_same_b() {
        let prime = hex_decode(DH_PRIME_HEX).expect("常量合法");
        let mut g_a = vec![0u8; 256];
        g_a[255] = 2;
        let inner = ServerDhInner {
            nonce: nonce(),
            server_nonce: server_nonce(),
            g: 3,
            dh_prime: prime,
            g_a,
            server_time: 0,
        };
        let b = [0x11u8; AUTH_KEY_BYTES];
        let (k1, gb1) = compute_auth_key(&inner, &b);
        let (k2, gb2) = compute_auth_key(&inner, &b);
        assert_eq!(k1, k2);
        assert_eq!(gb1, gb2);
        assert_eq!(gb1.len(), AUTH_KEY_BYTES, "g_b 必须定长");
        assert_eq!(k1.len(), AUTH_KEY_BYTES, "auth_key 必须定长");
        // g_b = 3^b mod p，必须落在 (1, p-1)。
        let gb = bytes_to_big(&gb1);
        assert!(gb > BigUint::from(1u32));
    }

    #[test]
    fn random_helpers_produce_the_right_lengths() {
        assert_eq!(random_bytes(7).len(), 7);
        assert_eq!(random_nonce().len(), NONCE_BYTES);
        assert_eq!(random_new_nonce().len(), NEW_NONCE_BYTES);
        // 两次调用不该相同（2^-128 的碰撞概率可以忽略）。
        assert_ne!(random_nonce(), random_nonce());
    }

    #[test]
    fn hex_decoding_rejects_odd_and_invalid_input() {
        assert!(hex_decode("abc").is_none());
        assert!(hex_decode("zz").is_none());
        assert_eq!(hex_decode("00ff"), Some(vec![0x00, 0xff]));
    }
}
