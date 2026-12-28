use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::{Mutex, MutexGuard, PoisonError},
};

static FILE_LOCK: Mutex<()> = Mutex::new(());

pub fn normalize_fingerprint(raw: &str) -> String {
    raw.trim().to_uppercase().replace(['-', ' '], ":")
}

/// `known_servers.txt`: one `address=fingerprint` line per address a server was reached at.
#[derive(Debug, Clone)]
pub struct PinStore {
    path: Option<PathBuf>,
}

impl PinStore {
    /// Without a path nothing is remembered between connections.
    pub fn new(path: Option<PathBuf>) -> Self {
        Self { path }
    }

    fn lock() -> MutexGuard<'static, ()> {
        FILE_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn read(&self) -> BTreeMap<String, String> {
        let raw = self
            .path
            .as_ref()
            .and_then(|p| fs::read_to_string(p).ok())
            .unwrap_or_default();
        raw.lines()
            .filter_map(|line| line.split_once('='))
            .map(|(k, v)| (k.trim().to_string(), normalize_fingerprint(v)))
            .filter(|(k, v)| !k.is_empty() && !v.is_empty())
            .collect()
    }

    pub fn get(&self, address: &str) -> Option<String> {
        let _guard = Self::lock();
        self.read().remove(address)
    }

    pub fn is_empty(&self) -> bool {
        let _guard = Self::lock();
        self.read().is_empty()
    }

    /// Whether this server was already verified at any address.
    pub fn knows(&self, fingerprint: &str) -> bool {
        let _guard = Self::lock();
        let wanted = normalize_fingerprint(fingerprint);
        self.read().values().any(|fp| *fp == wanted)
    }

    pub fn record(&self, address: &str, fingerprint: &str) {
        let Some(path) = &self.path else { return };
        let _guard = Self::lock();
        let mut map = self.read();
        let fingerprint = normalize_fingerprint(fingerprint);
        if map.get(address) == Some(&fingerprint) {
            return;
        }
        map.insert(address.to_string(), fingerprint);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let body: String = map.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
        let _ = fs::write(path, body);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_fingerprint_format() {
        assert_eq!(normalize_fingerprint(" aa-bb cc "), "AA:BB:CC");
    }

    #[test]
    fn reads_existing_files_and_knows_a_server_at_any_address() {
        let path = std::env::temp_dir().join(format!("rb-pins-{}", uuid::Uuid::new_v4()));
        fs::write(&path, "192.168.1.50:4433=aa:bb\n\nbroken line\n").unwrap();
        let pins = PinStore::new(Some(path.clone()));

        assert_eq!(pins.get("192.168.1.50:4433").as_deref(), Some("AA:BB"));
        assert!(pins.knows("AA:BB"));
        assert_eq!(pins.get("100.64.0.1:4433"), None);

        pins.record("100.64.0.1:4433", "AA:BB");
        assert_eq!(pins.get("100.64.0.1:4433").as_deref(), Some("AA:BB"));
        assert_eq!(pins.get("192.168.1.50:4433").as_deref(), Some("AA:BB"));
        let _ = fs::remove_file(path);
    }
}
