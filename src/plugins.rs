//! Persisted package metadata. Only the isolated frontend runtime evaluates JavaScript.
#[cfg(feature = "media-library")]
pub mod library;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Registry {
    pub defaults: BTreeMap<String, Options>,
    pub overrides: BTreeMap<String, BTreeMap<String, Override>>,
    pub migrated_services: bool,
    pub enabled_builtins: BTreeSet<String>,
    pub disabled: BTreeSet<String>,
    pub installed: BTreeMap<String, Manifest>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    #[serde(default)]
    pub scope: Scope,
    #[serde(default)]
    pub settings: BTreeMap<String, Field>,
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

type Options = BTreeMap<String, serde_json::Value>;
#[derive(Default, Clone, Serialize, Deserialize)]
pub struct Override {
    pub enabled: Option<bool>,
    pub values: Options,
}
#[derive(Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Global,
    Repository,
    #[default]
    Both,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Field {
    label: String,
    kind: String,
    default: serde_json::Value,
    #[serde(default)]
    choices: Vec<String>,
    min: Option<i32>,
    max: Option<i32>,
}
impl Field {
    fn accepts(&self, v: &serde_json::Value) -> bool {
        match self.kind.as_str() {
            "switch" => v.is_boolean(),
            "number" | "range" => v.as_i64().is_some_and(|n| {
                (self.min.unwrap_or(0) as i64..=self.max.unwrap_or(100) as i64).contains(&n)
            }),
            "select" | "radio" => self.choices.iter().any(|c| v == c),
            "multi" => v.as_array().is_some_and(|a| {
                a.len() <= self.choices.len()
                    && a.iter().all(|x| self.choices.iter().any(|c| x == c))
            }),
            "file" | "directory" => v.as_str().is_some_and(|s| {
                s.len() <= 4096
                    && !s.contains(['\\', ':', '\0'])
                    && (s.is_empty() || s.split('/').all(|part| !matches!(part, "" | "." | "..")))
            }),
            "text" => v.as_str().is_some_and(|s| s.len() <= 1024),
            "color" => v.as_str().is_some_and(|s| {
                s.len() == 7 && s.starts_with('#') && s[1..].bytes().all(|b| b.is_ascii_hexdigit())
            }),
            _ => false,
        }
    }
}
impl Manifest {
    pub fn validate(&self) -> Result<()> {
        self.validate_source(false)
    }

    fn validate_source(&self, bundled: bool) -> Result<()> {
        // Only compiled-in pages may use the host UI. Installed files never supply a module URL.
        let page = bundled && self.api_version == 4 && self.id.starts_with("org.rustsync.");
        ensure!(
            self.settings.len() <= 32
                && self.settings.iter().all(|(k, f)| !k.is_empty()
                    && k.len() <= 64
                    && k != "__proto__"
                    && !f.label.is_empty()
                    && f.label.len() <= 128
                    && f.choices.len() <= 128
                    && matches!(f.kind.as_str(), "radio" | "select" | "multi")
                        != f.choices.is_empty()
                    && f.choices.iter().all(|v| !v.is_empty() && v.len() <= 128)
                    && f.accepts(&f.default)),
            "插件设置声明无效"
        );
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
            (4, None) if page => ensure!(self.views.is_empty(), "内置页面不能声明普通视图"),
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
                && (page || !self.id.starts_with("org.rustsync."))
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
    Resolve {
        plugin: String,
        repo: String,
        version: String,
    },
    Set {
        plugin: String,
        repo: Option<String>,
        enabled: Option<bool>,
        values: Option<Options>,
    },
    List,
    Install {
        manifest: Manifest,
    },
    Upgrade {
        manifest: Manifest,
    },
    Remove {
        plugin: String,
    },
    Toggle {
        plugin: String,
        enabled: bool,
    },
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
        #[cfg(feature = "media-library")]
        apps.push(
            serde_json::from_str(include_str!("../desktop-ui/builtins/library/manifest.json"))
                .unwrap(),
        );
        for app in &apps {
            app.validate_source(true).expect("invalid bundled plugin");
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
                // The original SDK 3 reader predates settings. Only migrate the exact shipped source.
                if app.id == "example.ink-reader"
                    && normalized.settings.is_empty()
                    && normalized.javascript.as_ref().is_some_and(|js| {
                        blake3::hash(js.as_bytes()).to_hex().as_str()
                            == "9d1177e0e865cd1dbf84a64785c14b02a68e4f5b8ec3a389934ab62bf11e04d3"
                    })
                {
                    normalized.javascript.clone_from(&app.javascript);
                    normalized.settings.clone_from(&app.settings);
                }
                if serde_json::to_value(normalized).unwrap() == serde_json::to_value(app).unwrap() {
                    if self.enabled(&app.id) {
                        self.enabled_builtins.insert(app.id.clone());
                    }
                    self.installed.remove(&app.id);
                }
            }
        }
    }

