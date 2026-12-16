use super::*;
use axum::{
    Json,
    extract::{ConnectInfo, State as App},
    http::{HeaderMap, StatusCode},
};
use ring::{
    pbkdf2,
    rand::{SecureRandom, SystemRandom},
};
use std::{net::SocketAddr, num::NonZeroU32, os::unix::fs::DirBuilderExt};

const ROUNDS: NonZeroU32 = NonZeroU32::new(600_000).unwrap();
pub(super) struct Login {
    port: u16,
    verifier: Option<[u8; 48]>,
    gate: Arc<tokio::sync::Semaphore>,
}

pub(super) fn secret() -> anyhow::Result<String> {
    let mut bytes = [0; 32];
    SystemRandom::new().fill(&mut bytes)?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

fn password(path: &Path) -> anyhow::Result<[u8; 48]> {
    if path.try_exists()? {
        return fs::read(path)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid password file"));
    }
    let input = rpassword::prompt_password("首次开启外部访问，请设置管理密码（至少 12 个字符）：")?;
    ensure!(
        input.trim().chars().count() >= 12 && input.len() <= 1024,
        "密码长度不符合要求"
    );
    ensure!(
        input == rpassword::prompt_password("再次输入密码：")?,
        "两次密码不一致"
    );
    let mut bytes = [0; 48];
    let (salt, hash) = bytes.split_at_mut(16);
    SystemRandom::new().fill(salt)?;
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        ROUNDS,
        salt,
        input.as_bytes(),
        hash,
    );
    use std::io::Write;
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    file.write_all(&bytes)?;
    file.persist_noclobber(path)?;
    Ok(bytes)
}

pub(super) async fn run(lan: bool, port: u16, data: Option<PathBuf>) -> anyhow::Result<()> {
    let base = match data {
        Some(dir) => dir,
        None => std::env::current_exe()?.with_file_name("portable"),
    };
    let config = base.join("config");
    let root = base.join("files");
    let data = base.join("data");
    for dir in [&base, &config, &root, &data] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let meta = dir.symlink_metadata()?;
        ensure!(
            meta.is_dir() && meta.permissions().mode() & 0o077 == 0,
            "需要私有目录 (chmod 700): {}",
            dir.display()
        );
    }
    let lock = fs::File::create(config.join("web.lock"))?;
    lock.try_lock().context("portable web already running")?;
    let verifier = if lan {
        Some(password(&config.join("password"))?)
    } else {
        None
    };
    let mut names = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    let mut ips: Vec<_> = netdev::get_interfaces()
        .into_iter()
        .filter(|nic| nic.is_up())
        .flat_map(|nic| nic.ipv4.into_iter().map(|ip| ip.addr().to_string()))
        .collect();
    ips.sort();
    ips.dedup();
    names.extend(ips.iter().filter(|ip| *ip != "127.0.0.1").cloned());
    let cert = config.join("cert.pem");
    let key = config.join("key.pem");
    let manifest = config.join("addresses");
    let addresses = names.join(",");
    if !cert.try_exists()?
        || !key.try_exists()?
        || fs::read_to_string(&manifest).ok().as_ref() != Some(&addresses)
    {
        let pair = rcgen::generate_simple_self_signed(names)?;
        use std::io::Write;
        let mut private_key = tempfile::NamedTempFile::new_in(&config)?;
        private_key.write_all(pair.signing_key.serialize_pem().as_bytes())?;
        private_key.persist(&key)?;
        fs::write(&cert, pair.cert.pem())?;
        fs::write(manifest, addresses)?;
    }
    use rustls::pki_types::{CertificateDer, pem::PemObject};
    let der = CertificateDer::from_pem_file(&cert)?;
    let fingerprint = ring::digest::digest(&ring::digest::SHA256, der.as_ref());
    eprintln!("HTTPS 证书 SHA-256 {:02X?}", fingerprint.as_ref());
    let web = SocketAddr::from((if lan { [0; 4] } else { [127, 0, 0, 1] }, port));
    eprintln!(
        "便携目录 {}   本机 https://127.0.0.1:{port}",
        base.canonicalize()?.display()
    );
    if lan {
        for ip in ips {
            if !ip.starts_with("127.") {
                eprintln!("外部 https://{ip}:{port}");
            }
        }
    }
    let args = cli::Options {
        root,
        data,
        config,
        socket: base.join("control.sock"),
        web,
        bind: "0.0.0.0:48223".parse()?,
    };
    serve(
        args,
        Some(Login {
            port,
            verifier,
            gate: Arc::new(tokio::sync::Semaphore::new(1)),
        }),
    )
    .await
}

#[derive(serde::Deserialize)]
pub(super) struct Request {
    password: Option<String>,
}

pub(super) async fn session(
    App(server): App<Arc<Server>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    Json(req): Json<Request>,
) -> Result<Json<String>, StatusCode> {
    let login = server.portable.as_ref().ok_or(StatusCode::NOT_FOUND)?;
    if local_browser(
        peer,
        login.port,
        &headers,
        uri.authority().map(|a| a.as_str()),
    ) {
        return Ok(Json(server.token.clone()));
    }
    let verifier = login.verifier.ok_or(StatusCode::FORBIDDEN)?;
    let input = req.password.ok_or(StatusCode::UNAUTHORIZED)?;
    let permit = login
        .gate
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let valid = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        pbkdf2::verify(
            pbkdf2::PBKDF2_HMAC_SHA256,
            ROUNDS,
            &verifier[..16],
            input.as_bytes(),
            &verifier[16..],
        )
        .is_ok()
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if !valid {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(Json(server.token.clone()))
}

// The peer is supplied by the TCP listener. Never trust forwarded addresses.
fn local_browser(
    peer: SocketAddr,
    port: u16,
    headers: &HeaderMap,
    authority: Option<&str>,
) -> bool {
    // HTTP/2 uses :authority instead of the HTTP/1.1 Host header.
    let host = authority
        .or_else(|| headers.get("host").and_then(|v| v.to_str().ok()))
        .unwrap_or("");
    let local = ["127.0.0.1", "localhost"]
        .iter()
        .any(|name| host == format!("{name}:{}", port) || (port == 443 && host == *name));
    peer.ip().is_loopback()
        && local
        && headers
            .get("origin")
            .is_some_and(|origin| *origin == format!("https://{host}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_login_requires_loopback_and_same_origin() {
        let mut headers = HeaderMap::new();
        headers.insert("host", "127.0.0.1:8484".parse().unwrap());
        headers.insert("origin", "https://127.0.0.1:8484".parse().unwrap());
        let local = "127.0.0.1:52123".parse().unwrap();
        assert!(local_browser(local, 8484, &headers, None));
        headers.remove("host");
        assert!(local_browser(local, 8484, &headers, Some("127.0.0.1:8484")));
        headers.insert("host", "127.0.0.1:8484".parse().unwrap());
        headers.insert("x-forwarded-for", "127.0.0.1".parse().unwrap());
        assert!(!local_browser(
            "192.0.2.3:52123".parse().unwrap(),
            8484,
            &headers,
            None
        ));
        assert!(!local_browser(local, 9443, &headers, None));
        headers.insert("origin", "https://example.org".parse().unwrap());
        assert!(!local_browser(local, 8484, &headers, None));
        headers.insert("host", "example.org".parse().unwrap());
        assert!(!local_browser(local, 443, &headers, None));
    }
}
