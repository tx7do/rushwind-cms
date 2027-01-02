//! The post service — CRUD with the translation sub-tables
//! (the reference's post_service.go).

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use tonic::{Request, Response, Status};

use crate::data::post_translation_repo as repo;
use crate::state::{bad, db_status, not_found, ts_to_proto, AppState};
use store::entities::{post_categories, post_tags, post_translations, posts};
use store::paging::fetch_paged;

use proto::proto::content::service::v1 as contentv1;

use crate::data::{post_repo, post_translation_repo};
use crate::service::content_support::{seo_of, seo_to_json, status_from_i32, status_to_i32};

// ── Post ─────────────────────────────────────────────────────────────

pub(crate) fn post_translation_proto(r: post_translations::Model) -> contentv1::PostTranslation {
    contentv1::PostTranslation {
        id: Some(r.id),
        post_id: r.post_id,
        language_code: r.language_code,
        title: r.title,
        slug: r.slug,
        summary: r.summary,
        content: r.content,
        original_content: r.original_content,
        full_path: r.full_path,
        word_count: r.word_count.map(|v| v as u32),
        seo: seo_of(r.seo),
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

pub(crate) fn post_proto(
    r: posts::Model,
    translations: Vec<post_translations::Model>,
    category_ids: Vec<i64>,
    tag_ids: Vec<i64>,
) -> contentv1::Post {
    let available_languages = translations
        .iter()
        .filter_map(|t| t.language_code.clone())
        .collect();
    contentv1::Post {
        id: Some(r.id),
        status: status_to_i32("post", r.status),
        editor_type: r.editor_type.as_deref().map(|_| 1),
        code: r.code,
        disallow_comment: r.disallow_comment,
        in_progress: r.in_progress,
        auto_summary: r.auto_summary,
        is_featured: r.is_featured,
        sort_order: r.sort_order.map(|v| v as u32),
        author_id: r.author_id,
        author_name: r.author_name,
        thumbnail: r.thumbnail,
        custom_fields: r
            .custom_fields
            .and_then(|j| serde_json::from_value(j).ok())
            .unwrap_or_default(),
        translations: translations
            .into_iter()
            .map(post_translation_proto)
            .collect(),
        available_languages,
        category_ids: category_ids.into_iter().collect(),
        tag_ids: tag_ids.into_iter().collect(),
        password_hash: r.password_hash,
        publish_time: r.publish_time.and_then(ts_to_proto),
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

async fn post_relations(
    db: &sea_orm::DatabaseConnection,
    post_id: i64,
) -> Result<(Vec<post_translations::Model>, Vec<i64>, Vec<i64>), Status> {
    let translations = post_translations::Entity::find()
        .filter(post_translations::Column::PostId.eq(post_id))
        .all(db)
        .await
        .map_err(db_status)?;
    let category_ids = post_categories::Entity::find()
        .filter(post_categories::Column::PostId.eq(post_id))
        .all(db)
        .await
        .map_err(db_status)?
        .into_iter()
        .map(|r| r.category_id)
        .collect();
    let tag_ids = post_tags::Entity::find()
        .filter(post_tags::Column::PostId.eq(post_id))
        .all(db)
        .await
        .map_err(db_status)?
        .into_iter()
        .map(|r| r.tag_id)
        .collect();
    Ok((translations, category_ids, tag_ids))
}

pub struct PostService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl contentv1::post_service_server::PostService for PostService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<contentv1::ListPostResponse>, Status> {
        let (rows, total) =
            fetch_paged(&self.state.db, posts::Entity::find(), &request.into_inner())
                .await
                .map_err(|e| Status::internal(e.message))?;
        let mut items = Vec::with_capacity(rows.len());
        for r in rows {
            let (translations, category_ids, tag_ids) =
                post_relations(&self.state.db, r.id).await?;
            items.push(post_proto(r, translations, category_ids, tag_ids));
        }
        Ok(Response::new(contentv1::ListPostResponse {
            items,
            total: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<contentv1::GetPostRequest>,
    ) -> Result<Response<contentv1::Post>, Status> {
        let req = request.into_inner();
        let id = match req.query_by {
            Some(contentv1::get_post_request::QueryBy::Id(id)) => id,
            Some(contentv1::get_post_request::QueryBy::Code(code)) => {
                posts::Entity::find()
                    .filter(posts::Column::Code.eq(code))
                    .one(&self.state.db)
                    .await
                    .map_err(db_status)?
                    .ok_or_else(|| not_found("post"))?
                    .id
            }
            None => return Err(bad("query_by required")),
        };
        let row = posts::Entity::find_by_id(id)
            .one(&self.state.db)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("post"))?;
        let (translations, category_ids, tag_ids) = post_relations(&self.state.db, id).await?;
        Ok(Response::new(post_proto(
            row,
            translations,
            category_ids,
            tag_ids,
        )))
    }

    async fn create(
        &self,
        request: Request<contentv1::CreatePostRequest>,
    ) -> Result<Response<contentv1::Post>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let now = store::now();
        let row = posts::ActiveModel {
            // 新建文章状态缺省落草稿（显式携带状态则照收），发布仍以
            // Update 为正式切换口
            status: Set(Some(
                data.status
                    .and_then(|v| status_from_i32("post", v))
                    .unwrap_or_else(|| "POST_STATUS_DRAFT".to_string()),
            )),
            code: Set(data.code),
            disallow_comment: Set(data.disallow_comment),
            in_progress: Set(data.in_progress),
            auto_summary: Set(data.auto_summary),
            is_featured: Set(data.is_featured),
            sort_order: Set(data.sort_order.map(|v| v as i64)),
            author_id: Set(data.author_id),
            author_name: Set(data.author_name),
            thumbnail: Set(data.thumbnail),
            password_hash: Set(data.password_hash),
            publish_time: Set(data
                .publish_time
                .and_then(|ts| crate::state::ts_from_proto(&ts))),
            custom_fields: Set((!data.custom_fields.is_empty())
                .then(|| serde_json::to_value(&data.custom_fields).ok())
                .flatten()),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(&self.state.db)
        .await
        .map_err(db_status)?;

        // Translations + relations.
        for t in data.translations {
            post_translations::ActiveModel {
                post_id: Set(Some(row.id)),
                language_code: Set(t.language_code),
                title: Set(t.title),
                slug: Set(t.slug),
                summary: Set(t.summary),
                content: Set(t.content),
                original_content: Set(t.original_content),
                full_path: Set(t.full_path),
                word_count: Set(t.word_count.map(|v| v as i64)),
                seo: Set(seo_to_json(t.seo)),
                created_at: Set(Some(now)),
                ..Default::default()
            }
            .insert(&self.state.db)
            .await
            .map_err(db_status)?;
        }
        for cid in data.category_ids {
            post_categories::Entity::insert(post_categories::ActiveModel {
                post_id: Set(row.id),
                category_id: Set(cid),
                ..Default::default()
            })
            .exec(&self.state.db)
            .await
            .map_err(db_status)?;
        }
        for tid in data.tag_ids {
            post_tags::Entity::insert(post_tags::ActiveModel {
                post_id: Set(row.id),
                tag_id: Set(tid),
                ..Default::default()
            })
            .exec(&self.state.db)
            .await
            .map_err(db_status)?;
        }

        let (translations, category_ids, tag_ids) = post_relations(&self.state.db, row.id).await?;
        Ok(Response::new(post_proto(
            row,
            translations,
            category_ids,
            tag_ids,
        )))
    }

    async fn update(
        &self,
        request: Request<contentv1::UpdatePostRequest>,
    ) -> Result<Response<contentv1::Post>, Status> {
        let req = request.into_inner();
        let row = post_repo::post_by_id(&self.state.db, req.id).await?;
        let mut a: posts::ActiveModel = row.into();
        let embedded = req.data.as_ref().map(|d| d.translations.clone());
        if let Some(data) = req.data {
            if let Some(v) = data.status {
                a.status = Set(status_from_i32("post", v));
            }
            if let Some(v) = data.code {
                a.code = Set(Some(v));
            }
            if let Some(v) = data.disallow_comment {
                a.disallow_comment = Set(Some(v));
            }
            if let Some(v) = data.in_progress {
                a.in_progress = Set(Some(v));
            }
            if let Some(v) = data.is_featured {
                a.is_featured = Set(Some(v));
            }
            if let Some(v) = data.sort_order {
                a.sort_order = Set(Some(v as i64));
            }
            if let Some(v) = data.thumbnail {
                a.thumbnail = Set(Some(v));
            }
            if let Some(v) = data.author_name {
                a.author_name = Set(Some(v));
            }
            if let Some(v) = data.password_hash {
                a.password_hash = Set(Some(v));
            }
        }
        a.updated_at = Set(Some(store::now()));
        let row = a.update(&self.state.db).await.map_err(db_status)?;
        if let Some(ts) = embedded {
            let now = store::now();
            for t in ts {
                upsert_post_translation_row(&self.state.db, row.id, t, now).await?;
            }
        }
        let (translations, category_ids, tag_ids) = post_relations(&self.state.db, row.id).await?;
        Ok(Response::new(post_proto(
            row,
            translations,
            category_ids,
            tag_ids,
        )))
    }

    async fn search_posts(
        &self,
        request: Request<contentv1::SearchPostsRequest>,
    ) -> Result<Response<contentv1::SearchPostsResponse>, Status> {
        let req = request.into_inner();
        let keyword = format!("%{}%", req.query.replace('%', ""));
        // SQL full-text fallback (the OpenSearch bridge lands with the
        // search phase): published posts whose any translation matches,
        // returned as (post_id, language, title) hits.
        let page = req.page.max(1) as u64;
        let page_size = req.page_size.clamp(1, 50) as u64;
        let offset = (page - 1) * page_size;
        let db = &self.state.db;
        use sea_orm::ConnectionTrait as _;
        let rows = db
            .query_all_raw(sea_orm::Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                r#"SELECT p.id AS post_id, t.language_code AS lang, t.title AS title,
                          COALESCE(t.summary, '') AS summary
                   FROM posts p
                   JOIN post_translations t ON t.post_id = p.id
                   WHERE p.status = 'POST_STATUS_PUBLISHED'
                     AND (t.title ILIKE $1 OR t.content ILIKE $1 OR t.summary ILIKE $1)
                     AND ($2 = '' OR t.language_code = $2)
                   ORDER BY p.created_at DESC
                   LIMIT $3 OFFSET $4"#,
                [
                    keyword.into(),
                    req.language.clone().into(),
                    (page_size as i64).into(),
                    (offset as i64).into(),
                ],
            ))
            .await
            .map_err(db_status)?;
        let items: Vec<contentv1::SearchPostHit> = rows
            .into_iter()
            .map(|r| contentv1::SearchPostHit {
                post_id: r.try_get::<i64>("", "post_id").unwrap_or(0),
                language: r.try_get::<String>("", "lang").unwrap_or_default(),
                title: r.try_get::<String>("", "title").unwrap_or_default(),
                // 摘要随行返回（2026-11 契约批次扩字段）；<mark> 高亮片段
                // 属 OpenSearch highlight，随搜索深化批次落地，暂空。
                summary: r.try_get::<String>("", "summary").unwrap_or_default(),
                highlight_fragments: Vec::new(),
            })
            .collect();
        let total = items.len() as i32;
        Ok(Response::new(contentv1::SearchPostsResponse {
            items,
            total,
        }))
    }

    async fn delete(
        &self,
        request: Request<contentv1::DeletePostRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(contentv1::delete_post_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        post_repo::delete_post(&self.state.db, id).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn translation_exists(
        &self,
        request: Request<contentv1::PostTranslationExistsRequest>,
    ) -> Result<Response<contentv1::PostTranslationExistsResponse>, Status> {
        let req = request.into_inner();
        let exists =
            repo::post_translation_exists(&self.state.db, req.post_id, &req.language_code).await?;
        Ok(Response::new(contentv1::PostTranslationExistsResponse {
            exists,
        }))
    }

    async fn get_translation(
        &self,
        request: Request<contentv1::GetPostRequest>,
    ) -> Result<Response<contentv1::PostTranslation>, Status> {
        let req = request.into_inner();
        // The reference reads req.GetId(): a code query degrades to id 0
        // and thus the zero translation (a missing translation is not an
        // error — the response is simply the empty message).
        let id = match req.query_by {
            Some(contentv1::get_post_request::QueryBy::Id(id)) => id,
            _ => 0,
        };
        let row = post_translation_repo::get_post_translation(
            &self.state.db,
            id,
            &req.locale.unwrap_or_default(),
        )
        .await?;
        Ok(Response::new(
            row.map(post_translation_proto).unwrap_or_default(),
        ))
    }

    async fn create_translation(
        &self,
        request: Request<contentv1::CreatePostTranslationRequest>,
    ) -> Result<Response<contentv1::PostTranslation>, Status> {
        // The ES reindex enqueue the reference performs after every
        // translation mutation (enqueuePostReindex) is skipped: no
        // OpenSearch bridge in this port yet (known backlog).
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let row = repo::create_post_translation(
            &self.state.db,
            req.post_id,
            repo::PostTranslationFields {
                language_code: data.language_code,
                title: data.title,
                slug: data.slug,
                summary: data.summary,
                content: data.content,
                original_content: data.original_content,
                full_path: data.full_path,
                seo: seo_to_json(data.seo),
                created_by: data.created_by,
            },
        )
        .await?;
        Ok(Response::new(post_translation_proto(row)))
    }

    async fn update_translation(
        &self,
        request: Request<contentv1::UpdatePostTranslationRequest>,
    ) -> Result<Response<contentv1::PostTranslation>, Status> {
        // ES reindex enqueue skipped (see create_translation).
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let row = post_translation_repo::update_post_translation(
            &self.state.db,
            req.id,
            data.post_id.unwrap_or(0),
            // update_mask is accepted but not applied, like the other
            // update faces of this port.
            repo::PostTranslationFields {
                language_code: data.language_code,
                title: data.title,
                slug: data.slug,
                summary: data.summary,
                content: data.content,
                original_content: data.original_content,
                full_path: data.full_path,
                seo: seo_to_json(data.seo),
                created_by: data.created_by,
            },
            req.allow_missing.unwrap_or(false),
        )
        .await?;
        Ok(Response::new(post_translation_proto(row)))
    }

    async fn delete_translation(
        &self,
        request: Request<contentv1::DeletePostTranslationRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        // ES reindex enqueue skipped (see create_translation).
        let req = request.into_inner();
        let query = match req.query_by {
            Some(contentv1::delete_post_translation_request::QueryBy::Id(id)) => {
                repo::PostTranslationQuery::Id(id)
            }
            Some(contentv1::delete_post_translation_request::QueryBy::Identifier(identifier)) => {
                repo::PostTranslationQuery::Identifier {
                    post_id: identifier.post_id,
                    language_code: identifier.language_code,
                }
            }
            None => return Err(bad("query_by required")),
        };
        post_translation_repo::delete_post_translation(&self.state.db, query).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}

/// The embedded-array translation upsert shared by the update faces
/// (the reference's repo semantics): a (main id, language) row is
/// updated in place, a missing language inserts fresh.
pub(crate) async fn upsert_post_translation_row(
    db: &sea_orm::DatabaseConnection,
    post_id: i64,
    t: contentv1::PostTranslation,
    now: chrono::DateTime<chrono::FixedOffset>,
) -> Result<(), Status> {
    let lang = t.language_code.clone().unwrap_or_default();
    if lang.is_empty() {
        return Ok(());
    }
    let existing = post_translations::Entity::find()
        .filter(post_translations::Column::PostId.eq(post_id))
        .filter(post_translations::Column::LanguageCode.eq(lang.clone()))
        .one(db)
        .await
        .map_err(db_status)?;
    if let Some(row) = existing {
        let mut a: post_translations::ActiveModel = row.into();
        a.title = Set(t.title);
        a.slug = Set(t.slug);
        a.summary = Set(t.summary);
        a.content = Set(t.content);
        a.full_path = Set(t.full_path);
        a.seo = Set(seo_to_json(t.seo));
        a.updated_at = Set(Some(now));
        a.update(db).await.map_err(db_status)?;
    } else {
        post_translations::ActiveModel {
            post_id: Set(Some(post_id)),
            language_code: Set(Some(lang)),
            title: Set(t.title),
            slug: Set(t.slug),
            summary: Set(t.summary),
            content: Set(t.content),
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
        count_row, db_err, post, post_category, post_tag, post_translation, sql_log, state_bare,
        Script,
    };
    use contentv1::delete_post_request::QueryBy as DeleteBy;
    use contentv1::delete_post_translation_request::QueryBy as DeleteTranslationBy;
    use contentv1::get_post_request::QueryBy;
    use contentv1::post_service_server::PostService as _;
    use contentv1::{
        CreatePostRequest, CreatePostTranslationRequest, DeletePostRequest,
        DeletePostTranslationRequest, GetPostRequest, PostTranslation,
        PostTranslationExistsRequest, SearchPostsRequest, UpdatePostRequest,
        UpdatePostTranslationRequest,
    };
    use proto::proto::pagination::PagingRequest;
    use std::collections::BTreeMap;

    fn svc_of(state: &Arc<AppState>) -> PostService {
        PostService {
            state: Arc::clone(state),
        }
    }

    fn search_hit(post_id: i64) -> BTreeMap<String, sea_orm::Value> {
        BTreeMap::from([
            ("post_id".to_string(), sea_orm::Value::BigInt(Some(post_id))),
            (
                "lang".to_string(),
                sea_orm::Value::String(Some("zh-CN".to_string())),
            ),
            (
                "title".to_string(),
                sea_orm::Value::String(Some("标题".to_string())),
            ),
            (
                "summary".to_string(),
                sea_orm::Value::String(Some("摘要".to_string())),
            ),
        ])
    }

    #[tokio::test]
    async fn list_maps_the_rows_with_their_relations() {
        let state = Script::new()
            .q([count_row(2)])
            .q([post(1), post(2)])
            .q([post_translation(10, 1)])
            .q([post_category(11, 1, 7)])
            .q([post_tag(12, 1, 9)])
            .none()
            .none()
            .none()
            .state();
        let svc = svc_of(&state);
        let resp = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 2);
        let first = &resp.items[0];
        assert_eq!(first.id, Some(1));
        assert_eq!(first.status, Some(2)); // POST_STATUS_PUBLISHED
        assert_eq!(first.available_languages, ["zh-CN"]);
        assert_eq!(first.category_ids, [7]);
        assert_eq!(first.tag_ids, [9]);
        assert!(resp.items[1].translations.is_empty());
        // The relations load per row, after the page.
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 8);
        assert!(log[2].contains("\"post_translations\""), "{}", log[2]);
        assert!(log[3].contains("\"post_categories\""), "{}", log[3]);
        assert!(log[4].contains("\"post_tags\""), "{}", log[4]);
        // The page query failing answers Internal.
        let svc = svc_of(&Script::new().q_err(db_err()).state());
        let err = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_resolves_by_id_or_code_and_refuses_the_rest() {
        let req = |q: Option<QueryBy>| {
            Request::new(GetPostRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let state = Script::new()
            .q([post(5)])
            .q([post_translation(1, 5)])
            .q([post_category(2, 5, 7)])
            .q([post_tag(3, 5, 9)])
            .state();
        let got = svc_of(&state)
            .get(req(Some(QueryBy::Id(5))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(5));
        assert_eq!(got.translations[0].title.as_deref(), Some("标题"));
        assert_eq!(got.category_ids, [7]);

        // The by-code lookup resolves the row first, then reloads it by id.
        let state = Script::new()
            .q([post(5)])
            .q([post(5)])
            .none()
            .none()
            .none()
            .state();
        svc_of(&state)
            .get(req(Some(QueryBy::Code("post-5".into()))))
            .await
            .unwrap();

        let svc = svc_of(&state_bare());
        let err = svc.get(req(None)).await.unwrap_err();
        assert_eq!(err.message(), "query_by required");
        // A code miss and an id miss are both not-found.
        let err = svc_of(&Script::new().none().state())
            .get(req(Some(QueryBy::Code("x".into()))))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
        let err = svc_of(&Script::new().none().state())
            .get(req(Some(QueryBy::Id(9))))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn create_writes_the_row_then_the_translations_and_links() {
        let data = || {
            contentv1::Post {
                status: Some(1), // DRAFT
                code: Some("post-9".into()),
                author_id: Some(7),
                author_name: Some("admin".into()),
                translations: vec![PostTranslation {
                    language_code: Some("en".into()),
                    title: Some("Hello".into()),
                    ..Default::default()
                }],
                category_ids: vec![3],
                tag_ids: vec![4],
                ..Default::default()
            }
        };
        let svc = svc_of(&state_bare());
        let err = svc
            .create(Request::new(CreatePostRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        // The post insert, one translation insert, one link insert per
        // family (all through RETURNING), then the relations reload.
        let state = Script::new()
            .q([post(9)])
            .q([post_translation(1, 9)])
            .q([post_category(2, 9, 3)])
            .q([post_tag(3, 9, 4)])
            .q([post_translation(1, 9)])
            .q([post_category(2, 9, 3)])
            .q([post_tag(3, 9, 4)])
            .state();
        let svc = svc_of(&state);
        let created = svc
            .create(Request::new(CreatePostRequest { data: Some(data()) }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(created.id, Some(9));
        assert_eq!(created.category_ids, [3]);
        assert_eq!(created.tag_ids, [4]);
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 7);
        assert!(log[0].starts_with("INSERT INTO \"posts\""), "{}", log[0]);
        assert!(
            log[1].starts_with("INSERT INTO \"post_translations\""),
            "{}",
            log[1]
        );
        assert!(
            log[2].starts_with("INSERT INTO \"post_categories\""),
            "{}",
            log[2]
        );
        assert!(
            log[3].starts_with("INSERT INTO \"post_tags\""),
            "{}",
            log[3]
        );
        // A failing insert surfaces as Internal.
        let svc = svc_of(&state_bare());
        let err = svc
            .create(Request::new(CreatePostRequest { data: Some(data()) }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_patches_and_upserts_the_embedded_translations() {
        let state = Script::new()
            .q([post(4)])
            .q([post(4)])
            .q([post_translation(1, 4)])
            .q([post_translation(1, 4)])
            .none()
            .q([post_translation(2, 4)])
            .q([post_translation(1, 4)])
            .none()
            .none()
            .none()
            .state();
        let svc = svc_of(&state);
        let updated = svc
            .update(Request::new(UpdatePostRequest {
                id: 4,
                data: Some(contentv1::Post {
                    status: Some(2),
                    code: Some("post-4".into()),
                    is_featured: Some(false),
                    // The known language updates in place; a new one
                    // inserts; the empty one is skipped.
                    translations: vec![
                        PostTranslation {
                            language_code: Some("zh-CN".into()),
                            title: Some("新".into()),
                            ..Default::default()
                        },
                        PostTranslation {
                            language_code: Some("".into()),
                            ..Default::default()
                        },
                        PostTranslation {
                            language_code: Some("en".into()),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(updated.status, Some(2));
        let log = sql_log(&state.db);
        // find, update, then per translation (find + write), then the reload.
        assert_eq!(log.len(), 9);
        assert!(log[1].starts_with("UPDATE \"posts\""), "{}", log[1]);
        assert!(
            log[2].contains(r#""post_translations"."post_id""#),
            "{}",
            log[2]
        );
        assert!(
            log[3].starts_with("UPDATE \"post_translations\""),
            "{}",
            log[3]
        );
        assert!(
            log[5].starts_with("INSERT INTO \"post_translations\""),
            "{}",
            log[5]
        );
        assert!(log[6].starts_with("SELECT"), "{}", log[6]);

        // No data: the timestamp-only write.
        let state = Script::new()
            .q([post(4)])
            .q([post(4)])
            .none()
            .none()
            .none()
            .state();
        svc_of(&state)
            .update(Request::new(UpdatePostRequest {
                id: 4,
                data: None,
                ..Default::default()
            }))
            .await
            .unwrap();
        // A missing row is not found.
        let err = svc_of(&Script::new().none().state())
            .update(Request::new(UpdatePostRequest {
                id: 4,
                data: None,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn search_posts_maps_the_raw_rows() {
        let state = Script::new().q([search_hit(5)]).state();
        let svc = svc_of(&state);
        let resp = svc
            .search_posts(Request::new(SearchPostsRequest {
                query: "标题".into(),
                language: "zh-CN".into(),
                page: 2,
                page_size: 10,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 1);
        let hit = &resp.items[0];
        assert_eq!(hit.post_id, 5);
        assert_eq!(hit.language, "zh-CN");
        assert_eq!(hit.title, "标题");
        assert_eq!(hit.summary, "摘要");
        assert!(hit.highlight_fragments.is_empty());
        // The raw fallback rides the ILIKE join over published posts.
        let log = sql_log(&state.db);
        assert!(log[0].contains("ILIKE"), "{}", log[0]);
        assert!(log[0].contains("FROM posts"), "{}", log[0]);

        // No hits: an empty page.
        let svc = svc_of(&Script::new().none().state());
        let resp = svc
            .search_posts(Request::new(SearchPostsRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.items.is_empty());
        assert_eq!(resp.total, 0);
        // The query failing answers Internal.
        let svc = svc_of(&Script::new().q_err(db_err()).state());
        let err = svc
            .search_posts(Request::new(SearchPostsRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn delete_requires_the_id_discriminator() {
        let svc = svc_of(&state_bare());
        let err = svc
            .delete(Request::new(DeletePostRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "query_by required");
        let state = Script::new().exec(1).state();
        svc_of(&state)
            .delete(Request::new(DeletePostRequest {
                query_by: Some(DeleteBy::Id(4)),
            }))
            .await
            .unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"posts\""));
        // The statement failing surfaces as Internal.
        let err = svc_of(&state_bare())
            .delete(Request::new(DeletePostRequest {
                query_by: Some(DeleteBy::Id(4)),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn translation_faces_count_get_and_write() {
        // exists: the (post, language) count decides.
        let svc = svc_of(&Script::new().q([count_row(1)]).state());
        let resp = svc
            .translation_exists(Request::new(PostTranslationExistsRequest {
                post_id: 4,
                language_code: "en".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.exists);
        let svc = svc_of(&Script::new().q([count_row(0)]).state());
        assert!(
            !svc.translation_exists(Request::new(PostTranslationExistsRequest::default()))
                .await
                .unwrap()
                .into_inner()
                .exists
        );

        // get: a hit maps; a miss answers the empty message (a code query
        // degrades to id 0).
        let svc = svc_of(&Script::new().q([post_translation(3, 4)]).state());
        let got = svc
            .get_translation(Request::new(GetPostRequest {
                query_by: Some(QueryBy::Id(4)),
                locale: Some("zh-CN".into()),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(3));
        let svc = svc_of(&Script::new().none().state());
        let got = svc
            .get_translation(Request::new(GetPostRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got, PostTranslation::default());

        // create: the data rides the repo (which validates); the happy
        // path writes one row.
        let svc = svc_of(&state_bare());
        let err = svc
            .create_translation(Request::new(CreatePostTranslationRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");
        let svc = svc_of(&Script::new().q([post_translation(9, 4)]).state());
        let created = svc
            .create_translation(Request::new(CreatePostTranslationRequest {
                post_id: 4,
                data: Some(PostTranslation {
                    language_code: Some("en".into()),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(created.id, Some(9));
    }

    #[tokio::test]
    async fn translation_update_follows_the_allow_missing_switch() {
        let update = |allow_missing: bool| {
            Request::new(UpdatePostTranslationRequest {
                id: 3,
                allow_missing: Some(allow_missing),
                data: Some(PostTranslation {
                    post_id: Some(4),
                    language_code: Some("zh-CN".into()),
                    title: Some("T".into()),
                    ..Default::default()
                }),
                ..Default::default()
            })
        };
        // The guard.
        let svc = svc_of(&state_bare());
        let err = svc
            .update_translation(Request::new(UpdatePostTranslationRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");
        // Missing translation without the switch: not found; with it: an
        // insert.
        let err = svc_of(&Script::new().q([count_row(0)]).state())
            .update_translation(update(false))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
        let got = svc_of(
            &Script::new()
                .q([count_row(0)])
                .q([post_translation(3, 4)])
                .state(),
        )
        .update_translation(update(true))
        .await
        .unwrap()
        .into_inner();
        assert_eq!(got.id, Some(3));
        // Present: the row by id updates; a vanished id is not found.
        let state = Script::new()
            .q([count_row(1)])
            .q([post_translation(3, 4)])
            .q([post_translation(3, 4)])
            .state();
        let got = svc_of(&state)
            .update_translation(update(false))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(3));
        assert!(sql_log(&state.db)[2].starts_with("UPDATE \"post_translations\""));
        let err = svc_of(&Script::new().q([count_row(1)]).none().state())
            .update_translation(update(false))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn translation_delete_validates_the_query_forms() {
        let del = |q: Option<DeleteTranslationBy>| {
            Request::new(DeletePostTranslationRequest { query_by: q })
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
                contentv1::PostTranslationIdentifier {
                    post_id: 0,
                    language_code: "en".into(),
                },
            ))))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "post id must be greater than 0");
        let err = svc_of(&state_bare())
            .delete_translation(del(Some(DeleteTranslationBy::Identifier(
                contentv1::PostTranslationIdentifier {
                    post_id: 4,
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
                contentv1::PostTranslationIdentifier {
                    post_id: 4,
                    language_code: "en".into(),
                },
            ))))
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
    }
}
