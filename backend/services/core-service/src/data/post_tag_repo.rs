//! The `post_tag` relation repository (post_tag_repo.go).

use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};

use crate::state::StatusResult;
use store::entities::post_tags;

pub async fn link_post_tag(db: &DatabaseConnection, post_id: i64, tag_id: i64) -> StatusResult<()> {
    post_tags::ActiveModel {
        post_id: Set(post_id),
        tag_id: Set(tag_id),
        ..Default::default()
    }
    .insert(db)
    .await
    .map_err(crate::db_status)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{post_tag, sql_log, Script};

    #[tokio::test]
    async fn link_inserts_the_relation_row() {
        let state = Script::new().q([post_tag(1, 5, 9)]).state();
        link_post_tag(&state.db, 5, 9).await.unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"post_tags\""),
            "{}",
            log[0]
        );
        // A failing insert surfaces as Internal.
        let err = link_post_tag(&Script::new().state().db, 5, 9)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
