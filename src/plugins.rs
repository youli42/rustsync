//! Persisted package metadata. Only the isolated frontend runtime evaluates JavaScript.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Registry {
    pub enabled_builtins: BTreeSet<String>,
    pub disabled: BTreeSet<String>,
    pub installed: BTreeMap<String, Manifest>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub id: String,
    pub api_version: u32,
    pub name: String,
    pub version: String,
    pub description: String,
    #[serde(default)]
    pub views: Vec<View>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub javascript: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<Access>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct View {
    pub name: String,
    pub layout: Layout,
    pub extensions: Vec<String>,
    pub sort: Sort,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layout {
    Gallery,
    Reader,
    List,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sort {
    Path,
    Recent,
    Size,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    Comic,
    File,
    Media,
    Archive,
    Gallery,
}

impl Manifest {
    pub fn validate(&self) -> Result<()> {
        if self.api_version == 3 {
            ensure!(
                self.access.is_some()
                    && (1..=32).contains(&self.extensions.len())
                    && self.extensions.iter().all(|s| (1..=16).contains(&s.len())
                        && s.bytes()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())),
                "API 3 需声明访问类型和文件扩展名"
            );
        } else {
            ensure!(
                self.access.is_none() && self.extensions.is_empty(),
                "旧版插件不能申请新权限"
            );
        }
        match (self.api_version, &self.javascript) {
            (1, None) => ensure!(
                (1..=8).contains(&self.views.len()),
                "每个插件需提供 1–8 个视图"
            ),
            (2 | 3, Some(source)) => ensure!(
                self.views.is_empty() && !source.trim().is_empty() && source.len() <= 64 * 1024,
                "JavaScript 插件应只包含非空脚本，最大 64 KiB"
            ),
            _ => anyhow::bail!("插件 API 版本与内容不匹配"),
        }
        ensure!(
            self.id.len() <= 96
                && self.id.contains('.')
                && !self.id.starts_with("org.rustsync.")
                && self.id.split('.').all(|part| !part.is_empty()
                    && part
                        .bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')),
            "插件 ID 格式无效或使用了保留名称"
        );
        let label = |s: &str, max: usize| {
            !s.trim().is_empty() && s.chars().count() <= max && !s.chars().any(char::is_control)
        };
        ensure!(
            label(&self.name, 48) && label(&self.description, 240) && label(&self.version, 24),
            "请检查插件名称、版本和简介"
        );
        for view in &self.views {
            ensure!(
                label(&view.name, 32)
                    && (1..=64).contains(&view.extensions.len())
                    && view.extensions.iter().all(|s| (1..=16).contains(&s.len())
                        && s.bytes()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())),
                "请检查视图名称和小写文件扩展名"
            );
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
pub enum Request {
    List,
    Install { manifest: Manifest },
    Upgrade { manifest: Manifest },
    Remove { plugin: String },
    Toggle { plugin: String, enabled: bool },
}

pub fn bundled() -> &'static [Manifest] {
    static APPS: std::sync::LazyLock<Vec<Manifest>> = std::sync::LazyLock::new(|| {
        let mut apps: Vec<Manifest> =
            serde_json::from_str(include_str!("bundled-views.json")).unwrap();
        let source = include_str!("../examples/ink-reader.js");
        let mut reader: Manifest = serde_json::from_str(
            source
                .lines()
                .next()
                .unwrap()
                .strip_prefix("// @rustsync ")
                .unwrap(),
        )
        .unwrap();
        reader.javascript = Some(source.replace("\r\n", "\n"));
        apps.push(reader);
        for app in &apps {
            app.validate().expect("invalid bundled plugin");
        }
        apps
    });
    &APPS
}

impl Registry {
    pub fn manifest(&self, id: &str) -> Option<&Manifest> {
        self.installed
            .get(id)
            .or_else(|| bundled().iter().find(|app| app.id == id))
    }

    // Old clients persisted copies of the offline catalog. Preserve custom forks.
    pub fn migrate_bundled(&mut self) {
        for app in bundled() {
            if let Some(old) = self.installed.get(&app.id) {
                let mut normalized = old.clone();
                normalized.javascript = normalized.javascript.map(|js| js.replace("\r\n", "\n"));
                if serde_json::to_value(normalized).unwrap() == serde_json::to_value(app).unwrap() {
                    if self.enabled(&app.id) {
                        self.enabled_builtins.insert(app.id.clone());
                    }
                    self.installed.remove(&app.id);
                }
            }
        }
    }

    pub fn enabled(&self, id: &str) -> bool {
        !self.disabled.contains(id)
            && (self.installed.contains_key(id) || self.enabled_builtins.contains(id))
    }

    pub fn apply(
        &mut self,
        request: Request,
        builtins: &[crate::services::Descriptor],
    ) -> Result<()> {
        let builtin = |id: &str| builtins.iter().any(|b| b.id == id);
        match request {
            Request::List => {}
            Request::Install { manifest } => {
                manifest.validate()?;
                ensure!(
                    !builtin(&manifest.id) && self.manifest(&manifest.id).is_none(),
                    "插件已安装，不能覆盖已有插件"
                );
                ensure!(self.installed.len() < 64, "已达到 64 个本地插件上限");
                self.disabled.remove(&manifest.id);
                self.installed.insert(manifest.id.clone(), manifest);
            }
            Request::Upgrade { manifest } => {
                manifest.validate()?;
                ensure!(
                    !builtin(&manifest.id)
                        && manifest.api_version == 3
                        && self
                            .installed
                            .get(&manifest.id)
                            .is_some_and(|old| old.api_version >= 2),
                    "仅能更新已安装的脚本插件"
                );
                self.installed.insert(manifest.id.clone(), manifest);
            }
            Request::Remove { plugin } => {
                ensure!(
                    !builtin(&plugin) && self.installed.remove(&plugin).is_some(),
                    "只能卸载已安装的本地插件"
                );
                self.disabled.remove(&plugin);
                self.enabled_builtins.remove(&plugin);
            }
            Request::Toggle { plugin, enabled } => {
                ensure!(
                    builtin(&plugin) || self.manifest(&plugin).is_some(),
                    "找不到此插件"
                );
                if !self.installed.contains_key(&plugin) {
                    if enabled {
                        self.enabled_builtins.insert(plugin.clone());
                    } else {
                        self.enabled_builtins.remove(&plugin);
                    }
                }
                if enabled {
                    self.disabled.remove(&plugin);
                } else {
                    self.disabled.insert(plugin);
                }
            }
        }
        self.migrate_bundled();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn javascript_is_versioned_and_bounded() -> Result<()> {
        let mut m: Manifest = serde_json::from_str(SAMPLE)?;
        m.javascript = Some("function render() {}".into());
        assert!(m.validate().is_err());
        m.api_version = 2;
        assert!(m.validate().is_err());
        m.views.clear();
        m.validate()?;
        let mut r = Registry::default();
        r.apply(
            Request::Install {
                manifest: m.clone(),
            },
            &[],
        )?;
        let saved: Registry = serde_json::from_value(serde_json::to_value(&r)?)?;
        assert_eq!(saved.installed[&m.id].javascript, m.javascript);
        m.javascript = Some("x".repeat(65537));
        assert!(m.validate().is_err());
        Ok(())
    }

    #[test]
    fn builtins_are_opt_in_and_survive_restart() -> Result<()> {
        let mut registry = Registry::default();
        let services = [crate::services::Descriptor {
            id: "org.rustsync.webdav",
            name: "WebDAV",
            api_version: 1,
        }];
        for id in bundled()
            .iter()
            .map(|app| app.id.as_str())
            .chain([services[0].id])
        {
            assert!(!registry.enabled(id));
            for enabled in [true, false] {
                registry.apply(
                    Request::Toggle {
                        plugin: id.into(),
                        enabled,
                    },
                    &services,
                )?;
                registry = serde_json::from_value(serde_json::to_value(&registry)?)?;
                assert_eq!(registry.enabled(id), enabled);
                assert!(registry.installed.is_empty());
            }
            assert!(
                registry
                    .apply(Request::Remove { plugin: id.into() }, &services)
                    .is_err()
            );
        }
        let app = &bundled()[0];
        assert!(
            registry
                .apply(
                    Request::Install {
                        manifest: app.clone()
                    },
                    &services
                )
                .is_err()
        );
        registry.installed.insert(app.id.clone(), app.clone());
        registry.disabled.remove(&app.id);
        registry.migrate_bundled();
        assert!(registry.enabled(&app.id));
        assert!(registry.installed.is_empty());
        Ok(())
    }

    const SAMPLE: &str = include_str!("../examples/comic-reader.rsplugin");
    #[test]
    fn install_toggle_restart_remove() -> Result<()> {
        let mut state = Registry::default();
        let manifest: Manifest = serde_json::from_str(SAMPLE)?;
        let plugin = manifest.id.clone();
        state.apply(
            Request::Install {
                manifest: manifest.clone(),
            },
            &[],
        )?;
        assert!(state.apply(Request::Install { manifest }, &[]).is_err());
        state.apply(
            Request::Toggle {
                plugin: plugin.clone(),
                enabled: false,
            },
            &[],
        )?;
        let mut state: Registry = serde_json::from_value(serde_json::to_value(&state)?)?;
        assert!(!state.enabled(&plugin));
        assert_eq!(state.installed[&plugin].views.len(), 2);
        state.apply(Request::Remove { plugin }, &[])?;
        assert!(state.installed.is_empty() && state.disabled.is_empty());
        Ok(())
    }

    #[test]
    fn reject_reserved_incompatible_or_mixed_packages() {
        for (field, value) in [
            ("id", json!("org.rustsync.webdav")),
            ("api_version", json!(9)),
            ("views", json!([])),
            ("script", json!("app.js")),
            ("id", json!("../bad")),
        ] {
            let mut sample: serde_json::Value = serde_json::from_str(SAMPLE).unwrap();
            sample[field] = value;
            if let Ok(m) = serde_json::from_value::<Manifest>(sample) {
                assert!(m.validate().is_err());
            }
        }
    }
}
