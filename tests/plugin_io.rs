use http::{HeaderMap, Method};
use rustsync::{plugin_io::*, plugins::Access};
use std::{fs::File, io::Write};
fn bytes(offset: u64, length: u64) -> ReadRequest {
    ReadRequest::Bytes {
        index: 0,
        offset,
        length,
    }
}
#[test]
fn books() -> anyhow::Result<()> {
    for name in ["book.cbz", "book.cbr"] {
        let book = |access| {
            open(
                "comic".into(),
                "books".into(),
                access,
                name.into(),
                File::open(format!("tests/fixtures/sdk3/{name}"))?,
            )
        };
        let g = book(Access::Comic)?;
        assert_eq!(g.entries.len(), 2);
        assert_eq!(g.entries[0].name, "pages/2.png");
        assert!(read(&g.token, bytes(0, 1)).is_err());
        for index in 0..2 {
            assert_eq!(
                read(
                    &g.token,
                    ReadRequest::Page {
                        index,
                        thumbnail: false
                    }
                )?,
                include_bytes!("../src-tauri/icons/icon.png")
            );
            assert!(
                !read(
                    &g.token,
                    ReadRequest::Page {
                        index,
                        thumbnail: true
                    }
                )?
                .is_empty()
            );
        }
        assert!(
            read(
                &g.token,
                ReadRequest::Page {
                    index: 2,
                    thumbnail: false
                }
            )
            .is_err()
        );
        close(&g.token);
        let g = book(Access::Archive)?;
        assert_eq!(g.entries.len(), 3);
        assert_eq!(read(&g.token, bytes(1, 65536))?, b"otes");
        assert!(
            read(
                &g.token,
                ReadRequest::Page {
                    index: 1,
                    thumbnail: false
                }
            )
            .is_err()
        );
        revoke_repo("books");
        assert!(read(&g.token, bytes(0, 1)).is_err());
    }
    Ok(())
}
#[test]
fn file_and_media() -> anyhow::Result<()> {
    let mut f = tempfile::tempfile()?;
    let data: Vec<u8> = (0..2200000).map(|n| (n % 251) as u8).collect();
    f.write_all(&data)?;
    let g = open(
        "text".into(),
        "music".into(),
        Access::File,
        "a.txt".into(),
        f.try_clone()?,
    )?;
    let mut all = vec![];
    while all.len() < data.len() {
        all.extend(read(&g.token, bytes(all.len() as u64, 65536))?);
    }
    assert_eq!(all, data);
    assert!(read(&g.token, bytes(0, 65537)).is_err());
    let mut headers = HeaderMap::new();
    assert_eq!(media(&g.token, &Method::GET, &headers).status(), 403);
    revoke_scoped("text", |repo| repo == "music");
    assert!(read(&g.token, bytes(0, 1)).is_ok());
    revoke_scoped("text", |_| false);
    assert!(read(&g.token, bytes(0, 1)).is_err());
    let g = open(
        "player".into(),
        "music".into(),
        Access::Media,
        "a.wav".into(),
        f,
    )?;
    assert!(read(&g.token, bytes(0, 1)).is_err());
    assert_eq!(
        media(&g.token, &Method::HEAD, &headers).headers()["content-length"],
        "2200000"
    );
    for (value, start, end) in [
        ("0-", 0, 1048576),
        ("1100000-1100033", 1100000, 1100034),
        ("-20", 2199980, 2200000),
    ] {
        headers.insert("range", format!("bytes={value}").parse()?);
        let r = media(&g.token, &Method::GET, &headers);
        assert_eq!(r.status(), 206);
        assert_eq!(r.body(), &data[start..end]);
    }
    headers.insert("range", "bytes=2200000-".parse()?);
    assert_eq!(media(&g.token, &Method::GET, &headers).status(), 416);
    revoke_plugin("player");
    assert_eq!(media(&g.token, &Method::GET, &headers).status(), 404);
    Ok(())
}

#[test]
fn upgrade_requires_explicit_sdk_permissions_and_preserves_switch() -> anyhow::Result<()> {
    use rustsync::plugins::{Manifest, Registry, Request};
    let source = include_str!("../examples/ink-reader.js");
    let mut m: Manifest = serde_json::from_str(
        source
            .lines()
            .next()
            .unwrap()
            .strip_prefix("// @rustsync ")
            .unwrap(),
    )?;
    m.javascript = Some(source.to_owned());
    let mut r = Registry::default();
    let upgrade = || Request::Upgrade {
        manifest: m.clone(),
    };
    assert!(r.apply(upgrade(), &[]).is_err());
    let mut old = m.clone();
    old.api_version = 2;
    assert!(
        r.apply(
            Request::Install {
                manifest: old.clone()
            },
            &[]
        )
        .is_err()
    );
    old.access = None;
    old.extensions.clear();
    r.installed.insert(old.id.clone(), old); // Legacy offline install.
    r.apply(
        Request::Toggle {
            plugin: m.id.clone(),
            enabled: false,
        },
        &[],
    )?;
    r.apply(upgrade(), &[])?;
    assert!(!r.enabled(&m.id));
    assert_eq!(r.manifest(&m.id).unwrap().api_version, 3);
    assert!(r.installed.is_empty());
    Ok(())
}

#[test]
fn package_scopes_are_enforced_and_removed() -> anyhow::Result<()> {
    use rustsync::plugins::{Manifest, Registry, Request, Scope};
    for scope in [Scope::Global, Scope::Repository] {
        let mut registry = Registry::default();
        let mut manifest: Manifest =
            serde_json::from_str(include_str!("../examples/comic-reader.rsplugin"))?;
        manifest.scope = scope;
        let plugin = manifest.id.clone();
        registry.apply(Request::Install { manifest }, &[])?;
        let set = |repo| Request::Set {
            plugin: plugin.clone(),
            repo,
            enabled: Some(true),
            values: None,
        };
        let global = scope == Scope::Global;
        assert_eq!(registry.effective(&plugin, "A"), global);
        assert_eq!(registry.apply(set(None), &[]).is_ok(), global);
        assert_eq!(registry.apply(set(Some("A".into())), &[]).is_ok(), !global);
        assert!(registry.effective(&plugin, "A"));
        assert_eq!(registry.effective(&plugin, "B"), global);
        registry.apply(
            Request::Remove {
                plugin: plugin.clone(),
            },
            &[],
        )?;
        assert!(!registry.effective(&plugin, "A"));
    }
    Ok(())
}
