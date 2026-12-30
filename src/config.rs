//! Persistent configuration compatible with `chrome-lens-py`.
//!
//! Reads and writes `~/.config/chrome-lens-py/config.json` (or
//! `$XDG_CONFIG_HOME/chrome-lens-py/config.json` when set), including on
//! Windows via `%USERPROFILE%\.config\chrome-lens-py\config.json` so existing
//! user configs work seamlessly across both tools.

use std::env;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

const CONFIG_DIR_NAME: &str = "chrome-lens-py";
const CONFIG_FILE_NAME: &str = "config.json";
const MIN_CONCURRENCY: usize = 1;
const MAX_CONCURRENCY: usize = 30;

/// Returns the default config file path compatible with `chrome-lens-py`.
#[must_use]
pub fn default_config_path() -> PathBuf {
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg)
            .join(CONFIG_DIR_NAME)
            .join(CONFIG_FILE_NAME);
    }

    let home = env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));

    home.join(".config")
        .join(CONFIG_DIR_NAME)
        .join(CONFIG_FILE_NAME)
}

/// Resolved or partial settings loaded from CLI flags, `config.json`, or env.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trust_env: Option<bool>,
    /// API key override. Never written back to disk by [`save_config`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoints: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ocr_language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_lang: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_lang: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_time_zone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alpha_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daemon_idle_timeout: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub google_cookies: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub google_email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub google_auth_user: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quiet: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sharex: Option<bool>,
}

impl Settings {
    /// Merges `base` into `self`, keeping any `Some` fields already set on `self`
    /// and filling `None` fields from `base`.
    pub fn merge_over(&mut self, base: &Self) {
        macro_rules! fill {
            ($($field:ident),+ $(,)?) => {
                $(
                    if self.$field.is_none() {
                        self.$field = base.$field.clone();
                    }
                )+
            };
        }

        fill!(
            proxy,
            trust_env,
            api_key,
            endpoints,
            ocr_language,
            target_lang,
            source_lang,
            client_region,
            client_time_zone,
            alpha_mode,
            timeout_secs,
            max_retries,
            concurrency,
            daemon_idle_timeout,
            port,
            google_cookies,
            google_email,
            google_auth_user,
            format,
            quiet,
            sharex,
        );
    }

    /// Resolves effective settings with precedence:
    /// `CLI > config.json > LENS_* > defaults`.
    pub fn resolve(cli: &Self, config_path: Option<&Path>) -> Result<Self> {
        let env_cfg = from_env();
        let default_path = default_config_path();
        let path = config_path.unwrap_or(&default_path);
        let mut resolved = load_config(path)?;
        resolved.merge_over(&env_cfg);

        let mut merged = cli.clone();
        merged.merge_over(&resolved);
        merged.clamp_concurrency();
        Ok(merged)
    }

    fn clamp_concurrency(&mut self) {
        if let Some(c) = self.concurrency {
            self.concurrency = Some(c.clamp(MIN_CONCURRENCY, MAX_CONCURRENCY));
        }
    }
}

/// Loads settings from `path`, stripping a leading UTF-8 BOM, normalizing
/// kebab-case/UPPERCASE keys to snake_case, and applying compatibility aliases.
///
/// A missing file returns `Ok(Settings::default())`.
pub fn load_config(path: &Path) -> Result<Settings> {
    if !path.exists() {
        return Ok(Settings::default());
    }

    let raw = fs::read_to_string(path)
        .with_context(|| format!("reading config file {}", path.display()))?;
    let stripped = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    if stripped.trim().is_empty() {
        return Ok(Settings::default());
    }

    let value: Value = serde_json::from_str(stripped)
        .with_context(|| format!("parsing JSON config {}", path.display()))?;
    let obj = match value {
        Value::Object(map) => map,
        _ => bail!(
            "config file {} must contain a JSON object at top level",
            path.display()
        ),
    };

    let normalized = normalize_config_object(obj);
    let mut settings: Settings = serde_json::from_value(Value::Object(normalized))
        .with_context(|| format!("deserializing config file {}", path.display()))?;
    settings.clamp_concurrency();
    Ok(settings)
}

