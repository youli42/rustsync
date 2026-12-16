use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use iroh::{SecretKey, Signature};
use serde::{Deserialize, Serialize};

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
    pairing: String,
    hosts: Vec<String>,
    token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<SyncMode>,
}

pub(crate) struct DecodedCode {
    pub inviter: Option<Route>,
    // Some(empty) is a repository-wide invitation from the first member.
    // None preserves the issuer-only semantics of temporary and legacy codes.
    pub members: Option<Vec<Route>>,
    pub peer: Peer,
    pub hosts: Vec<String>,
    pub token: [u8; 32],
    pub mode: Option<SyncMode>,
}

// All RS3 members hold the same repository key. Derive a separate bearer
// credential so an invitation never contains the signing key itself.
pub(crate) fn permanent_token(key: &SecretKey) -> blake3::Hash {
    blake3::keyed_hash(&key.to_bytes(), b"rustsync/repository-invitation/1")
}

impl Payload {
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

pub(crate) fn encode_permanent(
    key: &SecretKey,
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
    let mut payload = Payload {
        inviter: Some(inviter),
        members,
        permanent: None,
        pairing: peer.to_string(),
        hosts: Vec::new(),
        token: URL_SAFE_NO_PAD.encode(permanent_token(key).as_bytes()),
        mode: Some(mode),
    };
    payload.permanent = Some(key.sign(&payload.signed_fields()?));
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
    let code = format!(
        "{prefix}{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload)?)
    );
    ensure!(
        code.len() <= limit,
        "shared code is too long; remove some predefined hosts"
    );
    Ok(code)
}

pub(crate) fn repository(invitation: &str) -> Result<DecodedCode> {
    let input = invitation.trim();
    ensure!(
        input.starts_with(REPOSITORY_PREFIX),
        "请使用新版对等仓库共享码（RS3-）"
    );
    let code = decode(input)?.context("无效共享码")?;
    crate::hosts::normalize(&code.hosts)?;
    let route = code.inviter.as_ref().context("缺少邀请设备")?;
    route.verify(code.peer.id, code.peer.share.context("缺少仓库 ID")?)?;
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
    ensure!(code.len() <= limit, "invalid share code length");
    let payload: Payload = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(encoded)
            .context("invalid share code")?,
    )
    .context("invalid share code")?;
    let mut token = [0; 32];
    let decoded = URL_SAFE_NO_PAD
        .decode(&payload.token)
        .context("invalid share code credential")?;
    ensure!(
        decoded.len() == token.len(),
        "invalid share code credential length"
    );
    token.copy_from_slice(&decoded);
    let peer: Peer = payload.pairing.parse()?;
    ensure!(peer.is_repository() == repo, "共享码版本与仓库类型不匹配");
    let members = if let Some(signature) = &payload.permanent {
        ensure!(
            repo && payload.inviter.is_some() && payload.members.len() < MAX_ROUTES,
            "无效的仓库成员列表"
        );
        peer.id
            .verify(&payload.signed_fields()?, signature)
            .context("永久共享码签名无效")?;
        let share = peer.share.context("缺少仓库 ID")?;
        for route in &payload.members {
            route.verify(peer.id, share)?;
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
        token,
        mode: payload.mode,
    }))
}
