use super::*;
use crate::folder::resources::{Entry, Mutation};
use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, StatusCode as Code, Uri, header},
    response::{IntoResponse, Response},
};
use dav_server::{DavHandler, DavMethodSet};
use std::time::Duration;
use tokio::{io::AsyncWriteExt, sync::Mutex};
use tokio_stream::StreamExt;

fn authenticate(headers: &HeaderMap, grants: &Grants) -> Option<Login> {
    let (scheme, encoded) = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("Basic") {
        return None;
    }
    let raw = STANDARD.decode(encoded).ok()?;
    let (name, password) = std::str::from_utf8(&raw).ok()?.split_once(':')?;
    let grant = grants.read().unwrap().get(name)?.clone();
    (blake3::Hash::from_hex(&grant.digest).ok()? == blake3::hash(password.as_bytes())).then(|| {
        Login {
            grants: grants.clone(),
            name: name.to_owned(),
            grant,
        }
    })
}

fn path(uri: &Uri) -> Result<String, Code> {
    let raw = uri.path();
    if raw == "/" {
        return Ok(String::new());
    }
    if !raw.starts_with('/') || raw.contains("//") || raw.to_ascii_lowercase().contains("%2f") {
        return Err(Code::FORBIDDEN);
    }
    let relative = percent_encoding::percent_decode_str(raw.trim_matches('/'))
        .decode_utf8()
        .map_err(|_| Code::BAD_REQUEST)?;
    validate(&relative).map_err(|_| Code::FORBIDDEN)?;
    Ok(relative.into_owned())
}

fn preconditions(headers: &HeaderMap, entry: Option<&Entry>) -> Result<(), Code> {
    for (key, positive) in [(header::IF_MATCH, true), (header::IF_NONE_MATCH, false)] {
        if let Some(value) = headers.get(key) {
            let text = value.to_str().map_err(|_| Code::BAD_REQUEST)?;
            let matched = entry.is_some_and(|e| {
                text.split(',').any(|s| {
                    let s = s.trim();
                    s == "*" || s == format!("\"{}\"", e.tag)
                })
            });
            if matched != positive {
                return Err(Code::PRECONDITION_FAILED);
            }
        }
    }
    if headers.contains_key("if") || headers.contains_key(header::IF_UNMODIFIED_SINCE) {
        return Err(Code::PRECONDITION_FAILED);
    }
    Ok(())
}

pub(super) async fn serve<H: Host>(
    State(endpoint): State<Arc<Endpoint<H>>>,
    req: Request,
) -> Response {
    let Some(login) = authenticate(req.headers(), &endpoint.grants) else {
        return (
            Code::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Basic realm=\"RustSync WebDAV\"")],
        )
            .into_response();
    };
    let mut response = dispatch(endpoint, login, req)
        .await
        .unwrap_or_else(IntoResponse::into_response);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "private, no-store".parse().unwrap());
    // Uploaded HTML/SVG is untrusted, even when a browser remembers Basic auth.
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        "sandbox; default-src 'none'; frame-ancestors 'none'"
            .parse()
            .unwrap(),
    );
    response
        .headers_mut()
        .insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    response
}