/// Saves `settings` to `path` atomically, creating a `.bak` backup of any
/// existing file and stripping `api_key` before serializing.
pub fn save_config(path: &Path, settings: &Settings) -> Result<()> {
    let mut sanitized = settings.clone();
    sanitized.api_key = None;
    sanitized.clamp_concurrency();

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("creating config directory {}", parent.display()))?;

    if path.exists() {
        let mut backup_name = path
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_else(|| CONFIG_FILE_NAME.into());
        backup_name.push(".bak");
        let backup_path = parent.join(backup_name);
        fs::copy(path, &backup_path).with_context(|| {
            format!(
                "creating backup {} from {}",
                backup_path.display(),
                path.display()
            )
        })?;
    }

    let json = serde_json::to_string_pretty(&sanitized).context("serializing settings")?;

    let tmp_name = format!(
        ".{}.{}.{:x}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(CONFIG_FILE_NAME),
        std::process::id(),
        rand::random::<u64>()
    );
    let tmp_path = parent.join(tmp_name);

    let write_result = (|| -> Result<()> {
        let mut file = File::create(&tmp_path)
            .with_context(|| format!("creating temp config file {}", tmp_path.display()))?;
        file.write_all(json.as_bytes())
            .with_context(|| format!("writing temp config file {}", tmp_path.display()))?;
        file.write_all(b"\n")
            .with_context(|| format!("writing trailing newline to {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("syncing temp config file {}", tmp_path.display()))?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "atomically replacing {} with {}",
                path.display(),
                tmp_path.display()
            )
        });
    }

    Ok(())
}

/// Reads supported `LENS_*` environment variables into a [`Settings`] struct.
#[must_use]
pub fn from_env() -> Settings {
    let mut settings = Settings {
        proxy: env_string("LENS_PROXY"),
        trust_env: env_bool("LENS_NO_ENV_PROXY").map(|no_env| !no_env),
        api_key: env_string("LENS_API_KEY"),
        endpoints: env_string("LENS_ENDPOINT").map(|s| split_endpoints(&s)),
        ocr_language: env_string("LENS_OCR_LANGUAGE"),
        target_lang: env_string("LENS_TARGET_LANG"),
        source_lang: env_string("LENS_SOURCE_LANG"),
        client_region: env_string("LENS_CLIENT_REGION"),
        client_time_zone: env_string("LENS_CLIENT_TIME_ZONE"),
        timeout_secs: env_parse("LENS_TIMEOUT"),
        max_retries: env_parse("LENS_RETRIES"),
        concurrency: env_parse("LENS_CONCURRENCY"),
        daemon_idle_timeout: env_parse("LENS_DAEMON_IDLE_TIMEOUT"),
        port: env_parse("LENS_PORT"),
        google_cookies: env_string("LENS_GOOGLE_COOKIES"),
        google_email: env_string("LENS_GOOGLE_EMAIL"),
        google_auth_user: env_parse("LENS_GOOGLE_AUTH_USER"),
        ..Settings::default()
    };
    settings.clamp_concurrency();
    settings
}

fn normalize_key(key: &str) -> String {
    key.trim().replace('-', "_").to_ascii_lowercase()
}

fn normalize_config_object(obj: Map<String, Value>) -> Map<String, Value> {
    let mut canonical = Map::new();
    let mut aliases = Vec::new();

    for (raw_key, value) in obj {
        let key = normalize_key(&raw_key);
        match key.as_str() {
            "no_env_proxy" => aliases.push(("trust_env", invert_bool_value(value))),
            "translate" => aliases.push(("target_lang", value)),
            "translate_from" => aliases.push(("source_lang", value)),
            "ocr_lang" => aliases.push(("ocr_language", value)),
            "timeout" => aliases.push(("timeout_secs", value)),
            "retries" => aliases.push(("max_retries", value)),
            "endpoint" => {
                let normalized = match value {
                    Value::String(s) => Value::Array(
                        split_endpoints(&s)
                            .into_iter()
                            .map(Value::String)
                            .collect(),
                    ),
                    other => other,
                };
                aliases.push(("endpoints", normalized));
            }
            "endpoints" => {
                let normalized = match value {
                    Value::String(s) => Value::Array(
                        split_endpoints(&s)
                            .into_iter()
                            .map(Value::String)
                            .collect(),
                    ),
                    other => other,
                };
                canonical.insert(key, normalized);
            }
            _ => {
                canonical.insert(key, value);
            }
        }
    }

    for (target, value) in aliases {
        canonical.entry(target.to_owned()).or_insert(value);
    }

    canonical
}

