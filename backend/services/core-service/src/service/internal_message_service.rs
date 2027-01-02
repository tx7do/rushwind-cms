//! The internal-message service — the complete message face: the
//! send flow (message row → recipient rows), the CRUD over sys
//! messages and the revoke, mirroring the reference's
//! internal_message_service.go.

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set, TransactionTrait};
use tonic::{Request, Response, Status};

use crate::data::internal_message_repo;
use crate::service::context::{
    operator_of, optional_operator_user_id, tenant_of as request_tenant_of,
};
use crate::state::{bad, db_status, forbidden, not_found, ts_to_proto, AppState};
use store::entities::{
    internal_message_categories, internal_message_recipients, internal_messages,
};
use store::paging::fetch_paged;

use crate::service::internal_message_recipient_service::recipient_proto;
use proto::proto::internal_message::service::v1 as imv1;

fn message_status_num(name: &str) -> Option<i32> {
    Some(match name {
        "DRAFT" => 0,
        "PUBLISHED" => 1,
        "SCHEDULED" => 2,
        "REVOKED" => 3,
        "ARCHIVED" => 5,
        "DELETED" => 6,
        _ => return None,
    })
}

fn message_status_name(v: i32) -> Option<&'static str> {
    Some(match v {
        0 => "DRAFT",
        1 => "PUBLISHED",
        2 => "SCHEDULED",
        3 => "REVOKED",
        5 => "ARCHIVED",
        6 => "DELETED",
        _ => return None,
    })
}

fn message_type_num(name: &str) -> Option<i32> {
    Some(match name {
        "NOTIFICATION" => 0,
        "PRIVATE" => 1,
        "GROUP" => 2,
        _ => return None,
    })
}

