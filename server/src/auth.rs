use std::{
    collections::HashSet,
    fs,
    path::PathBuf,
    sync::Mutex,
};
use uuid::Uuid;

pub struct AuthStore {
    token: Mutex<String>,
    token_path: Option<PathBuf>,
    approved: Mutex<HashSet<Uuid>>,
    approved_path: Option<PathBuf>,
}

impl AuthStore {
    pub fn load_or_init() -> Self {
        let dir = server_data_dir();
        if let Some(ref d) = dir {
            let _ = fs::create_dir_all(d);
        }

        let token_path = dir.as_ref().map(|d| d.join("server_token.txt"));
        let token = std::env::var("REMOTE_BRIDGE_TOKEN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| load_or_create_token(dir.as_deref()));

        let approved_path = dir.map(|d| d.join("approved_clients.txt"));
        let approved = approved_path
            .as_ref()
            .and_then(|p| fs::read_to_string(p).ok())
            .map(|s| parse_uuid_set(&s))
            .unwrap_or_default();

        Self {
            token: Mutex::new(token),
            token_path,
            approved: Mutex::new(approved),
            approved_path,
        }
    }

    pub fn token(&self) -> String {
        self.token
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn regenerate_token(&self) -> String {
        let new_tok = generate_pairing_token();
        if let Ok(mut guard) = self.token.lock() {
            *guard = new_tok.clone();
        }
        if let Some(ref path) = self.token_path {
            let _ = fs::write(path, format!("{}\n", new_tok));
        }
        new_tok
    }

    pub fn is_authorized(&self, client_id: Uuid, provided_token: Option<&str>) -> bool {
        if let Some(tok) = provided_token {
            let current = self.token();
            if !current.is_empty() && tok.trim() == current {
                self.approve(client_id);
                return true;
            }
        }
        self.approved
            .lock()
            .map(|set| set.contains(&client_id))
            .unwrap_or(false)
    }

    pub fn approve(&self, client_id: Uuid) {
        if let Ok(mut set) = self.approved.lock() {
            if set.insert(client_id) {
                self.persist_locked(&set);
            }
        }
    }

    pub fn revoke(&self, client_id: Uuid) {
        if let Ok(mut set) = self.approved.lock() {
            if set.remove(&client_id) {
                self.persist_locked(&set);
            }
        }
    }

    fn persist_locked(&self, set: &HashSet<Uuid>) {
        if let Some(ref path) = self.approved_path {
            let mut ids: Vec<String> = set.iter().map(|id| id.to_string()).collect();
            ids.sort();
            let _ = fs::write(path, ids.join("\n") + "\n");
        }
    }
}

pub fn server_data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(|p| PathBuf::from(p).join("RemoteBridge"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|h| {
            PathBuf::from(h)
                .join("Library")
                .join("Application Support")
                .join("RemoteBridge")
        })
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(|p| PathBuf::from(p).join("remote-bridge"))
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(|h| PathBuf::from(h).join(".local").join("share").join("remote-bridge"))
            })
    }
}

fn load_or_create_token(dir: Option<&std::path::Path>) -> String {
    if let Some(d) = dir {
        let path = d.join("server_token.txt");
        if let Ok(raw) = fs::read_to_string(&path) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        let generated = generate_pairing_token();
        let _ = fs::write(path, format!("{}\n", generated));
        return generated;
    }
    generate_pairing_token()
}

pub fn generate_pairing_token() -> String {
    let raw = Uuid::new_v4().simple().to_string().to_uppercase();
    format!("RB-{}-{}-{}", &raw[0..4], &raw[4..8], &raw[8..12])
}

pub fn parse_uuid_set(raw: &str) -> HashSet<Uuid> {
    raw.lines()
        .filter_map(|l| Uuid::parse_str(l.trim()).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_token_has_expected_format() {
        let tok = generate_pairing_token();
        assert!(tok.starts_with("RB-"));
        assert_eq!(tok.len(), 17);
    }

    #[test]
    fn parses_approved_uuid_list() {
        let id1 = Uuid::new_v4();
        let id2 = Uuid::new_v4();
        let text = format!("{}\ninvalid-line\n{}\n", id1, id2);
        let parsed = parse_uuid_set(&text);
        assert_eq!(parsed.len(), 2);
        assert!(parsed.contains(&id1));
        assert!(parsed.contains(&id2));
    }
}
