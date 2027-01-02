//! The comment service — moderated CRUD (PENDING gate, the guest
//! author type, the post/page content types), mirroring the
//! reference's comment_service.go.

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, Set};
use tonic::{Request, Response, Status};

use crate::data::comment_repo;
use crate::service::context::request_tenant_of;
use crate::state::{bad, db_status, forbidden, not_found, ts_to_proto, AppState};
use store::entities::{comments, site_settings};
use store::paging::fetch_paged;

use proto::proto::comment::service::v1 as commentv1;

pub(crate) fn content_type_num(name: &str) -> Option<i32> {
    Some(match name {
        "POST" => 1,
        "PAGE" => 2,
        _ => return None,
    })
}

pub(crate) fn content_type_name(v: i32) -> Option<String> {
    Some(
        match v {
            1 => "POST",
            2 => "PAGE",
            _ => return None,
        }
        .to_string(),
    )
}

pub(crate) fn author_type_num(name: &str) -> Option<i32> {
    Some(match name {
        "USER" => 1,
        "GUEST" => 2,
        _ => return None,
    })
}

pub(crate) fn author_type_name(v: i32) -> Option<String> {
    Some(
        match v {
            1 => "USER",
            2 => "GUEST",
            _ => return None,
        }
        .to_string(),
    )
}

pub(crate) fn comment_status_num(name: &str) -> Option<i32> {
    Some(match name {
        "PENDING" => 1,
        "APPROVED" => 2,
        "REJECTED" => 3,
        "SPAM" => 4,
        _ => return None,
    })
}

pub(crate) fn comment_status_name(v: i32) -> Option<String> {
    Some(
        match v {
            1 => "PENDING",
            2 => "APPROVED",
            3 => "REJECTED",
            4 => "SPAM",
            _ => return None,
        }
        .to_string(),
    )
}

/// The site-settings boolean (the newest row for the key): missing row
/// or unreadable store reads as enabled — the switch only turns things
/// off explicitly (the reference's boolSetting).
async fn bool_setting(db: &sea_orm::DatabaseConnection, key: &str) -> bool {
    use sea_orm::QueryOrder as _;
    match site_settings::Entity::find()
        .filter(site_settings::Column::Key.eq(key))
        .order_by_desc(site_settings::Column::CreatedAt)
        .one(db)
        .await
    {
        Ok(Some(s)) => s
            .value
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(true),
        _ => true,
    }
}

