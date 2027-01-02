//! The `post` repository (post_repo.go).

use sea_orm::{ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};

use crate::state::StatusResult;
use store::entities::{post_categories, post_tags, post_translations, posts};

pub async fn post_by_id(db: &DatabaseConnection, id: i64) -> StatusResult<posts::Model> {
    posts::Entity::find_by_id(id)
        .one(db)
        .await
        .map_err(crate::db_status)?
        .ok_or_else(|| crate::not_found_status("post"))
}

pub async fn post_by_code(db: &DatabaseConnection, code: &str) -> StatusResult<posts::Model> {
    posts::Entity::find()
        .filter(posts::Column::Code.eq(code))
        .one(db)
        .await
        .map_err(crate::db_status)?
        .ok_or_else(|| crate::not_found_status("post"))
}

pub async fn post_relations(
    db: &DatabaseConnection,
    post_id: i64,
) -> StatusResult<(Vec<post_translations::Model>, Vec<i64>, Vec<i64>)> {
    let translations = post_translations::Entity::find()
        .filter(post_translations::Column::PostId.eq(post_id))
        .all(db)
        .await
        .map_err(crate::db_status)?;
    let category_ids = post_categories::Entity::find()
        .filter(post_categories::Column::PostId.eq(post_id))
        .all(db)
        .await
        .map_err(crate::db_status)?
        .into_iter()
        .map(|r| r.category_id)
        .collect();
    let tag_ids = post_tags::Entity::find()
        .filter(post_tags::Column::PostId.eq(post_id))
        .all(db)
        .await
        .map_err(crate::db_status)?
        .into_iter()
        .map(|r| r.tag_id)
        .collect();
    Ok((translations, category_ids, tag_ids))
}

pub async fn insert_post(
    db: &DatabaseConnection,
    a: posts::ActiveModel,
) -> StatusResult<posts::Model> {
    a.insert(db).await.map_err(crate::db_status)
}

pub async fn update_post(
    db: &DatabaseConnection,
    a: posts::ActiveModel,
) -> StatusResult<posts::Model> {
    a.update(db).await.map_err(crate::db_status)
}

pub async fn delete_post(db: &DatabaseConnection, id: i64) -> StatusResult<()> {
    posts::Entity::delete_by_id(id)
        .exec(db)
        .await
        .map_err(crate::db_status)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        db_err, post_category, post_tag, post_translation, sql_log, Script,
    };
    use crate::test_support::post as post_fixture;
    use sea_orm::Set;


    #[tokio::test]
    async fn post_by_id_and_code_resolve_hit_miss_and_failure() {
        let got = post_by_id(&Script::new().q([post_fixture(5)]).state().db, 5)
            .await
            .unwrap();
        assert_eq!(got.code.as_deref(), Some("post-5"));
        let err = post_by_id(&Script::new().none().state().db, 5)
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "post not found")
        );
        let err = post_by_id(&Script::new().q_err(db_err()).state().db, 5)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);

        let got = post_by_code(&Script::new().q([post_fixture(6)]).state().db, "post-6")
            .await
            .unwrap();
        assert_eq!(got.id, 6);
        let err = post_by_code(&Script::new().none().state().db, "nope")
            .await
            .unwrap_err();
        assert_eq!(err.message(), "post not found");
    }

    #[tokio::test]
    async fn post_relations_collect_the_three_families() {
        let state = Script::new()
            .q([post_translation(1, 5), post_translation(2, 5)])
            .q([post_category(3, 5, 7)])
            .q([post_tag(4, 5, 9)])
            .state();
        let (translations, category_ids, tag_ids) = post_relations(&state.db, 5).await.unwrap();
        assert_eq!(translations.len(), 2);
        assert_eq!(category_ids, [7]);
        assert_eq!(tag_ids, [9]);
        // The families read in order: translations, categories, tags.
        let log = sql_log(&state.db);
        assert!(log[0].contains("\"post_translations\""), "{}", log[0]);
        assert!(log[1].contains("\"post_categories\""), "{}", log[1]);
        assert!(log[2].contains("\"post_tags\""), "{}", log[2]);
        // A failing family is an error, not a silent empty.
        let err = post_relations(
            &Script::new()
                .q([post_translation(1, 5)])
                .q_err(db_err())
                .state()
                .db,
            5,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn the_crud_faces_write_the_posts_table() {
        let state = Script::new()
            .q([post_fixture(8)])
            .q([post_fixture(8)])
            .exec(1)
            .state();
        insert_post(
            &state.db,
            posts::ActiveModel {
                code: Set(Some("post-8".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut a: posts::ActiveModel = post_fixture(8).into();
        a.status = Set(Some("POST_STATUS_DRAFT".into()));
        update_post(&state.db, a).await.unwrap();
        delete_post(&state.db, 8).await.unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 3);
        assert!(log[0].starts_with("INSERT INTO \"posts\""), "{}", log[0]);
        assert!(log[1].starts_with("UPDATE \"posts\""), "{}", log[1]);
        assert!(log[2].starts_with("DELETE FROM \"posts\""), "{}", log[2]);
        // A failing write surfaces as Internal.
        let err = insert_post(&Script::new().state().db, Default::default())
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
