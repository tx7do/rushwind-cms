//! The `post` repository (post_repo.go).

use sea_orm::sea_query::Condition;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder, Set,
};

use super::language_repo::language_of;
use crate::state::StatusResult;
use store::entities::tag_translations;

pub(crate) use super::category_translation_repo::NamedTranslationFields;

pub(crate) enum TagTranslationQuery {
    Id(i64),
    Identifier { tag_id: i64, language_code: String },
}

// ── tag translations ─────────────────────────────────────────────────

pub(crate) async fn tag_translation_exists(
    db: &DatabaseConnection,
    tag_id: i64,
    language_code: &str,
) -> StatusResult<bool> {
    let count = tag_translations::Entity::find()
        .filter(
            Condition::all()
                .add(tag_translations::Column::TagId.eq(tag_id))
                .add(tag_translations::Column::LanguageCode.eq(language_code)),
        )
        .count(db)
        .await
        .map_err(crate::db_status)?;
    Ok(count > 0)
}

/// The (tag_id, language_code) row with the smallest id; `None` when
/// missing (not an error, as in the reference).
pub(crate) async fn get_tag_translation(
    db: &DatabaseConnection,
    tag_id: i64,
    language_code: &str,
) -> StatusResult<Option<tag_translations::Model>> {
    tag_translations::Entity::find()
        .filter(
            Condition::all()
                .add(tag_translations::Column::TagId.eq(tag_id))
                .add(tag_translations::Column::LanguageCode.eq(language_code)),
        )
        .order_by_asc(tag_translations::Column::Id)
        .one(db)
        .await
        .map_err(crate::db_status)
}

