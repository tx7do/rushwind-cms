//! The UserCredentialService — the credential admin face (the
//! reference's user_credential_service.go): the paged listing, the
//! by-id/by-identifier fetches, the CRUD with the bcrypt front, and
//! the verify/change/reset trio. Tenant scoping rides the forwarded
//! operator metadata — platform tenant 0 stays unscoped; the internal
//! VerifyCredential always checks in the platform scope like the
//! reference.

use std::sync::Arc;

use tonic::{Request, Response, Status};

use authenticationv1::user_credential_service_server::UserCredentialService;
use proto::proto::authentication::service::v1 as authv1;
use proto::proto::authentication::service::v1 as authenticationv1;
use proto::proto::authentication::service::v1::user_credential::{
    CredentialType, IdentityType, Status as CredentialStatus,
};

use crate::data::user_credential_repo as repo;
use crate::state::{bad, ts_to_proto, AppState};

pub struct UserCredentialServiceImpl {
    pub state: Arc<AppState>,
}

/// The caller's tenant scope off the forwarded metadata — `Some` only
/// for a positive tenant (the reference's maybeTenantFromViewer).
fn scoped_tenant_of<T>(request: &Request<T>) -> Option<i64> {
    for name in ["x-md-global-tenant-id", "x-tenant-id"] {
        if let Some(v) = request.metadata().get(name).and_then(|v| v.to_str().ok()) {
            if let Ok(n) = v.parse::<i64>() {
                if n > 0 {
                    return Some(n);
                }
            }
        }
    }
    None
}

