use std::{
    collections::BTreeSet,
    net::{IpAddr, SocketAddr, SocketAddrV6},
    time::Duration,
};

use anyhow::{Result, ensure};
use tokio::{net::lookup_host, task::JoinSet, time::timeout};

const DNS_TIMEOUT: Duration = Duration::from_secs(3);

fn ip_address(host: &str, port: u16) -> Option<SocketAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Some(SocketAddr::new(ip, port));
    }
    format!("[{host}]:{port}")
        .parse::<SocketAddrV6>()
        .ok()
        .map(SocketAddr::V6)
}

fn usable(address: SocketAddr) -> bool {
    !address.ip().is_unspecified() && !address.ip().is_multicast()
}

pub(crate) fn normalize(hosts: &[String]) -> Result<Vec<String>> {
    let mut seen = BTreeSet::new();
    let mut normalized = Vec::new();
    for input in hosts {
        let input = input.trim();
        if input.is_empty() {
            continue;
        }
        let bracketed = input
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'));
        let host = bracketed.unwrap_or(input);
        let name = if let Some(address) = ip_address(host, 1) {
            ensure!(
                usable(address),
                "predefined host must be a unicast address: {input}"
            );
            match address {
                SocketAddr::V4(address) => address.ip().to_string(),
                SocketAddr::V6(address) if address.scope_id() != 0 => {
                    format!("{}%{}", address.ip(), address.scope_id())
                }
                SocketAddr::V6(address) => address.ip().to_string(),
            }
        } else {
            let domain = host.strip_suffix('.').unwrap_or(host);
            ensure!(
                bracketed.is_none()
                    && domain.len() <= 253
                    && !domain
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || byte == b'.')
                    && domain.split('.').all(|label| {
                        (1..=63).contains(&label.len())
                            && !label.starts_with('-')
                            && !label.ends_with('-')
                            && label
                                .bytes()
                                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                    }),
                "invalid predefined host {input:?}: enter an IP address or hostname without a port"
            );
            host.to_ascii_lowercase()
        };
        if seen.insert(name.clone()) {
            normalized.push(name);
        }
    }
    Ok(normalized)
}

pub(crate) async fn resolve(hosts: &[String], port: u16) -> BTreeSet<SocketAddr> {
    let mut addresses = BTreeSet::new();
    let mut lookups = JoinSet::new();
    for host in hosts {
        if let Some(address) = host
            .parse::<SocketAddr>()
            .ok()
            .or_else(|| ip_address(host, port))
        {
            if usable(address) {
                addresses.insert(address);
            }
        } else {
            let host = host.clone();
            lookups.spawn(async move {
                timeout(DNS_TIMEOUT, lookup_host((host.as_str(), port)))
                    .await
                    .ok()?
                    .ok()
                    .map(|addresses| {
                        addresses
                            .filter(|address| usable(*address))
                            .collect::<Vec<_>>()
                    })
            });
        }
    }
    while let Some(result) = lookups.join_next().await {
        if let Ok(Some(resolved)) = result {
            addresses.extend(resolved);
        }
    }
    addresses
}