pub(crate) async fn create_tag_translation(
    db: &DatabaseConnection,
    tag_id: i64,
    f: NamedTranslationFields,
) -> StatusResult<tag_translations::Model> {
    if language_of(&f.language_code).is_empty() {
        return Err(crate::state::bad("language code is required"));
    }
    // The reference reuses the post wording here.
    if tag_id == 0 {
        return Err(crate::state::bad("post id is required"));
    }
    let mut a = tag_translations::ActiveModel {
        tag_id: Set(Some(tag_id)),
        language_code: Set(f.language_code),
        created_at: Set(Some(store::now())),
        ..Default::default()
    };
    if let Some(v) = f.name {
        a.name = Set(Some(v));
    }
    if let Some(v) = f.slug {
        a.slug = Set(Some(v));
    }
    if let Some(v) = f.description {
        a.description = Set(Some(v));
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

pub(crate) async fn update_tag_translation(
    db: &DatabaseConnection,
    id: i64,
    tag_id: i64,
    f: NamedTranslationFields,
    allow_missing: bool,
) -> StatusResult<tag_translations::Model> {
    if language_of(&f.language_code).is_empty() {
        return Err(crate::state::bad("language code is required"));
    }
    if tag_id == 0 {
        return Err(crate::state::bad("post id is required"));
    }
    if !tag_translation_exists(db, tag_id, language_of(&f.language_code)).await? {
        if allow_missing {
            return create_tag_translation(db, tag_id, f).await;
        }
        return Err(crate::not_found_status("translation"));
    }
    let row = tag_translations::Entity::find_by_id(id)
        .one(db)
        .await
        .map_err(crate::db_status)?
        .ok_or_else(|| crate::not_found_status("translation"))?;
    let mut a: tag_translations::ActiveModel = row.into();
    a.tag_id = Set(Some(tag_id));
    a.language_code = Set(f.language_code);
    if let Some(v) = f.name {
        a.name = Set(Some(v));
    }
    if let Some(v) = f.slug {
        a.slug = Set(Some(v));
    }
    if let Some(v) = f.description {
        a.description = Set(Some(v));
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

pub(crate) async fn delete_tag_translation(
    db: &DatabaseConnection,
    query: TagTranslationQuery,
) -> StatusResult<()> {
    let filter = match query {
        TagTranslationQuery::Id(id) => {
            if id == 0 {
                return Err(crate::state::bad("id must be greater than 0"));
            }
            Condition::all().add(tag_translations::Column::Id.eq(id))
        }
        TagTranslationQuery::Identifier {
            tag_id,
            language_code,
        } => {
            if tag_id == 0 {
                return Err(crate::state::bad("tag id must be greater than 0"));
            }
            if language_code.is_empty() {
                return Err(crate::state::bad("language code is required"));
            }
            Condition::all()
                .add(tag_translations::Column::TagId.eq(tag_id))
                .add(tag_translations::Column::LanguageCode.eq(language_code))
        }
    };
    tag_translations::Entity::delete_many()
        .filter(filter)
        .exec(db)
        .await
        .map_err(crate::db_status)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::tag_translation;
    use crate::test_support::{count_row, sql_log, state_bare, Script};

    fn fields(lang: &str) -> NamedTranslationFields {
        NamedTranslationFields {
            language_code: Some(lang.into()),
            name: Some("Tag".into()),
            slug: Some("tag".into()),
            description: None,
            cover_image: None,
            full_path: Some("/tag".into()),
            seo: None,
            created_by: Some(1),
        }
    }

    #[tokio::test]
    async fn exists_and_get_read_the_language_row() {
        let state = Script::new().q([count_row(1)]).state();
        assert!(tag_translation_exists(&state.db, 5, "zh-CN").await.unwrap());
        let state = Script::new().q([count_row(0)]).state();
        assert!(!tag_translation_exists(&state.db, 5, "zh-CN").await.unwrap());

        let got = get_tag_translation(
            &Script::new().q([tag_translation(2, 5)]).state().db,
            5,
            "zh-CN",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(got.id, 2);
        // A missing translation is None, not an error.
        let got = get_tag_translation(&Script::new().none().state().db, 5, "zh-CN")
            .await
            .unwrap();
        assert!(got.is_none());
    }

    #[tokio::test]
    async fn create_validates_then_inserts_the_row() {
        let err = create_tag_translation(&state_bare().db, 5, fields(""))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "language code is required");
        // The reference's wording: the tag id requirement rides the post message.
        let err = create_tag_translation(&state_bare().db, 0, fields("en"))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "post id is required");

        let state = Script::new().q([tag_translation(9, 5)]).state();
        let got = create_tag_translation(&state.db, 5, fields("en"))
            .await
            .unwrap();
        assert_eq!(got.id, 9);
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"tag_translations\""),
            "{}",
            log[0]
        );
    }

    #[tokio::test]
    async fn update_follows_allow_missing_and_rewrites_the_row() {
        // A missing translation without the switch: not found; with it: a create.
        let err = update_tag_translation(
            &Script::new().q([count_row(0)]).state().db,
            2,
            5,
            fields("zh-CN"),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
        let got = update_tag_translation(
            &Script::new()
                .q([count_row(0)])
                .q([tag_translation(3, 5)])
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
            .q([tag_translation(2, 5)])
            .q([tag_translation(2, 5)])
            .state();
        let got = update_tag_translation(&state.db, 2, 5, fields("zh-CN"), false)
            .await
            .unwrap();
        assert_eq!(got.id, 2);
        assert!(sql_log(&state.db)[2].starts_with("UPDATE \"tag_translations\""));
        let err = update_tag_translation(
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
        let err = delete_tag_translation(&state_bare().db, TagTranslationQuery::Id(0))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "id must be greater than 0");
        let err = delete_tag_translation(
            &state_bare().db,
            TagTranslationQuery::Identifier {
                tag_id: 0,
                language_code: "en".into(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.message(), "tag id must be greater than 0");
        let err = delete_tag_translation(
            &state_bare().db,
            TagTranslationQuery::Identifier {
                tag_id: 5,
                language_code: "".into(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.message(), "language code is required");
        // Both modes delete; a zero-match delete is not an error.
        let state = Script::new().exec(0).exec(1).state();
        delete_tag_translation(&state.db, TagTranslationQuery::Id(2))
            .await
            .unwrap();
        delete_tag_translation(
            &state.db,
            TagTranslationQuery::Identifier {
                tag_id: 5,
                language_code: "en".into(),
            },
        )
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert!(
            log[0].starts_with("DELETE FROM \"tag_translations\""),
            "{}",
            log[0]
        );
        assert!(
            log[1].starts_with("DELETE FROM \"tag_translations\""),
            "{}",
            log[1]
        );
        // A failing delete surfaces as Internal.
        let err = delete_tag_translation(&Script::new().state().db, TagTranslationQuery::Id(2))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
