//! Trusted built-in services. Only descriptors and commands cross the UI boundary.
use crate::FolderReplica;
use anyhow::{Result, anyhow};
use serde::Serialize;
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::Mutex;

pub trait Host: Send + Sync + 'static {
    fn folder(&self) -> &FolderReplica;
    fn sync_lock(&self) -> &Mutex<()>;
    fn projection(&self) -> Option<&Mutex<()>> {
        None
    }
    fn available(&self) -> bool;
}

#[derive(Serialize)]
pub struct Descriptor {
    pub id: &'static str,
    pub name: &'static str,
    pub api_version: u32,
}

pub type Settings = BTreeMap<String, Value>;
pub(crate) type Save<'a> = &'a mut dyn FnMut(Value) -> Result<(), String>;

// One instance per repository. Dropping it must close listeners and revoke access.
pub(crate) trait Service<H: Host>: Send {
    fn descriptor(&self) -> Descriptor;
    fn stop(&mut self);
    fn running(&self) -> bool;
    fn configured(&self, config: &Value) -> bool;
    fn restore(&mut self, host: &Arc<H>, config: &Value) -> Result<()>;
    fn command(
        &mut self,
        host: &Arc<H>,
        config: Option<&Value>,
        change: Value,
        save: Save<'_>,
    ) -> Result<Value>;
}

pub struct Services<H: Host>(Vec<Box<dyn Service<H>>>);

impl<H: Host> Default for Services<H> {
    fn default() -> Self {
        Self(vec![
            #[cfg(all(feature = "webdav", any(windows, target_os = "linux")))]
            Box::new(crate::webdav::Plugin::default()),
            #[cfg(all(feature = "sftp", any(windows, target_os = "linux")))]
            Box::new(crate::sftp::Plugin::default()),
        ])
    }
}

impl<H: Host> Services<H> {
    pub fn catalog(&self) -> Vec<Descriptor> {
        self.0.iter().map(|p| p.descriptor()).collect()
    }

    pub fn command(
        &mut self,
        host: &Arc<H>,
        plugin: &str,
        config: Option<&Value>,
        change: Value,
        mut save: impl FnMut(Value) -> Result<(), String>,
    ) -> Result<Value> {
        let service = self
            .0
            .iter_mut()
            .find(|p| p.descriptor().id == plugin)
            .ok_or_else(|| anyhow!("未安装或不支持此服务插件"))?;
        service.command(host, config, change, &mut save)
    }

    pub fn running(&self, id: &str) -> bool {
        self.0
            .iter()
            .any(|p| p.descriptor().id == id && p.running())
    }

    pub fn configured(&self, id: &str, config: &Value) -> bool {
        self.0
            .iter()
            .any(|p| p.descriptor().id == id && p.configured(config))
    }

    pub fn switch(
        &mut self,
        host: &Arc<H>,
        id: &str,
        enabled: bool,
        config: Option<&Value>,
    ) -> Result<()> {
        let service = self
            .0
            .iter_mut()
            .find(|p| p.descriptor().id == id)
            .ok_or_else(|| anyhow!("插件不可用"))?;
        if !enabled {
            service.stop();
        } else if !service.running()
            && let Some(config) = config
        {
            service.restore(host, config)?;
        }
        Ok(())
    }

    pub fn stop(&mut self) {
        for service in &mut self.0 {
            service.stop();
        }
    }

    pub fn restore(&mut self, host: &Arc<H>, settings: Option<&Settings>) -> Vec<String> {
        self.stop();
        let mut errors = vec![];
        for plugin in &mut self.0 {
            let info = plugin.descriptor();
            if let Some(config) = settings.and_then(|s| s.get(info.id))
                && let Err(error) = plugin.restore(host, config)
            {
                errors.push(format!("{} 启动失败：{error}", info.name));
            }
        }
        errors
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct UnusedHost;

    impl Host for UnusedHost {
        fn folder(&self) -> &FolderReplica {
            unreachable!()
        }
        fn sync_lock(&self) -> &Mutex<()> {
            unreachable!()
        }
        fn available(&self) -> bool {
            unreachable!()
        }
    }

    #[test]
    fn catalog_matches_compiled_services_and_ignores_unavailable_settings() {
        let host = Arc::new(UnusedHost);
        let mut services = Services::<UnusedHost>::default();
        let supported = cfg!(any(windows, target_os = "linux"));
        let mut expected = Vec::new();
        let mut saved = Settings::new();
        for (id, enabled) in [
            ("org.rustsync.webdav", cfg!(feature = "webdav")),
            ("org.rustsync.sftp", cfg!(feature = "sftp")),
        ] {
            assert!(!services.running(id));
            if supported && enabled {
                expected.push((id, 1));
                continue;
            }
            // Persisted settings can outlive an installation with this plugin.
            let config = serde_json::json!({"enabled":true, "legacy":"keep"});
            assert!(!services.configured(id, &config));
            assert!(services.switch(&host, id, true, Some(&config)).is_err());
            assert!(
                services
                    .command(&host, id, Some(&config), Value::Null, |_| panic!(
                        "unavailable plugin must not rewrite settings"
                    ))
                    .is_err()
            );
            saved.insert(id.into(), config);
        }
        assert_eq!(
            services
                .catalog()
                .iter()
                .map(|d| (d.id, d.api_version))
                .collect::<Vec<_>>(),
            expected
        );
        assert!(services.restore(&host, Some(&saved)).is_empty());
    }
}
