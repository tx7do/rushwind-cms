//! The `category` repository (category_repo.go).

use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait};

use crate::state::StatusResult;
use store::entities::categories;

pub async fn category_by_id(db: &DatabaseConnection, id: i64) -> StatusResult<categories::Model> {
    categories::Entity::find_by_id(id)
        .one(db)
        .await
        .map_err(crate::db_status)?
        .ok_or_else(|| crate::not_found_status("category"))
}

pub async fn insert_category(
    db: &DatabaseConnection,
    a: categories::ActiveModel,
) -> StatusResult<categories::Model> {
    a.insert(db).await.map_err(crate::db_status)
}

pub async fn update_category(
    db: &DatabaseConnection,
    a: categories::ActiveModel,
) -> StatusResult<categories::Model> {
    a.update(db).await.map_err(crate::db_status)
}

pub async fn delete_category(db: &DatabaseConnection, id: i64) -> StatusResult<()> {
    categories::Entity::delete_by_id(id)
        .exec(db)
        .await
        .map_err(crate::db_status)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{category, db_err, sql_log, Script};
    use sea_orm::Set;

    #[tokio::test]
    async fn category_by_id_resolves_hit_miss_and_failure() {
        let got = category_by_id(&Script::new().q([category(4)]).state().db, 4)
            .await
            .unwrap();
        assert_eq!(got.code.as_deref(), Some("cat-4"));
        let err = category_by_id(&Script::new().none().state().db, 4)
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "category not found")
        );
        let err = category_by_id(&Script::new().q_err(db_err()).state().db, 4)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn the_crud_faces_write_the_categories_table() {
        let state = Script::new()
            .q([category(8)])
            .q([category(8)])
            .exec(1)
            .state();
        insert_category(
            &state.db,
            categories::ActiveModel {
                code: Set(Some("cat-8".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut a: categories::ActiveModel = category(8).into();
        a.status = Set(Some("CATEGORY_STATUS_HIDDEN".into()));
        update_category(&state.db, a).await.unwrap();
        delete_category(&state.db, 8).await.unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 3);
        assert!(
            log[0].starts_with("INSERT INTO \"categories\""),
            "{}",
            log[0]
        );
        assert!(log[1].starts_with("UPDATE \"categories\""), "{}", log[1]);
        assert!(
            log[2].starts_with("DELETE FROM \"categories\""),
            "{}",
            log[2]
        );
        // A failing write surfaces as Internal.
        let err = insert_category(&Script::new().state().db, Default::default())
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
