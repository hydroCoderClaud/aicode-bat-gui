//! 会话（thread）与端点/模型的迁移。
//!
//! Codex 把 `model` 与 `model_provider` 记录在 `~/.codex/state_5.sqlite` 的 `threads` 表里。
//! 切换端点后，旧会话仍绑定旧 provider，续聊会报
//! `supported API model names are …`。这里提供「把选中的旧会话改成与当前 config 一致」的能力。
//!
//! 关键约束（均已实测）：
//! - 必须在 ChatGPT 关闭时写库，否则可能被客户端覆盖；
//! - 迁移时同步写入 `model` / `model_provider` / `reasoning_effort`，让会话与目标端点使用同一档位；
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

const SESSION_ROWS: &str = "
    WITH sessions AS (
        SELECT t.id, COALESCE(NULLIF(t.name, ''), NULLIF(t.title, ''), NULLIF(t.first_user_message, ''), '') AS title,
               COALESCE(NULLIF(TRIM(p.name), ''), project_folder(t.cwd)) AS project,
               COALESCE(t.model_provider, '') AS provider, COALESCE(t.model, '') AS model,
               COALESCE(datetime(t.updated_at, 'unixepoch', 'localtime'), '') AS updated,
               t.updated_at AS timestamp
          FROM threads t LEFT JOIN projects p ON p.id = t.project_id
         WHERE t.archived = 0
    )";
const SESSION_FILTER: &str = "WHERE (?1 = '' OR provider = ?1 COLLATE NOCASE)
    AND (?2 = '' OR project = ?2)
    AND (?3 = '' OR instr(title, ?3) > 0 OR instr(id, ?3) > 0)";
pub const PAGE_SIZE: usize = 10;

fn read_db(path: &Path) -> rusqlite::Result<rusqlite::Connection> {
    let conn =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.create_scalar_function(
        "project_folder",
        1,
        rusqlite::functions::FunctionFlags::SQLITE_UTF8
            | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let cwd: Option<String> = ctx.get(0)?;
            Ok(cwd
                .as_deref()
                .unwrap_or("")
                .rsplit(['\\', '/'])
                .find(|part| !part.is_empty())
                .unwrap_or("")
                .to_string())
        },
    )?;
    Ok(conn)
}

fn session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ThreadEntry> {
    Ok(ThreadEntry {
        id: row.get(0)?,
        title: row.get(1)?,
        project: row.get(2)?,
        provider: row.get(3)?,
        model: row.get(4)?,
        updated: row.get(5)?,
    })
}

#[derive(Default)]
pub struct SessionOptions {
    pub total: usize,
    pub providers: Vec<String>,
    pub projects: Vec<String>,
}

pub fn session_options(config: &Path) -> Result<SessionOptions, String> {
    let db = db_path(config);
    if !db.is_file() {
        return Ok(SessionOptions::default());
    }
    let read = || -> rusqlite::Result<SessionOptions> {
        let conn = read_db(&db)?;
        let distinct = |field: &str| -> rusqlite::Result<Vec<String>> {
            let mut query = conn.prepare(&format!(
                "{SESSION_ROWS} SELECT DISTINCT {field} FROM sessions WHERE {field} <> '' ORDER BY {field}"
            ))?;
            let result = query.query_map([], |row| row.get(0))?.collect();
            result
        };
        Ok(SessionOptions {
            total: conn.query_row(
                "SELECT COUNT(*) FROM threads WHERE archived = 0",
                [],
                |row| row.get(0),
            )?,
            providers: distinct("provider COLLATE NOCASE")?,
            projects: distinct("project")?,
        })
    };
    read().map_err(|error| format!("读取会话筛选选项失败：{error}"))
}

#[derive(Clone, Default)]
pub struct SessionPage {
    pub rows: Vec<ThreadEntry>,
    pub matched: usize,
    pub index: usize,
}

