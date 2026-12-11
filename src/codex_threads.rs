//! 会话（thread）与端点/模型的迁移。
//!
//! Codex 把 `model` 与 `model_provider` 记录在 `~/.codex/state_5.sqlite` 的 `threads` 表里。
//! 切换端点后，旧会话仍绑定旧 provider，续聊会报
//! `supported API model names are …`。这里提供「把选中的旧会话改成与当前 config 一致」的能力。
//!
//! 关键约束（均已实测）：
//! - 必须在 ChatGPT 关闭时写库，否则可能被客户端覆盖；
//! - 只改 `model` / `model_provider`，**不要动 `reasoning_effort`**（会被客户端改写）；
//! - 写库前先做一致性备份（SQLite backup API，能正确处理 WAL）。

use std::path::{Path, PathBuf};

/// 一条待迁移的会话
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadEntry {
    pub id: String,
    pub title: String,
    /// 所属工程名（`projects.name`；没有则退回 cwd 的末级目录）
    pub project: String,
    pub provider: String,
    pub model: String,
    pub updated: String,
}

/// `state_5.sqlite` 与 `config.toml` 同目录
pub fn db_path(config_path: &Path) -> PathBuf {
    config_path.with_file_name("state_5.sqlite")
}

/// 列出 provider 或 model 与目标配置不一致的会话（排除已归档）。
///
/// 只读；应用运行时也可以安全调用。数据库不存在或没有 `threads` 表时返回空列表。
pub fn list_mismatched(
    config_path: &Path,
    target_provider: &str,
    target_model: &str,
) -> Vec<ThreadEntry> {
    let db = db_path(config_path);
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        &db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return Vec::new();
    };

    let sql = "SELECT t.id,
                      COALESCE(NULLIF(t.title, ''), NULLIF(t.first_user_message, ''), ''),
                      COALESCE(p.name, ''),
                      COALESCE(t.cwd, ''),
                      COALESCE(t.model_provider, ''),
                      COALESCE(t.model, ''),
                      datetime(t.updated_at, 'unixepoch', 'localtime')
                 FROM threads t
                 LEFT JOIN projects p ON p.id = t.project_id
                WHERE t.archived = 0
                  AND ((t.model_provider IS NULL OR LOWER(t.model_provider) <> LOWER(?1))
                       OR COALESCE(t.model, '') <> ?2)
                ORDER BY t.updated_at DESC
                LIMIT 2000";
    let mut stmt = match conn.prepare(sql) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let rows = stmt.query_map([target_provider, target_model], |r| {
        let project: String = {
            let name: String = r.get(2)?;
            let cwd: String = r.get(3)?;
            if name.trim().is_empty() {
                cwd.rsplit(['\\', '/'])
                    .find(|s| !s.is_empty())
                    .unwrap_or("")
                    .to_string()
            } else {
                name
            }
        };
        Ok(ThreadEntry {
            id: r.get(0)?,
            title: r.get(1)?,
            project,
            provider: r.get(4)?,
            model: r.get(5)?,
            updated: r.get(6)?,
        })
    });
    match rows {
        Ok(it) => it.filter_map(Result::ok).collect(),
        Err(_) => Vec::new(),
    }
}

/// 一致性备份数据库到 `dest`（调用方负责目录与命名）。
///
/// 用 SQLite 的 backup API，而不是直接复制文件：`-wal` 里可能还有未 checkpoint 的数据。
pub fn backup_db(config_path: &Path, dest: &Path) -> Result<(), String> {
    let db = db_path(config_path);
    if !db.is_file() {
        return Err(format!("未找到会话数据库：{}", db.display()));
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建备份目录 {} 失败：{e}", parent.display()))?;
    }
    let src = rusqlite::Connection::open_with_flags(
        &db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("打开会话数据库失败：{e}"))?;
    let mut dst =
        rusqlite::Connection::open(dest).map_err(|e| format!("创建备份文件失败：{e}"))?;
    {
        let backup = rusqlite::backup::Backup::new(&src, &mut dst)
            .map_err(|e| format!("初始化备份失败：{e}"))?;
        backup
            .run_to_completion(200, std::time::Duration::from_millis(10), None)
            .map_err(|e| format!("备份会话数据库失败：{e}"))?;
    }
    Ok(())
}

