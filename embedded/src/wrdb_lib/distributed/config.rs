use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadStrategy {
    Local,
    ValidateOnRead,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteStrategy {
    Local,
    WriteAround,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfflineMode {
    Strict,
    CachedFallback,
}

impl ReadStrategy {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "local" | "local_only" => Ok(Self::Local),
            "validate_on_read" | "validate-on-read" => Ok(Self::ValidateOnRead),
            other => Err(Error::new(
                ErrorKind::InvalidInput,
                format!("unsupported read strategy '{other}'"),
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::ValidateOnRead => "validate_on_read",
        }
    }
}

impl WriteStrategy {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "local" | "local_only" => Ok(Self::Local),
            "write_around" | "write-around" => Ok(Self::WriteAround),
            other => Err(Error::new(
                ErrorKind::InvalidInput,
                format!("unsupported write strategy '{other}'"),
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::WriteAround => "write_around",
        }
    }
}

impl OfflineMode {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "strict" => Ok(Self::Strict),
            "cached_fallback" | "cached-fallback" => Ok(Self::CachedFallback),
            other => Err(Error::new(
                ErrorKind::InvalidInput,
                format!("unsupported offline mode '{other}'"),
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::CachedFallback => "cached_fallback",
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
struct StrategyLayer {
    remote_source: Option<String>,
    source_id: Option<String>,
    read_strategy: Option<String>,
    write_strategy: Option<String>,
    validation_interval: Option<String>,
    offline_mode: Option<String>,
    periodic_validation_interval: Option<String>,
    retry_delay: Option<String>,
    certificate_profile: Option<PathBuf>,
    #[serde(default)]
    wardrobes: BTreeMap<String, WardrobeLayer>,
    #[serde(default)]
    drawers: BTreeMap<String, DrawerLayer>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct WardrobeLayer {
    remote_source: Option<String>,
    source_id: Option<String>,
    read_strategy: Option<String>,
    write_strategy: Option<String>,
    validation_interval: Option<String>,
    offline_mode: Option<String>,
    periodic_validation_interval: Option<String>,
    retry_delay: Option<String>,
    certificate_profile: Option<PathBuf>,
    #[serde(default)]
    bays: BTreeMap<String, BayLayer>,
    #[serde(default)]
    drawers: BTreeMap<String, DrawerLayer>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct BayLayer {
    remote_source: Option<String>,
    source_id: Option<String>,
    read_strategy: Option<String>,
    write_strategy: Option<String>,
    validation_interval: Option<String>,
    offline_mode: Option<String>,
    periodic_validation_interval: Option<String>,
    retry_delay: Option<String>,
    certificate_profile: Option<PathBuf>,
    #[serde(default)]
    drawers: BTreeMap<String, DrawerLayer>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct DrawerLayer {
    remote_source: Option<String>,
    source_id: Option<String>,
    read_strategy: Option<String>,
    write_strategy: Option<String>,
    validation_interval: Option<String>,
    offline_mode: Option<String>,
    periodic_validation_interval: Option<String>,
    retry_delay: Option<String>,
    certificate_profile: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct RootFile {
    distributed: Option<StrategyLayer>,
}

#[derive(Debug, Clone)]
pub struct DistributedConfig {
    root: StrategyLayer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveDrawerConfig {
    pub remote_source: Option<String>,
    pub source_id: Option<String>,
    pub read_strategy: ReadStrategy,
    pub write_strategy: WriteStrategy,
    pub validation_interval: Duration,
    pub offline_mode: OfflineMode,
    pub periodic_validation_interval: Option<Duration>,
    pub retry_delay: Duration,
    pub certificate_profile: Option<PathBuf>,
}

impl Default for EffectiveDrawerConfig {
    fn default() -> Self {
        Self {
            remote_source: None,
            source_id: None,
            read_strategy: ReadStrategy::Local,
            write_strategy: WriteStrategy::Local,
            validation_interval: Duration::from_millis(0),
            offline_mode: OfflineMode::Strict,
            periodic_validation_interval: None,
            retry_delay: Duration::from_millis(200),
            certificate_profile: None,
        }
    }
}

impl EffectiveDrawerConfig {
    pub fn is_distributed(&self) -> bool {
        self.read_strategy != ReadStrategy::Local || self.write_strategy != WriteStrategy::Local
    }
}

impl DistributedConfig {
    pub fn load_from_root(root: &Path) -> Result<Option<Self>> {
        let path = root.join("wardrobe.toml");
        if !path.exists() {
            return Ok(None);
        }
        let contents = fs::read_to_string(&path)?;
        Self::from_toml_str(&contents)
    }

    pub fn from_toml_str(contents: &str) -> Result<Option<Self>> {
        let parsed: RootFile = toml::from_str(contents).map_err(|error| {
            Error::new(
                ErrorKind::InvalidInput,
                format!("invalid distributed persistence configuration: {error}"),
            )
        })?;
        Ok(parsed.distributed.map(|root| Self { root }))
    }

    pub fn is_enabled(&self) -> bool {
        self.effective(None, None, None).is_distributed()
            || self.root.drawers.values().any(|drawer| {
                drawer.read_strategy.is_some() || drawer.write_strategy.is_some()
            })
            || self.root.wardrobes.values().any(|wardrobe| {
                wardrobe.read_strategy.is_some()
                    || wardrobe.write_strategy.is_some()
                    || wardrobe.bays.values().any(|bay| {
                        bay.read_strategy.is_some()
                            || bay.write_strategy.is_some()
                            || bay.drawers.values().any(|drawer| {
                                drawer.read_strategy.is_some() || drawer.write_strategy.is_some()
                            })
                    })
                    || wardrobe.drawers.values().any(|drawer| {
                        drawer.read_strategy.is_some() || drawer.write_strategy.is_some()
                    })
            })
    }

    pub fn effective(
        &self,
        wardrobe: Option<&str>,
        bay: Option<&str>,
        drawer: Option<&str>,
    ) -> EffectiveDrawerConfig {
        let mut effective = EffectiveDrawerConfig::default();
        apply_root(&mut effective, &self.root);
        if wardrobe.is_none() {
            if let Some(drawer_name) = drawer {
                if let Some(layer) = self.root.drawers.get(drawer_name) {
                    apply_drawer(&mut effective, layer);
                }
            }
        }
        if let Some(wardrobe_name) = wardrobe {
            if let Some(layer) = self.root.wardrobes.get(wardrobe_name) {
                apply_wardrobe(&mut effective, layer);
                if bay.map(str::is_empty).unwrap_or(true) {
                    if let Some(drawer_name) = drawer {
                        if let Some(layer) = layer.drawers.get(drawer_name) {
                            apply_drawer(&mut effective, layer);
                        }
                    }
                } else if let Some(bay_name) = bay {
                    if let Some(bay_layer) = layer.bays.get(bay_name) {
                        apply_bay(&mut effective, bay_layer);
                        if let Some(drawer_name) = drawer {
                            if let Some(layer) = bay_layer.drawers.get(drawer_name) {
                                apply_drawer(&mut effective, layer);
                            }
                        }
                    }
                }
            }
        }
        effective
    }

    pub fn any_remote_source(&self) -> Option<String> {
        self.effective(None, None, None).remote_source.clone()
    }

    pub fn shortest_periodic_interval(&self) -> Option<Duration> {
        let mut shortest = self
            .effective(None, None, None)
            .periodic_validation_interval;
        let mut consider = |interval: Option<Duration>| {
            if let Some(interval) = interval {
                shortest = Some(match shortest {
                    Some(current) => current.min(interval),
                    None => interval,
                });
            }
        };
        for drawer in self.root.drawers.values() {
            consider(
                drawer
                    .periodic_validation_interval
                    .as_deref()
                    .and_then(|value| parse_duration(value).ok()),
            );
        }
        for wardrobe in self.root.wardrobes.values() {
            consider(
                wardrobe
                    .periodic_validation_interval
                    .as_deref()
                    .and_then(|value| parse_duration(value).ok()),
            );
            for drawer in wardrobe.drawers.values() {
                consider(
                    drawer
                        .periodic_validation_interval
                        .as_deref()
                        .and_then(|value| parse_duration(value).ok()),
                );
            }
            for bay in wardrobe.bays.values() {
                consider(
                    bay.periodic_validation_interval
                        .as_deref()
                        .and_then(|value| parse_duration(value).ok()),
                );
                for drawer in bay.drawers.values() {
                    consider(
                        drawer
                            .periodic_validation_interval
                            .as_deref()
                            .and_then(|value| parse_duration(value).ok()),
                    );
                }
            }
        }
        shortest
    }
}

fn apply_root(effective: &mut EffectiveDrawerConfig, layer: &StrategyLayer) {
    apply_fields(
        effective,
        layer.remote_source.as_deref(),
        layer.source_id.as_deref(),
        layer.read_strategy.as_deref(),
        layer.write_strategy.as_deref(),
        layer.validation_interval.as_deref(),
        layer.offline_mode.as_deref(),
        layer.periodic_validation_interval.as_deref(),
        layer.retry_delay.as_deref(),
        layer.certificate_profile.clone(),
    );
}

fn apply_wardrobe(effective: &mut EffectiveDrawerConfig, layer: &WardrobeLayer) {
    apply_fields(
        effective,
        layer.remote_source.as_deref(),
        layer.source_id.as_deref(),
        layer.read_strategy.as_deref(),
        layer.write_strategy.as_deref(),
        layer.validation_interval.as_deref(),
        layer.offline_mode.as_deref(),
        layer.periodic_validation_interval.as_deref(),
        layer.retry_delay.as_deref(),
        layer.certificate_profile.clone(),
    );
}

fn apply_bay(effective: &mut EffectiveDrawerConfig, layer: &BayLayer) {
    apply_fields(
        effective,
        layer.remote_source.as_deref(),
        layer.source_id.as_deref(),
        layer.read_strategy.as_deref(),
        layer.write_strategy.as_deref(),
        layer.validation_interval.as_deref(),
        layer.offline_mode.as_deref(),
        layer.periodic_validation_interval.as_deref(),
        layer.retry_delay.as_deref(),
        layer.certificate_profile.clone(),
    );
}

fn apply_drawer(effective: &mut EffectiveDrawerConfig, layer: &DrawerLayer) {
    apply_fields(
        effective,
        layer.remote_source.as_deref(),
        layer.source_id.as_deref(),
        layer.read_strategy.as_deref(),
        layer.write_strategy.as_deref(),
        layer.validation_interval.as_deref(),
        layer.offline_mode.as_deref(),
        layer.periodic_validation_interval.as_deref(),
        layer.retry_delay.as_deref(),
        layer.certificate_profile.clone(),
    );
}

fn apply_fields(
    effective: &mut EffectiveDrawerConfig,
    remote_source: Option<&str>,
    source_id: Option<&str>,
    read_strategy: Option<&str>,
    write_strategy: Option<&str>,
    validation_interval: Option<&str>,
    offline_mode: Option<&str>,
    periodic_validation_interval: Option<&str>,
    retry_delay: Option<&str>,
    certificate_profile: Option<PathBuf>,
) {
    if let Some(remote_source) = remote_source {
        effective.remote_source = Some(remote_source.to_string());
    }
    if let Some(source_id) = source_id {
        effective.source_id = Some(source_id.to_string());
    }
    if let Some(read_strategy) = read_strategy {
        if let Ok(parsed) = ReadStrategy::parse(read_strategy) {
            effective.read_strategy = parsed;
        }
    }
    if let Some(write_strategy) = write_strategy {
        if let Ok(parsed) = WriteStrategy::parse(write_strategy) {
            effective.write_strategy = parsed;
        }
    }
    if let Some(validation_interval) = validation_interval {
        if let Ok(parsed) = parse_duration(validation_interval) {
            effective.validation_interval = parsed;
        }
    }
    if let Some(offline_mode) = offline_mode {
        if let Ok(parsed) = OfflineMode::parse(offline_mode) {
            effective.offline_mode = parsed;
        }
    }
    if let Some(periodic_validation_interval) = periodic_validation_interval {
        effective.periodic_validation_interval = parse_duration(periodic_validation_interval).ok();
    }
    if let Some(retry_delay) = retry_delay {
        if let Ok(parsed) = parse_duration(retry_delay) {
            effective.retry_delay = parsed;
        }
    }
    if certificate_profile.is_some() {
        effective.certificate_profile = certificate_profile;
    }
}

pub fn parse_duration(value: &str) -> Result<Duration> {
    let value = value.trim();
    if let Some(ms) = value.strip_suffix("ms") {
        let millis: u64 = ms.trim().parse().map_err(|_| invalid_duration(value))?;
        return Ok(Duration::from_millis(millis));
    }
    if let Some(seconds) = value.strip_suffix('s') {
        let seconds: u64 = seconds.trim().parse().map_err(|_| invalid_duration(value))?;
        return Ok(Duration::from_secs(seconds));
    }
    if let Some(minutes) = value.strip_suffix("min") {
        let minutes: u64 = minutes.trim().parse().map_err(|_| invalid_duration(value))?;
        return Ok(Duration::from_secs(minutes.saturating_mul(60)));
    }
    if let Some(minutes) = value.strip_suffix('m') {
        let minutes: u64 = minutes.trim().parse().map_err(|_| invalid_duration(value))?;
        return Ok(Duration::from_secs(minutes.saturating_mul(60)));
    }
    let millis: u64 = value.parse().map_err(|_| invalid_duration(value))?;
    Ok(Duration::from_millis(millis))
}

fn invalid_duration(value: &str) -> Error {
    Error::new(
        ErrorKind::InvalidInput,
        format!("invalid duration '{value}'"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inheritance_prefers_the_most_specific_override() {
        let config = DistributedConfig::from_toml_str(
            r#"
            [distributed]
            remote_source = "wardrobe://root:24842"
            source_id = "root-source"
            read_strategy = "validate_on_read"
            write_strategy = "write_around"
            validation_interval = "5s"

            [distributed.wardrobes.shop]
            validation_interval = "1s"
            remote_source = "wardrobe://shop:24842"

            [distributed.wardrobes.shop.bays.public]
            validation_interval = "500ms"

            [distributed.wardrobes.shop.bays.public.drawers.book]
            validation_interval = "0ms"
            write_strategy = "local"
            "#,
        )
        .unwrap()
        .unwrap();

        let root = config.effective(None, None, None);
        assert_eq!(root.remote_source.as_deref(), Some("wardrobe://root:24842"));
        assert_eq!(root.validation_interval, Duration::from_secs(5));

        let wardrobe = config.effective(Some("shop"), None, None);
        assert_eq!(wardrobe.remote_source.as_deref(), Some("wardrobe://shop:24842"));
        assert_eq!(wardrobe.read_strategy, ReadStrategy::ValidateOnRead);
        assert_eq!(wardrobe.validation_interval, Duration::from_secs(1));

        let drawer = config.effective(Some("shop"), Some("public"), Some("book"));
        assert_eq!(drawer.remote_source.as_deref(), Some("wardrobe://shop:24842"));
        assert_eq!(drawer.validation_interval, Duration::from_millis(0));
        assert_eq!(drawer.write_strategy, WriteStrategy::Local);
        assert_eq!(drawer.read_strategy, ReadStrategy::ValidateOnRead);
    }

    #[test]
    fn unconfigured_drawers_remain_local() {
        let config = DistributedConfig::from_toml_str(
            r#"
            [distributed.wardrobes.shop.bays.public.drawers.book]
            remote_source = "wardrobe://127.0.0.1:9"
            read_strategy = "validate_on_read"
            write_strategy = "write_around"
            "#,
        )
        .unwrap()
        .unwrap();
        let other = config.effective(Some("shop"), Some("public"), Some("author"));
        assert!(!other.is_distributed());
        let book = config.effective(Some("shop"), Some("public"), Some("book"));
        assert!(book.is_distributed());
    }

    #[test]
    fn duration_parsing_supports_ms_and_seconds() {
        assert_eq!(parse_duration("0ms").unwrap(), Duration::from_millis(0));
        assert_eq!(parse_duration("100ms").unwrap(), Duration::from_millis(100));
        assert_eq!(parse_duration("1s").unwrap(), Duration::from_secs(1));
        assert_eq!(parse_duration("5 min").unwrap(), Duration::from_secs(300));
        assert_eq!(parse_duration("5min").unwrap(), Duration::from_secs(300));
        assert_eq!(parse_duration("nope").unwrap_err().kind(), ErrorKind::InvalidInput);
        assert_eq!(parse_duration("5m").unwrap(), Duration::from_secs(300));
        assert_eq!(parse_duration("250").unwrap(), Duration::from_millis(250));
    }

    #[test]
    fn strategy_aliases_and_invalid_values_are_handled() {
        assert_eq!(ReadStrategy::parse("local_only").unwrap(), ReadStrategy::Local);
        assert_eq!(
            ReadStrategy::parse("validate-on-read").unwrap().as_str(),
            "validate_on_read"
        );
        assert!(ReadStrategy::parse("write_behind").is_err());
        assert_eq!(WriteStrategy::parse("write-around").unwrap().as_str(), "write_around");
        assert_eq!(WriteStrategy::parse("local").unwrap(), WriteStrategy::Local);
        assert!(WriteStrategy::parse("write_through").is_err());
        assert_eq!(OfflineMode::parse("cached-fallback").unwrap().as_str(), "cached_fallback");
        assert_eq!(OfflineMode::parse("strict").unwrap(), OfflineMode::Strict);
        assert!(OfflineMode::parse("queue").is_err());
        assert!(DistributedConfig::from_toml_str("not toml [[[").is_err());
        assert!(DistributedConfig::from_toml_str("[data]\ndirectory = \"./x\"\n")
            .unwrap()
            .is_none());
    }

    #[test]
    fn load_from_root_and_periodic_interval_inheritance() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("wardrobe_distributed_config_{nanos}"));
        std::fs::create_dir_all(&root).unwrap();
        assert!(DistributedConfig::load_from_root(&root).unwrap().is_none());
        std::fs::write(
            root.join("wardrobe.toml"),
            r#"
            [distributed]
            remote_source = "wardrobe://127.0.0.1:24842"
            periodic_validation_interval = "5s"
            offline_mode = "cached_fallback"
            retry_delay = "100ms"
            source_id = "primary"

            [distributed.drawers.book]
            periodic_validation_interval = "100ms"
            certificate_profile = "./profile"

            [distributed.wardrobes.shop]
            periodic_validation_interval = "1s"

            [distributed.wardrobes.shop.drawers.sku]
            read_strategy = "validate_on_read"

            [distributed.wardrobes.shop.bays.public]
            periodic_validation_interval = "500ms"
            "#,
        )
        .unwrap();
        let config = DistributedConfig::load_from_root(&root).unwrap().unwrap();
        assert!(config.is_enabled());
        assert_eq!(
            config.any_remote_source().as_deref(),
            Some("wardrobe://127.0.0.1:24842")
        );
        assert_eq!(
            config.shortest_periodic_interval(),
            Some(Duration::from_millis(100))
        );
        let book = config.effective(None, None, Some("book"));
        assert_eq!(book.offline_mode, OfflineMode::CachedFallback);
        assert_eq!(book.retry_delay, Duration::from_millis(100));
        assert_eq!(book.source_id.as_deref(), Some("primary"));
        let sku = config.effective(Some("shop"), None, Some("sku"));
        assert_eq!(sku.read_strategy, ReadStrategy::ValidateOnRead);
        let _ = std::fs::remove_dir_all(root);
    }
}
