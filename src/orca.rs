//! Orca 托管会话元数据只读解析：关联 `agy-sessions/<hash>/brain/<conv-id>` 与 `orca_session_id`。
//!
//! 数据来源：`<orca_dir>/agent-session-domain.db` 的 `agent_session_records` 表（严格只读打开）。
//! 按 `(db_path, db_size, db_mtime_ms, wal_size, wal_mtime_ms)` 在进程内缓存映射，
//! 避免单次 `sync()` 扫描数百个会话文件时重复读库；库或 WAL 变化、或测试切换 `ASH_ORCA_DIR` 时自动刷新。

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const DOMAIN_DB: &str = "agent-session-domain.db";
const AGY_SESSIONS_DIR: &str = "agy-sessions";

/// 一个 Orca Antigravity 会话的元数据摘要
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrcaSessionMeta {
    pub orca_session_id: String,
    /// Orca 侧展示名（用户命名或任务标题），优先级高于模型自动标题
    pub conversation_name: Option<String>,
    /// provider 上报的英文/自动标题，仅作兜底
    pub provider_title: Option<String>,
    pub created_at: Option<i64>,
    pub updated_at: Option<i64>,
}

/// 生成 Orca 热转派地址：`orca_session_id:<id>`
pub fn address(orca_session_id: &str) -> String {
    format!("orca_session_id:{orca_session_id}")
}

/// 由 `transcript_full.jsonl` 路径反推所属的 Orca 根目录（仅当位于 `<orca>/agy-sessions/<hash>/brain/<id>/...`）
pub fn orca_dir_from_transcript(path: &Path) -> Option<PathBuf> {
    // <orca>/agy-sessions/<hash>/brain/<id>/.system_generated/logs/transcript_full.jsonl
    let root = path.ancestors().nth(5)?;
    let parent = root.parent()?;
    if parent.file_name().and_then(|name| name.to_str()) != Some(AGY_SESSIONS_DIR) {
        return None;
    }
    parent.parent().map(Path::to_path_buf)
}

/// 查某个 Antigravity `conversation_id` 对应的 Orca 会话元数据
pub fn lookup_for_transcript(path: &Path, native_id: &str) -> Option<OrcaSessionMeta> {
    let orca_dir = orca_dir_from_transcript(path)?;
    let map = load_antigravity_map(&orca_dir);
    map.get(native_id).cloned()
}

/// 列出当前配置下所有 Orca 根目录中 `native_id -> OrcaSessionMeta` 映射与指纹。
/// 没有找到任何 `agent-session-domain.db` 时返回 `(None, empty)`。
pub fn load_all_antigravity_maps() -> (Option<String>, HashMap<String, OrcaSessionMeta>) {
    let mut fingerprints = Vec::new();
    let mut merged = HashMap::new();
    for orca_dir in crate::paths::orca_data_dirs() {
        let db = orca_dir.join(DOMAIN_DB);
        let Some(fp) = db_fingerprint(&db) else {
            continue;
        };
        fingerprints.push(fp);
        for (native_id, meta) in load_antigravity_map(&orca_dir) {
            merged.entry(native_id).or_insert(meta);
        }
    }
    if fingerprints.is_empty() {
        (None, merged)
    } else {
        (Some(fingerprints.join("|")), merged)
    }
}

/// 计算 DB + WAL 的轻量指纹，包含完整路径以免切换目录时误命中缓存
pub fn db_fingerprint(db_path: &Path) -> Option<String> {
    let (db_size, db_mtime) = crate::adapters::file_stat(db_path)?;
    let wal_path = wal_path_for(db_path);
    let (wal_size, wal_mtime) = crate::adapters::file_stat(&wal_path).unwrap_or((0, 0));
    Some(format!(
        "{}:{db_size}:{db_mtime}:{wal_size}:{wal_mtime}",
        db_path.to_string_lossy()
    ))
}

fn wal_path_for(db_path: &Path) -> PathBuf {
    let mut raw = db_path.as_os_str().to_os_string();
    raw.push("-wal");
    PathBuf::from(raw)
}

type CacheMap = HashMap<PathBuf, (String, HashMap<String, OrcaSessionMeta>)>;

fn cache() -> &'static Mutex<CacheMap> {
    static CACHE: OnceLock<Mutex<CacheMap>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn load_antigravity_map(orca_dir: &Path) -> HashMap<String, OrcaSessionMeta> {
    let db = orca_dir.join(DOMAIN_DB);
    let Some(fingerprint) = db_fingerprint(&db) else {
        return HashMap::new();
    };
    if let Ok(guard) = cache().lock() {
        if let Some((cached_fp, map)) = guard.get(orca_dir) {
            if cached_fp == &fingerprint {
                return map.clone();
            }
        }
    }
    let map = read_antigravity_map(&db).unwrap_or_default();
    if let Ok(mut guard) = cache().lock() {
        guard.insert(orca_dir.to_path_buf(), (fingerprint, map.clone()));
    }
    map
}

