//! The `tag` repository (tag_repo.go).

use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait};

use crate::state::StatusResult;
use store::entities::tags;

pub async fn tag_by_id(db: &DatabaseConnection, id: i64) -> StatusResult<tags::Model> {
    tags::Entity::find_by_id(id)
        .one(db)
        .await
        .map_err(crate::db_status)?
        .ok_or_else(|| crate::not_found_status("tag"))
}

pub async fn insert_tag(
    db: &DatabaseConnection,
    a: tags::ActiveModel,
) -> StatusResult<tags::Model> {
    a.insert(db).await.map_err(crate::db_status)
}

pub async fn update_tag(
    db: &DatabaseConnection,
    a: tags::ActiveModel,
) -> StatusResult<tags::Model> {
    a.update(db).await.map_err(crate::db_status)
}

pub async fn delete_tag(db: &DatabaseConnection, id: i64) -> StatusResult<()> {
    tags::Entity::delete_by_id(id)
        .exec(db)
        .await
        .map_err(crate::db_status)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{db_err, sql_log, tag, Script};
    use sea_orm::Set;

    #[tokio::test]
    async fn tag_by_id_resolves_hit_miss_and_failure() {
        let got = tag_by_id(&Script::new().q([tag(4)]).state().db, 4)
            .await
            .unwrap();
        assert_eq!(got.code.as_deref(), Some("tag-4"));
        let err = tag_by_id(&Script::new().none().state().db, 4)
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "tag not found")
        );
        let err = tag_by_id(&Script::new().q_err(db_err()).state().db, 4)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn the_crud_faces_write_the_tags_table() {
        let state = Script::new().q([tag(8)]).q([tag(8)]).exec(1).state();
        insert_tag(
            &state.db,
            tags::ActiveModel {
                code: Set(Some("tag-8".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut a: tags::ActiveModel = tag(8).into();
        a.status = Set(Some("TAG_STATUS_HIDDEN".into()));
        update_tag(&state.db, a).await.unwrap();
        delete_tag(&state.db, 8).await.unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 3);
        assert!(log[0].starts_with("INSERT INTO \"tags\""), "{}", log[0]);
        assert!(log[1].starts_with("UPDATE \"tags\""), "{}", log[1]);
        assert!(log[2].starts_with("DELETE FROM \"tags\""), "{}", log[2]);
        // A failing write surfaces as Internal.
        let err = delete_tag(&Script::new().state().db, 8).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
