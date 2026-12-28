//! Runtime settings for pool and Apollo board tuning.
//!
//! Settings can be changed from the OZ-OS web UI (and the API) without
//! editing the service environment. They are saved to a JSON file so they
//! survive restarts and power loss.
//!
//! The file path comes from `MUJINA_SETTINGS_FILE`, or defaults to
//! `mujina-settings.json` in the working directory. If the file does not
//! exist, the startup values come from the usual environment variables
//! (`MUJINA_POOL_URL`, `MUJINA_POOL_USER`, `MUJINA_POOL_PASS`,
//! `MUJINA_APOLLO_*`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use utoipa::ToSchema;

/// Full runtime settings snapshot.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Settings {
    pub pool: PoolSettings,
    pub apollo: ApolloSettings,
}

/// Pool connection settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct PoolSettings {
    /// Stratum pool URL, e.g. `stratum+tcp://pool.example:3333`.
    pub url: String,
    /// Worker name (usually wallet address, optionally `.worker`).
    pub user: String,
    /// Worker password (most pools use `x`).
    pub pass: String,
}

impl Default for PoolSettings {
    fn default() -> Self {
        Self {
            url: String::new(),
            user: "mujina-testing".into(),
            pass: "x".into(),
        }
    }
}

impl PoolSettings {
    /// Defaults from the environment, as used before settings existed.
    pub fn from_env() -> Self {
        Self {
            url: std::env::var("MUJINA_POOL_URL").unwrap_or_default(),
            user: std::env::var("MUJINA_POOL_USER")
                .unwrap_or_else(|_| "mujina-testing".to_string()),
            pass: std::env::var("MUJINA_POOL_PASS").unwrap_or_else(|_| "x".to_string()),
        }
    }

    /// Trims input and adds the `stratum+tcp://` scheme when it is missing.
    /// Returns an error if the URL or user is not usable.
    pub fn validated(mut self) -> Result<Self, String> {
        self.url = self.url.trim().to_string();
        self.user = self.user.trim().to_string();
        self.pass = self.pass.trim().to_string();
        if self.url.is_empty() {
            return Err("pool URL is required".into());
        }
        if !self.url.contains("://") {
            self.url = format!("stratum+tcp://{}", self.url);
        }
        let rest = self
            .url
            .strip_prefix("stratum+tcp://")
            .or_else(|| self.url.strip_prefix("stratum://"))
            .or_else(|| self.url.strip_prefix("tcp://"))
            .ok_or_else(|| {
                "pool URL must start with stratum+tcp://, stratum:// or tcp://".to_string()
            })?;
        let (host, port) = rest
            .rsplit_once(':')
            .ok_or_else(|| "pool URL must include a port (host:port)".to_string())?;
        if host.is_empty() || host.contains('/') || host.chars().any(char::is_whitespace) {
            return Err("pool URL host is not valid".into());
        }
        match port.parse::<u16>() {
            Ok(p) if p > 0 => {}
            _ => return Err("pool port must be a number from 1 to 65535".into()),
        }
        if self.user.is_empty() {
            return Err("pool worker name is required".into());
        }
        if self.user.chars().any(char::is_whitespace) {
            return Err("pool worker name must not contain spaces".into());
        }
        if self.pass.is_empty() {
            self.pass = "x".into();
        }
        Ok(self)
    }

    /// Host part for display, e.g. `192.168.2.1:3333`.
    pub fn source_name(url: &str) -> String {
        url.strip_prefix("stratum+tcp://")
            .or_else(|| url.strip_prefix("stratum://"))
            .or_else(|| url.strip_prefix("tcp://"))
            .unwrap_or(url)
            .to_string()
    }
}

/// Apollo board tuning settings (sent in the MSP `0x0001` config).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct ApolloSettings {
    /// Static oscillator register, 30-60 (stock: ECO 30, BALANCED 40, TURBO 50).
    pub osc: u8,
    /// Over-current limit per power line, 1-100 (stock: ECO 48, BALANCED 60, TURBO 75).
    pub ocp: u8,
    /// 0 = static clock, 1 = auto-tune clock (`-ao_mode`).
    pub ao_mode: bool,
    /// Fan PWM percent, locked (0-100). 100 is the tested default.
    pub fan_pwm: u8,
}

