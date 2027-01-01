//! Exercise the plugin without a filesystem, catalog, network or async runtime.
use anyhow::{Result, ensure};
use rustsync_media_library::{
    Documents, Library, PAGE_BYTES, ReadingPosition, position_path, validate_cover,
};
use serde_json::{Value, json};
use std::{cell::RefCell, collections::BTreeMap};

const WORK: &str = "563bcda0-0000-4000-8000-000000000001";
const DEVICE: &str = "563bcda0-0000-4000-8000-000000000002";

#[derive(Default)]
struct Store(RefCell<BTreeMap<String, (String, Vec<u8>)>>);

impl Documents for &Store {
    fn read(&self, path: &str, limit: u64) -> Result<Option<(String, Vec<u8>)>> {
        let files = self.0.borrow();
        let Some((tag, bytes)) = files.get(path) else {
            return Ok(None);
        };
        ensure!(bytes.len() as u64 <= limit, "too large");
        Ok(Some((tag.clone(), bytes.clone())))
    }

    fn put(&self, path: &str, expected: Option<&str>, bytes: &[u8]) -> Result<String> {
        let mut files = self.0.borrow_mut();
        let old = files.get(path).map(|(version, _)| version.as_str());
        ensure!(old == expected, "wrong base revision");
        let next = format!("{}+", old.unwrap_or("initial"));
        files.insert(path.into(), (next.clone(), bytes.to_vec()));
        Ok(next)
    }

    fn validate_path(path: &str) -> Result<()> {
        ensure!(!path.is_empty() && !path.contains(".."), "invalid path");
        Ok(())
    }

    fn validate_hash(hash: &str) -> Result<()> {
        ensure!(hash == "host-hash", "unknown hash");
        Ok(())
    }
}

#[test]
fn creation_requires_a_readable_id_but_legacy_ids_can_still_be_repaired() -> Result<()> {
    let store = Store::default();
    let library = Library::new(&store);
    let path = "media.json";
    for id in ["x".repeat(36), "0".repeat(36), WORK.replace('-', "_")] {
        assert!(
            library
                .media_record(path, None, Some(json!({"id":id})))
                .is_err()
        );
        assert!(store.0.borrow().is_empty());
    }
    let created = library.media_record(path, None, Some(json!({"id":WORK})))?;
    position_path(created["data"]["id"].as_str().unwrap(), DEVICE)?;

    let legacy = "old.media.json";
    let original = json!({"schemaVersion":1,"id":"x".repeat(36),"title":"原题"});
    let tag = (&store).put(legacy, None, &serde_json::to_vec(&original)?)?;
    assert_eq!(library.media_record(legacy, None, None)?["data"], original);
    let repaired = library.prepare_reading(legacy, Some(&tag), "小说", DEVICE, None)?;
    assert_eq!(repaired["data"]["id"], DEVICE);
    assert_eq!(repaired["data"]["title"], "原题");
    Ok(())
}

#[test]
fn locked_and_unknown_fields_survive_edits_and_rekeying() -> Result<()> {
    let store = Store::default();
    let library = Library::new(&store);
    let original = json!({"schemaVersion":1,"id":WORK,"lockedFields":["title"],
        "title":"原题","extra":{"provider":"local"}});
    let bytes = serde_json::to_vec(&original)?;
    let path = "a.media.json";
    let base = (&store).put(path, None, &bytes)?;
    let patch = |title| Some(json!({"id":WORK,"title":title,"tags":["新"]}));
    assert!(
        library
            .media_record(path, Some(&base), patch("改题"))
            .is_err()
    );
    let saved = library.media_record(path, Some(&base), patch("原题"))?;
    assert!(
        library
            .media_record(path, Some(&base), patch("原题"))
            .is_err()
    );
    let witness = "b.media.json";
    let change_id = || {
        library.prepare_reading(
            path,
            saved["version"].as_str(),
            "小说",
            DEVICE,
            Some(witness),
        )
    };
    assert!(change_id().is_err());
    (&store).put(witness, None, &bytes)?;
    let updated = change_id()?;
    let mut expected = original;
    expected["tags"] = json!(["新"]);
    expected["id"] = json!(DEVICE);
    assert_eq!(updated["data"], expected);
    assert_eq!(store.0.borrow()[witness].1, bytes);
    Ok(())
}

#[test]
fn progress_uses_work_relative_paths_and_utf8_page_boundaries() -> Result<()> {
    let store = Store::default();
    let library = Library::new(&store);
    let position = |offset| ReadingPosition {
        work: WORK.into(),
        device: DEVICE.into(),
        chapter: "01.txt".into(),
        hash: "host-hash".into(),
        page: 1,
        scroll: 0,
        offset: Some(offset),
        member: None,
        time: 1,
    };
    assert!(position(0).matches_source("书/01.txt"));
    assert!(position(0).matches_source("01.txt"));
    assert!(!position(0).matches_source("书/101.txt"));
    for offset in [PAGE_BYTES - 4, PAGE_BYTES * 2] {
        assert!(
            library
                .reading_position(WORK, DEVICE, None, Some(position(offset)))
                .is_err()
        );
    }
    let saved = library.reading_position(WORK, DEVICE, None, Some(position(PAGE_BYTES - 3)))?;
    let path = position_path(WORK, DEVICE)?;
    let data: Value = serde_json::from_slice(&store.0.borrow()[&path].1)?;
    assert_eq!(data["chapter"], "01.txt");
    assert_eq!(data, saved["data"]);
    let updated = library.reading_position(
        WORK,
        DEVICE,
        saved["version"].as_str(),
        Some(position(PAGE_BYTES * 2 - 1)),
    )?;
    assert_eq!(library.reading_position(WORK, DEVICE, None, None)?, updated);
    Ok(())
}

#[test]
fn malformed_personal_progress_cannot_be_overwritten() -> Result<()> {
    let store = Store::default();
    let library = Library::new(&store);
    let path = position_path(WORK, DEVICE)?;
    let mut data = json!({"work":WORK,"device":DEVICE,"chapter":"01.txt","hash":"host-hash",
        "page":0,"scroll":0,"time":1});
    let valid = serde_json::from_value(data.clone())?;
    data["sourcePath"] = json!("private/book/01.txt");
    let bytes = serde_json::to_vec(&data)?;
    let tag = (&store).put(&path, None, &bytes)?;
    assert!(library.reading_position(WORK, DEVICE, None, None).is_err());
    assert!(
        library
            .reading_position(WORK, DEVICE, Some(&tag), Some(valid))
            .is_err()
    );
    assert_eq!(store.0.borrow()[&path].1, bytes);
    Ok(())
}

#[test]
fn covers_require_a_generated_jpeg_name_and_bounded_input() {
    let name = format!("rs-cover-{WORK}.jpg");
    assert!(validate_cover(&name, 4 * 1024 * 1024).is_ok());
    assert!(validate_cover(&name, 4 * 1024 * 1024 + 1).is_err());
    for wrong in [
        format!("../{name}"),
        format!("{name}.png"),
        "rs-cover-x.jpg".into(),
    ] {
        assert!(validate_cover(&wrong, 1).is_err());
    }
}