/// The entity row → the proto message (the varchar enum values read
/// back through their string names).
fn credential_proto(r: store::entities::sys_user_credentials::Model) -> authv1::UserCredential {
    authv1::UserCredential {
        id: r.id,
        user_id: r.user_id,
        tenant_id: r.tenant_id,
        identity_type: r
            .identity_type
            .as_deref()
            .and_then(IdentityType::from_str_name)
            .map(|e| e as i32),
        identifier: r.identifier,
        credential_type: r
            .credential_type
            .as_deref()
            .and_then(CredentialType::from_str_name)
            .map(|e| e as i32),
        credential: r.credential,
        is_primary: r.is_primary,
        status: r
            .status
            .as_deref()
            .and_then(CredentialStatus::from_str_name)
            .map(|e| e as i32),
        extra_info: r.extra_info.and_then(|v| serde_json::to_string(&v).ok()),
        provider: r.provider,
        provider_account_id: r.provider_account_id,
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

#[async_trait::async_trait]
impl UserCredentialService for UserCredentialServiceImpl {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<authv1::ListUserCredentialResponse>, Status> {
        let (rows, total) = repo::list(&self.state.db, &request.into_inner()).await?;
        Ok(Response::new(authv1::ListUserCredentialResponse {
            items: rows.into_iter().map(credential_proto).collect(),
            total: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<authv1::GetUserCredentialRequest>,
    ) -> Result<Response<authv1::UserCredential>, Status> {
        let req = request.into_inner();
        let Some(authv1::get_user_credential_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        let row = repo::by_id(&self.state.db, id).await?;
        Ok(Response::new(credential_proto(row)))
    }

    async fn get_by_identifier(
        &self,
        request: Request<authv1::GetUserCredentialByIdentifierRequest>,
    ) -> Result<Response<authv1::UserCredential>, Status> {
        let tenant = scoped_tenant_of(&request);
        let req = request.into_inner();
        let row = repo::by_identifier(
            &self.state.db,
            &repo::identity_type_name(req.identity_type).unwrap_or_default(),
            &req.identifier,
            tenant,
        )
        .await?;
        Ok(Response::new(credential_proto(row)))
    }

    async fn create(
        &self,
        request: Request<authv1::CreateUserCredentialRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let Some(data) = request.into_inner().data else {
            return Err(bad("invalid parameter"));
        };
        repo::insert(&self.state.db, data).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn update(
        &self,
        request: Request<authv1::UpdateUserCredentialRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        repo::update(&self.state.db, request.into_inner()).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn delete(
        &self,
        request: Request<authv1::DeleteUserCredentialRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        // Only the Id target deletes — any other target resolves to a
        // zero id and lands on the not-found face like the reference.
        let Some(authv1::delete_user_credential_request::QueryBy::Id(id)) =
            request.into_inner().query_by
        else {
            return Err(crate::state::not_found_status("user credential"));
        };
        repo::delete(&self.state.db, id).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn verify_credential(
        &self,
        request: Request<authv1::VerifyCredentialRequest>,
    ) -> Result<Response<authv1::VerifyCredentialResponse>, Status> {
        let req = request.into_inner();
        // The internal check runs in the platform scope (tenant 0) —
        // the request carries no tenant context.
        repo::find_user_credential(
            &self.state.db,
            0,
            &repo::identity_type_name(req.identity_type).unwrap_or_default(),
            &req.identifier,
            &req.credential,
            req.need_decrypt,
        )
        .await?;
        Ok(Response::new(authv1::VerifyCredentialResponse {
            success: true,
        }))
    }

    async fn change_credential(
        &self,
        request: Request<authv1::ChangeCredentialRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let tenant = scoped_tenant_of(&request);
        let req = request.into_inner();
        repo::change_credential(
            &self.state.db,
            tenant,
            req.identity_type,
            &req.identifier,
            &req.old_credential,
            &req.new_credential,
            req.need_decrypt,
        )
        .await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn reset_credential(
        &self,
        request: Request<authv1::ResetCredentialRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let tenant = scoped_tenant_of(&request);
        let req = request.into_inner();
        repo::reset_credential(
            &self.state.db,
            tenant,
            req.identity_type,
            &req.identifier,
            &req.new_credential,
            req.need_decrypt,
        )
        .await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use authv1::delete_user_credential_request::QueryBy as DeleteBy;
    use authv1::get_user_credential_request::QueryBy as GetBy;
    // The service trait is already in scope through the parent module.
    use authv1::{
        ChangeCredentialRequest, CreateUserCredentialRequest, DeleteUserCredentialRequest,
        GetUserCredentialByIdentifierRequest, GetUserCredentialRequest, ResetCredentialRequest,
        UpdateUserCredentialRequest, VerifyCredentialRequest,
    };
    use proto::proto::pagination::PagingRequest;

    /// A verbatim API_KEY row — the paths without bcrypt.
    fn row() -> store::entities::sys_user_credentials::Model {
        store::entities::sys_user_credentials::Model {
            id: 9,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            tenant_id: Some(3),
            user_id: Some(42),
            identity_type: Some("USERNAME".into()),
            identifier: Some("alice".into()),
            credential_type: Some("API_KEY".into()),
            credential: Some("k-123".into()),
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

    fn data() -> authv1::UserCredential {
        authv1::UserCredential {
            user_id: Some(42),
            tenant_id: Some(3),
            identity_type: Some(IdentityType::Username as i32),
            identifier: Some("alice".into()),
            credential_type: Some(CredentialType::ApiKey as i32),
            credential: Some("k-123".into()),
            is_primary: Some(true),
            status: Some(CredentialStatus::Enabled as i32),
            ..Default::default()
        }
    }

    fn svc_of(state: &Arc<AppState>) -> UserCredentialServiceImpl {
        UserCredentialServiceImpl {
            state: Arc::clone(state),
        }
    }

    fn with_headers<T>(
        mut request: Request<T>,
        headers: &[(&'static str, &'static str)],
    ) -> Request<T> {
        for (name, value) in headers {
            request.metadata_mut().insert(*name, value.parse().unwrap());
        }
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

    fn has_string(values: &[sea_orm::Value], pred: impl Fn(&str) -> bool) -> bool {
        values.iter().any(|v| match v {
            sea_orm::Value::String(Some(s)) => pred(s),
            _ => false,
        })
    }

    // ── list / get / get_by_identifier ────────────────────────────────

    #[tokio::test]
    async fn list_and_get_read_the_rows() {
        let state = Script::new().q([count_row(1)]).q([row()]).state();
        let resp = svc_of(&state)
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!((resp.items.len(), resp.total), (1, 1));
        assert_eq!(resp.items[0].id, 9);
        assert_eq!(sql_log(&state.db).len(), 2, "count then page");
        let err = svc_of(&Script::new().q_err(db_err()).state())
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);

        let req = |q: Option<GetBy>| {
            Request::new(GetUserCredentialRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let state = Script::new().q([row()]).state();
        let got = svc_of(&state)
            .get(req(Some(GetBy::Id(9))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!((got.id, got.identifier.as_deref()), (9, Some("alice")));
        let err = svc_of(&state_bare()).get(req(None)).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        let err = svc_of(&Script::new().none().state())
            .get(req(Some(GetBy::Id(9))))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "user credential not found")
        );
        let err = svc_of(&state_bare())
            .get(req(Some(GetBy::Id(9))))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_by_identifier_scopes_by_the_forwarded_tenant() {
        let request = |identity_type: i32, tenant: &'static str| {
            with_headers(
                Request::new(GetUserCredentialByIdentifierRequest {
                    identity_type,
                    identifier: "alice".into(),
                }),
                &[("x-tenant-id", tenant)],
            )
        };
        // A positive tenant scopes the lookup; the identity type number
        // maps onto its stored name.
        let state = Script::new().q([row()]).state();
        let got = svc_of(&state)
            .get_by_identifier(request(IdentityType::Email as i32, "3"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, 9);
        let stmts = statements(&state.db);
        assert!(stmts[0].0.contains("\"tenant_id\" = "), "{}", stmts[0].0);
        assert!(
            has_string(&stmts[0].1, |s| s == "EMAIL"),
            "{:?}",
            stmts[0].1
        );
        // The trusted global stamp leads the operator bag.
        let req = with_headers(
            Request::new(GetUserCredentialByIdentifierRequest {
                identity_type: IdentityType::Phone as i32,
                identifier: "alice".into(),
            }),
            &[("x-md-global-tenant-id", "0"), ("x-tenant-id", "3")],
        );
        let state = Script::new().q([row()]).state();
        svc_of(&state).get_by_identifier(req).await.unwrap();
        assert!(sql_log(&state.db)[0].contains("\"tenant_id\" = "));
        // An unknown type number folds onto USERNAME; the platform scope
        // leaves the tenant column out.
        let state = Script::new().q([row()]).state();
        svc_of(&state)
            .get_by_identifier(request(77, "0"))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        let where_clause = stmts[0].0.split("WHERE").nth(1).unwrap_or("");
        assert!(!where_clause.contains("\"tenant_id\""), "{}", stmts[0].0);
        assert!(
            has_string(&stmts[0].1, |s| s == "USERNAME"),
            "{:?}",
            stmts[0].1
        );
        // A miss is not found; a failing lookup is Internal.
        let err = svc_of(&Script::new().none().state())
            .get_by_identifier(request(IdentityType::Username as i32, "3"))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "user credential not found")
        );
        let err = svc_of(&state_bare())
            .get_by_identifier(request(IdentityType::Username as i32, "3"))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── create / update / delete ──────────────────────────────────────

    #[tokio::test]
    async fn create_update_and_delete_write_through_the_repo() {
        let err = svc_of(&state_bare())
            .create(Request::new(CreateUserCredentialRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "invalid parameter")
        );
        let state = Script::new().q([row()]).state();
        svc_of(&state)
            .create(Request::new(CreateUserCredentialRequest {
                data: Some(data()),
            }))
            .await
            .unwrap();
        assert!(
            sql_log(&state.db)[0].starts_with("INSERT INTO \"sys_user_credentials\""),
            "the verbatim credential inserts directly"
        );
        let err = svc_of(&state_bare())
            .create(Request::new(CreateUserCredentialRequest {
                data: Some(data()),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);

        // update: no data; absent without the switch; absent with it
        // (inserted); present (updated); a failing write.
        let req = |allow_missing: Option<bool>| UpdateUserCredentialRequest {
            id: 9,
            allow_missing,
            data: Some(data()),
            ..Default::default()
        };
        let err = svc_of(&state_bare())
            .update(Request::new(UpdateUserCredentialRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "invalid request"),
        );
        let err = svc_of(&Script::new().none().none().state())
            .update(Request::new(req(None)))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "user credential not found");
        let state = Script::new().none().q([row()]).state();
        svc_of(&state)
            .update(Request::new(req(Some(true))))
            .await
            .unwrap();
        assert!(
            sql_log(&state.db)[1].starts_with("INSERT INTO \"sys_user_credentials\""),
            "allow_missing inserts the absent row"
        );
        let state = Script::new().q([row()]).q([row()]).q([row()]).state();
        svc_of(&state)
            .update(Request::new(req(None)))
            .await
            .unwrap();
        assert!(
            sql_log(&state.db)[2].starts_with("UPDATE \"sys_user_credentials\""),
            "the present row updates"
        );
        let state = Script::new().q([row()]).q([row()]).state();
        let err = svc_of(&state)
            .update(Request::new(req(None)))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);

        // delete: only the id target deletes; zero rows is not found.
        let del = |q: Option<DeleteBy>| Request::new(DeleteUserCredentialRequest { query_by: q });
        let svc = svc_of(&state_bare());
        let err = svc.delete(del(None)).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "user credential not found"),
        );
        let err = svc
            .delete(del(Some(DeleteBy::UserId(42))))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "user credential not found");
        let state = Script::new().exec(1).state();
        svc_of(&state)
            .delete(del(Some(DeleteBy::Id(9))))
            .await
            .unwrap();
        assert!(
            sql_log(&state.db)[0].starts_with("DELETE FROM \"sys_user_credentials\""),
            "the delete is a plain exec"
        );
        let err = svc_of(&Script::new().exec(0).state())
            .delete(del(Some(DeleteBy::Id(9))))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "user credential not found");
        let err = svc.delete(del(Some(DeleteBy::Id(9)))).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── verify / change / reset ───────────────────────────────────────

    #[tokio::test]
    async fn verify_credential_runs_in_the_platform_scope() {
        let verify = |credential: &str, need_decrypt: bool| {
            Request::new(VerifyCredentialRequest {
                identity_type: IdentityType::Username as i32,
                identifier: "alice".into(),
                credential: credential.into(),
                need_decrypt,
            })
        };
        // The internal check never carries a tenant predicate.
        let state = Script::new().q([row()]).state();
        let resp = svc_of(&state)
            .verify_credential(verify("k-123", false))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.success);
        let log = sql_log(&state.db);
        let where_clause = log[0].split("WHERE").nth(1).unwrap_or("");
        assert!(!where_clause.contains("\"tenant_id\""), "unscoped");
        // A wrong presentation is the bad-request answer; an empty one too.
        let err = svc_of(&Script::new().q([row()]).state())
            .verify_credential(verify("wrong", false))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "incorrect password"),
        );
        let err = svc_of(&Script::new().q([row()]).state())
            .verify_credential(verify("", false))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "incorrect password");
        // A malformed wire form is refused before any lookup.
        let state = Script::new().state();
        let err = svc_of(&state)
            .verify_credential(verify("not-base64!!", true))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "invalid credential format"),
        );
        assert!(sql_log(&state.db).is_empty());
        // A miss is not found; a failing lookup is Unavailable.
        let err = svc_of(&Script::new().none().state())
            .verify_credential(verify("k-123", false))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "user not found"),
        );
        let err = svc_of(&state_bare())
            .verify_credential(verify("k-123", false))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::Unavailable, "db error")
        );
    }

    #[tokio::test]
    async fn change_credential_scopes_the_lookup_to_the_caller() {
        let change = |old: &str, new: &str, need_decrypt: bool, tenant: &'static str| {
            with_headers(
                Request::new(ChangeCredentialRequest {
                    identity_type: IdentityType::Username as i32,
                    identifier: "alice".into(),
                    old_credential: old.into(),
                    new_credential: new.into(),
                    need_decrypt,
                }),
                &[("x-tenant-id", tenant)],
            )
        };
        // The tenant scope rides the lookup, then the write.
        let state = Script::new().q([row()]).q([row()]).state();
        svc_of(&state)
            .change_credential(change("k-123", "k-new", false, "3"))
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains("\"tenant_id\" = "), "{}", log[0]);
        assert!(
            log[1].starts_with("UPDATE \"sys_user_credentials\""),
            "{}",
            log[1]
        );
        // Without a tenant the lookup is unscoped.
        let state = Script::new().q([row()]).q([row()]).state();
        svc_of(&state)
            .change_credential(change("k-123", "k-new", false, "0"))
            .await
            .unwrap();
        let log = sql_log(&state.db);
        let where_clause = log[0].split("WHERE").nth(1).unwrap_or("");
        assert!(!where_clause.contains("\"tenant_id\""));
        // A wrong old credential, a malformed wire form on either side, a
        // missing row and an empty new credential are each refused.
        let err = svc_of(&Script::new().q([row()]).state())
            .change_credential(change("wrong", "k-new", false, "3"))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "invalid old password"),
        );
        let err = svc_of(&state_bare())
            .change_credential(change("not-base64!!", "k-new", true, "3"))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "invalid old credential format");
        let err = svc_of(&state_bare())
            .change_credential(change(
                "h1EAUNtwVm48wiz7iW1sjw==",
                "not-base64!!",
                true,
                "3",
            ))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "invalid new credential format");
        let err = svc_of(&Script::new().none().state())
            .change_credential(change("k-123", "k-new", false, "3"))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "user credential not found"),
        );
        let err = svc_of(&Script::new().q([row()]).state())
            .change_credential(change("k-123", "", false, "3"))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "new credential cannot be empty");
        // A failing write is Internal.
        let err = svc_of(&Script::new().q([row()]).state())
            .change_credential(change("k-123", "k-new", false, "3"))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn reset_credential_skips_the_old_check() {
        let reset = |new: &str, need_decrypt: bool, tenant: &'static str| {
            with_headers(
                Request::new(ResetCredentialRequest {
                    identity_type: IdentityType::Username as i32,
                    identifier: "alice".into(),
                    new_credential: new.into(),
                    need_decrypt,
                }),
                &[("x-tenant-id", tenant)],
            )
        };
        let state = Script::new().q([row()]).q([row()]).state();
        svc_of(&state)
            .reset_credential(reset("k-new", false, "3"))
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains("\"tenant_id\" = "), "{}", log[0]);
        assert!(
            log[1].starts_with("UPDATE \"sys_user_credentials\""),
            "{}",
            log[1]
        );
        let err = svc_of(&state_bare())
            .reset_credential(reset("not-base64!!", true, "3"))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (
                tonic::Code::InvalidArgument,
                "invalid new credential format",
            ),
        );
        let err = svc_of(&Script::new().q([row()]).state())
            .reset_credential(reset("", false, "3"))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "new credential cannot be empty");
        let err = svc_of(&Script::new().none().state())
            .reset_credential(reset("k-new", false, "3"))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "user credential not found"),
        );
        let err = svc_of(&Script::new().q([row()]).state())
            .reset_credential(reset("k-new", false, "3"))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request_with(headers: &[(&'static str, &'static str)]) -> Request<()> {
        let mut request = Request::new(());
        for (name, value) in headers {
            request.metadata_mut().insert(*name, value.parse().unwrap());
        }
        request
    }

    #[test]
    fn tenant_scope_reads_the_trusted_stamp_then_the_operator_bag() {
        // The anonymous chain's trusted stamp leads ...
        assert_eq!(
            scoped_tenant_of(&request_with(&[
                ("x-md-global-tenant-id", "5"),
                ("x-tenant-id", "7")
            ])),
            Some(5)
        );
        // ... else the operator bag.
        assert_eq!(
            scoped_tenant_of(&request_with(&[("x-tenant-id", "7")])),
            Some(7)
        );
        // The platform scope (0) is "no scope": a stamp must be positive to lead.
        assert_eq!(
            scoped_tenant_of(&request_with(&[
                ("x-md-global-tenant-id", "0"),
                ("x-tenant-id", "7")
            ])),
            Some(7)
        );
        // Nothing named: unscoped (the platform caller) — never negative.
        let unscoped: [&[(&str, &str)]; 4] = [
            &[],
            &[("x-tenant-id", "0")],
            &[("x-tenant-id", "-3")],
            &[("x-md-global-tenant-id", "abc"), ("x-tenant-id", "")],
        ];
        for headers in unscoped {
            assert_eq!(
                scoped_tenant_of(&request_with(headers)),
                None,
                "{headers:?}"
            );
        }
    }

    /// A full credential row (the golden schema's 21 columns).
    fn row() -> store::entities::sys_user_credentials::Model {
        store::entities::sys_user_credentials::Model {
            id: 9,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            tenant_id: Some(3),
            user_id: Some(42),
            identity_type: Some("EMAIL".into()),
            identifier: Some("alice@example.com".into()),
            credential_type: Some("PASSWORD_HASH".into()),
            credential: Some("hash".into()),
            is_primary: Some(true),
            status: Some("ENABLED".into()),
            extra_info: Some(serde_json::json!({"k": "v"})),
            provider: Some("local".into()),
            provider_account_id: Some("acc-1".into()),
            activate_token_hash: None,
            activate_token_expires_at: None,
            activate_token_used_at: None,
            reset_token_hash: None,
            reset_token_expires_at: None,
            reset_token_used_at: None,
        }
    }

    #[test]
    fn credential_proto_reads_the_varchar_enums_back_through_their_names() {
        let p = credential_proto(row());
        // The id is a plain int64 (never optional in the proto).
        assert_eq!(p.id, 9);
        assert_eq!(p.tenant_id, Some(3));
        assert_eq!(p.user_id, Some(42));
        assert_eq!(
            p.identity_type,
            IdentityType::from_str_name("EMAIL").map(|e| e as i32)
        );
        assert_eq!(
            p.credential_type,
            CredentialType::from_str_name("PASSWORD_HASH").map(|e| e as i32)
        );
        assert_eq!(
            p.status,
            CredentialStatus::from_str_name("ENABLED").map(|e| e as i32)
        );
        assert_eq!(p.identifier.as_deref(), Some("alice@example.com"));
        assert_eq!(p.credential.as_deref(), Some("hash"));
        assert_eq!(p.is_primary, Some(true));
        // The JSON column rides as its text form.
        assert_eq!(p.extra_info.as_deref(), Some(r#"{"k":"v"}"#));
        assert_eq!(p.provider.as_deref(), Some("local"));
        assert_eq!(p.provider_account_id.as_deref(), Some("acc-1"));

        // A varchar value outside the enum reads as absent — never a
        // guessed ordinal.
        let p = credential_proto(store::entities::sys_user_credentials::Model {
            status: Some("FROZEN".into()),
            identity_type: None,
            ..row()
        });
        assert_eq!(p.status, None);
        assert_eq!(p.identity_type, None);

        // Every declared status name lands on its own ordinal.
        for v in 0..=20 {
            if let Ok(e) = CredentialStatus::try_from(v) {
                let p = credential_proto(store::entities::sys_user_credentials::Model {
                    status: Some(e.as_str_name().into()),
                    ..row()
                });
                assert_eq!(p.status, Some(v), "{e:?}");
            }
        }
    }
}
