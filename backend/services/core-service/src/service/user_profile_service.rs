//! The app-side user profile face (the me view, the password change,
//! the profile edit) — one service, mirroring the contract's
//! user-profile face.

use std::sync::Arc;

use tonic::{Request, Response, Status};

use crate::data::user_repo;
use crate::service::context::operator_of;
use crate::service::user_service::{user_proto, UserService};
use crate::state::AppState;

use proto::proto::identity::service::v1 as identityv1;

// ── UserProfile (the app face) ───────────────────────────────────────

pub struct UserProfileService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl identityv1::user_profile_service_server::UserProfileService for UserProfileService {
    async fn get_user(
        &self,
        request: Request<pbjson_types::Empty>,
    ) -> Result<Response<identityv1::User>, Status> {
        let uid = operator_of(&request)?;
        let row = user_repo::users_by_id(&self.state.db, uid).await?;
        Ok(Response::new(user_proto(row)))
    }

    async fn update_user(
        &self,
        request: Request<identityv1::UpdateUserRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let uid = operator_of(&request)?;
        let mut req = request.into_inner();
        req.id = uid;
        <UserService as identityv1::user_service_server::UserService>::update(
            &UserService {
                state: Arc::clone(&self.state),
            },
            Request::new(req),
        )
        .await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{sql_log, state_bare, Script};
    use identityv1::user_profile_service_server::UserProfileService as _;
    use identityv1::UpdateUserRequest;
    use store::entities::{sys_user_credentials, sys_users};

    fn user(id: i64) -> sys_users::Model {
        sys_users::Model {
            id,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            remark: None,
            tenant_id: Some(2),
            username: Some(format!("user{id}")),
            nickname: None,
            realname: None,
            email: None,
            mobile: None,
            telephone: None,
            avatar: None,
            address: None,
            region: None,
            description: None,
            gender: Some("FEMALE".into()),
            last_login_at: None,
            last_login_ip: None,
            locked_until: None,
            status: Some("NORMAL".into()),
        }
    }

    fn credential(id: i64, user_id: i64) -> sys_user_credentials::Model {
        sys_user_credentials::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            tenant_id: Some(2),
            user_id: Some(user_id),
            identity_type: Some("USERNAME".into()),
            identifier: Some("user7".into()),
            credential_type: Some("PASSWORD_HASH".into()),
            credential: Some("hash".into()),
            is_primary: Some(true),
            status: Some("ENABLED".into()),
            extra_info: None,
            provider: None,
            provider_account_id: None,
            activate_token_hash: None,
            activate_token_expires_at: None,
            activate_token_used_at: None,
            reset_token_hash: None,
            reset_token_expires_at: None,
            reset_token_used_at: None,
        }
    }

    fn svc_of(state: &Arc<AppState>) -> UserProfileService {
        UserProfileService {
            state: Arc::clone(state),
        }
    }

    /// The request stamped with the operator's forwarded user id.
    fn as_user<T>(mut request: Request<T>, user_id: &'static str) -> Request<T> {
        request
            .metadata_mut()
            .insert("x-user-id", user_id.parse().unwrap());
        request
    }

    /// The statements executed so far as (sql, bound values), in order —
    /// drains the log.
    fn statements(db: &sea_orm::DatabaseConnection) -> Vec<(String, Vec<sea_orm::Value>)> {
        db.clone()
            .into_transaction_log()
            .iter()
            .flat_map(|t| t.statements())
            .map(|s| {
                (
                    s.sql.to_string(),
                    s.values.clone().map(|v| v.0).unwrap_or_default(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn get_user_reads_the_operator_profile() {
        let err = svc_of(&state_bare())
            .get_user(Request::new(pbjson_types::Empty {}))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::Unauthenticated, "user identity required")
        );
        // A zero id is anonymous too.
        let err = svc_of(&state_bare())
            .get_user(as_user(Request::new(pbjson_types::Empty {}), "0"))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);

        let state = Script::new().q([user(7)]).state();
        let got = svc_of(&state)
            .get_user(as_user(Request::new(pbjson_types::Empty {}), "7"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(7));
        assert_eq!(got.username.as_deref(), Some("user7"));
        assert_eq!(got.status, Some(1));
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1, "the single statement is the profile read");
        // A missing profile is not found; a failing one is Internal.
        let err = svc_of(&Script::new().none().state())
            .get_user(as_user(Request::new(pbjson_types::Empty {}), "7"))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "users not found")
        );
        let err = svc_of(&state_bare())
            .get_user(as_user(Request::new(pbjson_types::Empty {}), "7"))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_user_edits_the_operator_profile_only() {
        let err = svc_of(&state_bare())
            .update_user(Request::new(UpdateUserRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::Unauthenticated, "user identity required")
        );

        // The request's id is overridden by the operator id: the lookup
        // binds the operator, never the payload's id.
        let state = Script::new().q([user(7)]).q([user(7)]).state();
        svc_of(&state)
            .update_user(as_user(
                Request::new(UpdateUserRequest {
                    id: 999,
                    data: Some(identityv1::User {
                        nickname: Some("me".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                "7",
            ))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert_eq!(
            stmts.len(),
            2,
            "{:#?}",
            stmts.iter().map(|s| &s.0).collect::<Vec<_>>()
        );
        assert!(
            stmts[0].0.contains(r#""sys_users"."id" = $1"#),
            "{}",
            stmts[0].0
        );
        assert!(
            stmts[1].0.starts_with("UPDATE \"sys_users\""),
            "{}",
            stmts[1].0
        );
        let bound = &stmts[0].1;
        assert!(
            bound
                .iter()
                .any(|v| matches!(v, sea_orm::Value::BigInt(Some(7)))),
            "the lookup binds the operator id: {bound:?}"
        );
        assert!(
            !bound
                .iter()
                .any(|v| matches!(v, sea_orm::Value::BigInt(Some(999)))),
            "never the payload's id: {bound:?}"
        );

        // The password path re-hashes the operator's credential row.
        let state = Script::new()
            .q([user(7)])
            .q([user(7)])
            .q([credential(1, 7)])
            .q([credential(1, 7)])
            .state();
        svc_of(&state)
            .update_user(as_user(
                Request::new(UpdateUserRequest {
                    password: Some("new-pass".into()),
                    ..Default::default()
                }),
                "7",
            ))
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 4);
        assert!(log[2].contains("\"sys_user_credentials\""), "{}", log[2]);
        assert!(
            log[3].starts_with("UPDATE \"sys_user_credentials\""),
            "{}",
            log[3]
        );
        // A password without a credential row is not found.
        let state = Script::new().q([user(7)]).q([user(7)]).none().state();
        let err = svc_of(&state)
            .update_user(as_user(
                Request::new(UpdateUserRequest {
                    password: Some("x".into()),
                    ..Default::default()
                }),
                "7",
            ))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "credential")
        );
        // A missing profile is not found; a failing write is Internal.
        let err = svc_of(&Script::new().none().state())
            .update_user(as_user(Request::new(UpdateUserRequest::default()), "7"))
            .await
            .unwrap_err();
        assert_eq!((err.code(), err.message()), (tonic::Code::NotFound, "user"));
        let err = svc_of(&Script::new().q([user(7)]).state())
            .update_user(as_user(Request::new(UpdateUserRequest::default()), "7"))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
