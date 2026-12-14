use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 独立于 v1/v2 发行清单的根签名项，不写入发行清单的载荷列表。
pub const RELEASE_SIGNATURE_PATH: &str = "release-signature.json";
pub(super) const MAX_SIGNATURE_JSON: u64 = 4096;
const SIGNATURE_VERSION: u32 = 1;
const DOMAIN: &[u8] = b"gsm-agent/release-manifest/ed25519/v1\0";

/// 从调用方受保护的配置取得的 32 字节原始 Ed25519 公钥。
pub type ReleasePublicKey = [u8; 32];

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Envelope {
    format_version: u32,
    key_id: String,
    signature: String,
}

pub fn parse_public_key(hex: &str) -> Result<ReleasePublicKey> {
    ensure!(
        hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
        "受信发行公钥须为 64 个十六进制字符"
    );
    let mut key = [0; 32];
    for (byte, pair) in key.iter_mut().zip(hex.as_bytes().chunks_exact(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair)?, 16)?;
    }
    let point = curve25519_dalek::edwards::CompressedEdwardsY(key)
        .decompress()
        .context("受信发行公钥不是有效的 Ed25519 点")?;
    ensure!(
        point.compress().to_bytes() == key && !point.is_small_order() && point.is_torsion_free(),
        "受信发行公钥不是规范的 Ed25519 主阶子群点"
    );
    Ok(key)
}

pub fn build_public_key() -> Result<ReleasePublicKey> {
    use std::sync::OnceLock;
    static KEY: OnceLock<Result<ReleasePublicKey, String>> = OnceLock::new();
    KEY.get_or_init(|| {
        option_env!("GSM_RELEASE_PUBLIC_KEY_HEX")
            .context("本构建未配置受信发行公钥 GSM_RELEASE_PUBLIC_KEY_HEX")
            .and_then(parse_public_key)
            .map_err(|error| error.to_string())
    })
    .as_ref()
    .copied()
    .map_err(|error| anyhow::anyhow!("{error}"))
}

/// 原始公钥的 SHA-256，使用小写十六进制表示。
pub fn release_key_id(public_key: &ReleasePublicKey) -> String {
    format!("{:x}", Sha256::digest(public_key))
}

fn message(manifest: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        !manifest.is_empty() && manifest.len() as u64 <= super::MAX_JSON,
        "待签名的发行清单为空或超过大小上限"
    );
    let mut message = Vec::with_capacity(DOMAIN.len() + manifest.len());
    message.extend_from_slice(DOMAIN);
    message.extend_from_slice(manifest);
    Ok(message)
}

fn parse_signing_key(pkcs8: &[u8]) -> Result<Ed25519KeyPair> {
    Ed25519KeyPair::from_pkcs8_maybe_unchecked(pkcs8)
        .map_err(|_| anyhow::anyhow!("无法读取 Ed25519 PKCS#8 签名私钥"))
}

fn raw_public_key(key: &Ed25519KeyPair) -> Result<ReleasePublicKey> {
    key.public_key()
        .as_ref()
        .try_into()
        .context("Ed25519 公钥长度不符")
}

/// 从发布方的 PKCS#8 DER 私钥派生原始公钥，供独立部署信任配置使用。
pub fn release_public_key_from_pkcs8(pkcs8: &[u8]) -> Result<ReleasePublicKey> {
    raw_public_key(&parse_signing_key(pkcs8)?)
}

/// 对必须原样写入归档的发行清单字节签名，返回根签名项的 JSON 字节。
/// 私钥输入为未加密的 Ed25519 PKCS#8 DER（v1 或 v2），不包含在输出中。
pub fn sign_release_manifest(manifest: &[u8], pkcs8: &[u8]) -> Result<Vec<u8>> {
    let message = message(manifest)?;
    let key = parse_signing_key(pkcs8)?;
    let public_key = raw_public_key(&key)?;
    let envelope = Envelope {
        format_version: SIGNATURE_VERSION,
        key_id: release_key_id(&public_key),
        signature: STANDARD.encode(key.sign(&message).as_ref()),
    };
    Ok(serde_json::to_vec(&envelope)?)
}

pub(super) fn verify(
    manifest: &[u8],
    signature: &[u8],
    trusted_keys: &[ReleasePublicKey],
) -> Result<String> {
    // 不转述不可信 JSON 中的字段内容，避免把上传者数据写进诊断日志。
    let envelope: Envelope =
        serde_json::from_slice(signature).map_err(|_| anyhow::anyhow!("发行签名 JSON 无效"))?;
    ensure!(
        envelope.format_version == SIGNATURE_VERSION,
        "不支持的发行签名格式版本"
    );
    ensure!(
        super::valid_digest(&envelope.key_id),
        "发行签名密钥 ID 无效"
    );
    let signature = STANDARD
        .decode(&envelope.signature)
        .map_err(|_| anyhow::anyhow!("发行签名 Base64 编码无效"))?;
    ensure!(
        signature.len() == 64 && STANDARD.encode(&signature) == envelope.signature,
        "发行 Ed25519 签名长度或编码不符"
    );
    let trusted = trusted_keys
        .iter()
        .find(|key| release_key_id(key) == envelope.key_id)
        .context("发行签名未匹配任何受信发布者密钥")?;
    UnparsedPublicKey::new(&ED25519, trusted)
        .verify(&message(manifest)?, &signature)
        .map_err(|_| anyhow::anyhow!("发行清单 Ed25519 签名验证失败"))?;
    Ok(envelope.key_id)
}
