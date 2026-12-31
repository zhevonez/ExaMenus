use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use exa_core::app::ExaApp;
use exa_core::cooldown::CooldownMap;
use exa_core::fs_safe::PluginFs;
use exa_core::storage::{DirtyStore, StorageFormat};
use exa_core::uuid::ExaUuid;
use serde::{Deserialize, Serialize};

use crate::config::ExaMenusConfig;

const COOLDOWNS_FILE: &str = "cooldowns.json";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct PersistedCooldowns {
    /// Ключ `"<uuid_u128>:<cooldown_key>"` -> unix timestamp окончания в миллисекундах.
    entries: HashMap<String, u64>,
}

/// Хранилище кулдаунов кнопок: быстрая RAM-таблица `CooldownMap` + авто-персист длинных кулдаунов в `cooldowns.json`.
pub struct ButtonCooldownStore {
    memory: CooldownMap<(ExaUuid, String)>,
    disk: Arc<DirtyStore<PersistedCooldowns>>,
    persist_min_secs: AtomicU64,
}

impl ButtonCooldownStore {
    /// Открывает и восстанавливает активные длинные кулдауны из `cooldowns.json`.
    #[must_use]
    pub fn open(fs: Arc<PluginFs>, persist_min_secs: u64) -> Arc<Self> {
        let disk: Arc<DirtyStore<PersistedCooldowns>> =
            DirtyStore::load(fs, COOLDOWNS_FILE, StorageFormat::JsonCompact);
        let memory = CooldownMap::new();
        let now_ms = unix_now_ms();

        let mut had_expired = false;
        let restored: Vec<(ExaUuid, String, Duration)> = disk.read(|data| {
            let mut active = Vec::new();
            for (raw_key, &expires_ms) in &data.entries {
                if expires_ms <= now_ms {
                    had_expired = true;
                    continue;
                }
                if let Some((uuid, cd_key)) = decode_disk_key(raw_key) {
                    let rem = Duration::from_millis(expires_ms - now_ms);
                    active.push((uuid, cd_key, rem));
                } else {
                    had_expired = true;
                }
            }
            active
        });

        for (uuid, cd_key, rem) in restored {
            memory.set((uuid, cd_key), rem);
        }

        if had_expired {
            disk.mutate(|data| {
                data.entries.retain(|raw_key, &mut expires_ms| {
                    expires_ms > now_ms && decode_disk_key(raw_key).is_some()
                });
            });
        }

        Arc::new(Self {
            memory,
            disk,
            persist_min_secs: AtomicU64::new(persist_min_secs),
        })
    }

    /// Подключает автосохранение `cooldowns.json` к `ExaApp`.
    pub fn register_autosave(&self, app: &ExaApp<ExaMenusConfig>) {
        app.track_dirty(&self.disk, Some(20 * 60));
    }

    /// Обновляет порог персистентности после `/em reload`.
    pub fn set_persist_min_secs(&self, secs: u64) {
        self.persist_min_secs.store(secs, Ordering::Relaxed);
    }

    /// Возвращает оставшееся время кулдауна, если он активен.
    #[must_use]
    pub fn remaining(&self, player_uuid: ExaUuid, key: &str) -> Option<Duration> {
        self.memory.remaining(&(player_uuid, key.to_owned()))
    }

    /// Устанавливает кулдаун в RAM и (если длительность >= порога) ставит его в очередь записи на диск.
    pub fn set(&self, player_uuid: ExaUuid, key: String, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        self.memory.set((player_uuid, key.clone()), duration);

        let min_secs = self.persist_min_secs.load(Ordering::Relaxed);
        if min_secs > 0 && duration.as_secs() >= min_secs {
            let expires_ms = unix_now_ms().saturating_add(duration.as_millis() as u64);
            let disk_key = encode_disk_key(player_uuid, &key);
            let now_ms = unix_now_ms();
            self.disk.mutate(|data| {
                if data.entries.len() >= 1024 {
                    data.entries.retain(|_, &mut exp| exp > now_ms);
                }
                data.entries.insert(disk_key, expires_ms);
            });
        }
    }

    /// Очищает истёкшие записи в памяти и на диске.
    pub fn purge_expired(&self) {
        let _ = self.memory.purge_expired();
        let now_ms = unix_now_ms();
        let has_expired = self
            .disk
            .read(|data| data.entries.values().any(|&exp| exp <= now_ms));
        if has_expired {
            self.disk.mutate(|data| {
                data.entries.retain(|_, &mut exp| exp > now_ms);
            });
        }
    }

    /// Принудительно сбрасывает `cooldowns.json` на диск (вызывается в `on_unload`).
    pub fn flush(&self) {
        self.purge_expired();
        let _ = self.disk.flush();
    }
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn encode_disk_key(player_uuid: ExaUuid, key: &str) -> String {
    format!("{}:{key}", player_uuid.0)
}

fn decode_disk_key(raw: &str) -> Option<(ExaUuid, String)> {
    let (uuid_s, cd_key) = raw.split_once(':')?;
    let id = uuid_s.parse::<u128>().ok()?;
    if cd_key.is_empty() {
        return None;
    }
    Some((ExaUuid(id), cd_key.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_key_roundtrip() {
        let uuid = ExaUuid(0x1234_5678_9abc_def0);
        let encoded = encode_disk_key(uuid, "menu:main:daily_reward");
        let (dec_uuid, dec_key) = decode_disk_key(&encoded).expect("valid disk key");
        assert_eq!(dec_uuid, uuid);
        assert_eq!(dec_key, "menu:main:daily_reward");
        assert!(decode_disk_key("badkey").is_none());
        assert!(decode_disk_key("123:").is_none());
    }
}