/// 把指定会话改成目标 provider / model。返回受影响行数。
///
/// 必须在 ChatGPT 关闭后调用。
pub fn migrate(
    config_path: &Path,
    target_provider: &str,
    target_model: &str,
    ids: &[String],
) -> Result<usize, String> {
    if ids.is_empty() {
        return Ok(0);
    }
    let db = db_path(config_path);
    let mut conn = rusqlite::Connection::open(&db)
        .map_err(|e| format!("打开会话数据库失败：{e}"))?;
    let tx = conn
        .transaction()
        .map_err(|e| format!("开启事务失败：{e}"))?;

    let placeholders = ids
        .iter()
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(",");
    // 只动 provider 或 model 任一项与目标不一致的会话；两者都一致才跳过。
    let sql = format!(
        "UPDATE threads SET model_provider = ?1, model = ?2 \
          WHERE id IN ({placeholders}) \
            AND (LOWER(COALESCE(model_provider, '')) <> LOWER(?1) OR COALESCE(model, '') <> ?2)"
    );
    let mut params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(ids.len() + 2);
    let provider = target_provider.to_string();
    let model = target_model.to_string();
    params.push(&provider);
    params.push(&model);
    for id in ids {
        params.push(id);
    }
    let changed = tx
        .execute(&sql, params.as_slice())
        .map_err(|e| format!("更新会话失败：{e}"))?;
    tx.commit().map_err(|e| format!("提交会话迁移失败：{e}"))?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_config() -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("aicode-threads-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.toml");
        std::fs::write(&cfg, "model = \"x\"\n").unwrap();
        (dir, cfg)
    }

    fn seed(cfg: &Path) {
        let db = db_path(cfg);
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                title TEXT,
                first_user_message TEXT,
                model TEXT,
                model_provider TEXT,
                reasoning_effort TEXT,
                archived INTEGER DEFAULT 0,
                updated_at INTEGER,
                project_id TEXT,
                cwd TEXT
            );
            CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT);
            INSERT INTO projects (id, name) VALUES ('p1', '演示工程');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO threads (id,title,model,model_provider,archived,updated_at,project_id,cwd)
             VALUES ('a','会话A','gpt-6.2-sol','acc',0,100,'p1','C:\\work\\demo')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO threads (id,title,model,model_provider,archived,updated_at)
             VALUES ('b','会话B','deepseek-flash','deepseek',0,200)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO threads (id,title,model,model_provider,archived,updated_at)
             VALUES ('c','已归档','gpt-6.2-sol','acc',1,300)",
            [],
        )
        .unwrap();
    }

    #[test]
    fn lists_only_mismatched_and_unarchived() {
        let (dir, cfg) = temp_config();
        seed(&cfg);
        let list = list_mismatched(&cfg, "deepseek", "deepseek-v4-pro");
        assert_eq!(list.len(), 2, "应列出 provider 或 model 不一致的未归档会话");
        assert_eq!(list[0].id, "b", "最近的同 provider/不同 model 会先列出");
        assert_eq!(list[0].provider, "deepseek");
        assert_eq!(list[1].id, "a");
        assert_eq!(list[1].provider, "acc");
        assert_eq!(list[1].project, "演示工程", "应带上所属工程名");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrate_updates_selected_rows_only() {
        let (dir, cfg) = temp_config();
        seed(&cfg);
        let n = migrate(&cfg, "deepseek", "deepseek-flash", &["a".to_string()]).unwrap();
        assert_eq!(n, 1);

        let conn = rusqlite::Connection::open(db_path(&cfg)).unwrap();
        let (prov, model): (String, String) = conn
            .query_row(
                "SELECT model_provider, model FROM threads WHERE id='a'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(prov, "deepseek");
        assert_eq!(model, "deepseek-flash");

        // 未选中的保持原样
        let other: String = conn
            .query_row("SELECT model_provider FROM threads WHERE id='c'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(other, "acc");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_produces_readable_copy() {
        let (dir, cfg) = temp_config();
        seed(&cfg);
        let dest = dir.join("bak").join("state_5.sqlite.bak");
        backup_db(&cfg, &dest).unwrap();

        let conn = rusqlite::Connection::open(&dest).unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM threads", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 3, "备份应包含全部会话");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn skips_only_fully_aligned_threads() {
        let (dir, cfg) = temp_config();
        seed(&cfg);
        // b 已经完整匹配目标 deepseek / deepseek-flash，不应被改动
        let n = migrate(&cfg, "deepseek", "deepseek-flash", &["b".to_string()]).unwrap();
        assert_eq!(n, 0, "provider 和 model 都一致时不应被更新");
        let conn = rusqlite::Connection::open(db_path(&cfg)).unwrap();
        let model: String = conn
            .query_row("SELECT model FROM threads WHERE id='b'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(model, "deepseek-flash");

        // provider 相同但 model 不同，也必须迁移到 config 的目标 model
        let n = migrate(&cfg, "deepseek", "deepseek-v4-pro", &["b".to_string()]).unwrap();
        assert_eq!(n, 1);
        let model: String = conn
            .query_row("SELECT model FROM threads WHERE id='b'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(model, "deepseek-v4-pro");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_selection_is_noop() {
        let (dir, cfg) = temp_config();
        seed(&cfg);
        assert_eq!(migrate(&cfg, "deepseek", "deepseek-flash", &[]).unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