impl Default for ApolloSettings {
    fn default() -> Self {
        Self {
            osc: 34,
            ocp: 55,
            ao_mode: false,
            fan_pwm: 100,
        }
    }
}

impl ApolloSettings {
    /// Defaults from the environment, as used before settings existed.
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        let parse = |name: &str| -> Option<u32> {
            std::env::var(name).ok()?.trim().parse::<u32>().ok()
        };
        if let Some(v) = parse("MUJINA_APOLLO_OSC") {
            cfg.osc = v.clamp(30, 60) as u8;
        }
        if let Some(v) = parse("MUJINA_APOLLO_OCP") {
            cfg.ocp = v.clamp(1, 100) as u8;
        }
        if let Some(v) = parse("MUJINA_APOLLO_AO_MODE") {
            cfg.ao_mode = v != 0;
        }
        if let Some(v) = parse("MUJINA_APOLLO_FAN_PWM") {
            cfg.fan_pwm = v.min(100) as u8;
        }
        cfg
    }

    pub fn validated(self) -> Result<Self, String> {
        if !(30..=60).contains(&self.osc) {
            return Err("osc must be from 30 to 60".into());
        }
        if !(1..=100).contains(&self.ocp) {
            return Err("ocp must be from 1 to 100".into());
        }
        if self.fan_pwm > 100 {
            return Err("fan PWM must be from 0 to 100".into());
        }
        Ok(self)
    }
}

impl Settings {
    /// Startup defaults: environment variables, not the settings file.
    pub fn from_env() -> Self {
        Self {
            pool: PoolSettings::from_env(),
            apollo: ApolloSettings::from_env(),
        }
    }

    /// Trims and checks every field. Pool settings are required; the board
    /// settings are range checked.
    pub fn validated(self) -> Result<Self, String> {
        Ok(Self {
            pool: self.pool.validated()?,
            apollo: self.apollo.validated()?,
        })
    }
}

/// Shared settings store: current value, change notifications, file save.
pub struct SettingsStore {
    path: Option<PathBuf>,
    current: Mutex<Settings>,
    tx: watch::Sender<Settings>,
}

impl SettingsStore {
    /// Create a store. With `path = None` changes stay in memory only.
    pub fn new(settings: Settings, path: Option<PathBuf>) -> Self {
        let (tx, _rx) = watch::channel(settings.clone());
        Self {
            path,
            current: Mutex::new(settings),
            tx,
        }
    }

    /// Load settings from `path`, falling back to environment defaults. A
    /// missing file is normal. A corrupt file is reported and ignored so
    /// the miner still starts.
    pub fn load(path: PathBuf) -> (Self, Option<String>) {
        let mut warning = None;
        let settings = match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<Settings>(&text) {
                Ok(s) => s,
                Err(e) => {
                    warning = Some(format!("settings file {} is not valid: {e}", path.display()));
                    Settings::from_env()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings::from_env(),
            Err(e) => {
                warning = Some(format!("cannot read settings file {}: {e}", path.display()));
                Settings::from_env()
            }
        };
        (Self::new(settings, Some(path)), warning)
    }

    /// Current settings snapshot.
    pub fn get(&self) -> Settings {
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Subscribe to changes (including the current value).
    pub fn subscribe(&self) -> watch::Receiver<Settings> {
        self.tx.subscribe()
    }

    /// Validate, save and publish new settings. On a validation or write
    /// error nothing changes.
    pub fn update(&self, new: Settings) -> Result<Settings, String> {
        let new = new.validated()?;
        if let Some(path) = &self.path {
            save_to(path, &new).map_err(|e| format!("cannot save settings: {e}"))?;
        }
        *self.current.lock().unwrap_or_else(|e| e.into_inner()) = new.clone();
        let _ = self.tx.send(new.clone());
        Ok(new)
    }
}

/// Writes JSON through a temp file and rename, so a power cut cannot leave a
/// half-written settings file.
fn save_to(path: &Path, settings: &Settings) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let json = serde_json::to_string_pretty(settings)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, path)
}

