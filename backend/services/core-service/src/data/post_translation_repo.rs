//! The `post` repository (post_repo.go).

use sea_orm::sea_query::Condition;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder, Set,
};

use super::language_repo::language_of;
use super::search_repo::generate_summary;
use super::search_repo::raw_chars;
use crate::state::StatusResult;
use store::entities::post_translations;

/// The client-visible fields of a post translation. A missing `summary`
/// and the `word_count` are server-derived here, never trusted from the
/// client.
pub(crate) struct PostTranslationFields {
    pub language_code: Option<String>,
    pub title: Option<String>,
    pub slug: Option<String>,
    pub summary: Option<String>,
    pub content: Option<String>,
    pub original_content: Option<String>,
    pub full_path: Option<String>,
    pub seo: Option<sea_orm::JsonValue>,
    pub created_by: Option<i64>,
}

/// The two delete modes: by the translation row's own id, or by the
/// (main-row id, language code) identifier.
pub(crate) enum PostTranslationQuery {
    Id(i64),
    Identifier { post_id: i64, language_code: String },
}

// ── post translations ────────────────────────────────────────────────

pub(crate) async fn post_translation_exists(
    db: &DatabaseConnection,
    post_id: i64,
    language_code: &str,
) -> StatusResult<bool> {
    let count = post_translations::Entity::find()
        .filter(
            Condition::all()
                .add(post_translations::Column::PostId.eq(post_id))
                .add(post_translations::Column::LanguageCode.eq(language_code)),
        )
        .count(db)
        .await
        .map_err(crate::db_status)?;
    Ok(count > 0)
}

/// The (post_id, language_code) row with the smallest id — the reference
/// keeps its historic duplicate rows deterministic by taking the first.
/// A missing translation is `None`, not an error (same as the reference).
pub(crate) async fn get_post_translation(
    db: &DatabaseConnection,
    post_id: i64,
    language_code: &str,
) -> StatusResult<Option<post_translations::Model>> {
    post_translations::Entity::find()
        .filter(
            Condition::all()
                .add(post_translations::Column::PostId.eq(post_id))
                .add(post_translations::Column::LanguageCode.eq(language_code)),
        )
        .order_by_asc(post_translations::Column::Id)
        .one(db)
        .await
        .map_err(crate::db_status)
}

pub(crate) async fn create_post_translation(
    db: &DatabaseConnection,
    post_id: i64,
    f: PostTranslationFields,
) -> StatusResult<post_translations::Model> {
    if language_of(&f.language_code).is_empty() {
        return Err(crate::state::bad("language code is required"));
    }
    if post_id == 0 {
        return Err(crate::state::bad("post id is required"));
    }
    // Summary falls back to the rule excerpt; word_count always recounts
    // the stripped content (both server-derived, client values ignored).
    let summary = match f.summary {
        Some(s) if !s.is_empty() => s,
        _ => generate_summary(f.content.as_deref().unwrap_or("")),
    };
    let mut a = post_translations::ActiveModel {
        post_id: Set(Some(post_id)),
        language_code: Set(f.language_code),
        summary: Set(Some(summary)),
        word_count: Set(Some(raw_chars(f.content.as_deref().unwrap_or("")))),
        created_at: Set(Some(store::now())),
        ..Default::default()
    };
    if let Some(v) = f.title {
        a.title = Set(Some(v));
    }
    if let Some(v) = f.slug {
        a.slug = Set(Some(v));
    }
    if let Some(v) = f.content {
        a.content = Set(Some(v));
    }
    if let Some(v) = f.original_content {
        a.original_content = Set(Some(v));
    }
    if let Some(v) = f.full_path {
        a.full_path = Set(Some(v));
    }
    if let Some(v) = f.seo {
        a.seo = Set(Some(v));
    }
    if let Some(v) = f.created_by {
        a.created_by = Set(Some(v));
    }
    a.insert(db).await.map_err(crate::db_status)
}

