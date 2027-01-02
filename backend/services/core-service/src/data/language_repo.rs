//! The `language` repository (language_repo.go).

use sea_orm::{DatabaseConnection, EntityTrait};

use crate::state::{db_status, not_found_status, StatusResult};
use store::entities::sys_languages;

pub async fn languages_by_id(
    db: &DatabaseConnection,
    id: i64,
) -> StatusResult<sys_languages::Model> {
    sys_languages::Entity::find_by_id(id)
        .one(db)
        .await
        .map_err(db_status)?
        .ok_or_else(|| not_found_status("languages"))
}

pub async fn insert_languages(
    db: &DatabaseConnection,
    a: sys_languages::ActiveModel,
) -> StatusResult<sys_languages::Model> {
    use sea_orm::ActiveModelTrait as _;
    a.insert(db).await.map_err(db_status)
}

pub async fn update_languages(
    db: &DatabaseConnection,
    a: sys_languages::ActiveModel,
) -> StatusResult<sys_languages::Model> {
    use sea_orm::ActiveModelTrait as _;
    a.update(db).await.map_err(db_status)
}

pub async fn delete_languages(db: &DatabaseConnection, id: i64) -> StatusResult<()> {
    sys_languages::Entity::delete_by_id(id)
        .exec(db)
        .await
        .map_err(db_status)?;
    Ok(())
}

// ── the language-code → column-value helper ──────────────────────────

pub(crate) fn language_of(code: &Option<String>) -> &str {
    code.as_deref().unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{sql_log, state_bare, Script};

    fn lang(id: i64) -> sys_languages::Model {
        sys_languages::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            sort_order: None,
            is_enabled: Some(true),
            language_code: Some("zh-CN".into()),
            language_name: Some("简体中文".into()),
            native_name: None,
            is_default: Some(false),
        }
    }

    #[test]
    fn language_of_unwraps_the_code_or_the_empty_string() {
        assert_eq!(language_of(&Some("en".to_string())), "en");
        assert_eq!(language_of(&None), "");
        assert_eq!(language_of(&Some(String::new())), "");
    }

    #[tokio::test]
    async fn languages_by_id_hits_misses_and_fails() {
        let state = Script::new().q([lang(3)]).state();
        let got = languages_by_id(&state.db, 3).await.unwrap();
        assert_eq!(got.id, 3);
        assert_eq!(got.language_code.as_deref(), Some("zh-CN"));

        let state = Script::new().none().state();
        let err = languages_by_id(&state.db, 9).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "languages not found")
        );
        let err = languages_by_id(&state_bare().db, 1).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn insert_and_update_ride_the_returning_queue() {
        let state = Script::new().q([lang(4)]).state();
        let got = insert_languages(
            &state.db,
            sys_languages::ActiveModel {
                language_code: sea_orm::Set(Some("en".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(got.id, 4);
        assert!(sql_log(&state.db)[0].starts_with("INSERT INTO \"sys_languages\""));
        let err = insert_languages(&state_bare().db, Default::default())
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);

        let mut ret = lang(5);
        ret.language_name = Some("English".into());
        let state = Script::new().q([ret]).state();
        let mut a: sys_languages::ActiveModel = lang(5).into();
        a.language_name = sea_orm::Set(Some("English".into()));
        let got = update_languages(&state.db, a).await.unwrap();
        assert_eq!(got.language_name.as_deref(), Some("English"));
        assert!(sql_log(&state.db)[0].starts_with("UPDATE \"sys_languages\""));
    }

    #[tokio::test]
    async fn delete_languages_sweeps_one_row() {
        let state = Script::new().exec(1).state();
        delete_languages(&state.db, 1).await.unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"sys_languages\""));
        let err = delete_languages(&state_bare().db, 1).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