pub fn session_page(
    config: &Path,
    provider: &str,
    project: &str,
    query: &str,
    index: usize,
) -> Result<SessionPage, String> {
    let db = db_path(config);
    if !db.is_file() {
        return Ok(SessionPage::default());
    }
    let read = || -> rusqlite::Result<SessionPage> {
        let mut conn = read_db(&db)?;
        let tx = conn.transaction()?;
        let matched: usize = tx.query_row(
            &format!("{SESSION_ROWS} SELECT COUNT(*) FROM sessions {SESSION_FILTER}"),
            [provider, project, query.trim()],
            |row| row.get(0),
        )?;
        let index = index.min(matched.div_ceil(PAGE_SIZE).saturating_sub(1));
        let mut stmt = tx.prepare(&format!(
            "{SESSION_ROWS} SELECT id, title, project, provider, model, updated FROM sessions
             {SESSION_FILTER} ORDER BY timestamp DESC, id LIMIT ?4 OFFSET ?5"
        ))?;
        let rows = stmt
            .query_map(
                rusqlite::params![
                    provider,
                    project,
                    query.trim(),
                    PAGE_SIZE,
                    index * PAGE_SIZE
                ],
                session_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(SessionPage {
            rows,
            matched,
            index,
        })
    };
    read().map_err(|error| format!("读取会话列表失败：{error}"))
}

/// 返回仍未归档且匹配筛选条件的已选 ID，确认框也用于计算隐藏选择数。
pub fn matching_selection(
    config: &Path,
    ids: &std::collections::HashSet<String>,
    provider: &str,
    project: &str,
    query: &str,
) -> Result<std::collections::HashSet<String>, String> {
    if ids.is_empty() || !db_path(config).is_file() {
        return Ok(Default::default());
    }
    let read = || -> rusqlite::Result<_> {
        let conn = read_db(&db_path(config))?;
        let mut stmt = conn.prepare(&format!(
            "{SESSION_ROWS} SELECT id FROM sessions {SESSION_FILTER} AND id IN (SELECT value FROM json_each(?4))"
        ))?;
        let ids = serde_json::to_string(ids).expect("会话 ID 可表示为 JSON 字符串");
        let result = stmt
            .query_map([provider, project, query.trim(), &ids], |row| row.get(0))?
            .collect();
        result
    };
    read().map_err(|error| format!("校验选中会话失败：{error}"))
}

#[cfg(test)]
fn list_not_on_target(config_path: &Path, target_provider: &str) -> Vec<ThreadEntry> {
    let conn = read_db(&db_path(config_path)).unwrap();
    let mut stmt = conn
        .prepare(&format!(
            "{SESSION_ROWS} SELECT id, title, project, provider, model, updated FROM sessions
         WHERE provider <> ?1 COLLATE NOCASE ORDER BY timestamp DESC, id"
        ))
        .unwrap();
    stmt.query_map([target_provider], session_row)
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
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
    let mut dst = rusqlite::Connection::open(dest).map_err(|e| format!("创建备份文件失败：{e}"))?;
    {
        let backup = rusqlite::backup::Backup::new(&src, &mut dst)
            .map_err(|e| format!("初始化备份失败：{e}"))?;
        backup
            .run_to_completion(200, std::time::Duration::from_millis(10), None)
            .map_err(|e| format!("备份会话数据库失败：{e}"))?;
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ModelFields {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct SessionChange {
    pub id: String,
    pub before: ModelFields,
    pub after: ModelFields,
}

const READ_MODEL: &str =
    "SELECT model_provider, model, reasoning_effort FROM threads WHERE id = ?1 AND archived = 0";

fn session_model(
    stmt: &mut rusqlite::Statement<'_>,
    id: &str,
) -> rusqlite::Result<Option<ModelFields>> {
    use rusqlite::OptionalExtension;
    stmt.query_row([id], |row| {
        Ok(ModelFields {
            provider: row.get(0)?,
            model: row.get(1)?,
            effort: row.get(2)?,
        })
    })
    .optional()
}

pub(crate) fn plan_migration(
    config: &Path,
    ids: &[String],
    target: &ModelFields,
) -> Result<Vec<SessionChange>, String> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let read = || -> rusqlite::Result<_> {
        let conn = read_db(&db_path(config))?;
        let mut stmt = conn.prepare(READ_MODEL)?;
        let mut changes = Vec::new();
        for id in ids {
            let Some(before) = session_model(&mut stmt, id)? else {
                continue;
            };
            let mut after = target.clone();
            if after.effort.is_none() {
                after.effort.clone_from(&before.effort);
            }
            if before != after {
                changes.push(SessionChange {
                    id: id.clone(),
                    before,
                    after,
                });
            }
        }
        Ok(changes)
    };
    read().map_err(|error| format!("读取待迁移会话失败：{error}"))
}

pub(crate) fn plan_undo(
    config: &Path,
    changes: &[SessionChange],
) -> Result<Vec<SessionChange>, String> {
    if changes.is_empty() {
        return Ok(Vec::new());
    }
    let read = || -> rusqlite::Result<_> {
        let conn = read_db(&db_path(config))?;
        let mut stmt = conn.prepare(READ_MODEL)?;
        let mut undo = Vec::new();
        for change in changes {
            if session_model(&mut stmt, &change.id)?.as_ref() == Some(&change.after) {
                undo.push(SessionChange {
                    id: change.id.clone(),
                    before: change.after.clone(),
                    after: change.before.clone(),
                });
            }
        }
        Ok(undo)
    };
    read().map_err(|error| format!("读取待撤销会话失败：{error}"))
}

/// 事务内比较原值，防止覆盖切换之后已被修改的会话。恢复时允许某条记录未应用过。
pub(crate) fn apply_changes(
    config: &Path,
    changes: &[SessionChange],
    rollback: bool,
) -> Result<usize, String> {
    if changes.is_empty() {
        return Ok(0);
    }
    let update = || -> Result<usize, String> {
        let mut conn = rusqlite::Connection::open_with_flags(
            db_path(config),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )
        .map_err(|error| error.to_string())?;
        conn.pragma_update(None, "foreign_keys", true)
            .map_err(|error| error.to_string())?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| error.to_string())?;
        let changed = {
            let mut read = tx.prepare(READ_MODEL).map_err(|error| error.to_string())?;
            let mut write = tx.prepare(
                "UPDATE threads SET model_provider = ?2, model = ?3, reasoning_effort = ?4 WHERE id = ?1",
            ).map_err(|error| error.to_string())?;
            let mut changed = 0;
            for change in changes {
                let (before, after) = if rollback {
                    (&change.after, &change.before)
                } else {
                    (&change.before, &change.after)
                };
                let current =
                    session_model(&mut read, &change.id).map_err(|error| error.to_string())?;
                if rollback && current.as_ref() == Some(after) {
                    continue;
                }
                if current.as_ref() != Some(before) {
                    return Err(format!("会话 {} 的模型设置已变化", change.id));
                }
                changed += write
                    .execute(rusqlite::params![
                        change.id,
                        after.provider,
                        after.model,
                        after.effort
                    ])
                    .map_err(|error| error.to_string())?;
            }
            changed
        };
        tx.commit()
            .map_err(|error| format!("提交会话迁移失败：{error}"))?;
        Ok(changed)
    };
    update().map_err(|error| format!("更新会话失败：{error}"))
}

#[cfg(test)]
pub fn migrate(
    config: &Path,
    provider: &str,
    model: &str,
    ids: &[String],
) -> Result<usize, String> {
    let changes = plan_migration(
        config,
        ids,
        &ModelFields {
            provider: Some(provider.to_string()),
            model: Some(model.to_string()),
            effort: None,
        },
    )?;
    apply_changes(config, &changes, false)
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
                name TEXT,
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
    fn filters_and_paginates_all_unarchived_sessions_before_limit() {
        let (dir, config) = temp_config();
        seed(&config);
        let conn = rusqlite::Connection::open(db_path(&config)).unwrap();
        conn.execute_batch(
            "WITH RECURSIVE numbers(i) AS (VALUES(1) UNION ALL SELECT i + 1 FROM numbers WHERE i < 5100)
             INSERT INTO threads (id, title, first_user_message, model_provider, archived, updated_at, cwd)
             SELECT 'bulk-' || i, 'newer', '', 'ACC', 0, 1000 + i, 'C:/work/current/' FROM numbers;
             INSERT INTO threads (id, title, first_user_message, model_provider, archived, updated_at, cwd)
             VALUES ('older', '', 'find old project', 'custom', 0, 1, 'D:/work/ancient/');",
        ).unwrap();
        let options = session_options(&config).unwrap();
        assert_eq!(options.total, 5103);
        assert!(options.projects.contains(&"ancient".into()));
        let older = session_page(&config, "CUSTOM", "ancient", "old project", 0).unwrap();
        assert_eq!(older.matched, 1);
        assert_eq!(older.rows[0].id, "older");
        assert_eq!(
            session_page(&config, "ACC", "ancient", "", 0)
                .unwrap()
                .matched,
            0
        );
        let page = session_page(&config, "acc", "current", "", 600).unwrap();
        assert_eq!((page.matched, page.index, page.rows.len()), (5100, 509, 10));
        let ids = ["older".to_string(), "a".into(), "c".into()]
            .into_iter()
            .collect();
        let filtered = matching_selection(&config, &ids, "custom", "ancient", "").unwrap();
        assert_eq!(filtered, ["older".to_string()].into_iter().collect());
        let current = matching_selection(&config, &ids, "", "", "").unwrap();
        assert_eq!(current.len(), 2);
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prefers_saved_name_then_falls_back_to_title_and_message() {
        let (dir, config) = temp_config();
        seed(&config);
        let conn = rusqlite::Connection::open(db_path(&config)).unwrap();
        conn.execute(
            "UPDATE threads SET name='短标题' WHERE id='a'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE threads SET title='', first_user_message='首条消息' WHERE id='b'",
            [],
        )
        .unwrap();
        drop(conn);

        let named = session_page(&config, "", "", "短标题", 0).unwrap();
        assert_eq!(named.rows[0].title, "短标题");
        let fallback = session_page(&config, "", "", "首条消息", 0).unwrap();
        assert_eq!(fallback.rows[0].title, "首条消息");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reversible_migration_sets_effort_even_when_model_matches() {
        let (dir, config) = temp_config();
        seed(&config);
        let target = ModelFields {
            provider: Some("deepseek".to_string()),
            model: Some("deepseek-flash".to_string()),
            effort: Some("low".to_string()),
        };
        let changes = plan_migration(&config, &["b".into(), "c".into()], &target).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].id, "b");
        assert_eq!(changes[0].before.effort, None);
        assert_eq!(apply_changes(&config, &changes, false).unwrap(), 1);
        assert_eq!(
            plan_migration(&config, &["b".into()], &target)
                .unwrap()
                .len(),
            0
        );
        let undo = plan_undo(&config, &changes).unwrap();
        assert_eq!(apply_changes(&config, &undo, false).unwrap(), 1);
        let conn = rusqlite::Connection::open(db_path(&config)).unwrap();
        let mut stmt = conn.prepare(READ_MODEL).unwrap();
        assert!(session_model(&mut stmt, "b")
            .unwrap()
            .unwrap()
            .effort
            .is_none());
        assert_eq!(
            session_model(&mut stmt, "a")
                .unwrap()
                .unwrap()
                .provider
                .as_deref(),
            Some("acc")
        );
        drop(stmt);
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lists_only_threads_not_on_target() {
        let (dir, cfg) = temp_config();
        seed(&cfg);
        // 目标是 acc：只剩 b（deepseek）需要迁移，a 已在 acc 上
        let list = list_not_on_target(&cfg, "acc");
        assert_eq!(list.len(), 1, "已在目标端点上的会话不应列出");
        assert_eq!(list[0].id, "b");
        assert_eq!(list[0].provider, "deepseek");

        // 目标是 deepseek：只剩 a
        let list = list_not_on_target(&cfg, "deepseek");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "a");
        assert_eq!(list[0].project, "演示工程", "应带上所属工程名");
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
