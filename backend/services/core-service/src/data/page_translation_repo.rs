//! The `post` repository (post_repo.go).

use sea_orm::sea_query::Condition;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder, Set,
};

use super::language_repo::language_of;
use crate::state::StatusResult;
use store::entities::page_translations;

/// The client-visible fields of a page translation.
pub(crate) struct PageTranslationFields {
    pub language_code: Option<String>,
    pub title: Option<String>,
    pub slug: Option<String>,
    pub cover_image: Option<String>,
    pub full_path: Option<String>,
    pub seo: Option<sea_orm::JsonValue>,
    pub created_by: Option<i64>,
}

pub(crate) enum PageTranslationQuery {
    Id(i64),
    Identifier { page_id: i64, language_code: String },
}

// ── page translations ────────────────────────────────────────────────

pub(crate) async fn page_translation_exists(
    db: &DatabaseConnection,
    page_id: i64,
    language_code: &str,
) -> StatusResult<bool> {
    let count = page_translations::Entity::find()
        .filter(
            Condition::all()
                .add(page_translations::Column::PageId.eq(page_id))
                .add(page_translations::Column::LanguageCode.eq(language_code)),
        )
        .count(db)
        .await
        .map_err(crate::db_status)?;
    Ok(count > 0)
}

/// The (page_id, language_code) row with the smallest id; `None` when
/// missing (not an error, as in the reference).
pub(crate) async fn get_page_translation(
    db: &DatabaseConnection,
    page_id: i64,
    language_code: &str,
) -> StatusResult<Option<page_translations::Model>> {
    page_translations::Entity::find()
        .filter(
            Condition::all()
                .add(page_translations::Column::PageId.eq(page_id))
                .add(page_translations::Column::LanguageCode.eq(language_code)),
        )
        .order_by_asc(page_translations::Column::Id)
        .one(db)
        .await
        .map_err(crate::db_status)
}