async fn dispatch<H: Host>(
    endpoint: Arc<Endpoint<H>>,
    login: Login,
    req: Request,
) -> Result<Response, Code> {
    let host = endpoint.host.upgrade().ok_or(Code::SERVICE_UNAVAILABLE)?;
    let permit = endpoint
        .slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| Code::TOO_MANY_REQUESTS)?;
    if !host.available() || !matches!(host.folder().pending_storage(), Ok(None)) {
        return Err(Code::SERVICE_UNAVAILABLE);
    }
    let method = req.method().as_str();
    if req.headers().contains_key(header::ORIGIN)
        && !matches!(method, "GET" | "HEAD" | "OPTIONS" | "PROPFIND")
    {
        return Err(Code::FORBIDDEN);
    }
    let role = login.grant.role;
    let read = matches!(method, "GET" | "HEAD" | "PROPFIND");
    match method {
        "OPTIONS" => {
            let allow = match role {
                Role::Read => "OPTIONS, GET, HEAD, PROPFIND",
                Role::Write => "OPTIONS, GET, HEAD, PROPFIND, PUT, MKCOL, MOVE",
                Role::Manage => "OPTIONS, GET, HEAD, PROPFIND, PUT, MKCOL, MOVE, DELETE",
            };
            return Ok((
                Code::OK,
                [("dav", "1"), ("allow", allow), ("ms-author-via", "DAV")],
            )
                .into_response());
        }
        "GET" | "HEAD" | "PROPFIND" => (),
        "DELETE" if role != Role::Manage => return Err(Code::FORBIDDEN),
        "PUT" | "MKCOL" | "MOVE" | "DELETE" if role != Role::Read => (),
        "PUT" | "MKCOL" | "MOVE" => return Err(Code::FORBIDDEN),
        _ => return Err(Code::METHOD_NOT_ALLOWED),
    }
    let relative = path(req.uri())?;
    let full = login.full_path(&relative);
    let reader = host.clone();
    let entries = tokio::task::spawn_blocking(move || reader.folder().resource_index())
        .await
        .map_err(|_| Code::INTERNAL_SERVER_ERROR)?
        .map_err(|_| Code::SERVICE_UNAVAILABLE)?;
    if !login.valid() {
        return Err(Code::FORBIDDEN);
    }
    let root = &login.grant.root;
    if !root.is_empty() && !entries.get(root).is_some_and(|e| e.hash.is_none()) {
        return Err(Code::FORBIDDEN);
    }
    if read {
        let prefix = if root.is_empty() {
            String::new()
        } else {
            format!("{root}/")
        };
        let mut visible = BTreeMap::new();
        for (p, e) in entries {
            if let Some(name) = p.strip_prefix(&prefix)
                && validate(name).is_ok()
            {
                visible.insert(name.to_owned(), e);
            }
        }
        visible.insert(
            String::new(),
            Entry {
                tag: "root".into(),
                hash: None,
                size: 0,
                modified: None,
            },
        );
        let fs = filesystem::Files(Arc::new(filesystem::Snapshot {
            host,
            login,
            entries: visible,
            lazy: req.headers().contains_key(header::RANGE) || method == "HEAD",
            _permit: permit,
        }));
        let handler = DavHandler::builder()
            .filesystem(Box::new(fs))
            .methods(DavMethodSet::WEBDAV_RO)
            .allow_infinity_depth(false)
            .autoindex(false)
            .build_handler();
        return Ok(handler.handle(req).await.map(Body::new));
    }
    if relative.is_empty() {
        return Err(Code::FORBIDDEN);
    }
    let old = entries.get(&full);
    preconditions(req.headers(), old)?;
    let created = old.is_none();
    let expected = old.map(|e| e.tag.clone());
    let mut status = Code::CREATED;
    let action = match method {
        "PUT" => {
            if req.headers().contains_key(header::CONTENT_RANGE)
                || req.headers().contains_key("x-update-range")
            {
                return Err(Code::BAD_REQUEST);
            }
            if req.uri().path().ends_with('/') || old.is_some_and(|e| e.hash.is_none()) {
                return Err(Code::CONFLICT);
            }
            let mut file = tokio::fs::File::from_std(
                host.folder()
                    .resource_temp()
                    .map_err(|_| Code::INSUFFICIENT_STORAGE)?,
            );
            let mut body = req.into_body().into_data_stream();
            let mut since_check = 0;
            while let Some(chunk) = tokio::time::timeout(Duration::from_secs(60), body.next())
                .await
                .map_err(|_| Code::REQUEST_TIMEOUT)?
            {
                if !login.valid() {
                    return Err(Code::FORBIDDEN);
                }
                let chunk = chunk.map_err(|_| Code::BAD_REQUEST)?;
                since_check += chunk.len();
                if since_check >= 8 * 1024 * 1024 {
                    if !host.available() {
                        return Err(Code::INSUFFICIENT_STORAGE);
                    }
                    since_check = 0;
                }
                file.write_all(&chunk)
                    .await
                    .map_err(|_| Code::INSUFFICIENT_STORAGE)?;
            }
            file.flush().await.map_err(|_| Code::INSUFFICIENT_STORAGE)?;
            if !created {
                status = Code::NO_CONTENT;
            }
            Mutation::Put(file.into_std().await)
        }
        "MKCOL" => {
            if !created {
                return Err(Code::METHOD_NOT_ALLOWED);
            }
            if !axum::body::to_bytes(req.into_body(), 0)
                .await
                .map_err(|_| Code::UNSUPPORTED_MEDIA_TYPE)?
                .is_empty()
            {
                return Err(Code::UNSUPPORTED_MEDIA_TYPE);
            }
            Mutation::Mkdir
        }
        "MOVE" => {
            if created {
                return Err(Code::NOT_FOUND);
            }
            let uri = req
                .headers()
                .get("destination")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<Uri>().ok())
                .ok_or(Code::BAD_REQUEST)?;
            if uri
                .authority()
                .is_some_and(|a| a.as_str() != endpoint.bind.to_string())
                || uri.scheme_str().is_some_and(|s| s != "https")
            {
                return Err(Code::BAD_GATEWAY);
            }
            let dest = path(&uri)?;
            if dest.is_empty() {
                return Err(Code::FORBIDDEN);
            }
            let target = login.full_path(&dest);
            if entries.contains_key(&target) {
                return Err(Code::PRECONDITION_FAILED);
            }
            Mutation::Move(target)
        }
        "DELETE" => {
            if created {
                return Err(Code::NOT_FOUND);
            }
            if req.headers().get("depth").is_some_and(|d| d != "infinity") {
                return Err(Code::BAD_REQUEST);
            }
            status = Code::NO_CONTENT;
            Mutation::Delete
        }
        _ => return Err(Code::METHOD_NOT_ALLOWED),
    };
    // Do not hold the repository sync lock while waiting for a slow client.
    // Once started the commit must finish even if the HTTP connection goes away.
    let tag = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let _sync = host.sync_lock().blocking_lock();
        let _gate = host.projection().map(Mutex::blocking_lock);
        if !login.valid() || !host.available() {
            return Err(Code::FORBIDDEN);
        }
        host.folder()
            .resource_commit(&full, expected.as_deref(), action)
            .map_err(|_| Code::CONFLICT)
    })
    .await
    .map_err(|_| Code::INTERNAL_SERVER_ERROR)??;
    let mut response = status.into_response();
    if let Some(tag) = tag {
        response
            .headers_mut()
            .insert(header::ETAG, format!("\"{tag}\"").parse().unwrap());
    }
    Ok(response)
}