/// Path of the settings file.
pub fn default_path() -> PathBuf {
    std::env::var_os("MUJINA_SETTINGS_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("mujina-settings.json"))
}

static GLOBAL: OnceLock<Arc<SettingsStore>> = OnceLock::new();

/// Install the process-wide store. Board workers read it through
/// [`global`] so tuning changes apply without a restart.
pub fn install(store: Arc<SettingsStore>) {
    let _ = GLOBAL.set(store);
}

/// Process-wide store, if the daemon installed one.
pub fn global() -> Option<&'static Arc<SettingsStore>> {
    GLOBAL.get()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn good() -> Settings {
        Settings {
            pool: PoolSettings {
                url: "stratum+tcp://192.168.2.1:3333".into(),
                user: "bc1qtest.apollo".into(),
                pass: "x".into(),
            },
            apollo: ApolloSettings::default(),
        }
    }

    #[test]
    fn pool_url_gets_scheme_and_host_port() {
        let p = PoolSettings {
            url: " pool.example:3333 ".into(),
            user: " wallet.worker ".into(),
            pass: "".into(),
        }
        .validated()
        .unwrap();
        assert_eq!(p.url, "stratum+tcp://pool.example:3333");
        assert_eq!(p.user, "wallet.worker");
        assert_eq!(p.pass, "x");
        assert_eq!(PoolSettings::source_name(&p.url), "pool.example:3333");
    }

    #[test]
    fn pool_rejects_bad_url_and_empty_user() {
        let mut p = good().pool;
        p.url = "http://pool:3333".into();
        assert!(p.clone().validated().is_err());
        p.url = "stratum+tcp://pool".into();
        assert!(p.clone().validated().is_err());
        p.url = "stratum+tcp://pool:0".into();
        assert!(p.validated().is_err());
        let mut p = good().pool;
        p.user = " ".into();
        assert!(p.validated().is_err());
    }

    #[test]
    fn apollo_ranges_are_checked() {
        let mut a = ApolloSettings::default();
        a.osc = 29;
        assert!(a.clone().validated().is_err());
        a.osc = 61;
        assert!(a.clone().validated().is_err());
        a = ApolloSettings::default();
        a.ocp = 0;
        assert!(a.clone().validated().is_err());
        a = ApolloSettings::default();
        a.fan_pwm = 101;
        assert!(a.validated().is_err());
        assert!(ApolloSettings::default().validated().is_ok());
    }

    #[tokio::test]
    async fn update_saves_reloads_and_notifies() {
        let dir = std::env::temp_dir().join(format!(
            "mujina-settings-test-{}",
            std::process::id()
        ));
        let path = dir.join("settings.json");
        let _ = std::fs::remove_dir_all(&dir);

        let store = SettingsStore::new(good(), Some(path.clone()));
        let mut rx = store.subscribe();
        let mut next = good();
        next.apollo.osc = 40;
        next.apollo.ocp = 60;
        next.apollo.ao_mode = true;
        next.apollo.fan_pwm = 80;
        next.pool.url = "pool.example:3333".into();
        let saved = store.update(next.clone()).unwrap();
        assert_eq!(saved.apollo, next.apollo);
        assert_eq!(saved.pool.url, "stratum+tcp://pool.example:3333");
        rx.changed().await.unwrap();
        assert_eq!(rx.borrow().apollo.osc, 40);

        // A fresh store reads the same values back from disk.
        let (reloaded, warning) = SettingsStore::load(path);
        assert!(warning.is_none());
        assert_eq!(reloaded.get(), saved);

        // Bad input leaves the old settings in place.
        let mut bad = good();
        bad.apollo.osc = 70;
        assert!(store.update(bad).is_err());
        assert_eq!(store.get().apollo.osc, 40);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