pub(crate) async fn create_page_translation(
    db: &DatabaseConnection,
    page_id: i64,
    f: PageTranslationFields,
) -> StatusResult<page_translations::Model> {
    if language_of(&f.language_code).is_empty() {
        return Err(crate::state::bad("language code is required"));
    }
    // The reference reuses the post wording here.
    if page_id == 0 {
        return Err(crate::state::bad("post id is required"));
    }
    let mut a = page_translations::ActiveModel {
        page_id: Set(Some(page_id)),
        language_code: Set(f.language_code),
        created_at: Set(Some(store::now())),
        ..Default::default()
    };
    if let Some(v) = f.title {
        a.title = Set(Some(v));
    }
    if let Some(v) = f.slug {
        a.slug = Set(Some(v));
    }
    if let Some(v) = f.cover_image {
        a.cover_image = Set(Some(v));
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

/// Note the reference's quirk kept verbatim: a page translation update
/// rewrites ONLY title / cover_image / full_path / seo — the page_id,
/// language_code and slug of the request are validated but not written.
pub(crate) async fn update_page_translation(
    db: &DatabaseConnection,
    id: i64,
    page_id: i64,
    f: PageTranslationFields,
    allow_missing: bool,
) -> StatusResult<page_translations::Model> {
    if language_of(&f.language_code).is_empty() {
        return Err(crate::state::bad("language code is required"));
    }
    if page_id == 0 {
        return Err(crate::state::bad("post id is required"));
    }
    if !page_translation_exists(db, page_id, language_of(&f.language_code)).await? {
        if allow_missing {
            return create_page_translation(db, page_id, f).await;
        }
        return Err(crate::not_found_status("translation"));
    }
    let row = page_translations::Entity::find_by_id(id)
        .one(db)
        .await
        .map_err(crate::db_status)?
        .ok_or_else(|| crate::not_found_status("translation"))?;
    let mut a: page_translations::ActiveModel = row.into();
    if let Some(v) = f.title {
        a.title = Set(Some(v));
    }
    if let Some(v) = f.cover_image {
        a.cover_image = Set(Some(v));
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

pub(crate) async fn delete_page_translation(
    db: &DatabaseConnection,
    query: PageTranslationQuery,
) -> StatusResult<()> {
    let filter = match query {
        PageTranslationQuery::Id(id) => {
            if id == 0 {
                return Err(crate::state::bad("id must be greater than 0"));
            }
            Condition::all().add(page_translations::Column::Id.eq(id))
        }
        PageTranslationQuery::Identifier {
            page_id,
            language_code,
        } => {
            if page_id == 0 {
                return Err(crate::state::bad("page id must be greater than 0"));
            }
            if language_code.is_empty() {
                return Err(crate::state::bad("language code is required"));
            }
            Condition::all()
                .add(page_translations::Column::PageId.eq(page_id))
                .add(page_translations::Column::LanguageCode.eq(language_code))
        }
    };
    page_translations::Entity::delete_many()
        .filter(filter)
        .exec(db)
        .await
        .map_err(crate::db_status)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{count_row, page_translation, sql_log, state_bare, Script};

    fn fields(lang: &str) -> PageTranslationFields {
        PageTranslationFields {
            language_code: Some(lang.into()),
            title: Some("About".into()),
            slug: Some("about".into()),
            cover_image: None,
            full_path: Some("/about".into()),
            seo: None,
            created_by: Some(1),
        }
    }

    #[tokio::test]
    async fn exists_and_get_read_the_language_row() {
        let state = Script::new().q([count_row(1)]).state();
        assert!(page_translation_exists(&state.db, 5, "zh-CN")
            .await
            .unwrap());
        let state = Script::new().q([count_row(0)]).state();
        assert!(!page_translation_exists(&state.db, 5, "zh-CN")
            .await
            .unwrap());

        let got = get_page_translation(
            &Script::new().q([page_translation(2, 5)]).state().db,
            5,
            "zh-CN",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(got.id, 2);
        // A missing translation is None, not an error.
        let got = get_page_translation(&Script::new().none().state().db, 5, "zh-CN")
            .await
            .unwrap();
        assert!(got.is_none());
    }

    #[tokio::test]
    async fn create_validates_then_inserts_the_row() {
        let err = create_page_translation(&state_bare().db, 5, fields(""))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "language code is required");
        // The reference's wording: the page id requirement rides the post message.
        let err = create_page_translation(&state_bare().db, 0, fields("en"))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "post id is required");

        let state = Script::new().q([page_translation(9, 5)]).state();
        let got = create_page_translation(&state.db, 5, fields("en"))
            .await
            .unwrap();
        assert_eq!(got.id, 9);
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"page_translations\""),
            "{}",
            log[0]
        );
    }

    #[tokio::test]
    async fn update_follows_allow_missing_and_keeps_the_reference_quirk() {
        // A missing translation without the switch: not found; with it: a create.
        let err = update_page_translation(
            &Script::new().q([count_row(0)]).state().db,
            2,
            5,
            fields("zh-CN"),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
        let got = update_page_translation(
            &Script::new()
                .q([count_row(0)])
                .q([page_translation(3, 5)])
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
        // Present: the row by id updates — but ONLY title / cover_image /
        // full_path / seo (the reference's quirk): the submitted slug and
        // page_id are validated, never written.
        let state = Script::new()
            .q([count_row(1)])
            .q([page_translation(2, 5)])
            .q([page_translation(2, 5)])
            .state();
        let got = update_page_translation(&state.db, 2, 5, fields("zh-CN"), false)
            .await
            .unwrap();
        assert_eq!(got.id, 2);
        let log = sql_log(&state.db);
        assert!(
            log[2].starts_with("UPDATE \"page_translations\""),
            "{}",
            log[2]
        );
        let set_clause = log[2].split("WHERE").next().unwrap_or("");
        assert!(set_clause.contains("\"title\""), "{}", log[2]);
        assert!(!set_clause.contains("\"slug\""), "{}", log[2]);
        assert!(!set_clause.contains("\"page_id\""), "{}", log[2]);
        let err = update_page_translation(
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
        let err = delete_page_translation(&state_bare().db, PageTranslationQuery::Id(0))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "id must be greater than 0");
        let err = delete_page_translation(
            &state_bare().db,
            PageTranslationQuery::Identifier {
                page_id: 0,
                language_code: "en".into(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.message(), "page id must be greater than 0");
        let err = delete_page_translation(
            &state_bare().db,
            PageTranslationQuery::Identifier {
                page_id: 5,
                language_code: "".into(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.message(), "language code is required");
        // Both modes delete; a zero-match delete is not an error.
        let state = Script::new().exec(0).exec(1).state();
        delete_page_translation(&state.db, PageTranslationQuery::Id(2))
            .await
            .unwrap();
        delete_page_translation(
            &state.db,
            PageTranslationQuery::Identifier {
                page_id: 5,
                language_code: "en".into(),
            },
        )
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert!(
            log[0].starts_with("DELETE FROM \"page_translations\""),
            "{}",
            log[0]
        );
        assert!(
            log[1].starts_with("DELETE FROM \"page_translations\""),
            "{}",
            log[1]
        );
        // A failing delete surfaces as Internal.
        let err = delete_page_translation(&Script::new().state().db, PageTranslationQuery::Id(2))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
