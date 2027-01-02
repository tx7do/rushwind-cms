//! The tag service — CRUD with the translation sub-tables
//! (the reference's tag_service.go).

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use tonic::{Request, Response, Status};

use crate::data::tag_translation_repo as repo;
use crate::state::{bad, db_status, ts_to_proto, AppState};
use store::entities::{tag_translations, tags};
use store::paging::fetch_paged;

use proto::proto::content::service::v1 as contentv1;

use crate::data::{tag_repo, tag_translation_repo};
use crate::service::content_support::{seo_of, seo_to_json, status_from_i32, status_to_i32};

pub(crate) fn tag_translation_proto(r: tag_translations::Model) -> contentv1::TagTranslation {
    contentv1::TagTranslation {
        id: Some(r.id),
        tag_id: r.tag_id,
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

pub(crate) fn tag_proto(
    r: tags::Model,
    translations: Vec<tag_translations::Model>,
) -> contentv1::Tag {
    let available_languages = translations
        .iter()
        .filter_map(|t| t.language_code.clone())
        .collect();
    contentv1::Tag {
        id: Some(r.id),
        status: status_to_i32("tag", r.status),
        color: r.color,
        icon: r.icon,
        group: r.r#group,
        sort_order: r.sort_order.map(|v| v as u32),
        is_featured: r.is_featured,
        code: r.code,
        post_count: r.post_count.map(|v| v as u32),
        translations: translations
            .into_iter()
            .map(tag_translation_proto)
            .collect(),
        available_languages,
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

pub struct TagService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl contentv1::tag_service_server::TagService for TagService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<contentv1::ListTagResponse>, Status> {
        let (rows, total) =
            fetch_paged(&self.state.db, tags::Entity::find(), &request.into_inner())
                .await
                .map_err(|e| Status::internal(e.message))?;
        let mut items = Vec::with_capacity(rows.len());
        for r in rows {
            let translations = tag_translations::Entity::find()
                .filter(tag_translations::Column::TagId.eq(r.id))
                .all(&self.state.db)
                .await
                .map_err(db_status)?;
            items.push(tag_proto(r, translations));
        }
        Ok(Response::new(contentv1::ListTagResponse {
            items,
            total: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<contentv1::GetTagRequest>,
    ) -> Result<Response<contentv1::Tag>, Status> {
        let req = request.into_inner();
        let Some(contentv1::get_tag_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        let row = tag_repo::tag_by_id(&self.state.db, id).await?;
        let translations = tag_translations::Entity::find()
            .filter(tag_translations::Column::TagId.eq(row.id))
            .all(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(tag_proto(row, translations)))
    }

    async fn create(
        &self,
        request: Request<contentv1::CreateTagRequest>,
    ) -> Result<Response<contentv1::Tag>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let now = store::now();
        let row = tags::ActiveModel {
            status: Set(status_from_i32("tag", data.status.unwrap_or(1))),
            color: Set(data.color),
            icon: Set(data.icon),
            group: Set(data.group),
            sort_order: Set(data.sort_order.map(|v| v as i64)),
            is_featured: Set(data.is_featured),
            code: Set(data.code),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(&self.state.db)
        .await
        .map_err(db_status)?;
        for t in data.translations {
            tag_translations::ActiveModel {
                tag_id: Set(Some(row.id)),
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
        let translations = tag_translations::Entity::find()
            .filter(tag_translations::Column::TagId.eq(row.id))
            .all(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(tag_proto(row, translations)))
    }

    async fn update(
        &self,
        request: Request<contentv1::UpdateTagRequest>,
    ) -> Result<Response<contentv1::Tag>, Status> {
        let req = request.into_inner();
        let row = tag_repo::tag_by_id(&self.state.db, req.id).await?;
        let mut a: tags::ActiveModel = row.into();
        let embedded = req.data.as_ref().map(|d| d.translations.clone());
        if let Some(data) = req.data {
            if let Some(v) = data.status {
                a.status = Set(status_from_i32("tag", v));
            }
            if let Some(v) = data.color {
                a.color = Set(Some(v));
            }
            if let Some(v) = data.icon {
                a.icon = Set(Some(v));
            }
            if let Some(v) = data.r#group {
                a.group = Set(Some(v));
            }
            if let Some(v) = data.sort_order {
                a.sort_order = Set(Some(v as i64));
            }
            if let Some(v) = data.is_featured {
                a.is_featured = Set(Some(v));
            }
        }
        a.updated_at = Set(Some(store::now()));
        let row = a.update(&self.state.db).await.map_err(db_status)?;
        if let Some(ts) = embedded {
            let now = store::now();
            for t in ts {
                upsert_tag_translation_row(&self.state.db, row.id, t, now).await?;
            }
        }
        let translations = tag_translations::Entity::find()
            .filter(tag_translations::Column::TagId.eq(row.id))
            .all(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(tag_proto(row, translations)))
    }

    async fn delete(
        &self,
        request: Request<contentv1::DeleteTagRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(contentv1::delete_tag_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        tag_repo::delete_tag(&self.state.db, id).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn translation_exists(
        &self,
        request: Request<contentv1::TagTranslationExistsRequest>,
    ) -> Result<Response<contentv1::TagTranslationExistsResponse>, Status> {
        let req = request.into_inner();
        let exists =
            repo::tag_translation_exists(&self.state.db, req.tag_id, &req.language_code).await?;
        Ok(Response::new(contentv1::TagTranslationExistsResponse {
            exists,
        }))
    }

    async fn get_translation(
        &self,
        request: Request<contentv1::GetTagRequest>,
    ) -> Result<Response<contentv1::TagTranslation>, Status> {
        let req = request.into_inner();
        // The reference reads req.GetId(): a code query degrades to id 0
        // and thus the zero translation (a missing translation is not an
        // error — the response is simply the empty message).
        let id = match req.query_by {
            Some(contentv1::get_tag_request::QueryBy::Id(id)) => id,
            _ => 0,
        };
        let row = tag_translation_repo::get_tag_translation(
            &self.state.db,
            id,
            &req.locale.unwrap_or_default(),
        )
        .await?;
        Ok(Response::new(
            row.map(tag_translation_proto).unwrap_or_default(),
        ))
    }

    async fn create_translation(
        &self,
        request: Request<contentv1::CreateTagTranslationRequest>,
    ) -> Result<Response<contentv1::TagTranslation>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let row = repo::create_tag_translation(
            &self.state.db,
            req.tag_id,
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
        Ok(Response::new(tag_translation_proto(row)))
    }

    async fn update_translation(
        &self,
        request: Request<contentv1::UpdateTagTranslationRequest>,
    ) -> Result<Response<contentv1::TagTranslation>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let row = repo::update_tag_translation(
            &self.state.db,
            req.id,
            data.tag_id.unwrap_or(0),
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
        Ok(Response::new(tag_translation_proto(row)))
    }

    async fn delete_translation(
        &self,
        request: Request<contentv1::DeleteTagTranslationRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let query = match req.query_by {
            Some(contentv1::delete_tag_translation_request::QueryBy::Id(id)) => {
                repo::TagTranslationQuery::Id(id)
            }
            Some(contentv1::delete_tag_translation_request::QueryBy::Identifier(identifier)) => {
                repo::TagTranslationQuery::Identifier {
                    tag_id: identifier.tag_id,
                    language_code: identifier.language_code,
                }
            }
            None => return Err(bad("query_by required")),
        };
        tag_translation_repo::delete_tag_translation(&self.state.db, query).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}

/// The tag translation embedded upsert (the named-translation shape).
pub(crate) async fn upsert_tag_translation_row(
    db: &sea_orm::DatabaseConnection,
    tag_id: i64,
    t: contentv1::TagTranslation,
    now: chrono::DateTime<chrono::FixedOffset>,
) -> Result<(), Status> {
    let lang = t.language_code.clone().unwrap_or_default();
    if lang.is_empty() {
        return Ok(());
    }
    let existing = tag_translations::Entity::find()
        .filter(tag_translations::Column::TagId.eq(tag_id))
        .filter(tag_translations::Column::LanguageCode.eq(lang.clone()))
        .one(db)
        .await
        .map_err(db_status)?;
    if let Some(row) = existing {
        let mut a: tag_translations::ActiveModel = row.into();
        a.name = Set(t.name);
        a.slug = Set(t.slug);
        a.description = Set(t.description);
        a.cover_image = Set(t.cover_image);
        a.full_path = Set(t.full_path);
        a.seo = Set(seo_to_json(t.seo));
        a.updated_at = Set(Some(now));
        a.update(db).await.map_err(db_status)?;
    } else {
        tag_translations::ActiveModel {
            tag_id: Set(Some(tag_id)),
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
        count_row, db_err, sql_log, state_bare, tag, tag_translation, Script,
    };
    use contentv1::delete_tag_request::QueryBy as DeleteBy;
    use contentv1::delete_tag_translation_request::QueryBy as DeleteTranslationBy;
    use contentv1::get_tag_request::QueryBy;
    use contentv1::tag_service_server::TagService as _;
    use contentv1::{
        CreateTagRequest, CreateTagTranslationRequest, DeleteTagRequest,
        DeleteTagTranslationRequest, GetTagRequest, TagTranslation, TagTranslationExistsRequest,
        UpdateTagRequest, UpdateTagTranslationRequest,
    };
    use proto::proto::pagination::PagingRequest;

    fn svc_of(state: &Arc<AppState>) -> TagService {
        TagService {
            state: Arc::clone(state),
        }
    }

    fn translation(lang: &str) -> TagTranslation {
        TagTranslation {
            language_code: Some(lang.into()),
            name: Some("Rust".into()),
            slug: Some("rust".into()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn list_joins_the_translations_per_row() {
        let state = Script::new()
            .q([count_row(2)])
            .q([tag(1), tag(2)])
            .q([tag_translation(10, 1)])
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
        assert_eq!(first.post_count, Some(0));
        assert_eq!(first.translations.len(), 1);
        assert_eq!(first.available_languages, ["zh-CN"]);
        assert!(second.translations.is_empty());
        // The translations load per row, after the page.
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 4);
        assert!(log[2].contains("\"tag_translations\""), "{}", log[2]);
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
            Request::new(GetTagRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let svc = svc_of(
            &Script::new()
                .q([tag(5)])
                .q([tag_translation(1, 5)])
                .state(),
        );
        let got = svc.get(req(Some(QueryBy::Id(5)))).await.unwrap().into_inner();
        assert_eq!(got.id, Some(5));
        assert_eq!(got.code.as_deref(), Some("tag-5"));
        assert_eq!(got.translations[0].name.as_deref(), Some("标签"));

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
            .create(Request::new(CreateTagRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        // The stored status is the enum NAME of the proto value; an
        // unknown ordinal stores NULL without failing.
        let state = Script::new()
            .q([tag(9)])
            .q([tag_translation(1, 9)])
            .none()
            .state();
        let svc = svc_of(&state);
        let created = svc
            .create(Request::new(CreateTagRequest {
                data: Some(contentv1::Tag {
                    status: Some(2),
                    color: Some("#00ff00".into()),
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
        assert!(log[0].starts_with("INSERT INTO \"tags\""), "{}", log[0]);
        assert!(
            log[1].starts_with("INSERT INTO \"tag_translations\""),
            "{}",
            log[1]
        );
        let svc = svc_of(&Script::new().q([tag(9)]).none().state());
        svc.create(Request::new(CreateTagRequest {
            data: Some(contentv1::Tag {
                status: Some(77),
                ..Default::default()
            }),
        }))
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn update_patches_and_upserts_the_embedded_translations() {
        let mut written = tag(4);
        written.sort_order = Some(8);
        let state = Script::new()
            .q([tag(4)])
            .q([written])
            .q([tag_translation(1, 4)])
            .q([tag_translation(1, 4)])
            .none()
            .q([tag_translation(2, 4)])
            .q([tag_translation(1, 4)])
            .state();
        let svc = svc_of(&state);
        let updated = svc
            .update(Request::new(UpdateTagRequest {
                id: 4,
                data: Some(contentv1::Tag {
                    status: Some(2),
                    sort_order: Some(8),
                    color: Some("#0000ff".into()),
                    is_featured: Some(true),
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
        assert!(log[1].starts_with("UPDATE \"tags\""), "{}", log[1]);
        assert!(
            log[2].contains(r#"WHERE "tag_translations"."tag_id" = $1"#),
            "{}",
            log[2]
        );
        assert!(
            log[3].starts_with("UPDATE \"tag_translations\""),
            "{}",
            log[3]
        );
        assert!(
            log[5].starts_with("INSERT INTO \"tag_translations\""),
            "{}",
            log[5]
        );
        assert!(log[6].starts_with("SELECT"), "{}", log[6]);

        // No data: the timestamp-only write, no translation pass.
        let state = Script::new()
            .q([tag(4)])
            .q([tag(4)])
            .none()
            .state();
        svc_of(&state)
            .update(Request::new(UpdateTagRequest {
                id: 4,
                data: None,
                ..Default::default()
            }))
            .await
            .unwrap();
        // A missing row is not found.
        let svc = svc_of(&Script::new().none().state());
        let err = svc
            .update(Request::new(UpdateTagRequest {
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
            .delete(Request::new(DeleteTagRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "query_by required");

        let state = Script::new().exec(1).state();
        let svc = svc_of(&state);
        svc.delete(Request::new(DeleteTagRequest {
            query_by: Some(DeleteBy::Id(4)),
        }))
        .await
        .unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"tags\""));
        // The statement failing surfaces as Internal.
        let err = svc_of(&state_bare())
            .delete(Request::new(DeleteTagRequest {
                query_by: Some(DeleteBy::Id(4)),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn translation_faces_count_get_and_write() {
        // exists: the (tag, language) count decides.
        let svc = svc_of(&Script::new().q([count_row(0)]).state());
        let resp = svc
            .translation_exists(Request::new(TagTranslationExistsRequest {
                tag_id: 4,
                language_code: "en".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!resp.exists);
        let svc = svc_of(&Script::new().q([count_row(1)]).state());
        assert!(svc
            .translation_exists(Request::new(TagTranslationExistsRequest::default()))
            .await
            .unwrap()
            .into_inner()
            .exists);

        // get: a hit maps; a miss answers the empty message (a code query
        // degrades to id 0).
        let svc = svc_of(&Script::new().q([tag_translation(3, 4)]).state());
        let got = svc
            .get_translation(Request::new(GetTagRequest {
                query_by: Some(QueryBy::Id(4)),
                locale: Some("zh-CN".into()),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(3));
        assert_eq!(got.name.as_deref(), Some("标签"));
        let svc = svc_of(&Script::new().none().state());
        let got = svc
            .get_translation(Request::new(GetTagRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got, TagTranslation::default());

        // create: the data, the language code, and the main id are all
        // mandatory; the happy path writes one row.
        let svc = svc_of(&state_bare());
        let err = svc
            .create_translation(Request::new(CreateTagTranslationRequest {
                data: None,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");
        let svc = svc_of(&state_bare());
        let err = svc
            .create_translation(Request::new(CreateTagTranslationRequest {
                tag_id: 4,
                data: Some(translation("")),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "language code is required");
        let svc = svc_of(&state_bare());
        let err = svc
            .create_translation(Request::new(CreateTagTranslationRequest {
                data: Some(translation("en")),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "post id is required");
        let svc = svc_of(&Script::new().q([tag_translation(9, 4)]).state());
        let created = svc
            .create_translation(Request::new(CreateTagTranslationRequest {
                tag_id: 4,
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
            Request::new(UpdateTagTranslationRequest {
                id: 3,
                allow_missing: Some(allow_missing),
                data: Some(TagTranslation {
                    tag_id: Some(4),
                    ..translation("zh-CN")
                }),
                ..Default::default()
            })
        };
        // The guards.
        let svc = svc_of(&state_bare());
        let err = svc
            .update_translation(Request::new(UpdateTagTranslationRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");
        let svc = svc_of(&state_bare());
        let err = svc
            .update_translation(Request::new(UpdateTagTranslationRequest {
                data: Some(translation("")),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "language code is required");
        let svc = svc_of(&state_bare());
        let err = svc
            .update_translation(Request::new(UpdateTagTranslationRequest {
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
        let svc = svc_of(&Script::new().q([count_row(0)]).q([tag_translation(3, 4)]).state());
        let got = svc
            .update_translation(update(true))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(3));

        // Present: the row by id updates; a vanished id is not found.
        let state = Script::new()
            .q([count_row(1)])
            .q([tag_translation(3, 4)])
            .q([tag_translation(3, 4)])
            .state();
        let svc = svc_of(&state);
        let got = svc
            .update_translation(update(false))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(3));
        assert!(sql_log(&state.db)[2].starts_with("UPDATE \"tag_translations\""));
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
            Request::new(DeleteTagTranslationRequest { query_by: q })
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
                contentv1::TagTranslationIdentifier {
                    tag_id: 0,
                    language_code: "en".into(),
                },
            ))))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "tag id must be greater than 0");
        let err = svc_of(&state_bare())
            .delete_translation(del(Some(DeleteTranslationBy::Identifier(
                contentv1::TagTranslationIdentifier {
                    tag_id: 4,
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
                contentv1::TagTranslationIdentifier {
                    tag_id: 4,
                    language_code: "en".into(),
                },
            ))))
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
        // A delete with nothing queued surfaces as Internal.
        let err = svc_of(&state_bare())
            .delete_translation(del(Some(DeleteTranslationBy::Id(3))))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
