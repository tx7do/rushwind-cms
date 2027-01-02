//! The page service — CRUD with the translation sub-tables
//! (the reference's page_service.go).

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use tonic::{Request, Response, Status};

use crate::data::page_translation_repo as repo;
use crate::state::{bad, db_status, ts_to_proto, AppState};
use store::entities::{page_translations, pages};
use store::paging::fetch_paged;

use proto::proto::content::service::v1 as contentv1;

use crate::data::{page_repo, page_translation_repo};
use crate::service::content_support::{seo_of, seo_to_json, status_from_i32, status_to_i32};

pub(crate) fn page_translation_proto(r: page_translations::Model) -> contentv1::PageTranslation {
    contentv1::PageTranslation {
        id: Some(r.id),
        page_id: r.page_id,
        language_code: r.language_code,
        title: r.title,
        slug: r.slug,
        cover_image: r.cover_image,
        full_path: r.full_path,
        seo: seo_of(r.seo),
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

pub(crate) fn page_proto(
    r: pages::Model,
    translations: Vec<page_translations::Model>,
) -> contentv1::Page {
    let available_languages = translations
        .iter()
        .filter_map(|t| t.language_code.clone())
        .collect();
    contentv1::Page {
        id: Some(r.id),
        status: status_to_i32("page", r.status),
        slug: r.slug,
        author_id: r.author_id,
        author_name: r.author_name,
        disallow_comment: r.disallow_comment,
        redirect_url: r.redirect_url,
        show_in_navigation: r.show_in_navigation,
        sort_order: r.sort_order.map(|v| v as u32),
        template: r.template,
        is_custom_template: r.is_custom_template,
        thumbnail: r.thumbnail,
        custom_fields: r
            .custom_fields
            .and_then(|j| serde_json::from_value(j).ok())
            .unwrap_or_default(),
        content_model_id: r.content_model_id,
        parent_id: r.parent_id,
        depth: r.depth,
        path: r.path,
        translations: translations
            .into_iter()
            .map(page_translation_proto)
            .collect(),
        available_languages,
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

pub struct PageService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl contentv1::page_service_server::PageService for PageService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<contentv1::ListPageResponse>, Status> {
        let (rows, total) =
            fetch_paged(&self.state.db, pages::Entity::find(), &request.into_inner())
                .await
                .map_err(|e| Status::internal(e.message))?;
        let mut items = Vec::with_capacity(rows.len());
        for r in rows {
            let translations = page_translations::Entity::find()
                .filter(page_translations::Column::PageId.eq(r.id))
                .all(&self.state.db)
                .await
                .map_err(db_status)?;
            items.push(page_proto(r, translations));
        }
        Ok(Response::new(contentv1::ListPageResponse {
            items,
            total: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<contentv1::GetPageRequest>,
    ) -> Result<Response<contentv1::Page>, Status> {
        let req = request.into_inner();
        let Some(contentv1::get_page_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        let row = page_repo::page_by_id(&self.state.db, id).await?;
        let translations = page_translations::Entity::find()
            .filter(page_translations::Column::PageId.eq(row.id))
            .all(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(page_proto(row, translations)))
    }

    async fn create(
        &self,
        request: Request<contentv1::CreatePageRequest>,
    ) -> Result<Response<contentv1::Page>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let now = store::now();
        let row = pages::ActiveModel {
            status: Set(status_from_i32("page", data.status.unwrap_or(1))),
            slug: Set(data.slug),
            author_id: Set(data.author_id),
            author_name: Set(data.author_name),
            disallow_comment: Set(data.disallow_comment),
            redirect_url: Set(data.redirect_url),
            show_in_navigation: Set(data.show_in_navigation),
            sort_order: Set(data.sort_order.map(|v| v as i64)),
            template: Set(data.template),
            is_custom_template: Set(data.is_custom_template),
            thumbnail: Set(data.thumbnail),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(&self.state.db)
        .await
        .map_err(db_status)?;
        for t in data.translations {
            page_translations::ActiveModel {
                page_id: Set(Some(row.id)),
                language_code: Set(t.language_code),
                title: Set(t.title),
                slug: Set(t.slug),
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
        let translations = page_translations::Entity::find()
            .filter(page_translations::Column::PageId.eq(row.id))
            .all(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(page_proto(row, translations)))
    }

    async fn update(
        &self,
        request: Request<contentv1::UpdatePageRequest>,
    ) -> Result<Response<contentv1::Page>, Status> {
        let req = request.into_inner();
        let row = page_repo::page_by_id(&self.state.db, req.id).await?;
        let mut a: pages::ActiveModel = row.into();
        let embedded = req.data.as_ref().map(|d| d.translations.clone());
        if let Some(data) = req.data {
            if let Some(v) = data.status {
                a.status = Set(status_from_i32("page", v));
            }
            if let Some(v) = data.slug {
                a.slug = Set(Some(v));
            }
            if let Some(v) = data.template {
                a.template = Set(Some(v));
            }
            if let Some(v) = data.thumbnail {
                a.thumbnail = Set(Some(v));
            }
            if let Some(v) = data.sort_order {
                a.sort_order = Set(Some(v as i64));
            }
        }
        a.updated_at = Set(Some(store::now()));
        let row = a.update(&self.state.db).await.map_err(db_status)?;
        if let Some(ts) = embedded {
            let now = store::now();
            for t in ts {
                upsert_page_translation_row(&self.state.db, row.id, t, now).await?;
            }
        }
        let translations = page_translations::Entity::find()
            .filter(page_translations::Column::PageId.eq(row.id))
            .all(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(page_proto(row, translations)))
    }

    async fn delete(
        &self,
        request: Request<contentv1::DeletePageRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(contentv1::delete_page_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        page_repo::delete_page(&self.state.db, id).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn translation_exists(
        &self,
        request: Request<contentv1::PageTranslationExistsRequest>,
    ) -> Result<Response<contentv1::PageTranslationExistsResponse>, Status> {
        let req = request.into_inner();
        let exists =
            repo::page_translation_exists(&self.state.db, req.page_id, &req.language_code).await?;
        Ok(Response::new(contentv1::PageTranslationExistsResponse {
            exists,
        }))
    }

    async fn get_translation(
        &self,
        request: Request<contentv1::GetPageRequest>,
    ) -> Result<Response<contentv1::PageTranslation>, Status> {
        let req = request.into_inner();
        // The reference reads req.GetId(): a slug query degrades to id 0
        // and thus the zero translation (a missing translation is not an
        // error — the response is simply the empty message).
        let id = match req.query_by {
            Some(contentv1::get_page_request::QueryBy::Id(id)) => id,
            _ => 0,
        };
        let row = page_translation_repo::get_page_translation(
            &self.state.db,
            id,
            &req.locale.unwrap_or_default(),
        )
        .await?;
        Ok(Response::new(
            row.map(page_translation_proto).unwrap_or_default(),
        ))
    }

    async fn create_translation(
        &self,
        request: Request<contentv1::CreatePageTranslationRequest>,
    ) -> Result<Response<contentv1::PageTranslation>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let row = repo::create_page_translation(
            &self.state.db,
            req.page_id,
            repo::PageTranslationFields {
                language_code: data.language_code,
                title: data.title,
                slug: data.slug,
                cover_image: data.cover_image,
                full_path: data.full_path,
                seo: seo_to_json(data.seo),
                created_by: data.created_by,
            },
        )
        .await?;
        Ok(Response::new(page_translation_proto(row)))
    }

    async fn update_translation(
        &self,
        request: Request<contentv1::UpdatePageTranslationRequest>,
    ) -> Result<Response<contentv1::PageTranslation>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let row = page_translation_repo::update_page_translation(
            &self.state.db,
            req.id,
            data.page_id.unwrap_or(0),
            // update_mask is accepted but not applied, like the other
            // update faces of this port; the repo writes only the fields
            // the reference's page-translation update writes.
            repo::PageTranslationFields {
                language_code: data.language_code,
                title: data.title,
                slug: data.slug,
                cover_image: data.cover_image,
                full_path: data.full_path,
                seo: seo_to_json(data.seo),
                created_by: data.created_by,
            },
            req.allow_missing.unwrap_or(false),
        )
        .await?;
        Ok(Response::new(page_translation_proto(row)))
    }

    async fn delete_translation(
        &self,
        request: Request<contentv1::DeletePageTranslationRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let query = match req.query_by {
            Some(contentv1::delete_page_translation_request::QueryBy::Id(id)) => {
                repo::PageTranslationQuery::Id(id)
            }
            Some(contentv1::delete_page_translation_request::QueryBy::Identifier(identifier)) => {
                repo::PageTranslationQuery::Identifier {
                    page_id: identifier.page_id,
                    language_code: identifier.language_code,
                }
            }
            None => return Err(bad("query_by required")),
        };
        repo::delete_page_translation(&self.state.db, query).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}

/// The page translation embedded upsert.
pub(crate) async fn upsert_page_translation_row(
    db: &sea_orm::DatabaseConnection,
    page_id: i64,
    t: contentv1::PageTranslation,
    now: chrono::DateTime<chrono::FixedOffset>,
) -> Result<(), Status> {
    let lang = t.language_code.clone().unwrap_or_default();
    if lang.is_empty() {
        return Ok(());
    }
    let existing = page_translations::Entity::find()
        .filter(page_translations::Column::PageId.eq(page_id))
        .filter(page_translations::Column::LanguageCode.eq(lang.clone()))
        .one(db)
        .await
        .map_err(db_status)?;
    if let Some(row) = existing {
        let mut a: page_translations::ActiveModel = row.into();
        a.title = Set(t.title);
        a.slug = Set(t.slug);
        a.cover_image = Set(t.cover_image);
        a.full_path = Set(t.full_path);
        a.seo = Set(seo_to_json(t.seo));
        a.updated_at = Set(Some(now));
        a.update(db).await.map_err(db_status)?;
    } else {
        page_translations::ActiveModel {
            page_id: Set(Some(page_id)),
            language_code: Set(Some(lang)),
            title: Set(t.title),
            slug: Set(t.slug),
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
        count_row, db_err, page, page_translation, sql_log, state_bare, Script,
    };
    use contentv1::delete_page_request::QueryBy as DeleteBy;
    use contentv1::delete_page_translation_request::QueryBy as DeleteTranslationBy;
    use contentv1::get_page_request::QueryBy;
    use contentv1::page_service_server::PageService as _;
    use contentv1::{
        CreatePageRequest, CreatePageTranslationRequest, DeletePageRequest,
        DeletePageTranslationRequest, GetPageRequest, PageTranslation, PageTranslationExistsRequest,
        UpdatePageRequest, UpdatePageTranslationRequest,
    };
    use proto::proto::pagination::PagingRequest;

    fn svc_of(state: &Arc<AppState>) -> PageService {
        PageService {
            state: Arc::clone(state),
        }
    }

    fn translation(lang: &str) -> PageTranslation {
        PageTranslation {
            language_code: Some(lang.into()),
            title: Some("About".into()),
            slug: Some("about".into()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn list_joins_the_translations_per_row() {
        let state = Script::new()
            .q([count_row(2)])
            .q([page(1), page(2)])
            .q([page_translation(10, 1)])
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
        assert_eq!(first.status, Some(2)); // PAGE_STATUS_PUBLISHED
        assert_eq!(first.slug.as_deref(), Some("about"));
        assert_eq!(first.translations.len(), 1);
        assert_eq!(first.available_languages, ["zh-CN"]);
        assert!(second.translations.is_empty());
        // The translations load per row, after the page.
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 4);
        assert!(log[2].contains("\"page_translations\""), "{}", log[2]);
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
            Request::new(GetPageRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let svc = svc_of(
            &Script::new()
                .q([page(5)])
                .q([page_translation(1, 5)])
                .state(),
        );
        let got = svc.get(req(Some(QueryBy::Id(5)))).await.unwrap().into_inner();
        assert_eq!(got.id, Some(5));
        assert_eq!(got.translations[0].title.as_deref(), Some("关于"));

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
            .create(Request::new(CreatePageRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        let state = Script::new()
            .q([page(9)])
            .q([page_translation(1, 9)])
            .none()
            .state();
        let svc = svc_of(&state);
        let created = svc
            .create(Request::new(CreatePageRequest {
                data: Some(contentv1::Page {
                    status: Some(2),
                    slug: Some("about".into()),
                    show_in_navigation: Some(true),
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
        assert!(log[0].starts_with("INSERT INTO \"pages\""), "{}", log[0]);
        assert!(
            log[1].starts_with("INSERT INTO \"page_translations\""),
            "{}",
            log[1]
        );
        // A failing insert surfaces as Internal.
        let svc = svc_of(&state_bare());
        let err = svc
            .create(Request::new(CreatePageRequest {
                data: Some(contentv1::Page::default()),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_patches_and_upserts_the_embedded_translations() {
        let mut written = page(4);
        written.sort_order = Some(8);
        let state = Script::new()
            .q([page(4)])
            .q([written])
            .q([page_translation(1, 4)])
            .q([page_translation(1, 4)])
            .none()
            .q([page_translation(2, 4)])
            .q([page_translation(1, 4)])
            .state();
        let svc = svc_of(&state);
        let updated = svc
            .update(Request::new(UpdatePageRequest {
                id: 4,
                data: Some(contentv1::Page {
                    status: Some(2),
                    sort_order: Some(8),
                    slug: Some("about".into()),
                    template: Some("wide".into()),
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
        assert!(log[1].starts_with("UPDATE \"pages\""), "{}", log[1]);
        assert!(
            log[2].contains(r#"WHERE "page_translations"."page_id" = $1"#),
            "{}",
            log[2]
        );
        assert!(
            log[3].starts_with("UPDATE \"page_translations\""),
            "{}",
            log[3]
        );
        assert!(
            log[5].starts_with("INSERT INTO \"page_translations\""),
            "{}",
            log[5]
        );
        assert!(log[6].starts_with("SELECT"), "{}", log[6]);

        // No data: the timestamp-only write, no translation pass.
        let state = Script::new().q([page(4)]).q([page(4)]).none().state();
        svc_of(&state)
            .update(Request::new(UpdatePageRequest {
                id: 4,
                data: None,
                ..Default::default()
            }))
            .await
            .unwrap();
        // A missing row is not found.
        let svc = svc_of(&Script::new().none().state());
        let err = svc
            .update(Request::new(UpdatePageRequest {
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
            .delete(Request::new(DeletePageRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "query_by required");

        let state = Script::new().exec(1).state();
        let svc = svc_of(&state);
        svc.delete(Request::new(DeletePageRequest {
            query_by: Some(DeleteBy::Id(4)),
        }))
        .await
        .unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"pages\""));
        // The statement failing surfaces as Internal.
        let err = svc_of(&state_bare())
            .delete(Request::new(DeletePageRequest {
                query_by: Some(DeleteBy::Id(4)),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn translation_faces_count_get_and_write() {
        // exists: the (page, language) count decides.
        let svc = svc_of(&Script::new().q([count_row(0)]).state());
        let resp = svc
            .translation_exists(Request::new(PageTranslationExistsRequest {
                page_id: 4,
                language_code: "en".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!resp.exists);
        let svc = svc_of(&Script::new().q([count_row(1)]).state());
        assert!(svc
            .translation_exists(Request::new(PageTranslationExistsRequest::default()))
            .await
            .unwrap()
            .into_inner()
            .exists);

        // get: a hit maps; a miss answers the empty message (a slug query
        // degrades to id 0).
        let svc = svc_of(&Script::new().q([page_translation(3, 4)]).state());
        let got = svc
            .get_translation(Request::new(GetPageRequest {
                query_by: Some(QueryBy::Id(4)),
                locale: Some("zh-CN".into()),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(3));
        assert_eq!(got.title.as_deref(), Some("关于"));
        let svc = svc_of(&Script::new().none().state());
        let got = svc
            .get_translation(Request::new(GetPageRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got, PageTranslation::default());

        // create: the data, the language code, and the main id are all
        // mandatory; the happy path writes one row.
        let svc = svc_of(&state_bare());
        let err = svc
            .create_translation(Request::new(CreatePageTranslationRequest {
                data: None,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");
        let svc = svc_of(&state_bare());
        let err = svc
            .create_translation(Request::new(CreatePageTranslationRequest {
                page_id: 4,
                data: Some(translation("")),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "language code is required");
        let svc = svc_of(&state_bare());
        let err = svc
            .create_translation(Request::new(CreatePageTranslationRequest {
                data: Some(translation("en")),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "post id is required");
        let svc = svc_of(&Script::new().q([page_translation(9, 4)]).state());
        let created = svc
            .create_translation(Request::new(CreatePageTranslationRequest {
                page_id: 4,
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
            Request::new(UpdatePageTranslationRequest {
                id: 3,
                allow_missing: Some(allow_missing),
                data: Some(PageTranslation {
                    page_id: Some(4),
                    ..translation("zh-CN")
                }),
                ..Default::default()
            })
        };
        // The guards.
        let svc = svc_of(&state_bare());
        let err = svc
            .update_translation(Request::new(UpdatePageTranslationRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");
        let svc = svc_of(&state_bare());
        let err = svc
            .update_translation(Request::new(UpdatePageTranslationRequest {
                data: Some(translation("")),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "language code is required");
        let svc = svc_of(&state_bare());
        let err = svc
            .update_translation(Request::new(UpdatePageTranslationRequest {
                data: Some(translation("en")),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "post id is required");

        // Missing translation without the switch: not found; with it: an
        // insert.
        let svc = svc_of(&Script::new().q([count_row(0)]).state());
        let err = svc
            .update_translation(update(false))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
        let svc = svc_of(
            &Script::new()
                .q([count_row(0)])
                .q([page_translation(3, 4)])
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
            .q([page_translation(3, 4)])
            .q([page_translation(3, 4)])
            .state();
        let svc = svc_of(&state);
        let got = svc
            .update_translation(update(false))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(3));
        assert!(sql_log(&state.db)[2].starts_with("UPDATE \"page_translations\""));
        let svc = svc_of(&Script::new().q([count_row(1)]).none().state());
        let err = svc
            .update_translation(update(false))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn translation_delete_validates_the_query_forms() {
        let del = |q: Option<DeleteTranslationBy>| {
            Request::new(DeletePageTranslationRequest { query_by: q })
        };
        let svc = svc_of(&state_bare());
        let err = svc.delete_translation(del(None)).await.unwrap_err();
        assert_eq!(err.message(), "query_by required");
        let err = svc_of(&state_bare())
            .delete_translation(del(Some(DeleteTranslationBy::Id(0))))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "id must be greater than 0");
        let err = svc_of(&state_bare())
            .delete_translation(del(Some(DeleteTranslationBy::Identifier(
                contentv1::PageTranslationIdentifier {
                    page_id: 0,
                    language_code: "en".into(),
                },
            ))))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "page id must be greater than 0");
        let err = svc_of(&state_bare())
            .delete_translation(del(Some(DeleteTranslationBy::Identifier(
                contentv1::PageTranslationIdentifier {
                    page_id: 4,
                    language_code: "".into(),
                },
            ))))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "language code is required");

        // Both modes delete.
        let state = Script::new().exec(1).exec(1).state();
        svc_of(&state)
            .delete_translation(del(Some(DeleteTranslationBy::Id(3))))
            .await
            .unwrap();
        svc_of(&state)
            .delete_translation(del(Some(DeleteTranslationBy::Identifier(
                contentv1::PageTranslationIdentifier {
                    page_id: 4,
                    language_code: "en".into(),
                },
            ))))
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
        // A delete with nothing queued surfaces as Internal.
        let err = svc_of(&state_bare())
            .delete_translation(del(Some(DeleteTranslationBy::Id(3))))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