    pub fn resolve(&self, id: &str, repo: &str, version: &str) -> Result<serde_json::Value> {
        let app = self
            .manifest(id)
            .ok_or_else(|| anyhow::anyhow!("插件不存在"))?;
        ensure!(
            app.version == version && self.effective(id, repo),
            "插件已更新或在此仓库停用，请重新打开"
        );
        let local = self.overrides.get(repo).and_then(|r| r.get(id));
        let global = self.defaults.get(id);
        let mut values = serde_json::Map::new();
        for (key, field) in &app.settings {
            let value = local
                .filter(|_| app.scope != Scope::Global)
                .and_then(|o| o.values.get(key))
                .filter(|v| field.accepts(v))
                .or_else(|| {
                    global
                        .filter(|_| app.scope != Scope::Repository)
                        .and_then(|g| g.get(key))
                        .filter(|v| field.accepts(v))
                })
                .unwrap_or(&field.default);
            values.insert(key.clone(), value.clone());
        }
        Ok(values.into())
    }
    pub fn effective(&self, id: &str, repo: &str) -> bool {
        let scope = self.manifest(id).map_or(Scope::Both, |m| m.scope);
        if scope != Scope::Global
            && let Some(value) = self.overrides.get(repo).and_then(|r| r.get(id))
            && let Some(on) = value.enabled
        {
            return on;
        }
        scope != Scope::Repository && self.enabled(id)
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
            Request::Resolve { .. } => anyhow::bail!("只读请求"),
            Request::List => {}
            Request::Set {
                plugin,
                repo,
                enabled,
                values,
            } => {
                let m = self.manifest(&plugin);
                ensure!(builtin(&plugin) || m.is_some(), "未知插件");
                ensure!(
                    !m.is_some_and(|m| if repo.is_some() {
                        m.scope == Scope::Global
                    } else {
                        m.scope == Scope::Repository
                    }),
                    "不支持此作用域"
                );
                ensure!(
                    values.is_none() || enabled.is_none(),
                    "开关和选项应分别保存"
                );
                if let Some(ref opts) = values {
                    ensure!(
                        m.is_some_and(|m| opts
                            .iter()
                            .all(|(k, v)| m.settings.get(k).is_some_and(|f| f.accepts(v)))),
                        "设置值无效"
                    );
                }
                if let Some(id) = repo {
                    let entries = self.overrides.entry(id).or_default();
                    let item = entries.entry(plugin.clone()).or_default();
                    if let Some(opts) = values {
                        item.values = opts;
                    } else {
                        item.enabled = enabled;
                    }
                    if item.values.is_empty() && item.enabled.is_none() {
                        entries.remove(&plugin);
                    }
                } else if let Some(opts) = values {
                    self.defaults.insert(plugin, opts);
                } else {
                    self.apply(
                        Request::Toggle {
                            plugin,
                            enabled: enabled.unwrap_or(false),
                        },
                        builtins,
                    )?;
                }
            }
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
                ensure!(
                    self.installed[&manifest.id].scope == manifest.scope,
                    "更改作用域需重新安装"
                );
                for opts in self.defaults.get_mut(&manifest.id).into_iter().chain(
                    self.overrides
                        .values_mut()
                        .filter_map(|r| r.get_mut(&manifest.id).map(|e| &mut e.values)),
                ) {
                    opts.retain(|k, v| manifest.settings.get(k).is_some_and(|f| f.accepts(v)));
                }
                self.installed.insert(manifest.id.clone(), manifest);
            }
            Request::Remove { plugin } => {
                ensure!(
                    !builtin(&plugin) && self.installed.remove(&plugin).is_some(),
                    "只能卸载已安装的本地插件"
                );
                self.defaults.remove(&plugin);
                for entries in self.overrides.values_mut() {
                    entries.remove(&plugin);
                }
                self.disabled.remove(&plugin);
                self.enabled_builtins.remove(&plugin);
            }
            Request::Toggle { plugin, enabled } => {
                ensure!(
                    builtin(&plugin) || self.manifest(&plugin).is_some(),
                    "找不到此插件"
                );
                ensure!(
                    !self
                        .manifest(&plugin)
                        .is_some_and(|m| m.scope == Scope::Repository),
                    "仅支持仓库设置"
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
    #[cfg(not(feature = "media-library"))]
    #[test]
    fn without_library_only_ink_is_available_for_comics() -> Result<()> {
        let mut registry = Registry::default();
        assert!(registry.manifest("org.rustsync.library").is_none());
        let toggle = |id: &str| Request::Toggle {
            plugin: id.into(),
            enabled: true,
        };
        assert!(registry.apply(toggle("org.rustsync.library"), &[]).is_err());
        registry.apply(toggle("example.ink-reader"), &[])?;
        let reader = registry.manifest("example.ink-reader").unwrap();
        assert!(reader.javascript.is_some());
        registry.resolve(&reader.id, "A", &reader.version)?;
        Ok(())
    }

    #[cfg(feature = "media-library")]
    #[test]
    fn native_page_is_reserved_and_independent_from_the_reader() -> Result<()> {
        let mut registry = Registry::default();
        let id = "org.rustsync.library";
        let manifest = registry.manifest(id).unwrap().clone();
        assert!(manifest.validate().is_err());
        assert!(registry.apply(Request::Install { manifest }, &[]).is_err());
        registry.apply(
            Request::Set {
                plugin: id.into(),
                repo: Some("A".into()),
                enabled: Some(true),
                values: None,
            },
            &[],
        )?;
        let registry: Registry = serde_json::from_value(serde_json::to_value(registry)?)?;
        assert!(registry.effective(id, "A"));
        assert!(!registry.effective(id, "B"));
        assert!(!registry.effective("example.ink-reader", "A"));
        Ok(())
    }

    #[test]
    fn scoped_options_survive_restart() -> Result<()> {
        let mut r = Registry::default();
        let id = "example.ink-reader";
        let set = |repo: Option<&str>, enabled, values| Request::Set {
            plugin: id.into(),
            repo: repo.map(String::from),
            enabled,
            values,
        };
        r.apply(set(Some("A"), Some(true), None), &[])?;
        assert!(r.effective(id, "A") && !r.effective(id, "B"));
        r.apply(set(Some("B"), Some(false), None), &[])?;
        r.apply(set(None, Some(true), None), &[])?;
        let fields = |v| Some(BTreeMap::from([("rtl".into(), v)]));
        r.apply(set(Some("A"), None, fields(true.into())), &[])?;
        assert!(r.apply(set(None, None, fields(1.into())), &[]).is_err());
        r = serde_json::from_value(serde_json::to_value(r)?)?;
        assert!(r.effective(id, "A") && !r.effective(id, "B"));
        assert_eq!(r.overrides["A"][id].values["rtl"], true);
        assert!(r.overrides["B"][id].values.is_empty());
        let version = r.manifest(id).unwrap().version.clone();
        assert!(r.resolve(id, "B", &version).is_err());
        r.apply(
            set(
                None,
                None,
                Some(BTreeMap::from([("spread".into(), true.into())])),
            ),
            &[],
        )?;
        let opts = r.resolve(id, "A", &version)?;
        assert_eq!(opts["rtl"], true);
        assert_eq!(opts["spread"], true);
        assert_eq!(opts["wide"], false);
        r.apply(set(Some("B"), None, None), &[])?;
        assert!(r.effective(id, "B"));
        Ok(())
    }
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