fn comment_proto(r: comments::Model) -> commentv1::Comment {
    commentv1::Comment {
        id: Some(r.id),
        content_type: r.content_type.as_deref().and_then(content_type_num),
        object_id: r.object_id,
        content: r.content,
        author_id: r.author_id,
        author_name: r.author_name,
        author_email: r.author_email,
        author_url: r.author_url,
        author_type: r.author_type.as_deref().and_then(author_type_num),
        status: r.status.as_deref().and_then(comment_status_num),
        ip_address: r.ip_address,
        location: r.location,
        user_agent: r.user_agent,
        detected_language: r.detected_language,
        is_spam: r.is_spam,
        is_sticky: r.is_sticky,
        reply_to_id: r.reply_to_id,
        parent_id: r.parent_id,
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

pub struct CommentService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl commentv1::comment_service_server::CommentService for CommentService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<commentv1::ListCommentResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            comments::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        Ok(Response::new(commentv1::ListCommentResponse {
            items: rows.into_iter().map(comment_proto).collect(),
            total: total as i64,
        }))
    }

    async fn count(
        &self,
        _request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<commentv1::CountCommentResponse>, Status> {
        let total = comments::Entity::find()
            .count(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(commentv1::CountCommentResponse {
            count: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<commentv1::GetCommentRequest>,
    ) -> Result<Response<commentv1::Comment>, Status> {
        let req = request.into_inner();
        let id = req.id;
        let row = comment_repo::comments_by_id(&self.state.db, id).await?;
        Ok(Response::new(comment_proto(row)))
    }

    async fn create(
        &self,
        request: Request<commentv1::CreateCommentRequest>,
    ) -> Result<Response<commentv1::Comment>, Status> {
        // The anonymous chain's tenant stamp rides the trusted inner
        // metadata; logged-in calls carry it in the operator bag.
        // Read before into_inner() consumes the request.
        let tenant_id = request_tenant_of(&request);
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        // The site comment policy (site_settings, the reference's
        // repo-level gate): enable_comments=false closes commenting for
        // everyone; allow_guest_comments=false bars guests only.
        if !bool_setting(&self.state.db, "enable_comments").await {
            return Err(forbidden("comments are disabled"));
        }
        if data.author_type == Some(commentv1::comment::AuthorType::Guest as i32)
            && !bool_setting(&self.state.db, "allow_guest_comments").await
        {
            return Err(forbidden("guest comments are disabled"));
        }
        let row = comments::ActiveModel {
            tenant_id: Set(Some(tenant_id)),
            content_type: Set(data.content_type.and_then(content_type_name)),
            object_id: Set(data.object_id),
            content: Set(Some(data.content.unwrap_or_default())),
            author_id: Set(data.author_id),
            author_name: Set(data.author_name),
            author_email: Set(data.author_email),
            author_url: Set(data.author_url),
            author_type: Set(data.author_type.and_then(author_type_name)),
            status: Set(Some(
                data.status
                    .and_then(comment_status_name)
                    .unwrap_or_else(|| "PENDING".to_string()),
            )),
            ip_address: Set(data.ip_address),
            user_agent: Set(data.user_agent),
            reply_to_id: Set(data.reply_to_id),
            parent_id: Set(data.parent_id),
            created_by: Set(data.created_by),
            created_at: Set(Some(store::now())),
            updated_at: Set(Some(store::now())),
            ..Default::default()
        }
        .insert(&self.state.db)
        .await
        .map_err(db_status)?;
        Ok(Response::new(comment_proto(row)))
    }

    async fn update(
        &self,
        request: Request<commentv1::UpdateCommentRequest>,
    ) -> Result<Response<commentv1::Comment>, Status> {
        let req = request.into_inner();
        let row = comments::Entity::find_by_id(req.id)
            .one(&self.state.db)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("comment"))?;
        let mut a: comments::ActiveModel = row.into();
        if let Some(data) = req.data {
            if let Some(v) = data.content {
                a.content = Set(Some(v));
            }
            if let Some(v) = data.is_sticky {
                a.is_sticky = Set(Some(v));
            }
        }
        a.updated_at = Set(Some(store::now()));
        let row = a.update(&self.state.db).await.map_err(db_status)?;
        Ok(Response::new(comment_proto(row)))
    }

    async fn delete(
        &self,
        request: Request<commentv1::DeleteCommentRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(commentv1::delete_comment_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        comment_repo::delete_comments(&self.state.db, id).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_type_round_trips_and_rejects_unknowns() {
        for (name, num) in [("POST", 1), ("PAGE", 2)] {
            assert_eq!(content_type_num(name), Some(num), "{name}");
            assert_eq!(content_type_name(num).as_deref(), Some(name), "{num}");
        }
        for name in ["COMMENT", "MEDIA", ""] {
            assert_eq!(content_type_num(name), None, "{name}");
        }
        for num in [0, 3, -1, 100] {
            assert_eq!(content_type_name(num), None, "{num}");
        }
    }

    #[test]
    fn author_type_round_trips_and_rejects_unknowns() {
        for (name, num) in [("USER", 1), ("GUEST", 2)] {
            assert_eq!(author_type_num(name), Some(num), "{name}");
            assert_eq!(author_type_name(num).as_deref(), Some(name), "{num}");
        }
        for name in ["ADMIN", "SYSTEM", ""] {
            assert_eq!(author_type_num(name), None, "{name}");
        }
        for num in [0, 3, -1, 100] {
            assert_eq!(author_type_name(num), None, "{num}");
        }
    }

    #[test]
    fn comment_status_round_trips_and_rejects_unknowns() {
        for (name, num) in [
            ("PENDING", 1),
            ("APPROVED", 2),
            ("REJECTED", 3),
            ("SPAM", 4),
        ] {
            assert_eq!(comment_status_num(name), Some(num), "{name}");
            assert_eq!(comment_status_name(num).as_deref(), Some(name), "{num}");
        }
        for name in ["TRASHED", "approved", ""] {
            assert_eq!(comment_status_num(name), None, "{name}");
        }
        for num in [0, 5, -1, 100] {
            assert_eq!(comment_status_name(num), None, "{num}");
        }
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use commentv1::comment_service_server::CommentService as _;
    use commentv1::delete_comment_request::QueryBy;
    use commentv1::{
        CreateCommentRequest, DeleteCommentRequest, GetCommentRequest, UpdateCommentRequest,
    };
    use proto::proto::pagination::PagingRequest;
    use store::entities::site_settings;

    fn svc_of(state: &Arc<AppState>) -> CommentService {
        CommentService {
            state: Arc::clone(state),
        }
    }

    fn comment_row(id: i64) -> comments::Model {
        comments::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: Some(0),
            content_type: Some("POST".into()),
            object_id: Some(5),
            content: Some("hello".into()),
            author_id: None,
            author_name: Some("guest".into()),
            author_email: None,
            author_url: None,
            author_type: Some("GUEST".into()),
            status: Some("PENDING".into()),
            ip_address: None,
            location: None,
            user_agent: None,
            detected_language: None,
            is_spam: Some(false),
            is_sticky: Some(false),
            reply_to_id: None,
            parent_id: None,
        }
    }

    /// A site-settings row carrying one switch value.
    fn setting(value: &str) -> site_settings::Model {
        site_settings::Model {
            id: 0,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: None,
            site_id: None,
            locale: None,
            group: None,
            key: Some("enable_comments".into()),
            value: Some(value.into()),
            r#type: None,
            label: None,
            description: None,
            placeholder: None,
            options: None,
            is_required: None,
            validation_regex: None,
        }
    }

    #[tokio::test]
    async fn bool_setting_only_turns_off_explicitly() {
        // An explicit false is the only off (case-insensitive).
        assert!(
            !bool_setting(
                &Script::new().q([setting("false")]).state().db,
                "enable_comments"
            )
            .await
        );
        assert!(
            bool_setting(
                &Script::new().q([setting("TRUE")]).state().db,
                "enable_comments"
            )
            .await
        );
        // A foreign value turns the feature off; a NULL, a missing row,
        // and an unreadable store keep it on.
        assert!(
            !bool_setting(
                &Script::new().q([setting("nope")]).state().db,
                "enable_comments"
            )
            .await
        );
        let mut null_value = setting("x");
        null_value.value = None;
        assert!(bool_setting(&Script::new().q([null_value]).state().db, "enable_comments").await);
        assert!(bool_setting(&Script::new().none().state().db, "enable_comments").await);
        assert!(bool_setting(&Script::new().q_err(db_err()).state().db, "enable_comments").await);
    }

    #[tokio::test]
    async fn list_and_count_read_the_page_and_the_aggregate() {
        let state = Script::new().q([count_row(1)]).q([comment_row(2)]).state();
        let svc = svc_of(&state);
        let resp = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 1);
        let item = &resp.items[0];
        assert_eq!(item.id, Some(2));
        assert_eq!(item.content_type, Some(1)); // POST
        assert_eq!(item.author_type, Some(2)); // GUEST
        assert_eq!(item.status, Some(1)); // PENDING
        assert_eq!(item.content.as_deref(), Some("hello"));

        let svc = svc_of(&Script::new().q([count_row(7)]).state());
        let resp = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.count, 7);
        // The page query failing answers Internal.
        let svc = svc_of(&Script::new().q_err(db_err()).state());
        let err = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
        let svc = svc_of(&Script::new().q_err(db_err()).state());
        let err = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_resolves_the_row_or_not_found() {
        let got = svc_of(&Script::new().q([comment_row(2)]).state())
            .get(Request::new(GetCommentRequest {
                id: 2,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(2));
        let err = svc_of(&Script::new().none().state())
            .get(Request::new(GetCommentRequest {
                id: 2,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "comments not found")
        );
    }

    #[tokio::test]
    async fn create_gates_the_switches_then_writes() {
        let data = |author_type: Option<i32>| {
            Request::new(CreateCommentRequest {
                data: Some(commentv1::Comment {
                    content: Some("hello".into()),
                    object_id: Some(5),
                    content_type: Some(commentv1::comment::ContentType::Post as i32),
                    author_type,
                    ..Default::default()
                }),
            })
        };
        // The guard.
        let svc = svc_of(&state_bare());
        let err = svc
            .create(Request::new(CreateCommentRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");
        // Comments closed for everyone.
        let svc = svc_of(&Script::new().q([setting("false")]).state());
        let err = svc
            .create(data(Some(commentv1::comment::AuthorType::User as i32)))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::PermissionDenied, "comments are disabled")
        );
        // Guests barred specifically.
        let svc = svc_of(
            &Script::new()
                .q([setting("true")])
                .q([setting("false")])
                .state(),
        );
        let err = svc
            .create(data(Some(commentv1::comment::AuthorType::Guest as i32)))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "guest comments are disabled");

        // The guest path passing both switches stamps the defaults (a
        // missing status lands PENDING).
        let state = Script::new()
            .q([setting("true")])
            .q([setting("true")])
            .q([comment_row(9)])
            .state();
        let svc = svc_of(&state);
        let created = svc
            .create(data(Some(commentv1::comment::AuthorType::Guest as i32)))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(created.id, Some(9));
        assert_eq!(created.status, Some(1)); // PENDING
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 3);
        assert!(log[0].contains("\"site_settings\""), "{}", log[0]);
        assert!(log[1].contains("\"site_settings\""), "{}", log[1]);
        assert!(log[2].starts_with("INSERT INTO \"comments\""), "{}", log[2]);

        // A non-guest author skips the guest switch entirely.
        let state = Script::new()
            .q([setting("true")])
            .q([comment_row(9)])
            .state();
        svc_of(&state).create(data(None)).await.unwrap();
        assert_eq!(sql_log(&state.db).len(), 2);
        // A failing insert surfaces as Internal.
        let svc = svc_of(&Script::new().q([setting("true")]).state());
        let err = svc.create(data(None)).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_patches_content_and_sticky() {
        let state = Script::new()
            .q([comment_row(2)])
            .q([comment_row(2)])
            .state();
        let svc = svc_of(&state);
        let updated = svc
            .update(Request::new(UpdateCommentRequest {
                id: 2,
                data: Some(commentv1::Comment {
                    content: Some("edited".into()),
                    is_sticky: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(updated.content.as_deref(), Some("hello")); // the RETURNING row
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains(r#""comments"."id" = $1"#), "{}", log[0]);
        assert!(log[1].starts_with("UPDATE \"comments\""), "{}", log[1]);

        // No data: still the timestamp-only write.
        let state = Script::new()
            .q([comment_row(2)])
            .q([comment_row(2)])
            .state();
        svc_of(&state)
            .update(Request::new(UpdateCommentRequest {
                id: 2,
                data: None,
                ..Default::default()
            }))
            .await
            .unwrap();
        assert_eq!(sql_log(&state.db).len(), 2);
        // A missing row is not found.
        let svc = svc_of(&Script::new().none().state());
        let err = svc
            .update(Request::new(UpdateCommentRequest {
                id: 2,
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
            .delete(Request::new(DeleteCommentRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "query_by required");

        let state = Script::new().exec(1).state();
        let svc = svc_of(&state);
        svc.delete(Request::new(DeleteCommentRequest {
            query_by: Some(QueryBy::Id(2)),
        }))
        .await
        .unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"comments\""));
        // The statement failing surfaces as Internal.
        let err = svc_of(&state_bare())
            .delete(Request::new(DeleteCommentRequest {
                query_by: Some(QueryBy::Id(2)),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
