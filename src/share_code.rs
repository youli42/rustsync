use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};

use crate::{SyncMode, network::Peer};

const PREFIX: &str = "RS1-";
const REPOSITORY_PREFIX: &str = "RS3-";
const MAX_CODE_LEN: usize = 16 * 1024;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareCodeKind {
    Permanent,
    Temporary,
}

#[derive(Serialize, Deserialize)]
struct Payload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inviter: Option<crate::peer::Route>,
    pairing: String,
    hosts: Vec<String>,
    token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<SyncMode>,
}

pub(crate) struct DecodedCode {
    pub inviter: Option<crate::peer::Route>,
    pub peer: Peer,
    pub hosts: Vec<String>,
    pub token: [u8; 32],
    pub mode: Option<SyncMode>,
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
    inviter: Option<crate::peer::Route>,
) -> Result<String> {
    let payload = Payload {
        inviter,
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
    let code = format!(
        "{prefix}{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload)?)
    );
    ensure!(
        code.len() <= MAX_CODE_LEN,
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
    let route = code.inviter.as_ref().context("缺少邀请设备")?;
    route.verify(code.peer.id, code.peer.share.context("缺少仓库 ID")?)?;
    Ok(code)
}

pub(crate) fn decode(code: &str) -> Result<Option<DecodedCode>> {
    let repo = code.starts_with(REPOSITORY_PREFIX);
    let Some(encoded) = code.strip_prefix(if repo { REPOSITORY_PREFIX } else { PREFIX }) else {
        return Ok(None);
    };
    ensure!(code.len() <= MAX_CODE_LEN, "invalid share code length");
    let payload: Payload = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(encoded)
            .context("invalid share code")?,
    )
    .context("invalid share code")?;
    let mut token = [0; 32];
    let decoded = URL_SAFE_NO_PAD
        .decode(payload.token)
        .context("invalid share code credential")?;
    ensure!(
        decoded.len() == token.len(),
        "invalid share code credential length"
    );
    token.copy_from_slice(&decoded);
    let peer: Peer = payload.pairing.parse()?;
    ensure!(peer.is_repository() == repo, "共享码版本与仓库类型不匹配");
    Ok(Some(DecodedCode {
        inviter: payload.inviter,
        peer,
        hosts: payload.hosts,
        token,
        mode: payload.mode,
    }))
}
