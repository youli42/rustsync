use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use flate2::{Compression, Decompress, FlushDecompress, Status, write::ZlibEncoder};
use iroh::{SecretKey, Signature};
use serde::{Deserialize, Serialize};
use std::io::Write;

use crate::{
    SyncMode,
    network::Peer,
    peer::{MAX_ROUTES, Route},
};

const PREFIX: &str = "RS1-";
const REPOSITORY_PREFIX: &str = "RS3-";
const MAX_CODE_LEN: usize = 16 * 1024;
// A repository code can carry the bounded directory of signed member routes.
const MAX_REPOSITORY_CODE_LEN: usize = 512 * 1024;
const TEMPORARY_SECONDS: u64 = 900;

#[derive(Debug)]
pub struct InvitationExpired;

impl std::fmt::Display for InvitationExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("临时共享码已过期，请使用新共享码")
    }
}

impl std::error::Error for InvitationExpired {}

fn now() -> Result<u64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs())
}

// Only public parameters travel in discovery queries. The token is a keyed
// MAC over these parameters and is only presented over authenticated QUIC.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Temporary {
    issued_at: u64,
    nonce: [u8; 8],
}

impl Temporary {
    fn new() -> Result<Self> {
        use ring::rand::{SecureRandom, SystemRandom};
        let mut nonce = [0; 8];
        SystemRandom::new().fill(&mut nonce)?;
        Ok(Self {
            issued_at: now()?,
            nonce,
        })
    }

    pub fn bytes(self) -> [u8; 16] {
        let mut data = [0; 16];
        data[..8].copy_from_slice(&self.issued_at.to_be_bytes());
        data[8..].copy_from_slice(&self.nonce);
        data
    }

    pub fn from_bytes(data: [u8; 16]) -> Self {
        Self {
            issued_at: u64::from_be_bytes(data[..8].try_into().unwrap()),
            nonce: data[8..].try_into().unwrap(),
        }
    }

    fn activation_delay(self, time: u64) -> Option<std::time::Duration> {
        let seconds = self.issued_at.saturating_sub(time);
        (1..=5)
            .contains(&seconds)
            .then(|| std::time::Duration::from_secs(seconds))
    }

    fn check_at(self, time: u64) -> Result<()> {
        ensure!(time >= self.issued_at, "临时共享码尚未生效，请检查设备时间");
        if time - self.issued_at >= TEMPORARY_SECONDS {
            return Err(InvitationExpired.into());
        }
        Ok(())
    }

    pub fn check(self) -> Result<()> {
        self.check_at(now()?)
    }

    pub fn token(self, root: &[u8; 32]) -> blake3::Hash {
        blake3::keyed_hash(root, &self.bytes())
    }
}

pub(crate) fn temporary_root(key: &SecretKey) -> [u8; 32] {
    *blake3::keyed_hash(&key.to_bytes(), b"rustsync/temporary-invitation/1").as_bytes()
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Credential {
    pub token: [u8; 32],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temporary: Option<Temporary>,
}

impl Credential {
    // Only callers redeeming a code locally may wait. Never extend the
    // validity window or make a network responder sleep on an incoming code.
    pub async fn wait_for_activation(self) -> Result<()> {
        if let Some(window) = self.temporary
            && let Some(delay) = window.activation_delay(now()?)
        {
            tokio::time::sleep(delay).await;
        }
        self.check()
    }

    pub fn check(self) -> Result<()> {
        if let Some(window) = self.temporary {
            window.check()?;
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignedTemporary {
    window: Temporary,
    signature: Signature,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareCodeKind {
    Permanent,
    Temporary,
}

#[derive(Serialize, Deserialize)]
struct Payload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inviter: Option<Route>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    members: Vec<Route>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    permanent: Option<Signature>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    temporary: Option<SignedTemporary>,
    pairing: String,
    hosts: Vec<String>,
    token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<SyncMode>,
}

pub(crate) struct DecodedCode {
    pub inviter: Option<Route>,
    // Some(empty) is a repository-wide invitation from the first member.
    // None preserves the issuer-only semantics of legacy codes.
    pub members: Option<Vec<Route>>,
    pub peer: Peer,
    pub hosts: Vec<String>,
    pub credential: Credential,
    pub mode: Option<SyncMode>,
}

// All RS3 members hold the same repository key. Derive a separate bearer
// credential so an invitation never contains the signing key itself.
pub(crate) fn permanent_token(key: &SecretKey) -> blake3::Hash {
    blake3::keyed_hash(&key.to_bytes(), b"rustsync/repository-invitation/1")
}

impl Payload {
    fn temporary_fields(&self, window: Temporary) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(
            "rustsync/temporary-code/1",
            window,
            &self.pairing,
            &self.token,
            &self.inviter,
            &self.members,
            &self.hosts,
            self.mode,
        ))?)
    }

    fn signed_fields(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(&(
            "rustsync/permanent-code/1",
            &self.pairing,
            &self.token,
            &self.inviter,
            &self.members,
            &self.hosts,
            self.mode,
        ))?)
    }
}

