use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use iroh::{SecretKey, Signature};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};

use crate::{SyncMode, network::Peer, peer::Route};

const PREFIX: &str = "RS1-";
const REPOSITORY_PREFIX: &str = "RS4-";
const MAX_CODE_LEN: usize = 16 * 1024;
const MAX_REPOSITORY_CODE_LEN: usize = 512;
const MAX_HINTS: usize = 3;
const MAX_ALTERNATIVES: usize = 16;
const DOMAIN: &[u8] = b"rustsync/repository-code/4";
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
    pairing: String,
    hosts: Vec<String>,
    token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<SyncMode>,
}

pub(crate) struct DecodedCode {
    pub inviter: Option<Route>,
    pub hints: Vec<Hint>,
    pub peer: Peer,
    pub hosts: Vec<String>,
    pub credential: Credential,
    pub mode: Option<SyncMode>,
}

// All repository members hold the same repository key. Derive a separate bearer
// credential so an invitation never contains the signing key itself.
pub(crate) fn permanent_token(key: &SecretKey) -> blake3::Hash {
    blake3::keyed_hash(&key.to_bytes(), b"rustsync/repository-invitation/1")
}

// Bootstrap addresses only. The repository signature authenticates the
// endpoint IDs before dialing. PeerHello supplies full signed member routes.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Hint {
    pub id: [u8; 32],
    pub address: SocketAddr,
    pub alternatives: Vec<IpAddr>,
}