/// The reference's update-by-identifier gate: a missing
/// (post_id, language_code) row either turns into a create
/// (allow_missing) or 404s. The row itself is then updated by its own id.
pub(crate) async fn update_post_translation(
    db: &DatabaseConnection,
    id: i64,
    post_id: i64,
    f: PostTranslationFields,
    allow_missing: bool,
) -> StatusResult<post_translations::Model> {
    if language_of(&f.language_code).is_empty() {
        return Err(crate::state::bad("language code is required"));
    }
    if post_id == 0 {
        return Err(crate::state::bad("post id is required"));
    }
    if !post_translation_exists(db, post_id, language_of(&f.language_code)).await? {
        if allow_missing {
            return create_post_translation(db, post_id, f).await;
        }
        return Err(crate::not_found_status("translation"));
    }
    let row = post_translations::Entity::find_by_id(id)
        .one(db)
        .await
        .map_err(crate::db_status)?
        .ok_or_else(|| crate::not_found_status("translation"))?;
    let mut a: post_translations::ActiveModel = row.into();
    a.post_id = Set(Some(post_id));
    a.language_code = Set(f.language_code);
    // word_count is re-derived from the submitted content (the reference
    // always recounts, ignoring the client value).
    a.word_count = Set(Some(raw_chars(f.content.as_deref().unwrap_or(""))));
    // The remaining columns follow the reference's SetNillable shape: a
    // field the client omitted stays untouched (never nulled).
    if let Some(v) = f.title {
        a.title = Set(Some(v));
    }
    if let Some(v) = f.slug {
        a.slug = Set(Some(v));
    }
    if let Some(v) = f.summary {
        a.summary = Set(Some(v));
    }
    if let Some(v) = f.content {
        a.content = Set(Some(v));
    }
    if let Some(v) = f.original_content {
        a.original_content = Set(Some(v));
    }
    if let Some(v) = f.full_path {
        a.full_path = Set(Some(v));
    }
    if let Some(v) = f.seo {
        a.seo = Set(Some(v));
    }
    a.updated_at = Set(Some(store::now()));
    a.update(db).await.map_err(crate::db_status)
}

