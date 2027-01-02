//! The category service — CRUD with the translation sub-tables
//! (the reference's category_service.go).

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use tonic::{Request, Response, Status};

use crate::data::category_translation_repo as repo;
use crate::state::{bad, db_status, ts_to_proto, AppState};
use store::entities::{categories, category_translations};
use store::paging::fetch_paged;

use proto::proto::content::service::v1 as contentv1;

use crate::data::{category_repo, category_translation_repo};
use crate::service::content_support::{seo_of, seo_to_json, status_from_i32, status_to_i32};

pub(crate) fn category_translation_proto(
    r: category_translations::Model,
) -> contentv1::CategoryTranslation {
    contentv1::CategoryTranslation {
        id: Some(r.id),
        category_id: r.category_id,
        language_code: r.language_code,
        name: r.name,
        slug: r.slug,
        description: r.description,
        cover_image: r.cover_image,
        full_path: r.full_path,
        seo: seo_of(r.seo),
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

pub(crate) fn category_proto(
    r: categories::Model,
    translations: Vec<category_translations::Model>,
) -> contentv1::Category {
    let available_languages = translations
        .iter()
        .filter_map(|t| t.language_code.clone())
        .collect();
    contentv1::Category {
        id: Some(r.id),
        status: status_to_i32("category", r.status),
        sort_order: r.sort_order.map(|v| v as u32),
        is_nav: r.is_nav,
        icon: r.icon,
        code: r.code,
        thumbnail: r.thumbnail,
        post_count: r.post_count.map(|v| v as u32),
        direct_post_count: r.direct_post_count.map(|v| v as u32),
        depth: r.depth,
        path: r.path,
        content_model_id: r.content_model_id,
        parent_id: r.parent_id,
        custom_fields: r
            .custom_fields
            .and_then(|j| serde_json::from_value(j).ok())
            .unwrap_or_default(),
        translations: translations
            .into_iter()
            .map(category_translation_proto)
            .collect(),
        available_languages,
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

async fn category_translations_of(
    db: &sea_orm::DatabaseConnection,
    id: i64,
) -> Result<Vec<category_translations::Model>, Status> {
    category_translations::Entity::find()
        .filter(category_translations::Column::CategoryId.eq(id))
        .all(db)
        .await
        .map_err(db_status)
}

pub struct CategoryService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl contentv1::category_service_server::CategoryService for CategoryService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<contentv1::ListCategoryResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            categories::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        let mut items = Vec::with_capacity(rows.len());
        for r in rows {
            let translations = category_translations_of(&self.state.db, r.id).await?;
            items.push(category_proto(r, translations));
        }
        Ok(Response::new(contentv1::ListCategoryResponse {
            items,
            total: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<contentv1::GetCategoryRequest>,
    ) -> Result<Response<contentv1::Category>, Status> {
        let req = request.into_inner();
        let Some(contentv1::get_category_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        let row = category_repo::category_by_id(&self.state.db, id).await?;
        let translations = category_translations_of(&self.state.db, row.id).await?;
        Ok(Response::new(category_proto(row, translations)))
    }

    async fn create(
        &self,
        request: Request<contentv1::CreateCategoryRequest>,
    ) -> Result<Response<contentv1::Category>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let now = store::now();
        let row = categories::ActiveModel {
            status: Set(status_from_i32("category", data.status.unwrap_or(1))),
            sort_order: Set(data.sort_order.map(|v| v as i64)),
            is_nav: Set(data.is_nav),
            icon: Set(data.icon),
            code: Set(data.code),
            thumbnail: Set(data.thumbnail),
            depth: Set(data.depth),
            parent_id: Set(data.parent_id),
            content_model_id: Set(data.content_model_id),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(&self.state.db)
        .await
        .map_err(db_status)?;
        for t in data.translations {
            category_translations::ActiveModel {
                category_id: Set(Some(row.id)),
                language_code: Set(t.language_code),
                name: Set(t.name),
                slug: Set(t.slug),
                description: Set(t.description),
                cover_image: Set(t.cover_image),
                full_path: Set(t.full_path),
                seo: Set(seo_to_json(t.seo)),
                created_at: Set(Some(now)),
                ..Default::default()
            }
            .insert(&self.state.db)
            .await
            .map_err(db_status)?;
        }
        let translations = category_translations_of(&self.state.db, row.id).await?;
        Ok(Response::new(category_proto(row, translations)))
    }

    async fn update(
        &self,
        request: Request<contentv1::UpdateCategoryRequest>,
    ) -> Result<Response<contentv1::Category>, Status> {
        let req = request.into_inner();
        let row = category_repo::category_by_id(&self.state.db, req.id).await?;
        let mut a: categories::ActiveModel = row.into();
        let embedded = req.data.as_ref().map(|d| d.translations.clone());
        if let Some(data) = req.data {
            if let Some(v) = data.status {
                a.status = Set(status_from_i32("category", v));
            }
            if let Some(v) = data.sort_order {
                a.sort_order = Set(Some(v as i64));
            }
            if let Some(v) = data.is_nav {
                a.is_nav = Set(Some(v));
            }
            if let Some(v) = data.icon {
                a.icon = Set(Some(v));
            }
            if let Some(v) = data.thumbnail {
                a.thumbnail = Set(Some(v));
            }
        }
        a.updated_at = Set(Some(store::now()));
        let row = a.update(&self.state.db).await.map_err(db_status)?;
        if let Some(ts) = embedded {
            let now = store::now();
            for t in ts {
                upsert_category_translation_row(&self.state.db, row.id, t, now).await?;
            }
        }
        let translations = category_translations_of(&self.state.db, row.id).await?;
        Ok(Response::new(category_proto(row, translations)))
    }

    async fn delete(
        &self,
        request: Request<contentv1::DeleteCategoryRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(contentv1::delete_category_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        category_repo::delete_category(&self.state.db, id).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn translation_exists(
        &self,
        request: Request<contentv1::CategoryTranslationExistsRequest>,
    ) -> Result<Response<contentv1::CategoryTranslationExistsResponse>, Status> {
        let req = request.into_inner();
        let exists =
            repo::category_translation_exists(&self.state.db, req.category_id, &req.language_code)
                .await?;
        Ok(Response::new(
            contentv1::CategoryTranslationExistsResponse { exists },
        ))
    }

    async fn get_translation(
        &self,
        request: Request<contentv1::GetCategoryRequest>,
    ) -> Result<Response<contentv1::CategoryTranslation>, Status> {
        let req = request.into_inner();
        // The reference reads req.GetId(): a code query degrades to id 0
        // and thus the zero translation (a missing translation is not an
        // error — the response is simply the empty message).
        let id = match req.query_by {
            Some(contentv1::get_category_request::QueryBy::Id(id)) => id,
            _ => 0,
        };
        let row = category_translation_repo::get_category_translation(
            &self.state.db,
            id,
            &req.locale.unwrap_or_default(),
        )
        .await?;
        Ok(Response::new(
            row.map(category_translation_proto).unwrap_or_default(),
        ))
    }

    async fn create_translation(
        &self,
        request: Request<contentv1::CreateCategoryTranslationRequest>,
    ) -> Result<Response<contentv1::CategoryTranslation>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let row = repo::create_category_translation(
            &self.state.db,
            req.category_id,
            repo::NamedTranslationFields {
                language_code: data.language_code,
                name: data.name,
                slug: data.slug,
                description: data.description,
                cover_image: data.cover_image,
                full_path: data.full_path,
                seo: seo_to_json(data.seo),
                created_by: data.created_by,
            },
        )
        .await?;
        Ok(Response::new(category_translation_proto(row)))
    }

    async fn update_translation(
        &self,
        request: Request<contentv1::UpdateCategoryTranslationRequest>,
    ) -> Result<Response<contentv1::CategoryTranslation>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let row = repo::update_category_translation(
            &self.state.db,
            req.id,
            data.category_id.unwrap_or(0),
            // update_mask is accepted but not applied, like the other
            // update faces of this port.
            repo::NamedTranslationFields {
                language_code: data.language_code,
                name: data.name,
                slug: data.slug,
                description: data.description,
                cover_image: data.cover_image,
                full_path: data.full_path,
                seo: seo_to_json(data.seo),
                created_by: data.created_by,
            },
            req.allow_missing.unwrap_or(false),
        )
        .await?;
        Ok(Response::new(category_translation_proto(row)))
    }

    async fn delete_translation(
        &self,
        request: Request<contentv1::DeleteCategoryTranslationRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let query = match req.query_by {
            Some(contentv1::delete_category_translation_request::QueryBy::Id(id)) => {
                repo::CategoryTranslationQuery::Id(id)
            }
            Some(contentv1::delete_category_translation_request::QueryBy::Identifier(
                identifier,
            )) => repo::CategoryTranslationQuery::Identifier {
                category_id: identifier.category_id,
                language_code: identifier.language_code,
            },
            None => return Err(bad("query_by required")),
        };
        category_translation_repo::delete_category_translation(&self.state.db, query).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}

/// The category translation embedded upsert (shared shape with tags).
pub(crate) async fn upsert_category_translation_row(
    db: &sea_orm::DatabaseConnection,
    category_id: i64,
    t: contentv1::CategoryTranslation,
    now: chrono::DateTime<chrono::FixedOffset>,
) -> Result<(), Status> {
    let lang = t.language_code.clone().unwrap_or_default();
    if lang.is_empty() {
        return Ok(());
    }
    let existing = category_translations::Entity::find()
        .filter(category_translations::Column::CategoryId.eq(category_id))
        .filter(category_translations::Column::LanguageCode.eq(lang.clone()))
        .one(db)
        .await
        .map_err(db_status)?;
    if let Some(row) = existing {
        let mut a: category_translations::ActiveModel = row.into();
        a.name = Set(t.name);
        a.slug = Set(t.slug);
        a.description = Set(t.description);
        a.cover_image = Set(t.cover_image);
        a.full_path = Set(t.full_path);
        a.seo = Set(seo_to_json(t.seo));
        a.updated_at = Set(Some(now));
        a.update(db).await.map_err(db_status)?;
    } else {
        category_translations::ActiveModel {
            category_id: Set(Some(category_id)),
            language_code: Set(Some(lang)),
            name: Set(t.name),
            slug: Set(t.slug),
            description: Set(t.description),
            cover_image: Set(t.cover_image),
            full_path: Set(t.full_path),
            seo: Set(seo_to_json(t.seo)),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(db)
        .await
        .map_err(db_status)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        category, category_translation, count_row, db_err, sql_log, state_bare, Script,
    };
    use contentv1::category_service_server::CategoryService as _;
    use contentv1::delete_category_translation_request::QueryBy as DeleteBy;
    use contentv1::get_category_request::QueryBy;
    use contentv1::{
        CategoryTranslation, CategoryTranslationExistsRequest, CreateCategoryRequest,
        CreateCategoryTranslationRequest, DeleteCategoryRequest, DeleteCategoryTranslationRequest,
        GetCategoryRequest, UpdateCategoryRequest, UpdateCategoryTranslationRequest,
    };
    use proto::proto::pagination::PagingRequest;
    use std::sync::Arc;

    fn translation(lang: &str) -> CategoryTranslation {
        CategoryTranslation {
            language_code: Some(lang.into()),
            name: Some("News".into()),
            slug: Some("news".into()),
            ..Default::default()
        }
    }

    fn svc_of(state: &Arc<AppState>) -> CategoryService {
        CategoryService {
            state: Arc::clone(state),
        }
    }

    #[tokio::test]
    async fn list_joins_the_translations_per_row() {
        let state = Script::new()
            .q([count_row(2)])
            .q([category(1), category(2)])
            .q([category_translation(10, 1)])
            .none()
            .state();
        let svc = svc_of(&state);
        let resp = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 2);
        let (first, second) = (&resp.items[0], &resp.items[1]);
        assert_eq!(first.status, Some(1));
        assert_eq!(first.translations.len(), 1);
        assert_eq!(first.available_languages, ["zh-CN"]);
        assert_eq!(first.post_count, Some(3));
        assert!(second.translations.is_empty());
        // The translations load per row, after the page.
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 4);
        assert!(log[2].contains("\"category_translations\""), "{}", log[2]);
        // The page query failing answers Internal.
        let svc = svc_of(&Script::new().q_err(db_err()).state());
        let err = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_loads_the_row_and_its_translations() {
        let req = |q: Option<QueryBy>| {
            Request::new(GetCategoryRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let svc = svc_of(
            &Script::new()
                .q([category(5)])
                .q([category_translation(1, 5)])
                .state(),
        );
        let got = svc
            .get(req(Some(QueryBy::Id(5))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(5));
        assert_eq!(got.code.as_deref(), Some("cat-5"));
        assert_eq!(got.translations[0].name.as_deref(), Some("新闻"));

        let svc = svc_of(&state_bare());
        let err = svc.get(req(None)).await.unwrap_err();
        assert_eq!(err.message(), "query_by required");
        let svc = svc_of(&Script::new().none().state());
        let err = svc.get(req(Some(QueryBy::Id(5)))).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn create_writes_the_row_then_each_translation() {
        let svc = svc_of(&state_bare());
        let err = svc
            .create(Request::new(CreateCategoryRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        // The stored status is the enum NAME of the proto value.
        let state = Script::new()
            .q([category(9)])
            .q([category_translation(1, 9)])
            .none()
            .state();
        let svc = svc_of(&state);
        let created = svc
            .create(Request::new(CreateCategoryRequest {
                data: Some(contentv1::Category {
                    status: Some(2),
                    is_nav: Some(false),
                    translations: vec![translation("en")],
                    ..Default::default()
                }),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(created.id, Some(9));
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 3);
        assert!(
            log[0].starts_with("INSERT INTO \"categories\""),
            "{}",
            log[0]
        );
        assert!(
            log[1].starts_with("INSERT INTO \"category_translations\""),
            "{}",
            log[1]
        );
        // An out-of-table status value falls back to the active name.
        let svc = svc_of(&Script::new().q([category(9)]).none().state());
        svc.create(Request::new(CreateCategoryRequest {
            data: Some(contentv1::Category {
                status: Some(77),
                ..Default::default()
            }),
        }))
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn update_patches_and_upserts_the_embedded_translations() {
        let mut written = category(4);
        written.sort_order = Some(8);
        let state = Script::new()
            .q([category(4)])
            .q([written])
            .q([category_translation(1, 4)])
            .q([category_translation(1, 4)])
            .none()
            .q([category_translation(2, 4)])
            .q([category_translation(1, 4)])
            .state();
        let svc = svc_of(&state);
        let updated = svc
            .update(Request::new(UpdateCategoryRequest {
                id: 4,
                data: Some(contentv1::Category {
                    status: Some(2),
                    sort_order: Some(8),
                    icon: Some("star".into()),
                    thumbnail: Some("t.png".into()),
                    // An existing language updates in place; a new one
                    // inserts; an empty language is skipped.
                    translations: vec![translation("zh-CN"), translation(""), translation("en")],
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(updated.sort_order, Some(8));
        let log = sql_log(&state.db);
        // find, update, then per translation (find + write), then the reload.
        assert_eq!(log.len(), 7);
        assert!(log[1].starts_with("UPDATE \"categories\""), "{}", log[1]);
        assert!(
            log[2].contains(r#"WHERE "category_translations"."category_id" = $1"#),
            "{}",
            log[2]
        );
        assert!(
            log[3].starts_with("UPDATE \"category_translations\""),
            "{}",
            log[3]
        );
        assert!(
            log[5].starts_with("INSERT INTO \"category_translations\""),
            "{}",
            log[5]
        );
        assert!(log[6].starts_with("SELECT"), "{}", log[6]);

        // No data: the timestamp-only write, no translation pass.
        let svc = svc_of(
            &Script::new()
                .q([category(4)])
                .q([category(4)])
                .none()
                .state(),
        );
        svc.update(Request::new(UpdateCategoryRequest {
            id: 4,
            data: None,
            ..Default::default()
        }))
        .await
        .unwrap();
        // A missing row is not found.
        let svc = svc_of(&Script::new().none().state());
        let err = svc
            .update(Request::new(UpdateCategoryRequest {
                id: 4,
                data: None,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn delete_requires_the_id_discriminator() {
        let svc = svc_of(&state_bare());
        let err = svc
            .delete(Request::new(DeleteCategoryRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "query_by required");

        let state = Script::new().exec(1).state();
        let svc = svc_of(&state);
        svc.delete(Request::new(DeleteCategoryRequest {
            query_by: Some(contentv1::delete_category_request::QueryBy::Id(4)),
        }))
        .await
        .unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"categories\""));
    }

    #[tokio::test]
    async fn translation_faces_count_get_and_write() {
        // exists: the (category, language) count decides.
        let svc = svc_of(&Script::new().q([count_row(0)]).state());
        let resp = svc
            .translation_exists(Request::new(CategoryTranslationExistsRequest {
                category_id: 4,
                language_code: "en".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!resp.exists);
        let svc = svc_of(&Script::new().q([count_row(1)]).state());
        assert!(
            svc.translation_exists(Request::new(CategoryTranslationExistsRequest::default()))
                .await
                .unwrap()
                .into_inner()
                .exists
        );

        // get: a hit maps; a miss answers the empty message (a code
        // query degrades to id 0).
        let svc = svc_of(&Script::new().q([category_translation(3, 4)]).state());
        let got = svc
            .get_translation(Request::new(GetCategoryRequest {
                query_by: Some(QueryBy::Id(4)),
                locale: Some("zh-CN".into()),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(3));
        assert_eq!(got.name.as_deref(), Some("新闻"));
        let svc = svc_of(&Script::new().none().state());
        let got = svc
            .get_translation(Request::new(GetCategoryRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got, CategoryTranslation::default());

        // create: the data, the language code, and the main id are all
        // mandatory; the happy path writes one row.
        let svc = svc_of(&state_bare());
        let err = svc
            .create_translation(Request::new(CreateCategoryTranslationRequest {
                data: None,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");
        let svc = svc_of(&state_bare());
        let err = svc
            .create_translation(Request::new(CreateCategoryTranslationRequest {
                category_id: 4,
                data: Some(translation("")),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "language code is required");
        let svc = svc_of(&state_bare());
        let err = svc
            .create_translation(Request::new(CreateCategoryTranslationRequest {
                data: Some(translation("en")),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "post id is required");
        let svc = svc_of(&Script::new().q([category_translation(9, 4)]).state());
        let created = svc
            .create_translation(Request::new(CreateCategoryTranslationRequest {
                category_id: 4,
                data: Some(translation("en")),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(created.id, Some(9));
    }

    #[tokio::test]
    async fn translation_update_follows_the_allow_missing_switch() {
        let update = |allow_missing: bool| {
            Request::new(UpdateCategoryTranslationRequest {
                id: 3,
                allow_missing: Some(allow_missing),
                data: Some(CategoryTranslation {
                    category_id: Some(4),
                    ..translation("zh-CN")
                }),
                ..Default::default()
            })
        };
        // The guards.
        let svc = svc_of(&state_bare());
        let err = svc
            .update_translation(Request::new(UpdateCategoryTranslationRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");
        let svc = svc_of(&state_bare());
        let err = svc
            .update_translation(Request::new(UpdateCategoryTranslationRequest {
                data: Some(translation("")),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "language code is required");
        let svc = svc_of(&state_bare());
        let err = svc
            .update_translation(Request::new(UpdateCategoryTranslationRequest {
                data: Some(translation("en")),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "post id is required");

        // Missing translation without the switch: not found; with it: an
        // insert.
        let svc = svc_of(&Script::new().q([count_row(0)]).state());
        let err = svc.update_translation(update(false)).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
        let svc = svc_of(
            &Script::new()
                .q([count_row(0)])
                .q([category_translation(3, 4)])
                .state(),
        );
        let got = svc
            .update_translation(update(true))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(3));

        // Present: the row by id updates; a vanished id is not found.
        let state = Script::new()
            .q([count_row(1)])
            .q([category_translation(3, 4)])
            .q([category_translation(3, 4)])
            .state();
        let svc = svc_of(&state);
        let got = svc
            .update_translation(update(false))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(3));
        assert!(sql_log(&state.db)[2].starts_with("UPDATE \"category_translations\""));
        let svc = svc_of(&Script::new().q([count_row(1)]).none().state());
        let err = svc.update_translation(update(false)).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn translation_delete_validates_the_id_mode_only() {
        let del =
            |q: Option<DeleteBy>| Request::new(DeleteCategoryTranslationRequest { query_by: q });
        let svc = svc_of(&state_bare());
        let err = svc.delete_translation(del(None)).await.unwrap_err();
        assert_eq!(err.message(), "query_by required");
        let svc = svc_of(&state_bare());
        let err = svc
            .delete_translation(del(Some(DeleteBy::Id(0))))
            .await
            .unwrap_err();
        assert_eq!(
            err.message(),
            "id is required for delete category translation"
        );

        // Both modes delete (the identifier form is taken as-is).
        let state = Script::new().exec(1).state();
        let svc = svc_of(&state);
        svc.delete_translation(del(Some(DeleteBy::Id(3))))
            .await
            .unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"category_translations\""));
        let state = Script::new().exec(1).state();
        let svc = svc_of(&state);
        svc.delete_translation(del(Some(DeleteBy::Identifier(
            contentv1::CategoryTranslationIdentifier {
                category_id: 4,
                language_code: "en".into(),
            },
        ))))
        .await
        .unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"category_translations\""));
        // A delete with nothing queued surfaces as Internal.
        let svc = svc_of(&state_bare());
        let err = svc
            .delete_translation(del(Some(DeleteBy::Id(3))))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