impl Hint {
    pub fn from_route(route: &Route) -> Self {
        let addresses = &route.announcement.addresses;
        Self {
            id: *route.ticket.member.as_bytes(),
            address: addresses.address,
            alternatives: addresses
                .alternatives
                .iter()
                .filter_map(|s| s.parse().ok())
                .take(MAX_ALTERNATIVES)
                .collect(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Invitation {
    repository: [u8; 32],
    token: [u8; 32],
    window: Option<Temporary>,
    mode: SyncMode,
    hints: Vec<Hint>,
}

impl Invitation {
    fn encode(&self, key: &SecretKey) -> Result<String> {
        // Keep every primary address. Allocate spare bytes round-robin so a
        // multi-homed issuer cannot crowd out the only reachable backup.
        let mut compact = self.clone();
        let alternatives: Vec<_> = compact
            .hints
            .iter_mut()
            .map(|h| std::mem::take(&mut h.alternatives))
            .collect();
        let mut bytes = postcard::to_allocvec(&compact)?;
        let budget = (MAX_REPOSITORY_CODE_LEN - REPOSITORY_PREFIX.len()) * 3 / 4;
        for index in 0..MAX_ALTERNATIVES {
            for (i, addresses) in alternatives.iter().enumerate() {
                let Some(&ip) = addresses.get(index) else {
                    continue;
                };
                compact.hints[i].alternatives.push(ip);
                let candidate = postcard::to_allocvec(&compact)?;
                if candidate.len() + 64 <= budget {
                    bytes = candidate;
                } else {
                    compact.hints[i].alternatives.pop();
                }
            }
        }
        let signature = key.sign(&[DOMAIN, &bytes].concat());
        bytes.extend_from_slice(&signature.to_bytes());
        let code = format!("{REPOSITORY_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes));
        ensure!(code.len() <= MAX_REPOSITORY_CODE_LEN, "共享码过长");
        Ok(code)
    }
}

pub(crate) fn encode_repository(
    key: &SecretKey,
    kind: ShareCodeKind,
    mode: SyncMode,
    inviter: Route,
    mut members: Vec<Route>,
) -> Result<String> {
    let share = *key.public().as_bytes();
    inviter.verify(key.public(), share)?;
    members.sort_by_key(|r| std::cmp::Reverse(r.announcement.issued));
    let hints = std::iter::once(Hint::from_route(&inviter))
        .chain(
            members
                .iter()
                .filter(|r| {
                    r.ticket.member != inviter.ticket.member
                        && r.verify(key.public(), share).is_ok()
                })
                .map(Hint::from_route),
        )
        .take(MAX_HINTS)
        .collect();
    let window = match kind {
        ShareCodeKind::Temporary => Some(Temporary::new()?),
        ShareCodeKind::Permanent => None,
    };
    let token = match window {
        Some(window) => window.token(&temporary_root(key)),
        None => permanent_token(key),
    };
    Invitation {
        repository: share,
        token: *token.as_bytes(),
        window,
        mode,
        hints,
    }
    .encode(key)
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
        mode,
        pairing: peer.to_string(),
        hosts,
        token: URL_SAFE_NO_PAD.encode(token),
    };
    ensure!(!peer.is_repository(), "仓库共享码需要仓库签名");
    let code = format!(
        "{PREFIX}{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload)?)
    );
    ensure!(code.len() <= MAX_CODE_LEN, "共享码过长");
    Ok(code)
}

const INCOMPLETE: &str = "共享码不完整或已损坏，请重新复制完整共享码";

pub(crate) fn repository(invitation: &str) -> Result<DecodedCode> {
    let input = invitation.trim();
    let encoded = input
        .strip_prefix(REPOSITORY_PREFIX)
        .context("请重新生成 RS4- 仓库共享码")?;
    ensure!(
        input.len() <= MAX_REPOSITORY_CODE_LEN,
        "共享码过长，请检查是否重复粘贴"
    );
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .context("共享码格式错误，请重新复制")?;
    ensure!(bytes.len() >= 32 + 32 + 64, INCOMPLETE);
    let (body, signature) = bytes.split_at(bytes.len() - 64);
    let id = iroh::EndpointId::from_bytes(body[..32].try_into()?).context(INCOMPLETE)?;
    id.verify(
        &[DOMAIN, body].concat(),
        &Signature::from_bytes(signature.try_into()?),
    )
    .context("共享码签名无效，请重新复制")?;
    let (data, rest) = postcard::take_from_bytes::<Invitation>(body).context(INCOMPLETE)?;
    ensure!(
        rest.is_empty()
            && data.repository == *id.as_bytes()
            && (1..=MAX_HINTS).contains(&data.hints.len()),
        INCOMPLETE
    );
    for hint in &data.hints {
        ensure!(
            hint.alternatives.len() <= MAX_ALTERNATIVES
                && hint.address.port() != 0
                && iroh::EndpointId::from_bytes(&hint.id)? != id,
            INCOMPLETE
        );
    }
    Ok(DecodedCode {
        inviter: None,
        hints: data.hints,
        peer: Peer::repository(id),
        hosts: vec![],
        credential: Credential {
            token: data.token,
            temporary: data.window,
        },
        mode: Some(data.mode),
    })
}

pub(crate) fn decode(code: &str) -> Result<Option<DecodedCode>> {
    if code.starts_with(REPOSITORY_PREFIX) {
        return repository(code).map(Some);
    }
    // Publisher shares use a separate protocol and cannot enroll repositories.
    let Some(encoded) = code.strip_prefix(PREFIX) else {
        return Ok(None);
    };
    ensure!(code.len() <= MAX_CODE_LEN, "共享码过长");
    let payload: Payload = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded)?)?;
    let peer: Peer = payload.pairing.parse()?;
    ensure!(!peer.is_repository(), "共享码版本与仓库类型不匹配");
    let token = URL_SAFE_NO_PAD
        .decode(payload.token)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("共享码凭据长度异常"))?;
    Ok(Some(DecodedCode {
        inviter: payload.inviter,
        hints: vec![],
        peer,
        hosts: payload.hosts,
        credential: Credential {
            token,
            temporary: None,
        },
        mode: payload.mode,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FolderReplica, Receiver};

    #[test]
    fn malformed_codes_explain_how_to_retry() {
        let error = |body: &str| format!("{:#}", repository(&format!("RS4-{body}")).err().unwrap());
        assert_eq!(error("AAAA"), INCOMPLETE);
        assert!(error("abc!").contains("格式错误"));
        assert!(error(&"A".repeat(MAX_REPOSITORY_CODE_LEN)).contains("过长"));
        assert!(repository("RS3-AAAA").is_err());
    }

    #[test]
    fn bounded_repository_codes_roundtrip() -> Result<()> {
        let key = SecretKey::generate();
        let mut data = Invitation {
            repository: *key.public().as_bytes(),
            token: *permanent_token(&key).as_bytes(),
            mode: SyncMode::Selective,
            window: None,
            hints: vec![Hint {
                id: *SecretKey::generate().public().as_bytes(),
                address: "127.0.0.1:48223".parse()?,
                alternatives: vec![],
            }],
        };
        for temporary in [false, true] {
            if temporary {
                let window = Temporary::new()?;
                data.token = *window.token(&temporary_root(&key)).as_bytes();
                data.window = Some(window);
            }
            let code = data.encode(&key)?;
            eprintln!(
                "single IPv4 temporary={temporary}: {} characters",
                code.len()
            );
            assert!(code.len() <= 256);
            let decoded = repository(&code)?;
            assert_eq!(decoded.mode, Some(SyncMode::Selective));
            assert_eq!(decoded.credential.token, data.token);
            assert_eq!(decoded.hints[0].address, data.hints[0].address);
            assert!(repository(&code[..code.len() - 1]).is_err());
            assert!(repository(&(code + "AA")).is_err());
        }
        data.window.as_mut().unwrap().issued_at = u64::MAX;
        data.hints = (0..MAX_HINTS)
            .map(|_| Hint {
                id: *SecretKey::generate().public().as_bytes(),
                address: "[2001:db8::1]:65535".parse().unwrap(),
                alternatives: vec![],
            })
            .collect();
        for hint in &mut data.hints {
            hint.alternatives = (2..=17)
                .map(|i| format!("2001:db8::{i}").parse().unwrap())
                .collect();
        }
        let code = data.encode(&key)?;
        assert!(code.len() <= MAX_REPOSITORY_CODE_LEN);
        let decoded = repository(&code)?;
        assert_eq!(decoded.hints.len(), MAX_HINTS);
        for (actual, original) in decoded.hints.iter().zip(&data.hints) {
            assert_eq!(actual.address, original.address);
            assert_eq!(actual.alternatives.first(), original.alternatives.first());
            assert!(actual.alternatives.len() < MAX_ALTERNATIVES);
        }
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
        let bytes = URL_SAFE_NO_PAD.decode(&original[4..])?;
        let mut data: Invitation = postcard::from_bytes(&bytes[..bytes.len() - 64])?;
        let window = data.window.as_mut().unwrap();
        window.issued_at -= TEMPORARY_SECONDS;
        data.token = *window.token(&temporary_root(&key)).as_bytes();
        let expired = data.encode(&key)?;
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
