//! The `post_category` relation repository (post_category_repo.go).

use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};

use crate::state::StatusResult;
use store::entities::post_categories;

pub async fn link_post_category(
    db: &DatabaseConnection,
    post_id: i64,
    category_id: i64,
) -> StatusResult<()> {
    post_categories::ActiveModel {
        post_id: Set(post_id),
        category_id: Set(category_id),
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
    use crate::test_support::{post_category, sql_log, Script};

    #[tokio::test]
    async fn link_inserts_the_relation_row() {
        let state = Script::new().q([post_category(1, 5, 3)]).state();
        link_post_category(&state.db, 5, 3).await.unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"post_categories\""),
            "{}",
            log[0]
        );
        // A failing insert surfaces as Internal.
        let err = link_post_category(&Script::new().state().db, 5, 3)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