/// The two delete modes: by the translation row's own id, or by the
/// (post_id, language_code) identifier. A zero-match delete is not an
/// error (same as the reference).
pub(crate) async fn delete_post_translation(
    db: &DatabaseConnection,
    query: PostTranslationQuery,
) -> StatusResult<()> {
    let filter = match query {
        PostTranslationQuery::Id(id) => {
            if id == 0 {
                return Err(crate::state::bad("id must be greater than 0"));
            }
            Condition::all().add(post_translations::Column::Id.eq(id))
        }
        PostTranslationQuery::Identifier {
            post_id,
            language_code,
        } => {
            if post_id == 0 {
                return Err(crate::state::bad("post id must be greater than 0"));
            }
            if language_code.is_empty() {
                return Err(crate::state::bad("language code is required"));
            }
            Condition::all()
                .add(post_translations::Column::PostId.eq(post_id))
                .add(post_translations::Column::LanguageCode.eq(language_code))
        }
    };
    post_translations::Entity::delete_many()
        .filter(filter)
        .exec(db)
        .await
        .map_err(crate::db_status)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{count_row, db_err, post_translation, sql_log, state_bare, Script};

    fn fields(lang: &str) -> PostTranslationFields {
        PostTranslationFields {
            language_code: Some(lang.into()),
            title: Some("T".into()),
            slug: Some("t".into()),
            // No summary: the create derives the rule excerpt.
            summary: None,
            content: Some("<p>Hello</p>".to_string()),
            original_content: None,
            full_path: Some("/t".into()),
            seo: None,
            created_by: Some(1),
        }
    }

    #[tokio::test]
    async fn exists_and_get_read_the_language_row() {
        let state = Script::new().q([count_row(1)]).state();
        assert!(post_translation_exists(&state.db, 5, "zh-CN")
            .await
            .unwrap());
        let state = Script::new().q([count_row(0)]).state();
        assert!(!post_translation_exists(&state.db, 5, "zh-CN")
            .await
            .unwrap());
        let err = post_translation_exists(&Script::new().q_err(db_err()).state().db, 5, "zh-CN")
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);

        let got = get_post_translation(
            &Script::new().q([post_translation(2, 5)]).state().db,
            5,
            "zh-CN",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(got.id, 2);
        // A missing translation is None, not an error.
        let got = get_post_translation(&Script::new().none().state().db, 5, "zh-CN")
            .await
            .unwrap();
        assert!(got.is_none());
    }

    #[tokio::test]
    async fn create_validates_then_inserts_the_row() {
        let err = create_post_translation(&state_bare().db, 5, fields(""))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "language code is required");
        let err = create_post_translation(&state_bare().db, 0, fields("en"))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "post id is required");

        let state = Script::new().q([post_translation(9, 5)]).state();
        let got = create_post_translation(&state.db, 5, fields("en"))
            .await
            .unwrap();
        assert_eq!(got.id, 9);
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"post_translations\""),
            "{}",
            log[0]
        );
    }

    #[tokio::test]
    async fn update_follows_allow_missing_and_rewrites_the_row() {
        // The guards run before any statement.
        let err = update_post_translation(&state_bare().db, 2, 0, fields("zh-CN"), false)
            .await
            .unwrap_err();
        assert_eq!(err.message(), "post id is required");
        // A missing translation without the switch: not found; with it: a create.
        let err = update_post_translation(
            &Script::new().q([count_row(0)]).state().db,
            2,
            5,
            fields("zh-CN"),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
        let got = update_post_translation(
            &Script::new()
                .q([count_row(0)])
                .q([post_translation(3, 5)])
                .state()
                .db,
            2,
            5,
            fields("zh-CN"),
            true,
        )
        .await
        .unwrap();
        assert_eq!(got.id, 3);
        // Present: the row by id updates; a vanished id is not found.
        let state = Script::new()
            .q([count_row(1)])
            .q([post_translation(2, 5)])
            .q([post_translation(2, 5)])
            .state();
        let got = update_post_translation(&state.db, 2, 5, fields("zh-CN"), false)
            .await
            .unwrap();
        assert_eq!(got.id, 2);
        let log = sql_log(&state.db);
        assert!(
            log[2].starts_with("UPDATE \"post_translations\""),
            "{}",
            log[2]
        );
        let err = update_post_translation(
            &Script::new().q([count_row(1)]).none().state().db,
            2,
            5,
            fields("zh-CN"),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn delete_validates_both_modes_then_wipes() {
        let err = delete_post_translation(&state_bare().db, PostTranslationQuery::Id(0))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "id must be greater than 0");
        let err = delete_post_translation(
            &state_bare().db,
            PostTranslationQuery::Identifier {
                post_id: 0,
                language_code: "en".into(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.message(), "post id must be greater than 0");
        let err = delete_post_translation(
            &state_bare().db,
            PostTranslationQuery::Identifier {
                post_id: 5,
                language_code: "".into(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.message(), "language code is required");
        // Both modes delete; a zero-match delete is not an error.
        let state = Script::new().exec(0).exec(1).state();
        delete_post_translation(&state.db, PostTranslationQuery::Id(2))
            .await
            .unwrap();
        delete_post_translation(
            &state.db,
            PostTranslationQuery::Identifier {
                post_id: 5,
                language_code: "en".into(),
            },
        )
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert!(
            log[0].starts_with("DELETE FROM \"post_translations\""),
            "{}",
            log[0]
        );
        assert!(
            log[1].starts_with("DELETE FROM \"post_translations\""),
            "{}",
            log[1]
        );
        // A failing delete surfaces as Internal.
        let err = delete_post_translation(&Script::new().state().db, PostTranslationQuery::Id(2))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
