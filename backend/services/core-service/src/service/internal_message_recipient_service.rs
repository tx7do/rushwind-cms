//! The internal-message recipient service — the inbox face: the
//! recipient listing/lookup, the read/status flips and the inbox
//! removal, mirroring the reference's
//! internal_message_recipient_service.go.

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use tonic::{Request, Response, Status};

use crate::data::internal_message_recipient_repo;
use crate::service::context::operator_of;
use crate::state::{bad, db_status, ts_to_proto, AppState};
use store::entities::{internal_message_recipients, internal_messages};
use store::paging::fetch_paged;

use proto::proto::internal_message::service::v1 as imv1;

fn recipient_status_num(name: &str) -> Option<i32> {
    Some(match name {
        "SENT" => 0,
        "RECEIVED" => 1,
        "READ" => 2,
        "REVOKED" => 3,
        "DELETED" => 4,
        _ => return None,
    })
}

fn recipient_status_name(v: i32) -> Option<&'static str> {
    Some(match v {
        0 => "SENT",
        1 => "RECEIVED",
        2 => "READ",
        3 => "REVOKED",
        4 => "DELETED",
        _ => return None,
    })
}
pub(crate) fn recipient_proto(
    r: internal_message_recipients::Model,
) -> imv1::InternalMessageRecipient {
    imv1::InternalMessageRecipient {
        id: Some(r.id),
        message_id: r.message_id,
        recipient_user_id: r.recipient_user_id,
        status: r.status.as_deref().and_then(recipient_status_num),
        received_at: r.received_at.and_then(ts_to_proto),
        read_at: r.read_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

// ── Recipient inbox face ─────────────────────────────────────────────

pub struct InternalMessageRecipientService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl imv1::internal_message_recipient_service_server::InternalMessageRecipientService
    for InternalMessageRecipientService
{
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<imv1::ListInternalMessageRecipientResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            internal_message_recipients::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        Ok(Response::new(imv1::ListInternalMessageRecipientResponse {
            items: rows.into_iter().map(recipient_proto).collect(),
            total: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<imv1::GetInternalMessageRecipientRequest>,
    ) -> Result<Response<imv1::InternalMessageRecipient>, Status> {
        let req = request.into_inner();
        let Some(imv1::get_internal_message_recipient_request::QueryBy::Id(id)) = req.query_by
        else {
            return Err(bad("query_by required"));
        };
        let row =
            internal_message_recipient_repo::internal_message_recipients_by_id(&self.state.db, id)
                .await?;
        Ok(Response::new(recipient_proto(row)))
    }

    async fn list_user_inbox(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<imv1::ListUserInboxResponse>, Status> {
        use proto::proto::pagination::paging_request::FilteringType;
        let uid = operator_of(&request)?;
        let req = request.into_inner();
        // The status form filter the front-end sends alongside its
        // (operator-pinned) recipient scope. The front page may also echo
        // an unresolved recipient_user_id ("undefined") — the operator
        // metadata wins, so the query's uid form is ignored outright and
        // `field__contains`-style operator suffixes are tolerated.
        let mut cond = sea_orm::Condition::all()
            .add(internal_message_recipients::Column::RecipientUserId.eq(uid));
        if let Some(FilteringType::Query(q)) = &req.filtering_type {
            if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(q)
            {
                if let Some(v) = map
                    .iter()
                    .find(|(k, _)| k.split("__").next() == Some("status"))
                    .and_then(|(_, v)| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    // The front form posts the proto enum number; the row
                    // stores the value name — accept either form.
                    let name = v
                        .parse::<i32>()
                        .ok()
                        .and_then(recipient_status_name)
                        .unwrap_or(v);
                    cond = cond.add(internal_message_recipients::Column::Status.eq(name));
                }
            }
        }
        let (rows, total) = fetch_paged(
            &self.state.db,
            internal_message_recipients::Entity::find().filter(cond),
            &req,
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        // The inbox shows the message's title/content beside the receipt
        // row — batch-join the referenced messages.
        let msg_ids: Vec<i64> = rows.iter().filter_map(|r| r.message_id).collect();
        let msgs: std::collections::HashMap<i64, (Option<String>, Option<String>)> =
            if msg_ids.is_empty() {
                std::collections::HashMap::new()
            } else {
                internal_messages::Entity::find()
                    .filter(internal_messages::Column::Id.is_in(msg_ids))
                    .all(&self.state.db)
                    .await
                    .map_err(db_status)?
                    .into_iter()
                    .map(|m| (m.id, (m.title, m.content)))
                    .collect()
            };
        let items = rows
            .into_iter()
            .map(|r| {
                let mut p = recipient_proto(r.clone());
                if let Some((title, content)) = msgs.get(&r.message_id.unwrap_or(0)) {
                    p.title = title.clone();
                    p.content = content.clone();
                }
                p
            })
            .collect();
        Ok(Response::new(imv1::ListUserInboxResponse {
            items,
            total: total as i64,
        }))
    }

    async fn mark_notification_as_read(
        &self,
        request: Request<imv1::MarkNotificationAsReadRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let uid = operator_of(&request)?;
        let req = request.into_inner();
        let _ = req.user_id; // operator wins over the echoed field
        for rid in req.recipient_ids {
            let row = internal_message_recipients::Entity::find_by_id(rid)
                .one(&self.state.db)
                .await
                .map_err(db_status)?;
            if let Some(row) = row {
                if row.recipient_user_id.unwrap_or(0) != uid {
                    continue;
                }
                let mut a: internal_message_recipients::ActiveModel = row.into();
                a.status = Set(Some("READ".to_string()));
                a.read_at = Set(Some(store::now()));
                a.update(&self.state.db).await.map_err(db_status)?;
            }
        }
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn mark_notifications_status(
        &self,
        request: Request<imv1::MarkNotificationsStatusRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let uid = operator_of(&request)?;
        let req = request.into_inner();
        if req.recipient_ids.is_empty() {
            return Err(bad("invalid parameter"));
        }
        let Some(new_status) = recipient_status_name(req.new_status) else {
            // 参照仓的枚举转换器对未知枚举值落不出目标状态，这里直接
            // 拒绝而不是静默 no-op。
            return Err(bad("unknown notification status"));
        };
        let _ = req.user_id; // 强制使用调用者身份，忽略请求体里的 user_id
        internal_message_recipient_repo::mark_notifications_status(
            &self.state.db,
            req.recipient_ids,
            uid,
            new_status,
            store::now(),
        )
        .await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn delete_notification_from_inbox(
        &self,
        request: Request<imv1::DeleteNotificationFromInboxRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let uid = operator_of(&request)?;
        let req = request.into_inner();
        internal_message_recipients::Entity::delete_many()
            .filter(
                sea_orm::Condition::all()
                    .add(internal_message_recipients::Column::Id.is_in(req.recipient_ids))
                    .add(internal_message_recipients::Column::RecipientUserId.eq(uid)),
            )
            .exec(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipient_status_round_trips_and_rejects_unknowns() {
        for (name, num) in [
            ("SENT", 0),
            ("RECEIVED", 1),
            ("READ", 2),
            ("REVOKED", 3),
            ("DELETED", 4),
        ] {
            assert_eq!(recipient_status_num(name), Some(num), "{name}");
            assert_eq!(recipient_status_name(num), Some(name), "{num}");
        }
        for num in [5, -1, 100] {
            assert_eq!(recipient_status_name(num), None, "{num}");
        }
        for name in ["UNREAD", "read", ""] {
            assert_eq!(recipient_status_num(name), None, "{name}");
        }
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use proto::proto::internal_message::service::v1::internal_message_recipient_service_server::InternalMessageRecipientService as _;
    use proto::proto::internal_message::service::v1::{
        DeleteNotificationFromInboxRequest, GetInternalMessageRecipientRequest,
        MarkNotificationAsReadRequest, MarkNotificationsStatusRequest,
    };
    use proto::proto::pagination::paging_request::FilteringType;
    use proto::proto::pagination::PagingRequest;
    use std::sync::Arc;

    fn rcpt_row(id: i64, message_id: Option<i64>, uid: i64) -> internal_message_recipients::Model {
        internal_message_recipients::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            tenant_id: Some(0),
            message_id,
            recipient_user_id: Some(uid),
            status: Some("RECEIVED".into()),
            received_at: None,
            read_at: None,
        }
    }

    fn msg_row(id: i64) -> internal_messages::Model {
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
            sender_id: 1,
            category_id: None,
            status: Some("PUBLISHED".into()),
            r#type: Some("NOTIFICATION".into()),
        }
    }

    /// A request carrying the operator identity.
    fn authed<T>(msg: T) -> Request<T> {
        let mut r = Request::new(msg);
        r.metadata_mut().insert("x-user-id", "7".parse().unwrap());
        r
    }

    #[tokio::test]
    async fn list_maps_the_paged_rows_and_their_total() {
        let state = Script::new()
            .q([count_row(1)])
            .q([rcpt_row(1, Some(5), 7)])
            .state();
        let svc = InternalMessageRecipientService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 1);
        let item = &resp.items[0];
        assert_eq!(item.id, Some(1));
        assert_eq!(item.status, Some(1));
        assert_eq!(item.recipient_user_id, Some(7));
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains("COUNT(*)"), "{}", log[0]);
        // The page query failing answers Internal.
        let svc = InternalMessageRecipientService {
            state: Script::new().q_err(db_err()).state(),
        };
        let err = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_resolves_only_by_id() {
        let req = |q: Option<imv1::get_internal_message_recipient_request::QueryBy>| {
            Request::new(GetInternalMessageRecipientRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let svc = InternalMessageRecipientService {
            state: Script::new().q([rcpt_row(2, Some(5), 7)]).state(),
        };
        let got = svc
            .get(req(Some(
                imv1::get_internal_message_recipient_request::QueryBy::Id(2),
            )))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(2));

        let svc = InternalMessageRecipientService {
            state: state_bare(),
        };
        let err = svc.get(req(None)).await.unwrap_err();
        assert_eq!(err.message(), "query_by required");
        let svc = InternalMessageRecipientService {
            state: Script::new().none().state(),
        };
        let err = svc
            .get(req(Some(
                imv1::get_internal_message_recipient_request::QueryBy::Id(9),
            )))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn list_user_inbox_scopes_the_operator_and_joins_the_messages() {
        // The operator identity is mandatory.
        let svc = InternalMessageRecipientService {
            state: state_bare(),
        };
        let err = svc
            .list_user_inbox(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);

        // The plain inbox: paged receipts + the batch message join.
        let state = Script::new()
            .q([count_row(1)])
            .q([rcpt_row(1, Some(5), 7)])
            .q([msg_row(5)])
            .state();
        let svc = InternalMessageRecipientService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .list_user_inbox(authed(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 1);
        assert_eq!(resp.items[0].title.as_deref(), Some("标题5"));
        assert_eq!(resp.items[0].content.as_deref(), Some("正文"));
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 3);
        // The receipt scope rides the operator's user id.
        assert!(log[0].contains("\"recipient_user_id\""), "{}", log[0]);

        // The numeric status filter folds onto the stored value name.
        let state = Script::new().q([count_row(0)]).none().state();
        let svc = InternalMessageRecipientService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .list_user_inbox(authed(PagingRequest {
                filtering_type: Some(FilteringType::Query(r#"{"status": "2"}"#.into())),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.items.is_empty());
        let log = sql_log(&state.db);
        assert!(log[0].contains("\"status\""), "{}", log[0]);

        // A malformed filter is ignored; receipts without a message id
        // skip the join.
        let state = Script::new()
            .q([count_row(1)])
            .q([rcpt_row(2, None, 7)])
            .state();
        let svc = InternalMessageRecipientService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .list_user_inbox(authed(PagingRequest {
                filtering_type: Some(FilteringType::Query("not json".into())),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.items.len(), 1);
        assert_eq!(resp.items[0].title, None);
        assert_eq!(sql_log(&state.db).len(), 2);

        // The message join failing answers Internal.
        let svc = InternalMessageRecipientService {
            state: Script::new()
                .q([count_row(1)])
                .q([rcpt_row(1, Some(5), 7)])
                .q_err(db_err())
                .state(),
        };
        let err = svc
            .list_user_inbox(authed(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn mark_as_read_only_touches_the_operator_rows() {
        // The operator identity is mandatory.
        let svc = InternalMessageRecipientService {
            state: state_bare(),
        };
        let err = svc
            .mark_notification_as_read(Request::new(MarkNotificationAsReadRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);

        // The operator's own row flips to READ through RETURNING.
        let state = Script::new()
            .q([rcpt_row(1, Some(5), 7)])
            .q([rcpt_row(1, Some(5), 7)])
            .state();
        let svc = InternalMessageRecipientService {
            state: Arc::clone(&state),
        };
        svc.mark_notification_as_read(authed(MarkNotificationAsReadRequest {
            recipient_ids: vec![1],
            ..Default::default()
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(
            log[1].starts_with("UPDATE \"internal_message_recipients\""),
            "{}",
            log[1]
        );

        // Someone else's row is skipped without a write; a missing row
        // too.
        let state = Script::new().q([rcpt_row(2, Some(5), 99)]).none().state();
        let svc = InternalMessageRecipientService {
            state: Arc::clone(&state),
        };
        svc.mark_notification_as_read(authed(MarkNotificationAsReadRequest {
            recipient_ids: vec![2, 3],
            ..Default::default()
        }))
        .await
        .unwrap();
        assert_eq!(sql_log(&state.db).len(), 2);

        // The lookup failing surfaces as Internal.
        let svc = InternalMessageRecipientService {
            state: state_bare(),
        };
        let err = svc
            .mark_notification_as_read(authed(MarkNotificationAsReadRequest {
                recipient_ids: vec![1],
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn mark_status_validates_then_bulk_updates() {
        // The operator identity is mandatory.
        let svc = InternalMessageRecipientService {
            state: state_bare(),
        };
        let err = svc
            .mark_notifications_status(Request::new(MarkNotificationsStatusRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);

        // The empty id set and the unknown status are refused.
        let svc = InternalMessageRecipientService {
            state: state_bare(),
        };
        let err = svc
            .mark_notifications_status(authed(MarkNotificationsStatusRequest {
                recipient_ids: vec![],
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "invalid parameter");
        let err = svc
            .mark_notifications_status(authed(MarkNotificationsStatusRequest {
                recipient_ids: vec![1],
                new_status: 99,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "unknown notification status");

        // The happy path bulk-updates the caller's own rows.
        let state = Script::new().exec(3).state();
        let svc = InternalMessageRecipientService {
            state: Arc::clone(&state),
        };
        svc.mark_notifications_status(authed(MarkNotificationsStatusRequest {
            recipient_ids: vec![1, 2, 3],
            new_status: 2,
            ..Default::default()
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("UPDATE \"internal_message_recipients\""),
            "{}",
            log[0]
        );
        // The bulk update failing surfaces as Internal.
        let svc = InternalMessageRecipientService {
            state: state_bare(),
        };
        let err = svc
            .mark_notifications_status(authed(MarkNotificationsStatusRequest {
                recipient_ids: vec![1],
                new_status: 2,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn delete_from_inbox_scopes_to_the_operator() {
        // The operator identity is mandatory.
        let svc = InternalMessageRecipientService {
            state: state_bare(),
        };
        let err = svc
            .delete_notification_from_inbox(Request::new(
                DeleteNotificationFromInboxRequest::default(),
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);

        let state = Script::new().exec(2).state();
        let svc = InternalMessageRecipientService {
            state: Arc::clone(&state),
        };
        svc.delete_notification_from_inbox(authed(DeleteNotificationFromInboxRequest {
            recipient_ids: vec![1, 2],
            ..Default::default()
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("DELETE FROM \"internal_message_recipients\""),
            "{}",
            log[0]
        );
        // The delete failing surfaces as Internal.
        let svc = InternalMessageRecipientService {
            state: state_bare(),
        };
        let err = svc
            .delete_notification_from_inbox(authed(DeleteNotificationFromInboxRequest {
                recipient_ids: vec![1],
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