pub(crate) fn encode_repository(
    key: &SecretKey,
    kind: ShareCodeKind,
    mode: SyncMode,
    inviter: Route,
    mut members: Vec<Route>,
) -> Result<String> {
    let peer = Peer::repository(key.public());
    let share = inviter.ticket.share;
    members.retain(|route| {
        route.ticket.member != inviter.ticket.member && route.verify(peer.id, share).is_ok()
    });
    members.truncate(MAX_ROUTES - 1);
    let window = match kind {
        ShareCodeKind::Temporary => Some(Temporary::new()?),
        ShareCodeKind::Permanent => None,
    };
    let token = match window {
        Some(window) => window.token(&temporary_root(key)),
        None => permanent_token(key),
    };
    let mut payload = Payload {
        inviter: Some(inviter),
        members,
        permanent: None,
        temporary: None,
        pairing: peer.to_string(),
        hosts: Vec::new(),
        token: URL_SAFE_NO_PAD.encode(token.as_bytes()),
        mode: Some(mode),
    };
    if let Some(window) = window {
        payload.temporary = Some(SignedTemporary {
            window,
            signature: key.sign(&payload.temporary_fields(window)?),
        });
    } else {
        payload.permanent = Some(key.sign(&payload.signed_fields()?));
    }
    encode_payload(&payload, REPOSITORY_PREFIX, MAX_REPOSITORY_CODE_LEN)
}

pub(crate) fn encode(peer: Peer, hosts: Vec<String>, token: [u8; 32]) -> Result<String> {
    encode_with_mode(peer, hosts, token, None)
}

pub(crate) fn encode_with_mode(
    peer: Peer,
    hosts: Vec<String>,
    token: [u8; 32],
    mode: Option<SyncMode>,
) -> Result<String> {
    encode_invitation(peer, hosts, token, mode, None)
}

pub(crate) fn encode_invitation(
    peer: Peer,
    hosts: Vec<String>,
    token: [u8; 32],
    mode: Option<SyncMode>,
    inviter: Option<Route>,
) -> Result<String> {
    let payload = Payload {
        inviter,
        members: Vec::new(),
        permanent: None,
        temporary: None,
        mode,
        pairing: peer.to_string(),
        hosts,
        token: URL_SAFE_NO_PAD.encode(token),
    };
    let prefix = if peer.is_repository() {
        REPOSITORY_PREFIX
    } else {
        PREFIX
    };
    encode_payload(&payload, prefix, MAX_CODE_LEN)
}

fn encode_payload(payload: &Payload, prefix: &str, limit: usize) -> Result<String> {
    let mut bytes = serde_json::to_vec(payload)?;
    if prefix == REPOSITORY_PREFIX {
        ensure!(
            bytes.len() <= MAX_REPOSITORY_CODE_LEN,
            "共享码内容过多，请减少成员地址后重试"
        );
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&bytes)?;
        bytes = encoder.finish()?;
    }
    let code = format!("{prefix}{}", URL_SAFE_NO_PAD.encode(bytes));
    ensure!(
        code.len() <= limit,
        "共享码过长，请减少预定义主机或成员地址后重试"
    );
    Ok(code)
}

const INCOMPLETE: &str = "共享码不完整或已损坏，请重新复制完整共享码";

fn decode_payload(encoded: &str, repo: bool) -> Result<Payload> {
    let mut bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| anyhow::anyhow!("共享码格式错误，请检查是否漏复制了字符或包含空格、换行"))?;
    // Zlib with a 32 KiB window starts with 0x78. Legacy codes contain plain JSON.
    if repo && bytes.first() == Some(&0x78) {
        let mut decoder = Decompress::new(true);
        let mut json = vec![0; MAX_REPOSITORY_CODE_LEN + 1];
        let status = decoder
            .decompress(&bytes, &mut json, FlushDecompress::Finish)
            .map_err(|_| anyhow::anyhow!(INCOMPLETE))?;
        ensure!(
            decoder.total_out() <= MAX_REPOSITORY_CODE_LEN as u64,
            "共享码解压后过长，请重新生成"
        );
        ensure!(
            status == Status::StreamEnd && decoder.total_in() == bytes.len() as u64,
            INCOMPLETE
        );
        json.truncate(decoder.total_out() as usize);
        bytes = json;
    }
    serde_json::from_slice(&bytes).map_err(|e| {
        if e.is_eof() {
            anyhow::anyhow!(INCOMPLETE)
        } else {
            anyhow::anyhow!("共享码格式无效，请确认双方版本兼容并重新生成共享码")
        }
    })
}