/// 从 `agent-session-domain.db` 只读抽取 `antigravity` 会话的全部 `providerHandleChain` 句柄映射。
/// 同一 `native_id` 若意外出现在多条记录里，优先保留 `updated_at` 较新或当前尾部句柄匹配的那条。
fn read_antigravity_map(db_path: &Path) -> Option<HashMap<String, OrcaSessionMeta>> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    conn.busy_timeout(Duration::from_secs(1)).ok()?;

    let mut stmt = conn
        .prepare("SELECT session_id, record_json FROM agent_session_records")
        .ok()?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .ok()?;

    let mut out: HashMap<String, (bool, i64, OrcaSessionMeta)> = HashMap::new();
    for row in rows.flatten() {
        let (session_id, raw_json) = row;
        let Ok(value) = serde_json::from_str::<Value>(&raw_json) else {
            continue;
        };
        if value.get("provider").and_then(Value::as_str) != Some("antigravity") {
            continue;
        }
        let meta = OrcaSessionMeta {
            orca_session_id: session_id,
            conversation_name: non_empty(value.get("conversationName").and_then(Value::as_str)),
            provider_title: non_empty(
                value
                    .get("providerConversationTitle")
                    .and_then(|obj| obj.get("title"))
                    .and_then(Value::as_str),
            ),
            created_at: value.get("createdAt").and_then(crate::adapters::parse_ts),
            updated_at: value.get("updatedAt").and_then(crate::adapters::parse_ts),
        };
        let Some(chain) = value.get("providerHandleChain").and_then(Value::as_array) else {
            continue;
        };
        let last_idx = chain.len().saturating_sub(1);
        let updated_sort = meta.updated_at.unwrap_or(0);
        for (idx, link) in chain.iter().enumerate() {
            let Some(handle) = link.get("handle") else {
                continue;
            };
            let is_latest = idx == last_idx;
            for key in ["nativeId", "sessionId", "threadId"] {
                let Some(native_id) = non_empty(handle.get(key).and_then(Value::as_str)) else {
                    continue;
                };
                let replace = match out.get(&native_id) {
                    None => true,
                    Some((existing_latest, existing_updated, _)) => {
                        (is_latest && !*existing_latest)
                            || (is_latest == *existing_latest && updated_sort >= *existing_updated)
                    }
                };
                if replace {
                    out.insert(native_id, (is_latest, updated_sort, meta.clone()));
                }
            }
        }
    }

    Some(
        out.into_iter()
            .map(|(native_id, (_, _, meta))| (native_id, meta))
            .collect(),
    )
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_sample_db(orca_dir: &Path) -> PathBuf {
        std::fs::create_dir_all(orca_dir).unwrap();
        let db = orca_dir.join(DOMAIN_DB);
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "CREATE TABLE agent_session_records (session_id TEXT PRIMARY KEY, record_json TEXT NOT NULL)",
            [],
        )
        .unwrap();
        let rec = serde_json::json!({
            "sessionId": "2c9c00fe-9a84-46b4-917d-d6ae094f6806",
            "provider": "antigravity",
            "conversationName": "兼容 nb -f/u 使用组长 Token 打包",
            "providerConversationTitle": {
                "providerSessionId": "38176a77-9a7e-4df5-985d-164df5c4d9df",
                "title": "Compatibilities For Token Packaging"
            },
            "createdAt": 1798107630000i64,
            "updatedAt": 1798183758902i64,
            "providerHandleChain": [
                {
                    "handle": {
                        "transport": "acp",
                        "agent": "antigravity",
                        "nativeId": "11111111-1111-1111-1111-111111111111"
                    }
                },
                {
                    "handle": {
                        "transport": "acp",
                        "agent": "antigravity",
                        "nativeId": "38176a77-9a7e-4df5-985d-164df5c4d9df"
                    }
                }
            ]
        });
        let codex_rec = serde_json::json!({
            "sessionId": "99999999-9999-9999-9999-999999999999",
            "provider": "codex",
            "conversationName": "ignore me",
            "providerHandleChain": [
                { "handle": { "nativeId": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa" } }
            ]
        });
        conn.execute(
            "INSERT INTO agent_session_records VALUES (?1, ?2)",
            ["2c9c00fe-9a84-46b4-917d-d6ae094f6806", &rec.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO agent_session_records VALUES (?1, ?2)",
            [
                "99999999-9999-9999-9999-999999999999",
                &codex_rec.to_string(),
            ],
        )
        .unwrap();
        db
    }

    #[test]
    fn maps_all_antigravity_handles_and_ignores_other_providers() {
        let dir = std::env::temp_dir().join(format!("ash-orca-map-{}", std::process::id()));
        create_sample_db(&dir);

        let map = read_antigravity_map(&dir.join(DOMAIN_DB)).unwrap();
        let latest = map.get("38176a77-9a7e-4df5-985d-164df5c4d9df").unwrap();
        assert_eq!(
            latest.orca_session_id,
            "2c9c00fe-9a84-46b4-917d-d6ae094f6806"
        );
        assert_eq!(
            latest.conversation_name.as_deref(),
            Some("兼容 nb -f/u 使用组长 Token 打包")
        );
        assert_eq!(
            latest.provider_title.as_deref(),
            Some("Compatibilities For Token Packaging")
        );
        assert!(map.contains_key("11111111-1111-1111-1111-111111111111"));
        assert!(!map.contains_key("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"));
        assert_eq!(
            address(&latest.orca_session_id),
            "orca_session_id:2c9c00fe-9a84-46b4-917d-d6ae094f6806"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn detects_orca_root_only_for_agy_sessions_paths() {
        let orca_transcript = Path::new(
            "/tmp/orca/agy-sessions/cd5ee590e5e212041b07559d640fc4f2/brain/33806578-ec3b-445e-8de8-2d4bd1bff424/.system_generated/logs/transcript_full.jsonl",
        );
        assert_eq!(
            orca_dir_from_transcript(orca_transcript),
            Some(PathBuf::from("/tmp/orca"))
        );

        let desktop_transcript = Path::new(
            "/tmp/.gemini/antigravity/brain/33806578-ec3b-445e-8de8-2d4bd1bff424/.system_generated/logs/transcript_full.jsonl",
        );
        assert_eq!(orca_dir_from_transcript(desktop_transcript), None);
    }
}
