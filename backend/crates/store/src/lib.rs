//! The shared data layer of the two CMS deployments: the generated
//! entity tree, the paging/filter select assembly, the bootstrap
//! migration (golden DDL + demo data), and shared query helpers.
//!
//! The entity modules are GENERATED from the golden DDL
//! (`backend/sql/schema.sql`) by `scripts/gen-entities.py` — regenerate
//! on schema re-dump, never hand-edit.

pub mod auth;
pub mod bootstrap;
pub mod crypto;
pub mod entities;
pub mod paging;

use sea_orm::DatabaseConnection;

/// The golden DDL, embedded.
pub const SCHEMA_SQL: &str = include_str!("../../../sql/schema.sql");
/// The system-default seed (empty-DB bootstrap), embedded.
pub const SEED_SQL: &str = include_str!("../../../sql/seed.sql");
/// The demo seed data, embedded.
pub const DEMO_DATA_SQL: &str = include_str!("../../../sql/demo-data.sql");
/// The menu seed (the admin-react route tree), embedded.
pub const MENUS_SEED_SQL: &str = include_str!("../../../sql/menus-seed.sql");

// The DB failure mappings and the entity-time helpers live in the
// framework bridge crate; re-exported so the repositories' and
// services' paths stay put.
pub use rushwind_storage_seaorm_support::time::now;
pub use rushwind_storage_seaorm_support::{db_err, internal_error_msg as db_err_internal};

/// The tables exist check — the bootstrap gate (fresh databases get the
/// golden DDL + demo seed; existing ones are left alone).
pub async fn tables_present(db: &DatabaseConnection) -> Result<bool, sea_orm::DbErr> {
    use sea_orm::ConnectionTrait as _;
    let row = db
        .query_one_raw(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            r#"SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
               WHERE n.nspname='public' AND c.relname='sys_users' LIMIT 1"#
                .to_string(),
        ))
        .await?;
    Ok(row.is_some())
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult, Value};
    use std::collections::BTreeMap;

    fn db_err() -> sea_orm::DbErr {
        sea_orm::DbErr::Custom("boom".into())
    }

    #[tokio::test]
    async fn tables_present_reads_the_catalog_probe() {
        // A probe row: present. No row: absent (the fresh-database gate).
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[BTreeMap::from([(
                "?column?".to_string(),
                Value::SmallInt(Some(1)),
            )])]])
            .into_connection();
        assert!(tables_present(&db).await.unwrap());

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<String, Value>>::new()])
            .into_connection();
        assert!(!tables_present(&db).await.unwrap());

        // A failing probe propagates.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([db_err()])
            .into_connection();
        assert!(tables_present(&db).await.is_err());
    }

    #[tokio::test]
    async fn bootstrap_leaves_a_seeded_database_alone() {
        // The tables-present probe answering a row: run() is a no-op and
        // never issues a second statement.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[BTreeMap::from([(
                "?column?".to_string(),
                Value::SmallInt(Some(1)),
            )])]])
            .into_connection();
        bootstrap::run(&db).await.unwrap();
        let log = db.clone().into_transaction_log();
        assert_eq!(log.len(), 1, "only the catalog probe runs");
    }

    #[tokio::test]
    async fn bootstrap_executes_the_whole_pipeline_on_a_fresh_database() {
        // Four scripts, every statement: the exec queue rides a repeating
        // canned success (the mock only counts down the queue).
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<String, Value>>::new()])
            .append_exec_results(std::iter::repeat_n(MockExecResult::default(), 50_000))
            .into_connection();
        bootstrap::run(&db).await.unwrap();
        let statements: Vec<String> = db
            .clone()
            .into_transaction_log()
            .iter()
            .flat_map(|t| t.statements())
            .map(|s| s.sql.to_string())
            .collect();
        // The probe, then at least one statement of each script in order.
        assert!(statements.len() > 10, "{} statements", statements.len());
        let joined = statements.join("\n");
        for marker in [
            "CREATE TABLE",
            "INSERT INTO",
            "sys_menus",
        ] {
            assert!(joined.contains(marker), "{marker} must ride the bootstrap");
        }
    }

    #[tokio::test]
    async fn bootstrap_propagates_a_failing_statement() {
        // The probe passes, the first DDL statement fails.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<BTreeMap<String, Value>>::new()])
            .append_exec_errors([db_err()])
            .into_connection();
        let err = bootstrap::run(&db).await.unwrap_err();
        assert!(err.to_string().contains("boom"), "{err}");
    }
}