fn invert_bool_value(value: Value) -> Value {
    match value {
        Value::Bool(b) => Value::Bool(!b),
        other => other,
    }
}

fn split_endpoints(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn env_string(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn env_bool(name: &str) -> Option<bool> {
    let val = env_string(name)?.to_ascii_lowercase();
    match val.as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn env_parse<T: std::str::FromStr>(name: &str) -> Option<T> {
    env_string(name)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "chrome-lens-config-{label}-{}-{:x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn load_missing_file_returns_default() {
        let dir = unique_temp_dir("missing");
        let path = dir.join("config.json");
        let cfg = load_config(&path).expect("missing file should succeed");
        assert_eq!(cfg, Settings::default());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn load_strips_bom_normalizes_keys_and_aliases() {
        let dir = unique_temp_dir("aliases");
        let path = dir.join("config.json");
        let content = "\u{feff}{\n\
            \"NO-ENV-PROXY\": true,\n\
            \"translate\": \"ru\",\n\
            \"TRANSLATE-FROM\": \"en\",\n\
            \"ocr-lang\": \"ja\",\n\
            \"TIMEOUT\": 45,\n\
            \"retries\": 4,\n\
            \"concurrency\": 99,\n\
            \"endpoint\": \"https://a.example, https://b.example\"\n\
        }";
        fs::write(&path, content).expect("write config");

        let cfg = load_config(&path).expect("load config");
        assert_eq!(cfg.trust_env, Some(false));
        assert_eq!(cfg.target_lang.as_deref(), Some("ru"));
        assert_eq!(cfg.source_lang.as_deref(), Some("en"));
        assert_eq!(cfg.ocr_language.as_deref(), Some("ja"));
        assert_eq!(cfg.timeout_secs, Some(45));
        assert_eq!(cfg.max_retries, Some(4));
        assert_eq!(cfg.concurrency, Some(MAX_CONCURRENCY));
        assert_eq!(
            cfg.endpoints,
            Some(vec![
                "https://a.example".to_owned(),
                "https://b.example".to_owned()
            ])
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn save_config_strips_api_key_and_creates_backup() {
        let dir = unique_temp_dir("save");
        let path = dir.join("config.json");

        let first = Settings {
            proxy: Some("http://127.0.0.1:8080".to_owned()),
            api_key: Some("secret-1".to_owned()),
            ..Settings::default()
        };
        save_config(&path, &first).expect("save first");
        let saved_first = fs::read_to_string(&path).expect("read first");
        assert!(!saved_first.contains("secret-1"));
        assert!(!path.with_file_name("config.json.bak").exists());

        let second = Settings {
            proxy: Some("http://127.0.0.1:9090".to_owned()),
            api_key: Some("secret-2".to_owned()),
            concurrency: Some(0),
            ..Settings::default()
        };
        save_config(&path, &second).expect("save second");
        let backup = fs::read_to_string(dir.join("config.json.bak")).expect("read backup");
        assert!(backup.contains("8080"));
        assert!(!backup.contains("secret-1"));

        let loaded = load_config(&path).expect("reload");
        assert_eq!(loaded.proxy.as_deref(), Some("http://127.0.0.1:9090"));
        assert_eq!(loaded.api_key, None);
        assert_eq!(loaded.concurrency, Some(MIN_CONCURRENCY));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn merge_over_gives_self_precedence() {
        let base = Settings {
            proxy: Some("http://base".to_owned()),
            target_lang: Some("de".to_owned()),
            port: Some(8000),
            ..Settings::default()
        };
        let mut top = Settings {
            target_lang: Some("ru".to_owned()),
            ..Settings::default()
        };
        top.merge_over(&base);
        assert_eq!(top.proxy.as_deref(), Some("http://base"));
        assert_eq!(top.target_lang.as_deref(), Some("ru"));
        assert_eq!(top.port, Some(8000));
    }

    #[test]
    fn split_endpoints_ignores_blanks() {
        assert_eq!(
            split_endpoints(" https://a.example , , https://b.example, "),
            vec!["https://a.example", "https://b.example"]
        );
    }
}
