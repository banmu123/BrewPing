//! Persistent per-device credentials. A single PairingStore mutex owns this value.
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialError {
    InvalidToken,
    DeviceRevoked,
    DeviceLimit,
    InvalidMetadata,
    StorageUnavailable,
}
impl CredentialError {
    pub fn reason(self) -> &'static str {
        match self {
            Self::InvalidToken => "invalid_token",
            Self::DeviceRevoked => "device_revoked",
            Self::DeviceLimit => "device_limit",
            Self::InvalidMetadata => "invalid_device_metadata",
            Self::StorageUnavailable => "credential_storage_unavailable",
        }
    }
    pub fn message(self) -> String {
        self.reason().replace('_', " ")
    }
}

/// Public owner-visible data; never add a secret or hash to this type.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedDevice {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub created_at: String,
    pub last_seen_at: String,
    pub last_address: Option<String>,
    pub revoked_at: Option<String>,
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacySummary {
    pub created_at: String,
    pub revoked_at: Option<String>,
}
#[derive(Serialize)]
pub struct DevicesSnapshot {
    pub devices: Vec<PairedDevice>,
    pub legacy: Option<LegacySummary>,
}
pub struct IssuedCredential {
    pub id: String,
    pub token: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    #[serde(flatten)]
    device: PairedDevice,
    secret_hash: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Legacy {
    secret_hash: String,
    created_at: String,
    revoked_at: Option<String>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Stored {
    version: u32,
    devices: Vec<Record>,
    legacy: Option<Legacy>,
}

pub struct DeviceCredentialStore {
    path: Option<PathBuf>,
    stored: Stored,
    last_persisted_seen_at: DateTime<Utc>,
}
impl DeviceCredentialStore {
    pub fn load(path: PathBuf) -> Result<Self, CredentialError> {
        let now = Utc::now();
        let _file_lock = lock_file(&path)?;
        let stored = match fs::read(&path) {
            Ok(data) => {
                let object: serde_json::Value = serde_json::from_slice(&data)
                    .map_err(|_| CredentialError::StorageUnavailable)?;
                if object.get("version").is_some() {
                    decode_v2(&data)?
                } else {
                    let token = object
                        .get("token")
                        .and_then(|x| x.as_str())
                        .filter(|s| s.len() >= 32)
                        .ok_or(CredentialError::StorageUnavailable)?;
                    let date = object
                        .get("createdAt")
                        .ok_or(CredentialError::StorageUnavailable)?;
                    let created_at = if let Some(text) = date.as_str() {
                        DateTime::parse_from_rfc3339(text)
                            .map(|d| timestamp(d.with_timezone(&Utc)))
                            .map_err(|_| CredentialError::StorageUnavailable)?
                    } else if let Some(number) = date.as_f64().filter(|n| n.is_finite()) {
                        timestamp(
                            DateTime::from_timestamp((number + 978_307_200.0).floor() as i64, 0)
                                .ok_or(CredentialError::StorageUnavailable)?,
                        )
                    } else {
                        return Err(CredentialError::StorageUnavailable);
                    };
                    let backup = path.with_file_name("pairing.v1.bak");
                    if !backup.exists() {
                        write_private(&backup, &data)?;
                    }
                    Stored {
                        version: 2,
                        devices: vec![],
                        legacy: Some(Legacy {
                            secret_hash: hash(token),
                            created_at,
                            revoked_at: None,
                        }),
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Stored {
                version: 2,
                devices: vec![],
                legacy: None,
            },
            Err(_) => return Err(CredentialError::StorageUnavailable),
        };
        let store = Self {
            path: Some(path),
            stored,
            last_persisted_seen_at: now,
        };
        store.persist(&store.stored)?;
        Ok(store)
    }

    pub fn memory(legacy_token: &str) -> Self {
        Self {
            path: None,
            stored: Stored {
                version: 2,
                devices: vec![],
                legacy: Some(Legacy {
                    secret_hash: hash(legacy_token),
                    created_at: timestamp(Utc::now()),
                    revoked_at: None,
                }),
            },
            last_persisted_seen_at: Utc::now(),
        }
    }

    fn issue_locked(
        &mut self,
        name: &str,
        platform: &str,
        address: Option<&str>,
    ) -> Result<IssuedCredential, CredentialError> {
        if !valid_name(name)
            || platform.is_empty()
            || platform.len() > 32
            || platform.chars().any(char::is_control)
        {
            return Err(CredentialError::InvalidMetadata);
        }
        let now = Utc::now();
        let mut next = self.stored.clone();
        next.devices.retain(|r| {
            r.device
                .revoked_at
                .as_ref()
                .and_then(|d| DateTime::parse_from_rfc3339(d).ok())
                .is_none_or(|d| now.signed_duration_since(d).num_seconds() < 7 * 86400)
        });
        if next
            .devices
            .iter()
            .filter(|r| r.device.revoked_at.is_none())
            .count()
            >= 32
        {
            return Err(CredentialError::DeviceLimit);
        }
        let id = loop {
            let id = format!("dev_{}", &Uuid::new_v4().simple().to_string()[..8]);
            if next.devices.iter().all(|r| r.device.id != id) {
                break id;
            }
        };
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes).map_err(|_| CredentialError::StorageUnavailable)?;
        let secret = URL_SAFE_NO_PAD.encode(bytes);
        next.devices.push(Record {
            device: PairedDevice {
                id: id.clone(),
                name: name.into(),
                platform: platform.into(),
                created_at: timestamp(now),
                last_seen_at: timestamp(now),
                last_address: address.map(str::to_owned),
                revoked_at: None,
            },
            secret_hash: hash(&secret),
        });
        self.commit(next)?;
        Ok(IssuedCredential {
            token: format!("bp1.{id}.{secret}"),
            id,
        })
    }

    fn authorize_locked(
        &mut self,
        token: &str,
        address: Option<&str>,
    ) -> Result<String, CredentialError> {
        if token.starts_with("bp1.") {
            let parts: Vec<_> = token.split('.').collect();
            if parts.len() != 3 || !valid_id(parts[1]) || parts[2].len() != 43 {
                return Err(CredentialError::InvalidToken);
            }
            let index = self
                .stored
                .devices
                .iter()
                .position(|r| r.device.id == parts[1]);
            let dummy_hash = format!("sha256:{}", "0".repeat(64));
            let expected = index
                .map(|i| self.stored.devices[i].secret_hash.as_str())
                .unwrap_or(&dummy_hash);
            let verified = matches(parts[2], expected);
            let index = index
                .filter(|_| verified)
                .ok_or(CredentialError::InvalidToken)?;
            if self.stored.devices[index].device.revoked_at.is_some() {
                return Err(CredentialError::DeviceRevoked);
            }
            let now = Utc::now();
            let mut next = self.stored.clone();
            let previous = DateTime::parse_from_rfc3339(&next.devices[index].device.last_seen_at)
                .map_err(|_| CredentialError::StorageUnavailable)?
                .with_timezone(&Utc);
            next.devices[index].device.last_seen_at = timestamp(now.max(previous));
            next.devices[index].device.last_address = address.map(str::to_owned);
            if now
                .signed_duration_since(self.last_persisted_seen_at)
                .num_seconds()
                >= 60
            {
                self.commit(next)?;
                self.last_persisted_seen_at = now;
            } else {
                self.stored = next;
            }
            Ok(parts[1].to_owned())
        } else {
            let legacy = self
                .stored
                .legacy
                .as_ref()
                .filter(|l| matches(token, &l.secret_hash))
                .ok_or(CredentialError::InvalidToken)?;
            if legacy.revoked_at.is_some() {
                return Err(CredentialError::DeviceRevoked);
            }
            Ok("legacy".into())
        }
    }

    fn snapshot_locked(&self) -> DevicesSnapshot {
        DevicesSnapshot {
            devices: self
                .stored
                .devices
                .iter()
                .map(|r| r.device.clone())
                .collect(),
            legacy: self.stored.legacy.as_ref().map(|l| LegacySummary {
                created_at: l.created_at.clone(),
                revoked_at: l.revoked_at.clone(),
            }),
        }
    }

    fn revoke_locked(&mut self, id: &str) -> Result<bool, CredentialError> {
        let mut next = self.stored.clone();
        let revoked = if id == "legacy" {
            match &mut next.legacy {
                Some(l) => &mut l.revoked_at,
                None => return Ok(false),
            }
        } else {
            match next.devices.iter_mut().find(|r| r.device.id == id) {
                Some(r) => &mut r.device.revoked_at,
                None => return Ok(false),
            }
        };
        if revoked.is_some() {
            return Ok(true);
        }
        *revoked = Some(timestamp(Utc::now()));
        self.commit(next)?;
        Ok(true)
    }

    fn rename_locked(&mut self, id: &str, name: &str) -> Result<bool, CredentialError> {
        if !valid_name(name) {
            return Err(CredentialError::InvalidMetadata);
        }
        let mut next = self.stored.clone();
        let Some(record) = next.devices.iter_mut().find(|r| r.device.id == id) else {
            return Ok(false);
        };
        record.device.name = name.into();
        self.commit(next)?;
        Ok(true)
    }

    fn revoke_all_locked(&mut self) -> Result<(), CredentialError> {
        let mut next = self.stored.clone();
        let now = timestamp(Utc::now());
        for record in &mut next.devices {
            record.device.revoked_at.get_or_insert_with(|| now.clone());
        }
        if let Some(legacy) = &mut next.legacy {
            legacy.revoked_at.get_or_insert(now);
        }
        self.commit(next)
    }

    pub fn issue(
        &mut self,
        name: &str,
        platform: &str,
        address: Option<&str>,
    ) -> Result<IssuedCredential, CredentialError> {
        self.transaction(|store| store.issue_locked(name, platform, address))
    }
    pub fn authorize(
        &mut self,
        token: &str,
        address: Option<&str>,
    ) -> Result<String, CredentialError> {
        self.transaction(|store| store.authorize_locked(token, address))
    }
    pub fn snapshot(&mut self) -> Result<DevicesSnapshot, CredentialError> {
        self.transaction(|store| Ok(store.snapshot_locked()))
    }
    pub fn revoke(&mut self, id: &str) -> Result<bool, CredentialError> {
        self.transaction(|store| store.revoke_locked(id))
    }
    pub fn rename(&mut self, id: &str, name: &str) -> Result<bool, CredentialError> {
        self.transaction(|store| store.rename_locked(id, name))
    }
    pub fn revoke_all(&mut self) -> Result<(), CredentialError> {
        self.transaction(|store| store.revoke_all_locked())
    }

    fn transaction<T>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> Result<T, CredentialError>,
    ) -> Result<T, CredentialError> {
        if let Some(path) = self.path.clone() {
            let _file_lock = lock_file(&path)?;
            let mut latest =
                decode_v2(&fs::read(&path).map_err(|_| CredentialError::StorageUnavailable)?)?;
            // Only merge unflushed observations. Authorization always comes from disk.
            for record in &mut latest.devices {
                if let Some(cached) = self.stored.devices.iter().find(|r| {
                    r.device.id == record.device.id && r.secret_hash == record.secret_hash
                }) {
                    let old = DateTime::parse_from_rfc3339(&record.device.last_seen_at)
                        .map_err(|_| CredentialError::StorageUnavailable)?;
                    let seen = DateTime::parse_from_rfc3339(&cached.device.last_seen_at)
                        .map_err(|_| CredentialError::StorageUnavailable)?;
                    if seen > old {
                        record.device.last_seen_at = cached.device.last_seen_at.clone();
                        record.device.last_address = cached.device.last_address.clone();
                    }
                }
            }
            self.stored = latest;
            self.last_persisted_seen_at = fs::metadata(&path)
                .and_then(|m| m.modified())
                .map(DateTime::<Utc>::from)
                .map_err(|_| CredentialError::StorageUnavailable)?;
            operation(self)
        } else {
            operation(self)
        }
    }

    fn commit(&mut self, next: Stored) -> Result<(), CredentialError> {
        self.persist(&next)?;
        self.stored = next;
        Ok(())
    }
    fn persist(&self, next: &Stored) -> Result<(), CredentialError> {
        if let Some(path) = &self.path {
            write_private(
                path,
                &serde_json::to_vec_pretty(next)
                    .map_err(|_| CredentialError::StorageUnavailable)?,
            )?;
        }
        Ok(())
    }
}

fn timestamp(date: DateTime<Utc>) -> String {
    date.to_rfc3339_opts(SecondsFormat::Secs, true)
}
fn valid_date(s: &str) -> bool {
    DateTime::parse_from_rfc3339(s).is_ok()
}
fn valid_name(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 128 && !s.chars().any(char::is_control)
}
fn valid_id(s: &str) -> bool {
    s.len() == 12
        && s.starts_with("dev_")
        && s.as_bytes()[4..]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}
fn valid_hash(s: &str) -> bool {
    s.len() == 71
        && s.starts_with("sha256:")
        && s.as_bytes()[7..]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}
fn hash(secret: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(secret.as_bytes()))
}
fn matches(secret: &str, expected: &str) -> bool {
    bool::from(hash(secret).as_bytes().ct_eq(expected.as_bytes()))
}

fn decode_v2(data: &[u8]) -> Result<Stored, CredentialError> {
    let stored: Stored =
        serde_json::from_slice(data).map_err(|_| CredentialError::StorageUnavailable)?;
    let mut ids = std::collections::HashSet::new();
    if stored.version != 2
        || stored
            .devices
            .iter()
            .filter(|r| r.device.revoked_at.is_none())
            .count()
            > 32
        || stored.devices.iter().any(|r| {
            !valid_id(&r.device.id)
                || !valid_hash(&r.secret_hash)
                || !ids.insert(r.device.id.clone())
                || !valid_date(&r.device.created_at)
                || !valid_date(&r.device.last_seen_at)
                || r.device.revoked_at.as_ref().is_some_and(|d| !valid_date(d))
        })
        || stored.legacy.as_ref().is_some_and(|l| {
            !valid_hash(&l.secret_hash)
                || !valid_date(&l.created_at)
                || l.revoked_at.as_ref().is_some_and(|d| !valid_date(d))
        })
    {
        return Err(CredentialError::StorageUnavailable);
    }
    Ok(stored)
}

fn lock_file(path: &Path) -> Result<std::fs::File, CredentialError> {
    let parent = path.parent().ok_or(CredentialError::StorageUnavailable)?;
    fs::create_dir_all(parent).map_err(|_| CredentialError::StorageUnavailable)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options
        .open(parent.join(".pairing.lock"))
        .map_err(|_| CredentialError::StorageUnavailable)?;
    lock.lock()
        .map_err(|_| CredentialError::StorageUnavailable)?;
    Ok(lock)
}

fn write_private(path: &Path, data: &[u8]) -> Result<(), CredentialError> {
    let parent = path.parent().ok_or(CredentialError::StorageUnavailable)?;
    fs::create_dir_all(parent).map_err(|_| CredentialError::StorageUnavailable)?;
    let temporary = parent.join(format!(".pairing-{}.tmp", Uuid::new_v4()));
    let result = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.map_err(|_| CredentialError::StorageUnavailable)
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Directory(PathBuf);
    impl Directory {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("brewping-credentials-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn file(&self) -> PathBuf {
            self.0.join("pairing.json")
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn stale_instance_cannot_accept_or_resurrect_revoked_credentials() {
        let dir = Directory::new();
        let mut first = DeviceCredentialStore::load(dir.file()).unwrap();
        let a = first.issue("A", "ios", None).unwrap();
        let mut stale = DeviceCredentialStore::load(dir.file()).unwrap();
        first.revoke(&a.id).unwrap();
        assert_eq!(
            stale.authorize(&a.token, None),
            Err(CredentialError::DeviceRevoked)
        );
        stale.issue("B", "ios", None).unwrap();
        let mut again = DeviceCredentialStore::load(dir.file()).unwrap();
        assert_eq!(
            again.authorize(&a.token, None),
            Err(CredentialError::DeviceRevoked)
        );
    }

    #[test]
    fn concurrent_instances_preserve_every_issued_device() {
        let dir = Directory::new();
        let first = DeviceCredentialStore::load(dir.file()).unwrap();
        let second = DeviceCredentialStore::load(dir.file()).unwrap();
        let handles: Vec<_> = [first, second]
            .into_iter()
            .enumerate()
            .map(|(index, mut store)| {
                std::thread::spawn(move || {
                    for n in 0..10 {
                        store
                            .issue(&format!("Phone {index}-{n}"), "ios", None)
                            .unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let mut reloaded = DeviceCredentialStore::load(dir.file()).unwrap();
        assert_eq!(reloaded.snapshot().unwrap().devices.len(), 20);
    }

    #[test]
    fn shared_authorization_vectors_and_safe_metadata() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../../Tests/Fixtures/device-credentials-v2.json"
        ))
        .unwrap();
        let dir = Directory::new();
        fs::write(dir.file(), serde_json::to_vec(&fixture["store"]).unwrap()).unwrap();
        let mut store = DeviceCredentialStore::load(dir.file()).unwrap();
        for vector in fixture["cases"].as_array().unwrap() {
            let actual = match store.authorize(vector["token"].as_str().unwrap(), None) {
                Ok(_) => "allowed",
                Err(e) => e.reason(),
            };
            assert_eq!(actual, vector["result"].as_str().unwrap());
        }
        let metadata = serde_json::to_string(&store.snapshot().unwrap()).unwrap();
        assert!(!metadata.contains("secretHash"));
        assert!(!metadata.contains("token"));
        assert!(store.rename("dev_00000001", "Roundtrip").unwrap());
        let written: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.file()).unwrap()).unwrap();
        assert!(written["devices"][0].get("secretHash").is_some());
        assert!(written["devices"][0].get("device").is_none());
        let mut reloaded = DeviceCredentialStore::load(dir.file()).unwrap();
        assert_eq!(
            reloaded
                .authorize(&format!("bp1.dev_00000001.{}", "A".repeat(43)), None)
                .unwrap(),
            "dev_00000001"
        );
    }

    #[test]
    fn selective_revocation_survives_restart() {
        let dir = Directory::new();
        let mut store = DeviceCredentialStore::load(dir.file()).unwrap();
        let a = store.issue("A", "ios", None).unwrap();
        let b = store.issue("B", "android", None).unwrap();
        assert_ne!(a.id, b.id);
        assert_ne!(a.token, b.token);
        let data = fs::read_to_string(dir.file()).unwrap();
        assert!(!data.contains(a.token.split('.').nth(2).unwrap()));
        assert!(store.revoke(&a.id).unwrap());
        assert!(store.revoke(&a.id).unwrap());
        assert!(!store.revoke("dev_ffffffff").unwrap());
        let mut restarted = DeviceCredentialStore::load(dir.file()).unwrap();
        assert_eq!(
            restarted.authorize(&a.token, None),
            Err(CredentialError::DeviceRevoked)
        );
        assert_eq!(restarted.authorize(&b.token, None).unwrap(), b.id);
        assert!(restarted.rename(&b.id, "Renamed").unwrap());
        assert_eq!(
            restarted.snapshot().unwrap().devices.last().unwrap().name,
            "Renamed"
        );
    }

    #[test]
    fn both_legacy_dates_migrate_with_private_backup() {
        for date in [
            serde_json::json!(0.0),
            serde_json::json!("2026-01-01T00:00:00Z"),
        ] {
            let dir = Directory::new();
            let token = "fake-legacy-token-for-migration-tests-only";
            let original =
                serde_json::to_vec(&serde_json::json!({"token":token,"createdAt":date})).unwrap();
            fs::write(dir.file(), &original).unwrap();
            let mut store = DeviceCredentialStore::load(dir.file()).unwrap();
            assert_eq!(store.authorize(token, None).unwrap(), "legacy");
            let new = store.issue("New phone", "ios", None).unwrap();
            assert!(store.revoke("legacy").unwrap());
            assert_eq!(
                store.authorize(token, None),
                Err(CredentialError::DeviceRevoked)
            );
            assert!(store.authorize(&new.token, None).is_ok());
            assert!(!fs::read_to_string(dir.file()).unwrap().contains(token));
            let backup = dir.0.join("pairing.v1.bak");
            assert_eq!(fs::read(&backup).unwrap(), original);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                for file in [dir.file(), backup] {
                    assert_eq!(
                        fs::metadata(file).unwrap().permissions().mode() & 0o777,
                        0o600
                    );
                }
            }
            let mut restarted = DeviceCredentialStore::load(dir.file()).unwrap();
            assert_eq!(
                restarted.authorize(token, None),
                Err(CredentialError::DeviceRevoked)
            );
        }
    }

    #[test]
    fn corrupt_file_is_not_replaced() {
        let dir = Directory::new();
        fs::write(dir.file(), b"{broken").unwrap();
        assert!(matches!(
            DeviceCredentialStore::load(dir.file()),
            Err(CredentialError::StorageUnavailable)
        ));
        assert_eq!(fs::read(dir.file()).unwrap(), b"{broken");
    }

    #[test]
    fn failed_write_does_not_report_successful_revocation() {
        let dir = Directory::new();
        let live = dir.0.join("live");
        let path = live.join("pairing.json");
        let mut store = DeviceCredentialStore::load(path).unwrap();
        let a = store.issue("Phone", "ios", None).unwrap();
        fs::rename(&live, dir.0.join("moved")).unwrap();
        fs::write(&live, b"").unwrap();
        assert_eq!(
            store.revoke(&a.id),
            Err(CredentialError::StorageUnavailable)
        );
        assert_eq!(
            store.authorize(&a.token, None),
            Err(CredentialError::StorageUnavailable)
        );
        fs::remove_file(&live).unwrap();
        fs::rename(dir.0.join("moved"), &live).unwrap();
        assert_eq!(store.authorize(&a.token, None).unwrap(), a.id);
    }

    #[test]
    fn device_limit_and_capacity_after_revocation() {
        let mut store = DeviceCredentialStore::memory("fake-legacy");
        let mut ids = vec![];
        for n in 0..32 {
            ids.push(store.issue(&format!("Phone {n}"), "ios", None).unwrap().id);
        }
        assert!(matches!(
            store.issue("Overflow", "ios", None),
            Err(CredentialError::DeviceLimit)
        ));
        store.revoke(&ids[0]).unwrap();
        store.issue("Replacement", "ios", None).unwrap();
        assert_eq!(
            store
                .snapshot()
                .unwrap()
                .devices
                .iter()
                .filter(|d| d.revoked_at.is_none())
                .count(),
            32
        );
    }

    #[test]
    fn revoke_all_and_invalid_metadata() {
        let mut store = DeviceCredentialStore::memory("fake-legacy");
        assert!(matches!(
            store.issue("\n", "ios", None),
            Err(CredentialError::InvalidMetadata)
        ));
        let a = store.issue("Phone", "ios", None).unwrap();
        store.revoke_all().unwrap();
        assert_eq!(
            store.authorize(&a.token, None),
            Err(CredentialError::DeviceRevoked)
        );
        assert_eq!(
            store.authorize("fake-legacy", None),
            Err(CredentialError::DeviceRevoked)
        );
    }
}
