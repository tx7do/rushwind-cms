//! The in-process service-test fixtures: a scripted mock database under
//! the real [`AppState`], with no external service. The database is
//! sea-orm's `MockDatabase` in the PostgreSQL dialect — inserts and
//! updates answer through RETURNING there, so every write is a *query*
//! result carrying the written row back — and the Redis manager is the
//! lazy kind, never dialed (the live token-store faces pin themselves
//! against `RUSHWIND_TEST_REDIS_URL`).
//!
//! Results are queued in execution order: the query queue and the exec
//! queue are consumed by two independent counters, and an empty queue
//! answers `DbErr` — the error path of the next statement.

use std::collections::BTreeMap;
use std::sync::Arc;

use redis::aio::ConnectionManager;
use sea_orm::{DatabaseBackend, DatabaseConnection, MockDatabase, MockExecResult, Value};
use store::entities::{
    categories, category_translations, page_translations, pages, post_categories, post_tags,
    post_translations, posts, tag_translations, tags,
};

use crate::config::Config;
use crate::state::AppState;

/// The dev profile of the embedded yaml, with no object store.
pub fn test_config() -> Config {
    Config {
        grpc_addr: "127.0.0.1:0".into(),
        database_source: "postgres://mock".into(),
        redis_addr: "127.0.0.1:1".into(),
        redis_password: String::new(),
        jwt_key: "unit-test-signing-key".into(),
        admin_access_secs: 5400,
        admin_refresh_secs: 43200,
        app_access_secs: 900,
        app_refresh_secs: 0,
        oss: None,
    }
}

/// A Redis manager that defers dialing to the first command — a test
/// that never issues one never connects. Needs a tokio runtime (the
/// manager locates it on construction).
pub fn lazy_redis() -> ConnectionManager {
    let client = redis::Client::open("redis://127.0.0.1:1/").expect("a well-formed DSN");
    ConnectionManager::new_lazy_with_config(client, Default::default())
        .expect("the lazy manager builds without dialing")
}

/// A state over the given connection.
pub fn state_over(db: DatabaseConnection) -> Arc<AppState> {
    Arc::new(AppState::for_tests(test_config(), db, lazy_redis()))
}

/// A state over the scripted database. The closure queues the results.
pub fn state_with(build: impl FnOnce(MockDatabase) -> MockDatabase) -> Arc<AppState> {
    state_over(build(MockDatabase::new(DatabaseBackend::Postgres)).into_connection())
}

/// A state over an unscripted database: every statement fails (the
/// error path of the first write).
pub fn state_bare() -> Arc<AppState> {
    state_with(|db| db)
}

/// The query script builder — one `.q(..)` per statement, in order.
pub struct Script {
    db: MockDatabase,
}

impl Default for Script {
    fn default() -> Self {
        Self::new()
    }
}

impl Script {
    pub fn new() -> Self {
        Self {
            db: MockDatabase::new(DatabaseBackend::Postgres),
        }
    }

    /// The rows the next SELECT answers (models, join tuples, or
    /// `BTreeMap`s of column values).
    pub fn q<T: sea_orm::IntoMockRow>(mut self, batch: impl IntoIterator<Item = T>) -> Self {
        self.db = self.db.append_query_results([batch]);
        self
    }

    /// The next SELECT answers no rows (the `.one()` miss).
    pub fn none(mut self) -> Self {
        self.db = self.db.append_query_results([Vec::<BTreeMap<String, Value>>::new()]);
        self
    }

    /// The next write statement (one without RETURNING) succeeds,
    /// reporting `rows_affected`.
    pub fn exec(mut self, rows_affected: u64) -> Self {
        self.db = self.db.append_exec_results([exec_n(rows_affected)]);
        self
    }

    /// The next SELECT fails.
    pub fn q_err(mut self, e: sea_orm::DbErr) -> Self {
        self.db = self.db.append_query_errors([e]);
        self
    }

    /// The mock, for the cases the builder does not shape.
    pub fn into_mock(self) -> MockDatabase {
        self.db
    }

    pub fn state(self) -> Arc<AppState> {
        state_over(self.db.into_connection())
    }
}

/// The row `fetch_paged`'s total and `PaginatorTrait::count` read: the
/// aggregate sea-orm aliases as `num_items`.
pub fn count_row(n: i64) -> BTreeMap<String, Value> {
    BTreeMap::from([("num_items".to_string(), Value::BigInt(Some(n)))])
}

/// A generic database failure (the `DbErr` path of the next statement).
pub fn db_err() -> sea_orm::DbErr {
    sea_orm::DbErr::Custom("boom".into())
}

/// A one-row exec answer (the DELETE / plain-INSERT result).
pub fn exec_ok() -> MockExecResult {
    exec_n(1)
}

/// An exec answer reporting `rows_affected`.
pub fn exec_n(rows_affected: u64) -> MockExecResult {
    MockExecResult {
        last_insert_id: 0,
        rows_affected,
    }
}

/// The SQL statements executed so far, in order (the mock's transaction
/// log flattened). Drains the log: a second call answers only what ran
/// in between.
pub fn sql_log(db: &DatabaseConnection) -> Vec<String> {
    db.clone()
        .into_transaction_log()
        .iter()
        .flat_map(|t| t.statements())
        .map(|s| s.sql.to_string())
        .collect()
}

// ── the entity fixtures ─────────────────────────────────────────────
// (every column at its empty value but the ones a test reads back)