pub(crate) fn repository(invitation: &str) -> Result<DecodedCode> {
    let input = invitation.trim();
    ensure!(
        input.starts_with(REPOSITORY_PREFIX),
        "请使用新版对等仓库共享码（RS3-）"
    );
    let code = decode(input)?.context("无效共享码")?;
    crate::hosts::normalize(&code.hosts)
        .map_err(|_| anyhow::anyhow!("共享码中的主机地址无效，请检查地址后重新生成"))?;
    let route = code.inviter.as_ref().context("缺少邀请设备")?;
    route
        .verify(code.peer.id, code.peer.share.context("缺少仓库 ID")?)
        .map_err(|_| anyhow::anyhow!("邀请设备信息校验失败，请向对方索取新共享码"))?;
    Ok(code)
}

pub(crate) fn decode(code: &str) -> Result<Option<DecodedCode>> {
    let repo = code.starts_with(REPOSITORY_PREFIX);
    let Some(encoded) = code.strip_prefix(if repo { REPOSITORY_PREFIX } else { PREFIX }) else {
        return Ok(None);
    };
    let limit = if repo {
        MAX_REPOSITORY_CODE_LEN
    } else {
        MAX_CODE_LEN
    };
    ensure!(code.len() <= limit, "共享码过长，请检查是否重复粘贴");
    let payload = decode_payload(encoded, repo)?;
    let mut token = [0; 32];
    let decoded = URL_SAFE_NO_PAD
        .decode(&payload.token)
        .map_err(|_| anyhow::anyhow!("共享码凭据无效，请重新生成共享码"))?;
    ensure!(
        decoded.len() == token.len(),
        "共享码凭据长度异常，请重新生成共享码"
    );
    token.copy_from_slice(&decoded);
    let peer: Peer = payload
        .pairing
        .parse()
        .map_err(|_| anyhow::anyhow!("共享码中的设备信息无效，请重新生成共享码"))?;
    ensure!(peer.is_repository() == repo, "共享码版本与仓库类型不匹配");
    let temporary = payload.temporary.as_ref().map(|t| t.window);
    let members = if payload.permanent.is_some() || temporary.is_some() {
        ensure!(
            repo && payload.inviter.is_some() && payload.members.len() < MAX_ROUTES,
            "无效的仓库成员列表"
        );
        if let Some(t) = &payload.temporary {
            ensure!(payload.permanent.is_none(), "共享码类型冲突");
            peer.id
                .verify(&payload.temporary_fields(t.window)?, &t.signature)
                .map_err(|_| anyhow::anyhow!("临时共享码签名无效，请向对方索取新共享码"))?;
        } else if let Some(signature) = &payload.permanent {
            peer.id
                .verify(&payload.signed_fields()?, signature)
                .map_err(|_| anyhow::anyhow!("永久共享码签名无效，请向对方索取新共享码"))?;
        }
        let share = peer.share.context("缺少仓库 ID")?;
        for route in &payload.members {
            route
                .verify(peer.id, share)
                .map_err(|_| anyhow::anyhow!("仓库成员信息校验失败，请向对方索取新共享码"))?;
        }
        Some(payload.members)
    } else {
        ensure!(
            payload.members.is_empty() && code.len() <= MAX_CODE_LEN,
            "无效的共享码"
        );
        None
    };
    Ok(Some(DecodedCode {
        inviter: payload.inviter,
        members,
        peer,
        hosts: payload.hosts,
        credential: Credential { token, temporary },
        mode: payload.mode,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FolderReplica, Receiver};

    #[test]
    fn malformed_codes_explain_how_to_retry() {
        let error = |body: &str| format!("{:#}", repository(&format!("RS3-{body}")).err().unwrap());
        assert_eq!(
            error(&URL_SAFE_NO_PAD.encode(br#"{"pairing":"abc"#)),
            INCOMPLETE
        );
        assert!(error("abc!").contains("格式错误"));
        assert!(error(&"A".repeat(MAX_REPOSITORY_CODE_LEN)).contains("过长"));
        assert!(
            error(&URL_SAFE_NO_PAD.encode(br#"{"pairing":"","hosts":[],"token":"AA"}"#))
                .contains("凭据长度")
        );
    }

    #[test]
    fn bounded_compressed_codes_require_a_complete_stream() -> Result<()> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&vec![b' '; MAX_REPOSITORY_CODE_LEN + 2])?;
        let bytes = encoder.finish()?;
        let error = decode_payload(&URL_SAFE_NO_PAD.encode(bytes), true)
            .err()
            .unwrap();
        assert!(error.to_string().contains("过长"));
        Ok(())
    }

    #[test]
    fn temporary_window_is_exactly_fifteen_minutes() {
        let window = Temporary {
            issued_at: 1000,
            nonce: [7; 8],
        };
        assert!(window.check_at(999).is_err());
        assert_eq!(window.activation_delay(994), None);
        assert_eq!(window.activation_delay(995).unwrap().as_secs(), 5);
        assert_eq!(window.activation_delay(999).unwrap().as_secs(), 1);
        assert_eq!(window.activation_delay(1000), None);
        assert_eq!(window.activation_delay(1900), None);
        assert!(window.check_at(1000).is_ok());
        assert!(window.check_at(1899).is_ok());
        assert!(window.check_at(1900).unwrap_err().is::<InvitationExpired>());
    }

    #[tokio::test]
    async fn local_join_waits_for_a_small_clock_difference() -> Result<()> {
        let mut credential = Credential {
            temporary: Some(Temporary {
                issued_at: now()? + 1,
                nonce: [0; 8],
            }),
            token: [0; 32],
        };
        credential.wait_for_activation().await?;
        credential.check()?;
        credential.temporary.as_mut().unwrap().issued_at = now()? + 60;
        assert!(credential.wait_for_activation().await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn expired_signed_code_only_identifies_a_saved_join() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let device = Receiver::open_device(&tmp.path().join("device"))?;
        let _node = device.start_peer("127.0.0.1:0".parse()?).await?;
        let dir = tmp.path().join("folder");
        std::fs::create_dir(&dir)?;
        let folder = FolderReplica::open(&device, &dir)?;
        let pairing = folder.create_repository().await?;
        let _active = folder.serve();
        let key =
            crate::Catalog::open(&device.identity_state)?.repository_key(pairing.parse()?, None)?;
        let original = folder.share_code(ShareCodeKind::Temporary).await?;
        let mut payload = decode_payload(&original[4..], true)?;
        let legacy = format!(
            "RS3-{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload)?)
        );
        eprintln!(
            "RS3 temporary: {} -> {} characters",
            legacy.len(),
            original.len()
        );
        assert!(original.len() < legacy.len());
        assert_eq!(
            Receiver::repository_invitation_id(&legacy)?,
            Receiver::repository_invitation_id(&original)?
        );
        let mut bytes = URL_SAFE_NO_PAD.decode(&original[4..])?;
        bytes.push(0);
        assert!(decode_payload(&URL_SAFE_NO_PAD.encode(&bytes), true).is_err());
        bytes.truncate(bytes.len() - 2);
        assert!(decode_payload(&URL_SAFE_NO_PAD.encode(&bytes), true).is_err());
        let mut window = payload.temporary.take().unwrap().window;
        window.issued_at -= TEMPORARY_SECONDS;
        payload.token = URL_SAFE_NO_PAD.encode(window.token(&temporary_root(&key)).as_bytes());
        payload.temporary = Some(SignedTemporary {
            window,
            signature: key.sign(&payload.temporary_fields(window)?),
        });
        let expired = encode_payload(&payload, REPOSITORY_PREFIX, MAX_REPOSITORY_CODE_LEN)?;
        assert_eq!(
            Receiver::saved_invitation_id(&expired)?,
            Receiver::repository_id(&pairing)?
        );
        assert!(
            Receiver::repository_invitation_id(&expired)
                .unwrap_err()
                .is::<InvitationExpired>()
        );
        let other = Receiver::open_device(&tmp.path().join("other"))?;
        let next = tmp.path().join("next");
        std::fs::create_dir(&next)?;
        let target = FolderReplica::open(&other, &next)?;
        assert!(
            target
                .join_repository(&expired)
                .await
                .unwrap_err()
                .is::<InvitationExpired>()
        );
        assert!(target.repository_pairing()?.is_none());
        Ok(())
    }
}