fn message_type_name(v: i32) -> Option<&'static str> {
    Some(match v {
        0 => "NOTIFICATION",
        1 => "PRIVATE",
        2 => "GROUP",
        _ => return None,
    })
}
fn message_proto(r: internal_messages::Model) -> imv1::InternalMessage {
    imv1::InternalMessage {
        id: Some(r.id),
        title: r.title,
        content: r.content,
        sender_id: Some(r.sender_id),
        category_id: r.category_id,
        status: r.status.as_deref().and_then(message_status_num),
        r#type: r.r#type.as_deref().and_then(message_type_num),
        tenant_id: r.tenant_id,
        created_by: r.created_by,
        updated_by: r.updated_by,
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

/// 分类名回填（参照 enrichRelations 的 CategoryName 面；best-effort）。
async fn bind_category_names(state: &AppState, items: &mut [imv1::InternalMessage]) {
    let ids: std::collections::BTreeSet<i64> = items.iter().filter_map(|m| m.category_id).collect();
    if ids.is_empty() {
        return;
    }
    let categories: std::collections::HashMap<i64, String> =
        internal_message_categories::Entity::find()
            .filter(internal_message_categories::Column::Id.is_in(ids))
            .all(&state.db)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|c| c.name.map(|n| (c.id, n)))
            .collect();
    for m in items {
        if let Some(cid) = m.category_id {
            m.category_name = categories.get(&cid).cloned();
        }
    }
}

pub struct InternalMessageService {
    pub state: Arc<AppState>,
}

/// The Create row shape of the reference's internalMessageRepo: fields
/// are set nillable from the submitted DTO, `sender_id` always (0 when
/// the client omitted it, the column is NOT NULL), `created_at` always,
/// and an explicit id only when the DTO carries one.
fn internal_message_insert_model(
    data: imv1::InternalMessage,
    created_by: Option<i64>,
    now: chrono::DateTime<chrono::FixedOffset>,
) -> internal_messages::ActiveModel {
    let mut m = internal_messages::ActiveModel {
        tenant_id: Set(data.tenant_id),
        title: Set(data.title),
        content: Set(data.content),
        sender_id: Set(data.sender_id.unwrap_or(0)),
        category_id: Set(data.category_id),
        status: Set(data
            .status
            .and_then(message_status_name)
            .map(str::to_string)),
        r#type: Set(data.r#type.and_then(message_type_name).map(str::to_string)),
        created_by: Set(created_by),
        created_at: Set(Some(now)),
        ..Default::default()
    };
    if let Some(id) = data.id {
        m.id = Set(id);
    }
    m
}

#[async_trait::async_trait]
impl imv1::internal_message_service_server::InternalMessageService for InternalMessageService {
    async fn list_message(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<imv1::ListInternalMessageResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            internal_messages::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        let mut items: Vec<imv1::InternalMessage> = rows.into_iter().map(message_proto).collect();
        bind_category_names(&self.state, &mut items).await;
        Ok(Response::new(imv1::ListInternalMessageResponse {
            items,
            total: total as i64,
        }))
    }

    async fn get_message(
        &self,
        request: Request<imv1::GetInternalMessageRequest>,
    ) -> Result<Response<imv1::InternalMessage>, Status> {
        let req = request.into_inner();
        let Some(imv1::get_internal_message_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        let row = internal_message_repo::internal_messages_by_id(&self.state.db, id).await?;
        let mut message = message_proto(row);
        bind_category_names(&self.state, std::slice::from_mut(&mut message)).await;
        Ok(Response::new(message))
    }

    async fn create_message(
        &self,
        request: Request<imv1::CreateInternalMessageRequest>,
    ) -> Result<Response<imv1::InternalMessage>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("invalid parameter"));
        };
        let created_by = data.created_by;
        let row = internal_message_insert_model(data, created_by, store::now())
            .insert(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(message_proto(row)))
    }

    async fn update_message(
        &self,
        request: Request<imv1::UpdateInternalMessageRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let tenant_id = request_tenant_of(&request);
        let operator_id = optional_operator_user_id(&request);
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("invalid parameter"));
        };
        let existing = internal_messages::Entity::find_by_id(req.id)
            .one(&self.state.db)
            .await
            .map_err(db_status)?;
        if existing.is_none() {
            // allow_missing: the create fallback reuses the submitted
            // data with created_by taking updated_by's value (the
            // reference's swap). Without allow_missing the reference's
            // bulk update simply affects no rows — a silent success.
            if req.allow_missing.unwrap_or(false) {
                let created_by = data.updated_by;
                internal_message_insert_model(data, created_by, store::now())
                    .insert(&self.state.db)
                    .await
                    .map_err(db_status)?;
            }
            return Ok(Response::new(pbjson_types::Empty {}));
        }
        let row = existing.unwrap();
        // The reference's tenant predicate applies for named tenants
        // only; a cross-tenant bulk update affects no rows (silent
        // success there, matching the port below).
        if tenant_id > 0 && row.tenant_id.unwrap_or(0) != tenant_id {
            return Ok(Response::new(pbjson_types::Empty {}));
        }

        let mut a: internal_messages::ActiveModel = row.into();
        if let Some(v) = data.title {
            a.title = Set(Some(v));
        }
        if let Some(v) = data.content {
            a.content = Set(Some(v));
        }
        if let Some(v) = data.sender_id {
            a.sender_id = Set(v);
        }
        if let Some(v) = data.category_id {
            a.category_id = Set(Some(v));
        }
        if let Some(v) = data.status.and_then(message_status_name) {
            a.status = Set(Some(v.to_string()));
        }
        if let Some(v) = data.r#type.and_then(message_type_name) {
            a.r#type = Set(Some(v.to_string()));
        }
        a.updated_at = Set(Some(store::now()));
        // updated_by is forced from the caller identity, the client
        // value is ignored (the reference's viewer rule).
        if operator_id > 0 {
            a.updated_by = Set(Some(operator_id));
        }
        a.update(&self.state.db).await.map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn delete_message(
        &self,
        request: Request<imv1::DeleteInternalMessageRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let tenant_id = request_tenant_of(&request);
        let req = request.into_inner();
        let Some(imv1::delete_internal_message_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        if id == 0 {
            return Err(bad("invalid parameter"));
        }

        // 消息体删除与收件人级联清理同一事务提交（参照仓的 Tx +
        // CleanByMessageID）；按 id（及具名租户域）删除，未命中时参照
        // 仓的批量删除是静默 no-op，这里同样不报 not found。
        let txn = self.state.db.begin().await.map_err(db_status)?;
        let mut del =
            internal_messages::Entity::delete_many().filter(internal_messages::Column::Id.eq(id));
        if tenant_id > 0 {
            del = del.filter(internal_messages::Column::TenantId.eq(tenant_id));
        }
        del.exec(&txn).await.map_err(db_status)?;
        internal_message_recipients::Entity::delete_many()
            .filter(internal_message_recipients::Column::MessageId.eq(id))
            .exec(&txn)
            .await
            .map_err(db_status)?;
        txn.commit().await.map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn send_message(
        &self,
        request: Request<imv1::SendMessageRequest>,
    ) -> Result<Response<imv1::SendMessageResponse>, Status> {
        let sender_id = operator_of(&request)?;
        let req = request.into_inner();
        let target_all = req.target_all.unwrap_or(false);
        if req.target_user_ids.is_empty() && !target_all {
            return Err(bad("recipients required"));
        }
        let now = store::now();
        // The message row.
        let msg = internal_messages::ActiveModel {
            title: Set(Some(req.title.clone().unwrap_or_default())),
            content: Set(Some(req.content.clone())),
            sender_id: Set(sender_id),
            category_id: Set(req.category_id),
            status: Set(Some("SENT".to_string())),
            r#type: Set(Some("NOTIFICATION".to_string())),
            tenant_id: Set(Some(0)),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(&self.state.db)
        .await
        .map_err(db_status)?;

        // Recipient set: explicit targets, or every user (broadcast).
        let targets: Vec<i64> = if target_all {
            use sea_orm::QueryFilter;
            store::entities::sys_users::Entity::find()
                .filter(store::entities::sys_users::Column::Status.eq("NORMAL"))
                .all(&self.state.db)
                .await
                .map_err(db_status)?
                .into_iter()
                .map(|u| u.id)
                .collect()
        } else {
            req.target_user_ids.clone()
        };
        // The recipient rows + the SSE payload list (returned via the
        // response metadata so the BFF hub can fan out without a
        // re-query).
        let mut events: Vec<serde_json::Value> = Vec::new();
        for uid in targets {
            let row = internal_message_recipients::ActiveModel {
                message_id: Set(Some(msg.id)),
                recipient_user_id: Set(Some(uid)),
                status: Set(Some("RECEIVED".to_string())),
                tenant_id: Set(Some(0)),
                received_at: Set(Some(now)),
                ..Default::default()
            }
            .insert(&self.state.db)
            .await
            .map_err(db_status)?;
            let proto = recipient_proto(row);
            events.push(serde_json::json!({
                "uid": uid,
                "payload": {
                    "id": proto.id,
                    "messageId": proto.message_id,
                    "recipientUserId": proto.recipient_user_id,
                    "status": "RECEIVED",
                    "title": req.title,
                    "content": req.content,
                    "receivedAt": proto.received_at.map(|ts| {
                        serde_json::json!({"seconds": ts.seconds, "nanos": ts.nanos})
                    }),
                },
            }));
        }

        // The event list rides a response metadata key — base64 of the
        // JSON array, because gRPC metadata is header-shaped: raw UTF-8
        // (Chinese titles/contents) would ride as obs-text and the BFF's
        // ASCII-only read would drop the whole fan-out.
        let wire =
            serde_json::to_string(&events).map_err(|_| Status::internal("sse payload encode"))?;
        use base64::Engine as _;
        let mut resp = Response::new(imv1::SendMessageResponse { message_id: msg.id });
        resp.metadata_mut().insert(
            "x-sse-payload",
            base64::engine::general_purpose::STANDARD
                .encode(wire)
                .parse()
                .map_err(|_| Status::internal("payload header"))?,
        );
        Ok(resp)
    }

    async fn revoke_message(
        &self,
        request: Request<imv1::RevokeMessageRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        // 仅消息发送者本人（或平台上下文）可撤销消息体，防止跨租户/
        // 越权删除他人消息；操作者身份只认元数据里的登录态。
        let operator_id = operator_of(&request)?;
        let is_platform = request
            .metadata()
            .get("x-tenant-id")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0)
            == 0;
        let req = request.into_inner();

        let txn = self.state.db.begin().await.map_err(db_status)?;
        let msg = internal_messages::Entity::find_by_id(req.message_id)
            .one(&txn)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("internal message"))?;
        if !is_platform && msg.sender_id != operator_id {
            return Err(forbidden("only the sender can revoke this message"));
        }

        // 删消息体 + 级联清理该消息的收件人收件箱行（同一事务，避免悬
        // 空收件行指向已删除的消息体）。
        internal_messages::Entity::delete_by_id(msg.id)
            .exec(&txn)
            .await
            .map_err(db_status)?;
        internal_message_recipients::Entity::delete_many()
            .filter(internal_message_recipients::Column::MessageId.eq(req.message_id))
            .exec(&txn)
            .await
            .map_err(db_status)?;
        txn.commit().await.map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_status_round_trips_and_rejects_unknowns() {
        for (name, num) in [
            ("DRAFT", 0),
            ("PUBLISHED", 1),
            ("SCHEDULED", 2),
            ("REVOKED", 3),
            ("ARCHIVED", 5),
            ("DELETED", 6),
        ] {
            assert_eq!(message_status_num(name), Some(num), "{name}");
            assert_eq!(message_status_name(num), Some(name), "{num}");
        }
        // The gap ordinal (4) and everything off the table reject.
        for num in [4, 7, -1, 100] {
            assert_eq!(message_status_name(num), None, "{num}");
        }
        for name in ["REMOVED", "published", ""] {
            assert_eq!(message_status_num(name), None, "{name}");
        }
    }

    #[test]
    fn message_type_round_trips_and_rejects_unknowns() {
        for (name, num) in [("NOTIFICATION", 0), ("PRIVATE", 1), ("GROUP", 2)] {
            assert_eq!(message_type_num(name), Some(num), "{name}");
            assert_eq!(message_type_name(num), Some(name), "{num}");
        }
        for num in [3, -1, 100] {
            assert_eq!(message_type_name(num), None, "{num}");
        }
        for name in ["BROADCAST", "notification", ""] {
            assert_eq!(message_type_num(name), None, "{name}");
        }
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use proto::proto::internal_message::service::v1::internal_message_service_server::InternalMessageService as _;
    use proto::proto::internal_message::service::v1::{
        CreateInternalMessageRequest, DeleteInternalMessageRequest, GetInternalMessageRequest,
        InternalMessage as MessageData, RevokeMessageRequest, SendMessageRequest,
        UpdateInternalMessageRequest,
    };
    use proto::proto::pagination::PagingRequest;
    use std::sync::Arc;

    fn msg_row(id: i64, category: Option<i64>) -> internal_messages::Model {
        internal_messages::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: Some(0),
            title: Some(format!("标题{id}")),
            content: Some("正文".into()),
            sender_id: 7,
            category_id: category,
            status: Some("PUBLISHED".into()),
            r#type: Some("NOTIFICATION".into()),
        }
    }

    fn rcpt_row(id: i64, message_id: i64, uid: i64) -> internal_message_recipients::Model {
        internal_message_recipients::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            tenant_id: Some(0),
            message_id: Some(message_id),
            recipient_user_id: Some(uid),
            status: Some("RECEIVED".into()),
            received_at: None,
            read_at: None,
        }
    }

    fn cat_row(id: i64) -> internal_message_categories::Model {
        internal_message_categories::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            is_enabled: Some(true),
            sort_order: None,
            path: None,
            remark: None,
            tenant_id: Some(0),
            name: Some(format!("分类{id}")),
            code: None,
            icon_url: None,
            depth: Some(0),
            parent_id: None,
        }
    }

    fn user_row(id: i64) -> store::entities::sys_users::Model {
        store::entities::sys_users::Model {
            id,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            remark: None,
            tenant_id: Some(0),
            username: Some(format!("u{id}")),
            nickname: None,
            realname: None,
            email: None,
            mobile: None,
            telephone: None,
            avatar: None,
            address: None,
            region: None,
            description: None,
            gender: None,
            last_login_at: None,
            last_login_ip: None,
            locked_until: None,
            status: Some("NORMAL".into()),
        }
    }

    /// A request carrying the operator identity.
    fn authed<T>(msg: T) -> Request<T> {
        let mut r = Request::new(msg);
        r.metadata_mut().insert("x-user-id", "7".parse().unwrap());
        r
    }

    #[tokio::test]
    async fn list_message_binds_the_category_names() {
        // The category ids drive one extra batch load.
        let state = Script::new()
            .q([count_row(1)])
            .q([msg_row(1, Some(3))])
            .q([cat_row(3)])
            .state();
        let svc = InternalMessageService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .list_message(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 1);
        assert_eq!(resp.items[0].id, Some(1));
        assert_eq!(resp.items[0].category_name.as_deref(), Some("分类3"));
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 3);
        assert!(
            log[2].contains("\"internal_message_categories\""),
            "{}",
            log[2]
        );

        // No category ids: no extra load. The load failing is folded onto
        // absent names (the best-effort bind).
        let state = Script::new()
            .q([count_row(1)])
            .q([msg_row(2, None)])
            .state();
        let svc = InternalMessageService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .list_message(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.items[0].category_name, None);
        assert_eq!(sql_log(&state.db).len(), 2);
        let state = Script::new()
            .q([count_row(1)])
            .q([msg_row(1, Some(3))])
            .q_err(db_err())
            .state();
        let svc = InternalMessageService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .list_message(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.items[0].category_name, None);
        // The page query failing answers Internal.
        let svc = InternalMessageService {
            state: Script::new().q_err(db_err()).state(),
        };
        let err = svc
            .list_message(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_message_requires_the_id_and_binds_the_category() {
        let req = |q: Option<imv1::get_internal_message_request::QueryBy>| {
            Request::new(GetInternalMessageRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let svc = InternalMessageService {
            state: Script::new()
                .q([msg_row(1, Some(3))])
                .q([cat_row(3)])
                .state(),
        };
        let got = svc
            .get_message(req(Some(imv1::get_internal_message_request::QueryBy::Id(
                1,
            ))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(1));
        assert_eq!(got.category_name.as_deref(), Some("分类3"));

        let svc = InternalMessageService {
            state: state_bare(),
        };
        let err = svc.get_message(req(None)).await.unwrap_err();
        assert_eq!(err.message(), "query_by required");
        let svc = InternalMessageService {
            state: Script::new().none().state(),
        };
        let err = svc
            .get_message(req(Some(imv1::get_internal_message_request::QueryBy::Id(
                9,
            ))))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn create_message_inserts_the_row() {
        let svc = InternalMessageService {
            state: state_bare(),
        };
        let err = svc
            .create_message(Request::new(CreateInternalMessageRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "invalid parameter");

        let state = Script::new().q([msg_row(5, None)]).state();
        let svc = InternalMessageService {
            state: Arc::clone(&state),
        };
        let got = svc
            .create_message(Request::new(CreateInternalMessageRequest {
                data: Some(MessageData {
                    title: Some("新消息".into()),
                    content: Some("内容".into()),
                    status: Some(1),
                    r#type: Some(2),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(5));
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"internal_messages\""),
            "{}",
            log[0]
        );
        let svc = InternalMessageService {
            state: state_bare(),
        };
        let err = svc
            .create_message(Request::new(CreateInternalMessageRequest {
                data: Some(MessageData::default()),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_message_follows_allow_missing_and_the_tenant_scope() {
        let svc = InternalMessageService {
            state: state_bare(),
        };
        let err = svc
            .update_message(Request::new(UpdateInternalMessageRequest {
                id: 1,
                data: None,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "invalid parameter");

        // Missing with allow_missing: the create fallback.
        let state = Script::new().none().q([msg_row(6, None)]).state();
        let svc = InternalMessageService {
            state: Arc::clone(&state),
        };
        svc.update_message(Request::new(UpdateInternalMessageRequest {
            id: 6,
            allow_missing: Some(true),
            data: Some(MessageData {
                title: Some("补发".into()),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(
            log[1].starts_with("INSERT INTO \"internal_messages\""),
            "{}",
            log[1]
        );

        // Missing without the switch: the silent no-op.
        let state = Script::new().none().state();
        let svc = InternalMessageService {
            state: Arc::clone(&state),
        };
        svc.update_message(Request::new(UpdateInternalMessageRequest {
            id: 1,
            data: Some(MessageData::default()),
            ..Default::default()
        }))
        .await
        .unwrap();
        assert_eq!(sql_log(&state.db).len(), 1);

        // A named tenant cannot touch another tenant's row (silent too).
        let mut request = authed(UpdateInternalMessageRequest {
            id: 1,
            data: Some(MessageData::default()),
            ..Default::default()
        });
        request
            .metadata_mut()
            .insert("x-tenant-id", "5".parse().unwrap());
        let mut row = msg_row(1, None);
        row.tenant_id = Some(9);
        let state = Script::new().q([row]).state();
        let svc = InternalMessageService {
            state: Arc::clone(&state),
        };
        svc.update_message(request).await.unwrap();
        assert_eq!(sql_log(&state.db).len(), 1);

        // The happy path patches and stamps the operator.
        let state = Script::new()
            .q([msg_row(1, None)])
            .q([msg_row(1, None)])
            .state();
        let svc = InternalMessageService {
            state: Arc::clone(&state),
        };
        svc.update_message(authed(UpdateInternalMessageRequest {
            id: 1,
            data: Some(MessageData {
                title: Some("改标题".into()),
                status: Some(3),
                r#type: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(
            log[1].starts_with("UPDATE \"internal_messages\""),
            "{}",
            log[1]
        );
        assert!(log[1].contains("\"title\""), "{}", log[1]);
    }

    #[tokio::test]
    async fn delete_message_cascades_the_recipients_in_one_transaction() {
        let svc = InternalMessageService {
            state: state_bare(),
        };
        let err = svc
            .delete_message(Request::new(DeleteInternalMessageRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "query_by required");
        let err = svc
            .delete_message(Request::new(DeleteInternalMessageRequest {
                query_by: Some(imv1::delete_internal_message_request::QueryBy::Id(0)),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "invalid parameter");

        let state = Script::new().exec(1).exec(2).state();
        let svc = InternalMessageService {
            state: Arc::clone(&state),
        };
        svc.delete_message(Request::new(DeleteInternalMessageRequest {
            query_by: Some(imv1::delete_internal_message_request::QueryBy::Id(4)),
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 4);
        assert_eq!(log[0], "BEGIN");
        assert!(
            log[1].starts_with("DELETE FROM \"internal_messages\""),
            "{}",
            log[1]
        );
        assert!(
            log[2].starts_with("DELETE FROM \"internal_message_recipients\""),
            "{}",
            log[2]
        );
        assert_eq!(log[3], "COMMIT");

        // The first delete failing surfaces as Internal.
        let svc = InternalMessageService {
            state: state_bare(),
        };
        let err = svc
            .delete_message(Request::new(DeleteInternalMessageRequest {
                query_by: Some(imv1::delete_internal_message_request::QueryBy::Id(4)),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn send_message_fans_out_and_stamps_the_sse_payload() {
        // The operator identity is mandatory.
        let svc = InternalMessageService {
            state: state_bare(),
        };
        let err = svc
            .send_message(Request::new(SendMessageRequest {
                target_user_ids: vec![7],
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);

        // No recipients and no broadcast: refused before any write.
        let svc = InternalMessageService {
            state: state_bare(),
        };
        let err = svc
            .send_message(authed(SendMessageRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "recipients required");

        // Explicit targets: one message row, one recipient row.
        let state = Script::new()
            .q([msg_row(11, None)])
            .q([rcpt_row(21, 11, 7)])
            .state();
        let svc = InternalMessageService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .send_message(authed(SendMessageRequest {
                title: Some("发布".into()),
                content: "通知内容".into(),
                target_user_ids: vec![7],
                ..Default::default()
            }))
            .await
            .unwrap();
        assert!(resp.metadata().get("x-sse-payload").is_some());
        assert_eq!(resp.into_inner().message_id, 11);
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(
            log[0].starts_with("INSERT INTO \"internal_messages\""),
            "{}",
            log[0]
        );
        assert!(
            log[1].starts_with("INSERT INTO \"internal_message_recipients\""),
            "{}",
            log[1]
        );

        // Broadcast: the active users answer the target set.
        let state = Script::new()
            .q([msg_row(12, None)])
            .q([user_row(7), user_row(8)])
            .q([rcpt_row(21, 12, 7)])
            .q([rcpt_row(22, 12, 8)])
            .state();
        let svc = InternalMessageService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .send_message(authed(SendMessageRequest {
                target_all: Some(true),
                ..Default::default()
            }))
            .await
            .unwrap();
        assert_eq!(resp.into_inner().message_id, 12);
        assert_eq!(sql_log(&state.db).len(), 4);

        // The message insert failing surfaces as Internal.
        let svc = InternalMessageService {
            state: state_bare(),
        };
        let err = svc
            .send_message(authed(SendMessageRequest {
                target_user_ids: vec![7],
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn revoke_message_guards_the_sender() {
        // The operator identity is mandatory.
        let svc = InternalMessageService {
            state: state_bare(),
        };
        let err = svc
            .revoke_message(Request::new(RevokeMessageRequest {
                message_id: 1,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);

        // A named-tenant operator cannot revoke someone else's message.
        let mut request = authed(RevokeMessageRequest {
            message_id: 1,
            ..Default::default()
        });
        request
            .metadata_mut()
            .insert("x-tenant-id", "7".parse().unwrap());
        let mut other = msg_row(1, None);
        other.sender_id = 99;
        let svc = InternalMessageService {
            state: Script::new().q([other]).state(),
        };
        let err = svc.revoke_message(request).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (
                tonic::Code::PermissionDenied,
                "only the sender can revoke this message"
            )
        );

        // A missing message is not found.
        let svc = InternalMessageService {
            state: Script::new().none().state(),
        };
        let err = svc
            .revoke_message(authed(RevokeMessageRequest {
                message_id: 9,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);

        // The platform context (no tenant header) revokes and cascades.
        let state = Script::new().q([msg_row(1, None)]).exec(1).exec(1).state();
        let svc = InternalMessageService {
            state: Arc::clone(&state),
        };
        svc.revoke_message(authed(RevokeMessageRequest {
            message_id: 1,
            ..Default::default()
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 5);
        assert_eq!(log[0], "BEGIN");
        assert!(
            log[2].starts_with("DELETE FROM \"internal_messages\""),
            "{}",
            log[2]
        );
        assert!(
            log[3].starts_with("DELETE FROM \"internal_message_recipients\""),
            "{}",
            log[3]
        );
        assert_eq!(log[4], "COMMIT");
    }
}
