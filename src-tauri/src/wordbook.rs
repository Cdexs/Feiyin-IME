#[path = "../../src/wordbook/mod.rs"]
mod wordbook_core;

use serde::Serialize;
use std::time::Duration;
use tauri::Emitter;
use wordbook_core::WordbookCache;

use crate::asr_shared::remote::RemotePairing;
use crate::asr_shared::ws_rpc;
use crate::config::AppConfig;

const WORDBOOK_SYNC_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize)]
pub struct WordbookEntry {
    pub id: i64,
    pub word: String,
    pub source: String,
    pub created_at: String,
    pub hit_count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct WordbookStats {
    pub total: usize,
    pub system_count: usize,
    pub user_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct WordbookSyncStatus {
    pub synced: bool,
    pub feiyin_mode: bool,
    pub user_id: String,
    pub error: Option<String>,
}

fn is_feiyin_server_mode() -> bool {
    let model = AppConfig::load()
        .map(|c| c.audio.asr_model)
        .unwrap_or_else(|_| "feiyin_server".to_string());
    !model.trim().eq_ignore_ascii_case("fun_asr_realtime")
}

pub fn sync_wordbook_with_pairing(p: &RemotePairing) -> Result<WordbookSyncStatus, String> {
    if !p.is_paired() {
        return Ok(WordbookSyncStatus {
            synced: false,
            feiyin_mode: true,
            user_id: p.user_id.clone(),
            error: Some("not_paired".to_string()),
        });
    }
    let res = ws_rpc::run_wordbook_sync(
        p,
        WORDBOOK_SYNC_TIMEOUT,
        || wordbook_core::db::load_user_words().map_err(|e| e.to_string()),
        |uid| wordbook_core::db::load_sync_baseline(uid).map_err(|e| e.to_string()),
        wordbook_core::db::compute_user_words_3way_merge,
        |uid, user_words, system_words, entries| {
            let snaps: Vec<wordbook_core::db::RemoteSyncEntrySnapshot> = entries
                .iter()
                .map(|e| wordbook_core::db::RemoteSyncEntrySnapshot {
                    word: e.word.clone(),
                    source: e.source.clone(),
                    hit_count: e.hit_count,
                    created_at: e.created_at.clone(),
                    last_used_at: e.last_used_at.clone(),
                })
                .collect();
            wordbook_core::db::apply_remote_wordbook_sync(uid, user_words, system_words, &snaps)
                .map_err(|e| e.to_string())
        },
    );
    match res {
        Ok(_) => Ok(WordbookSyncStatus {
            synced: true,
            feiyin_mode: true,
            user_id: p.user_id.clone(),
            error: None,
        }),
        Err(e) => Err(e.ui_code()),
    }
}

fn try_sync_wordbook_and_emit(app: &tauri::AppHandle) -> WordbookSyncStatus {
    if !is_feiyin_server_mode() {
        let st = WordbookSyncStatus {
            synced: false,
            feiyin_mode: false,
            user_id: String::new(),
            error: None,
        };
        let _ = app.emit("wordbook-sync-state", &st);
        return st;
    }
    let p = RemotePairing::load_for_use();
    let st = match sync_wordbook_with_pairing(&p) {
        Ok(s) => s,
        Err(err) => WordbookSyncStatus {
            synced: false,
            feiyin_mode: true,
            user_id: p.user_id,
            error: Some(err),
        },
    };
    let _ = app.emit("wordbook-sync-state", &st);
    st
}

#[tauri::command]
pub async fn get_wordbook_entries(app: tauri::AppHandle) -> Result<Vec<WordbookEntry>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let _ = try_sync_wordbook_and_emit(&app);
        let entries = wordbook_core::db::load_word_entries_with_stats()
            .map_err(|err| format!("读取词库条目失败：{}", err))?;
        Ok(entries
            .into_iter()
            .map(|entry| WordbookEntry {
                id: entry.id,
                word: entry.word,
                source: entry.source,
                created_at: entry.created_at,
                hit_count: entry.hit_count,
            })
            .collect())
    })
    .await
    .map_err(|err| format!("读取词库失败：{}", err))?
}

#[tauri::command]
pub async fn sync_wordbook(app: tauri::AppHandle) -> Result<WordbookSyncStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let st = try_sync_wordbook_and_emit(&app);
        if let Some(err) = st.error.as_ref() {
            return Err(err.clone());
        }
        Ok(st)
    })
    .await
    .map_err(|err| format!("同步词库失败：{}", err))?
}

#[tauri::command]
pub fn get_wordbook_stats() -> Result<WordbookStats, String> {
    let stats = WordbookCache::load_from_db()
        .map_err(|err| format!("读取词库统计失败：{}", err))?
        .get_stats();

    Ok(WordbookStats {
        total: stats.total,
        system_count: stats.system_count,
        user_count: stats.user_count,
    })
}

#[tauri::command]
pub async fn add_wordbook_entry(app: tauri::AppHandle, word: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let word = word.trim();
        validate_word(word)?;

        let mut cache =
            WordbookCache::load_from_db().map_err(|err| format!("打开词库失败：{}", err))?;
        let inserted = cache
            .add_entry(word, "user")
            .map_err(|err| format!("添加词库条目失败：{}", err))?;

        if !inserted {
            return Err("词库条目已存在，请勿重复添加。".to_string());
        }

        let _ = try_sync_wordbook_and_emit(&app);
        Ok(())
    })
    .await
    .map_err(|err| format!("添加词库条目失败：{}", err))?
}

#[tauri::command]
pub async fn delete_wordbook_entry_by_id(app: tauri::AppHandle, id: i64) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let removed = wordbook_core::db::delete_entry_by_id(id)
            .map_err(|err| format!("删除词库条目失败：{}", err))?;
        if !removed {
            return Err("词库条目不存在或已被删除。".to_string());
        }
        let _ = try_sync_wordbook_and_emit(&app);
        Ok(())
    })
    .await
    .map_err(|err| format!("删除词库条目失败：{}", err))?
}

fn validate_word(word: &str) -> Result<(), String> {
    if word.is_empty() {
        return Err("词条不能为空。".to_string());
    }
    Ok(())
}