pub fn category(id: i64) -> categories::Model {
    categories::Model {
        id,
        created_at: None,
        updated_at: None,
        deleted_at: None,
        created_by: None,
        updated_by: None,
        deleted_by: None,
        sort_order: Some(2),
        path: None,
        tenant_id: None,
        status: Some("CATEGORY_STATUS_ACTIVE".into()),
        is_nav: Some(true),
        icon: None,
        code: Some(format!("cat-{id}")),
        thumbnail: None,
        post_count: Some(3),
        direct_post_count: Some(1),
        depth: Some(0),
        custom_fields: None,
        content_model_id: None,
        parent_id: None,
    }
}

pub fn category_translation(id: i64, category_id: i64) -> category_translations::Model {
    category_translations::Model {
        id,
        created_at: None,
        updated_at: None,
        deleted_at: None,
        created_by: None,
        updated_by: None,
        deleted_by: None,
        seo: None,
        tenant_id: None,
        category_id: Some(category_id),
        language_code: Some("zh-CN".into()),
        name: Some("新闻".into()),
        slug: Some("news".into()),
        description: None,
        cover_image: None,
        full_path: Some("/news".into()),
    }
}

pub fn page(id: i64) -> pages::Model {
    pages::Model {
        id,
        created_at: None,
        updated_at: None,
        deleted_at: None,
        created_by: None,
        updated_by: None,
        deleted_by: None,
        sort_order: Some(1),
        path: None,
        editor_type: None,
        tenant_id: None,
        status: Some("PAGE_STATUS_PUBLISHED".into()),
        r#type: None,
        slug: Some("about".into()),
        author_id: Some(7),
        author_name: Some("admin".into()),
        disallow_comment: Some(false),
        redirect_url: None,
        show_in_navigation: Some(true),
        template: None,
        is_custom_template: Some(false),
        thumbnail: None,
        custom_fields: None,
        content_model_id: None,
        depth: Some(0),
        parent_id: None,
    }
}

pub fn page_translation(id: i64, page_id: i64) -> page_translations::Model {
    page_translations::Model {
        id,
        created_at: None,
        updated_at: None,
        deleted_at: None,
        created_by: None,
        updated_by: None,
        deleted_by: None,
        seo: None,
        tenant_id: None,
        page_id: Some(page_id),
        language_code: Some("zh-CN".into()),
        title: Some("关于".into()),
        slug: Some("about".into()),
        cover_image: None,
        full_path: Some("/about".into()),
    }
}

pub fn tag(id: i64) -> tags::Model {
    tags::Model {
        id,
        created_at: None,
        updated_at: None,
        deleted_at: None,
        created_by: None,
        updated_by: None,
        deleted_by: None,
        sort_order: Some(0),
        tenant_id: None,
        status: Some("TAG_STATUS_ACTIVE".into()),
        color: Some("#ff0000".into()),
        icon: None,
        group: None,
        code: Some(format!("tag-{id}")),
        is_featured: Some(false),
        post_count: Some(0),
    }
}

pub fn tag_translation(id: i64, tag_id: i64) -> tag_translations::Model {
    tag_translations::Model {
        id,
        created_at: None,
        updated_at: None,
        deleted_at: None,
        created_by: None,
        updated_by: None,
        deleted_by: None,
        seo: None,
        tenant_id: None,
        tag_id: Some(tag_id),
        language_code: Some("zh-CN".into()),
        name: Some("标签".into()),
        slug: Some("tag".into()),
        description: None,
        cover_image: None,
        full_path: Some("/tag".into()),
    }
}

pub fn post(id: i64) -> posts::Model {
    posts::Model {
        id,
        created_at: None,
        updated_at: None,
        deleted_at: None,
        created_by: None,
        updated_by: None,
        deleted_by: None,
        sort_order: None,
        editor_type: Some("MARKDOWN".into()),
        tenant_id: None,
        status: Some("POST_STATUS_PUBLISHED".into()),
        code: Some(format!("post-{id}")),
        disallow_comment: Some(false),
        in_progress: Some(false),
        auto_summary: Some(false),
        is_featured: Some(true),
        author_id: Some(7),
        author_name: Some("admin".into()),
        thumbnail: None,
        password_hash: None,
        custom_fields: None,
        publish_time: None,
    }
}

pub fn post_translation(id: i64, post_id: i64) -> post_translations::Model {
    post_translations::Model {
        id,
        created_at: None,
        updated_at: None,
        deleted_at: None,
        created_by: None,
        updated_by: None,
        deleted_by: None,
        seo: None,
        tenant_id: None,
        post_id: Some(post_id),
        language_code: Some("zh-CN".into()),
        title: Some("标题".into()),
        slug: Some("title".into()),
        summary: Some("摘要".into()),
        content: Some("正文".into()),
        original_content: None,
        full_path: Some("/posts/title".into()),
        word_count: Some(2),
    }
}

pub fn post_category(id: i64, post_id: i64, category_id: i64) -> post_categories::Model {
    post_categories::Model {
        id,
        created_at: None,
        tenant_id: None,
        post_id,
        category_id,
    }
}

pub fn post_tag(id: i64, post_id: i64, tag_id: i64) -> post_tags::Model {
    post_tags::Model {
        id,
        created_at: None,
        tenant_id: None,
        post_id,
        tag_id,
    }
}
