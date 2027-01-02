//! The `page` repository (page_repo.go).

use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait};

use crate::state::StatusResult;
use store::entities::pages;

pub async fn page_by_id(db: &DatabaseConnection, id: i64) -> StatusResult<pages::Model> {
    pages::Entity::find_by_id(id)
        .one(db)
        .await
        .map_err(crate::db_status)?
        .ok_or_else(|| crate::not_found_status("page"))
}

pub async fn insert_page(
    db: &DatabaseConnection,
    a: pages::ActiveModel,
) -> StatusResult<pages::Model> {
    a.insert(db).await.map_err(crate::db_status)
}

pub async fn update_page(
    db: &DatabaseConnection,
    a: pages::ActiveModel,
) -> StatusResult<pages::Model> {
    a.update(db).await.map_err(crate::db_status)
}

pub async fn delete_page(db: &DatabaseConnection, id: i64) -> StatusResult<()> {
    pages::Entity::delete_by_id(id)
        .exec(db)
        .await
        .map_err(crate::db_status)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{db_err, page, sql_log, Script};
    use sea_orm::Set;

    #[tokio::test]
    async fn page_by_id_resolves_hit_miss_and_failure() {
        let got = page_by_id(&Script::new().q([page(4)]).state().db, 4)
            .await
            .unwrap();
        assert_eq!(got.slug.as_deref(), Some("about"));
        let err = page_by_id(&Script::new().none().state().db, 4)
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "page not found")
        );
        let err = page_by_id(&Script::new().q_err(db_err()).state().db, 4)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn the_crud_faces_write_the_pages_table() {
        let state = Script::new().q([page(8)]).q([page(8)]).exec(1).state();
        insert_page(
            &state.db,
            pages::ActiveModel {
                slug: Set(Some("about".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut a: pages::ActiveModel = page(8).into();
        a.slug = Set(Some("contact".into()));
        update_page(&state.db, a).await.unwrap();
        delete_page(&state.db, 8).await.unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 3);
        assert!(log[0].starts_with("INSERT INTO \"pages\""), "{}", log[0]);
        assert!(log[1].starts_with("UPDATE \"pages\""), "{}", log[1]);
        assert!(log[2].starts_with("DELETE FROM \"pages\""), "{}", log[2]);
        // A failing write surfaces as Internal.
        let err = update_page(&Script::new().state().db, Default::default())
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
