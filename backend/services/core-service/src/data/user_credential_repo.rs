//! userCredentialRepo — the data layer of the credential domain,
//! mirroring the reference's `user_credential_repo.go`: the paged
//! listing, the by-id/by-identifier fetches (tenant-scoped — platform
//! tenant 0 stays unscoped), the insert/update with the bcrypt
//! `prepareCredential` front, and the verify/change/reset trio with
//! the AES unwrap, the dummy-verify timing equalizer and the
//! ENABLED-only gate.

use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, DatabaseConnection, EntityTrait, QueryFilter, Set,
};
use tonic::Status;

use proto::proto::authentication::service::v1 as authv1;
use proto::proto::pagination::PagingRequest;
use store::entities::sys_user_credentials;
use store::entities::sys_user_credentials as entity;
use store::paging::fetch_paged;

use crate::state::{db_status, not_found_status, StatusResult};

/// The proto enum number → the varchar value the golden schema stores
/// (the proto string names ARE the stored values); unknown numbers
/// collapse to the zero value like the reference's enum converter.
pub fn identity_type_name(v: i32) -> Option<String> {
    use proto::proto::authentication::service::v1::user_credential::IdentityType;
    Some(
        IdentityType::try_from(v)
            .map(|e| e.as_str_name())
            .unwrap_or("USERNAME")
            .to_string(),
    )
}

pub fn credential_type_name(v: i32) -> Option<String> {
    use proto::proto::authentication::service::v1::user_credential::CredentialType;
    Some(
        CredentialType::try_from(v)
            .map(|e| e.as_str_name())
            .unwrap_or("TYPE_UNSPECIFIED")
            .to_string(),
    )
}

pub fn status_name(v: i32) -> Option<String> {
    use proto::proto::authentication::service::v1::user_credential::Status;
    Some(
        Status::try_from(v)
            .map(|e| e.as_str_name())
            .unwrap_or("DISABLED")
            .to_string(),
    )
}

fn bad(message: &str) -> Status {
    Status::invalid_argument(message.to_string())
}

/// The stored form of a new credential — bcrypt for PASSWORD_HASH,
/// verbatim otherwise (the reference's prepareCredential).
pub fn prepare_credential(credential_type: Option<&str>, plain: &str) -> Result<String, Status> {
    match credential_type {
        Some("PASSWORD_HASH") => {
            store::crypto::hash_password(plain).map_err(|_| bad("hash new password failed"))
        }
        _ => Ok(plain.to_string()),
    }
}

/// The stored-credential check — bcrypt for PASSWORD_HASH, plain
/// equality otherwise; an empty presented credential never matches
/// (the reference's verifyCredential).
fn verify_credential(credential_type: Option<&str>, plain: &str, stored: &str) -> bool {
    if plain.is_empty() {
        return false;
    }
    match credential_type {
        Some("PASSWORD_HASH") => store::crypto::verify_password(plain, stored),
        _ => plain == stored,
    }
}

/// The tenant scope of the caller — `Some` when a positive tenant id
/// rides the request (the viewer's tenant); the platform (tenant 0)
/// stays unscoped (the reference's maybeTenantFromViewer).
fn tenant_condition(cond: Condition, tenant: Option<i64>) -> Condition {
    match tenant.filter(|t| *t > 0) {
        Some(tid) => cond.add(entity::Column::TenantId.eq(tid)),
        None => cond,
    }
}

fn identifier_condition(identity_type: &str, identifier: &str, tenant: Option<i64>) -> Condition {
    tenant_condition(
        Condition::all()
            .add(entity::Column::IdentityType.eq(identity_type))
            .add(entity::Column::Identifier.eq(identifier)),
        tenant,
    )
}

/// The paged listing (the reference's List).
pub async fn list(
    db: &DatabaseConnection,
    req: &PagingRequest,
) -> StatusResult<(Vec<entity::Model>, u64)> {
    fetch_paged(db, entity::Entity::find(), req)
        .await
        .map_err(|e| Status::internal(e.message))
}

/// The by-id fetch (the reference's Get with the Id query).
pub async fn by_id(db: &DatabaseConnection, id: i64) -> StatusResult<entity::Model> {
    entity::Entity::find_by_id(id)
        .one(db)
        .await
        .map_err(db_status)?
        .ok_or_else(|| crate::state::not_found_status("user credential"))
}

/// The by-identifier fetch with the tenant scope (the reference's
/// GetByIdentifier).
pub async fn by_identifier(
    db: &DatabaseConnection,
    identity_type: &str,
    identifier: &str,
    tenant: Option<i64>,
) -> StatusResult<entity::Model> {
    entity::Entity::find()
        .filter(identifier_condition(identity_type, identifier, tenant))
        .one(db)
        .await
        .map_err(db_status)?
        .ok_or_else(|| Status::not_found("user credential not found"))
}

/// The jsonb form of the extra-info string.
fn extra_info_json(value: &Option<String>) -> Option<sea_orm::prelude::Json> {
    value
        .as_ref()
        .map(|s| serde_json::from_str(s).unwrap_or(serde_json::Value::String(s.clone())))
}

/// The insert (the reference's CreateWithTx): the credential is
/// bcrypt-hashed up front when the type is PASSWORD_HASH.
pub async fn insert(
    db: &DatabaseConnection,
    data: authv1::UserCredential,
) -> StatusResult<entity::Model> {
    let credential = match data.credential.as_deref() {
        Some(c) => {
            let kind = data.credential_type.and_then(credential_type_name);
            Some(prepare_credential(kind.as_deref(), c)?)
        }
        None => None,
    };
    let row = entity::ActiveModel {
        tenant_id: Set(data.tenant_id),
        user_id: Set(data.user_id),
        identity_type: Set(data.identity_type.and_then(identity_type_name)),
        identifier: Set(data.identifier),
        credential_type: Set(data.credential_type.and_then(credential_type_name)),
        credential: Set(credential),
        is_primary: Set(data.is_primary),
        status: Set(data.status.and_then(status_name)),
        extra_info: Set(extra_info_json(&data.extra_info)),
        provider: Set(data.provider),
        provider_account_id: Set(data.provider_account_id),
        created_at: Set(Some(store::now())),
        ..Default::default()
    }
    .insert(db)
    .await
    .map_err(db_status)?;
    Ok(row)
}

/// Whether the update-mask (json or proto names) selects a field; no
/// mask selects everything.
fn in_mask(mask: Option<&pbjson_types::FieldMask>, field: &str) -> bool {
    let Some(mask) = mask else {
        return true;
    };
    let mut camel = String::with_capacity(field.len());
    for (i, part) in field.split('_').enumerate() {
        if i == 0 {
            camel.push_str(part);
        } else {
            let mut chars = part.chars();
            if let Some(head) = chars.next() {
                camel.extend(head.to_uppercase());
                camel.push_str(chars.as_str());
            }
        }
    }
    mask.paths.iter().any(|p| p == field || p == camel.as_str())
}

/// The update (the reference's Update): allow_missing creates the row
/// when absent; the credential re-runs prepareCredential; the update
/// mask (when present) selects the applied fields; user_id/tenant_id
/// never move.
pub async fn update(
    db: &DatabaseConnection,
    req: authv1::UpdateUserCredentialRequest,
) -> StatusResult<()> {
    let Some(data) = req.data else {
        return Err(bad("invalid request"));
    };
    let exists = entity::Entity::find_by_id(req.id)
        .one(db)
        .await
        .map_err(db_status)?
        .is_some();
    if req.allow_missing == Some(true) && !exists {
        insert(db, data).await?;
        return Ok(());
    }
    let row = by_id(db, req.id).await?;

    let credential = if in_mask(req.update_mask.as_ref(), "credential") {
        match data.credential.as_deref() {
            Some(c) => {
                let kind = data.credential_type.and_then(credential_type_name);
                Some(prepare_credential(kind.as_deref(), c)?)
            }
            None => None,
        }
    } else {
        None
    };

    let mut a: entity::ActiveModel = row.into();
    if in_mask(req.update_mask.as_ref(), "identity_type") {
        if let Some(v) = data.identity_type {
            a.identity_type = Set(identity_type_name(v));
        }
    }
    if in_mask(req.update_mask.as_ref(), "identifier") {
        if let Some(v) = data.identifier {
            a.identifier = Set(Some(v));
        }
    }
    if in_mask(req.update_mask.as_ref(), "credential_type") {
        if let Some(v) = data.credential_type {
            a.credential_type = Set(credential_type_name(v));
        }
    }
    if let Some(credential) = credential {
        a.credential = Set(Some(credential));
    }
    if in_mask(req.update_mask.as_ref(), "is_primary") {
        if let Some(v) = data.is_primary {
            a.is_primary = Set(Some(v));
        }
    }
    if in_mask(req.update_mask.as_ref(), "status") {
        if let Some(v) = data.status {
            a.status = Set(status_name(v));
        }
    }
    if in_mask(req.update_mask.as_ref(), "extra_info") {
        a.extra_info = Set(extra_info_json(&data.extra_info));
    }
    if in_mask(req.update_mask.as_ref(), "provider") {
        if let Some(v) = data.provider {
            a.provider = Set(Some(v));
        }
    }
    if in_mask(req.update_mask.as_ref(), "provider_account_id") {
        if let Some(v) = data.provider_account_id {
            a.provider_account_id = Set(Some(v));
        }
    }
    a.updated_at = Set(Some(store::now()));
    a.update(db).await.map_err(db_status)?;
    Ok(())
}

/// The delete (the reference's Delete) — zero affected rows is a miss.
pub async fn delete(db: &DatabaseConnection, id: i64) -> StatusResult<()> {
    let res = entity::Entity::delete_by_id(id)
        .exec(db)
        .await
        .map_err(db_status)?;
    if res.rows_affected == 0 {
        return Err(crate::state::not_found_status("user credential"));
    }
    Ok(())
}

/// The credential check of the reference's FindUserCredential: locate
/// the row inside the tenant scope, gate on ENABLED, bcrypt-compare —
/// with the dummy verify on every miss so response times do not leak
/// existence. Returns the matched user id.
pub async fn find_user_credential(
    db: &DatabaseConnection,
    tenant_id: i64,
    identity_type: &str,
    identifier: &str,
    credential: &str,
    need_decrypt: bool,
) -> Result<i64, Status> {
    let plain = if need_decrypt {
        store::crypto::decrypt_login_credential(credential)
            .map_err(|_| bad("invalid credential format"))?
    } else {
        credential.to_string()
    };

    let row = entity::Entity::find()
        .filter(identifier_condition(
            identity_type,
            identifier,
            Some(tenant_id),
        ))
        .one(db)
        .await
        .map_err(|_| Status::unavailable("db error"))?;

    let miss = || Status::not_found("user not found");
    let Some(row) = row else {
        store::crypto::dummy_verify();
        return Err(miss());
    };
    if row.status.as_deref() != Some("ENABLED")
        || row.credential_type.is_none()
        || row.credential.is_none()
    {
        store::crypto::dummy_verify();
        return Err(miss());
    }
    let user_id = row.user_id.unwrap_or(0);
    if user_id == 0 {
        store::crypto::dummy_verify();
        return Err(miss());
    }

    if verify_credential(
        row.credential_type.as_deref(),
        &plain,
        row.credential.as_deref().unwrap_or_default(),
    ) {
        return Ok(user_id);
    }
    Err(bad("incorrect password"))
}

/// The change (the reference's ChangeCredential): both credentials
/// unwrap when need_decrypt, the old one verifies against the stored
/// row, then the new one hashes in — all inside the caller's tenant
/// scope.
pub async fn change_credential(
    db: &DatabaseConnection,
    tenant: Option<i64>,
    identity_type: i32,
    identifier: &str,
    old_credential: &str,
    new_credential: &str,
    need_decrypt: bool,
) -> StatusResult<()> {
    let decrypt = |value: &str, what: &str| -> Result<String, Status> {
        if !need_decrypt {
            return Ok(value.to_string());
        }
        store::crypto::decrypt_login_credential(value)
            .map_err(|_| bad(&format!("invalid {what} credential format")))
    };
    let old_plain = decrypt(old_credential, "old")?;
    let new_plain = decrypt(new_credential, "new")?;

    let type_name = identity_type_name(identity_type).unwrap_or_else(|| "USERNAME".to_string());
    let row = entity::Entity::find()
        .filter(identifier_condition(&type_name, identifier, tenant))
        .one(db)
        .await
        .map_err(db_status)?
        .ok_or_else(|| Status::not_found("user credential not found"))?;

    if !verify_credential(
        row.credential_type.as_deref(),
        &old_plain,
        row.credential.as_deref().unwrap_or_default(),
    ) {
        return Err(bad("invalid old password"));
    }

    let prepared = prepare_credential(row.credential_type.as_deref(), &new_plain)?;
    if prepared.is_empty() {
        return Err(bad("new credential cannot be empty"));
    }

    let mut a: entity::ActiveModel = row.into();
    a.credential = Set(Some(prepared));
    a.updated_at = Set(Some(store::now()));
    a.update(db).await.map_err(db_status)?;
    Ok(())
}

/// The reset (the reference's ResetCredential): the change without the
/// old-credential check (the forgot-password face).
pub async fn reset_credential(
    db: &DatabaseConnection,
    tenant: Option<i64>,
    identity_type: i32,
    identifier: &str,
    new_credential: &str,
    need_decrypt: bool,
) -> StatusResult<()> {
    let new_plain = if need_decrypt {
        store::crypto::decrypt_login_credential(new_credential)
            .map_err(|_| bad("invalid new credential format"))?
    } else {
        new_credential.to_string()
    };

    let type_name = identity_type_name(identity_type).unwrap_or_else(|| "USERNAME".to_string());
    let row = entity::Entity::find()
        .filter(identifier_condition(&type_name, identifier, tenant))
        .one(db)
        .await
        .map_err(db_status)?
        .ok_or_else(|| Status::not_found("user credential not found"))?;

    let prepared = prepare_credential(row.credential_type.as_deref(), &new_plain)?;
    if prepared.is_empty() {
        return Err(bad("new credential cannot be empty"));
    }

    let mut a: entity::ActiveModel = row.into();
    a.credential = Set(Some(prepared));
    a.updated_at = Set(Some(store::now()));
    a.update(db).await.map_err(db_status)?;
    Ok(())
}
pub async fn user_credentials_by_id(
    db: &DatabaseConnection,
    id: i64,
) -> StatusResult<sys_user_credentials::Model> {
    sys_user_credentials::Entity::find_by_id(id)
        .one(db)
        .await
        .map_err(db_status)?
        .ok_or_else(|| not_found_status("user credentials"))
}
pub async fn insert_user_credentials(
    db: &DatabaseConnection,
    a: sys_user_credentials::ActiveModel,
) -> StatusResult<sys_user_credentials::Model> {
    use sea_orm::ActiveModelTrait as _;
    a.insert(db).await.map_err(db_status)
}
pub async fn update_user_credentials(
    db: &DatabaseConnection,
    a: sys_user_credentials::ActiveModel,
) -> StatusResult<sys_user_credentials::Model> {
    use sea_orm::ActiveModelTrait as _;
    a.update(db).await.map_err(db_status)
}
pub async fn delete_user_credentials(db: &DatabaseConnection, id: i64) -> StatusResult<()> {
    sys_user_credentials::Entity::delete_by_id(id)
        .exec(db)
        .await
        .map_err(db_status)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enum_names_collapse_unknown_numbers_onto_the_safe_defaults() {
        use proto::proto::authentication::service::v1::user_credential::{
            CredentialType, IdentityType, Status,
        };
        // Every declared number reads back through its own name ...
        for v in 0..=1000 {
            if let Ok(e) = IdentityType::try_from(v) {
                assert_eq!(
                    identity_type_name(v).as_deref(),
                    Some(e.as_str_name()),
                    "{v}"
                );
            }
            if let Ok(e) = CredentialType::try_from(v) {
                assert_eq!(
                    credential_type_name(v).as_deref(),
                    Some(e.as_str_name()),
                    "{v}"
                );
            }
            if let Ok(e) = Status::try_from(v) {
                assert_eq!(status_name(v).as_deref(), Some(e.as_str_name()), "{v}");
            }
        }
        // ... and an unknown number never answers None: each family folds
        // onto its own default (the reference's enum converter).
        for v in [-100, -1, 7, 999] {
            assert_eq!(identity_type_name(v).as_deref(), Some("USERNAME"), "{v}");
            assert_eq!(
                credential_type_name(v).as_deref(),
                Some("TYPE_UNSPECIFIED"),
                "{v}"
            );
            assert_eq!(status_name(v).as_deref(), Some("DISABLED"), "{v}");
        }
    }

    #[test]
    fn prepare_credential_hashes_only_the_password_family() {
        let hashed = prepare_credential(Some("PASSWORD_HASH"), "s3cret").unwrap();
        assert!(hashed.starts_with("$2"), "{hashed}");
        assert_ne!(
            hashed, "s3cret",
            "the plaintext never rides the stored form"
        );
        // Every other type — and an absent one — stores the value verbatim:
        // the caller's layer owns them (API keys, OAuth tokens).
        for kind in [None, Some("API_KEY"), Some(""), Some("password_hash")] {
            assert_eq!(
                prepare_credential(kind, "raw-value").unwrap(),
                "raw-value",
                "{kind:?}"
            );
        }
    }

    #[test]
    fn verify_credential_splits_hashed_and_verbatim_rows() {
        // Verbatim rows compare directly — API keys and the like.
        assert!(verify_credential(Some("API_KEY"), "k-123", "k-123"));
        assert!(!verify_credential(Some("API_KEY"), "k-123", "k-124"));
        assert!(verify_credential(None, "k-123", "k-123"));
        // An empty presentation never verifies — not even against an empty
        // row, in either branch.
        assert!(!verify_credential(Some("API_KEY"), "", ""));
        assert!(!verify_credential(None, "", ""));
        assert!(!verify_credential(Some("PASSWORD_HASH"), "", "not-a-hash"));
        // The hashed branch rides bcrypt (the reference dummy is a live
        // hash of some other password).
        assert!(!verify_credential(
            Some("PASSWORD_HASH"),
            "definitely-not-the-password",
            store::crypto::DUMMY_PASSWORD_HASH
        ));
    }

    #[test]
    fn extra_info_keeps_non_json_text_verbatim() {
        assert_eq!(extra_info_json(&None), None);
        assert_eq!(
            extra_info_json(&Some(r#"{"k":"v"}"#.into())),
            Some(serde_json::json!({"k": "v"}))
        );
        assert_eq!(
            extra_info_json(&Some("plain text".into())),
            Some(serde_json::Value::String("plain text".into()))
        );
        // The empty string is not JSON — it stays the empty string.
        assert_eq!(
            extra_info_json(&Some(String::new())),
            Some(serde_json::Value::String(String::new()))
        );
    }

    #[test]
    fn in_mask_accepts_the_snake_and_camel_spellings() {
        let mask = |paths: &[&str]| pbjson_types::FieldMask {
            paths: paths.iter().map(|p| p.to_string()).collect(),
        };
        // An absent mask is the full update.
        assert!(in_mask(None, "anything"));

        // The field's own spelling and its camelCase path both match.
        let m = mask(&["identityType", "status"]);
        assert!(in_mask(Some(&m), "identity_type"));
        assert!(in_mask(Some(&m), "identityType"));
        assert!(in_mask(Some(&m), "status"));
        assert!(!in_mask(Some(&m), "credential"));

        // Segments camel-case one by one — and only that exact casing matches.
        let m = mask(&["activateTokenExpiresAt"]);
        assert!(in_mask(Some(&m), "activate_token_expires_at"));
        let m = mask(&["activateTokenExpiresat"]);
        assert!(!in_mask(Some(&m), "activate_token_expires_at"));

        // An explicitly empty mask masks everything out.
        assert!(!in_mask(Some(&mask(&[])), "status"));
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::state::AppState;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use proto::proto::authentication::service::v1::user_credential::{
        CredentialType, IdentityType, Status as CredentialStatus,
    };

    /// A verbatim (API_KEY) credential row — the paths without bcrypt.
    fn api_key_row() -> entity::Model {
        entity::Model {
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

    /// A PASSWORD_HASH row carrying the given stored hash.
    fn hashed_row(hash: String) -> entity::Model {
        entity::Model {
            credential_type: Some("PASSWORD_HASH".into()),
            credential: Some(hash),
            ..api_key_row()
        }
    }

    fn mask_of(paths: &[&str]) -> pbjson_types::FieldMask {
        pbjson_types::FieldMask {
            paths: paths.iter().map(|p| p.to_string()).collect(),
        }
    }

    fn data() -> authv1::UserCredential {
        authv1::UserCredential {
            identity_type: Some(IdentityType::Username as i32),
            identifier: Some("alice".into()),
            credential_type: Some(CredentialType::ApiKey as i32),
            credential: Some("k-123".into()),
            is_primary: Some(true),
            status: Some(CredentialStatus::Enabled as i32),
            extra_info: Some(r#"{"k":"v"}"#.into()),
            provider: Some("local".into()),
            provider_account_id: Some("acc-1".into()),
            ..Default::default()
        }
    }

    /// The bound parameters of every statement so far, in order (drains
    /// the log) — the written values the SQL text only shows as `$n`.
    fn bound_values(db: &DatabaseConnection) -> Vec<Vec<sea_orm::Value>> {
        db.clone()
            .into_transaction_log()
            .iter()
            .flat_map(|t| t.statements())
            .map(|s| s.values.clone().map(|v| v.0).unwrap_or_default())
            .collect()
    }

    #[tokio::test]
    async fn list_pages_the_rows() {
        let state = Script::new()
            .q([count_row(2)])
            .q([api_key_row(), api_key_row()])
            .state();
        let (rows, total) = list(&state.db, &PagingRequest::default()).await.unwrap();
        assert_eq!((rows.len(), total), (2, 2));
        assert_eq!(sql_log(&state.db).len(), 2, "count then page");
        let state = Script::new().q_err(db_err()).state();
        let err = list(&state.db, &PagingRequest::default())
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn by_id_and_by_identifier_answer_hit_miss_and_failure() {
        let state = Script::new().q([api_key_row()]).state();
        assert_eq!(by_id(&state.db, 9).await.unwrap().id, 9);
        let state = Script::new().none().state();
        let err = by_id(&state.db, 9).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "user credential not found")
        );
        let err = by_id(&state_bare().db, 9).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);

        // A positive tenant scopes the identifier lookup onto the tenant column.
        let state = Script::new().q([api_key_row()]).state();
        let got = by_identifier(&state.db, "USERNAME", "alice", Some(3))
            .await
            .unwrap();
        assert_eq!(got.id, 9);
        let log = sql_log(&state.db);
        assert!(log[0].contains(r#""identity_type" = $1"#), "{}", log[0]);
        assert!(log[0].contains(r#""identifier" = "#), "{}", log[0]);
        assert!(log[0].contains(r#""tenant_id" = "#), "{}", log[0]);
        // The platform scope (absent, zero or negative) leaves the column out.
        for tenant in [None, Some(0), Some(-3)] {
            let state = Script::new().q([api_key_row()]).state();
            by_identifier(&state.db, "USERNAME", "alice", tenant)
                .await
                .unwrap();
            let log = sql_log(&state.db);
            let where_clause = log[0].split("WHERE").nth(1).unwrap_or("");
            assert!(!where_clause.contains("\"tenant_id\""), "{}", log[0]);
        }
        let state = Script::new().none().state();
        let err = by_identifier(&state.db, "USERNAME", "alice", None)
            .await
            .unwrap_err();
        assert_eq!(err.message(), "user credential not found");
        let err = by_identifier(&state_bare().db, "USERNAME", "alice", None)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn insert_hashes_the_password_family_and_stores_the_rest_verbatim() {
        // A verbatim credential rides through untouched.
        let state = Script::new().q([api_key_row()]).state();
        let inserted = insert(&state.db, data()).await.unwrap();
        assert_eq!(inserted.id, 9);
        let log = sql_log(&state.db);
        assert!(
            log[0].starts_with("INSERT INTO \"sys_user_credentials\""),
            "{}",
            log[0]
        );

        // A PASSWORD_HASH credential is bcrypt-hashed up front: the bound
        // value is the hash, never the plaintext.
        let state = Script::new().q([hashed_row(String::new())]).state();
        insert(
            &state.db,
            authv1::UserCredential {
                credential_type: Some(CredentialType::PasswordHash as i32),
                credential: Some("s3cret".into()),
                ..data()
            },
        )
        .await
        .unwrap();
        let bound = bound_values(&state.db).pop().unwrap();
        assert!(
            bound
                .iter()
                .any(|v| matches!(v, sea_orm::Value::String(Some(h)) if h.starts_with("$2"))),
            "{bound:?}"
        );
        assert!(
            !bound
                .iter()
                .any(|v| matches!(v, sea_orm::Value::String(Some(h)) if h == "s3cret")),
            "{bound:?}"
        );

        // A row without a credential inserts the absent column.
        let state = Script::new()
            .q([entity::Model {
                credential: None,
                ..api_key_row()
            }])
            .state();
        insert(
            &state.db,
            authv1::UserCredential {
                credential: None,
                ..data()
            },
        )
        .await
        .unwrap();

        // A failing insert surfaces as Internal.
        let err = insert(&state_bare().db, data()).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_requires_the_data_and_follows_the_allow_missing_switch() {
        let err = update(
            &state_bare().db,
            authv1::UpdateUserCredentialRequest::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "invalid request")
        );

        let req = |allow_missing: Option<bool>| authv1::UpdateUserCredentialRequest {
            id: 9,
            allow_missing,
            data: Some(data()),
            ..Default::default()
        };
        // Absent without the switch: not found.
        let state = Script::new().none().none().state();
        let err = update(&state.db, req(None)).await.unwrap_err();
        assert_eq!(err.message(), "user credential not found");
        // Absent with the switch: the row is inserted instead.
        let state = Script::new().none().q([api_key_row()]).state();
        update(&state.db, req(Some(true))).await.unwrap();
        let log = sql_log(&state.db);
        assert!(
            log[1].starts_with("INSERT INTO \"sys_user_credentials\""),
            "{}",
            log[1]
        );
        // Present with the switch: the ordinary update (probe, read, write).
        let state = Script::new()
            .q([api_key_row()])
            .q([api_key_row()])
            .q([api_key_row()])
            .state();
        update(&state.db, req(Some(true))).await.unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 3);
        assert!(
            log[2].starts_with("UPDATE \"sys_user_credentials\""),
            "{}",
            log[2]
        );
        // The write failing surfaces as Internal.
        let state = Script::new().q([api_key_row()]).q([api_key_row()]).state();
        let err = update(&state.db, req(None)).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_mask_selects_the_applied_columns() {
        let req = |paths: &[&str]| authv1::UpdateUserCredentialRequest {
            id: 9,
            update_mask: Some(mask_of(paths)),
            data: Some(authv1::UserCredential {
                identity_type: Some(IdentityType::Email as i32),
                identifier: Some("bob".into()),
                status: Some(CredentialStatus::Disabled as i32),
                credential: Some("k-999".into()),
                provider: Some("local".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let set_clause = |state: &AppState| {
            let log = sql_log(&state.db);
            assert_eq!(log.len(), 3, "probe, read, write");
            log[2].clone()
        };
        // Only the declared columns ride — the camel and snake spellings both.
        let state = Script::new()
            .q([api_key_row()])
            .q([api_key_row()])
            .q([api_key_row()])
            .state();
        update(
            &state.db,
            req(&["identifier", "status", "identityType", "extraInfo"]),
        )
        .await
        .unwrap();
        let set = set_clause(&state);
        for column in [
            "\"identifier\" = ",
            "\"status\" = ",
            "\"identity_type\" = ",
            "\"extra_info\" = ",
        ] {
            assert!(set.contains(column), "{column:?} missing from {set}");
        }
        for column in [
            "\"credential\" = ",
            "\"provider\" = ",
            "\"credential_type\" = ",
        ] {
            assert!(!set.contains(column), "{column:?} unexpected in {set}");
        }
        // The credential column rides when its mask path is declared.
        let state = Script::new()
            .q([api_key_row()])
            .q([api_key_row()])
            .q([api_key_row()])
            .state();
        update(&state.db, req(&["credential", "providerAccountId"]))
            .await
            .unwrap();
        let set = set_clause(&state);
        assert!(set.contains("\"credential\" = "), "{set}");
        // provider_account_id is declared but the payload leaves it unset: no write.
        assert!(!set.contains("\"provider_account_id\" = "), "{set}");
        // An explicitly empty mask writes the timestamp alone.
        let state = Script::new()
            .q([api_key_row()])
            .q([api_key_row()])
            .q([api_key_row()])
            .state();
        update(&state.db, req(&[])).await.unwrap();
        let set = set_clause(&state);
        assert!(set.contains("\"updated_at\" = "), "{set}");
        assert!(!set.contains("\"identifier\" = "), "{set}");
    }

    #[tokio::test]
    async fn delete_counts_the_affected_rows() {
        let state = Script::new().exec(1).state();
        delete(&state.db, 9).await.unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"sys_user_credentials\""));
        // Zero affected rows is the labelled not-found.
        let state = Script::new().exec(0).state();
        let err = delete(&state.db, 9).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "user credential not found")
        );
        let err = delete(&state_bare().db, 9).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn find_user_credential_gates_on_the_enabled_credential_row() {
        // The wire form is base64(AES): the reference vector carries
        // "admin", which matches the verbatim row after the unwrap.
        let state = Script::new()
            .q([entity::Model {
                credential: Some("admin".into()),
                ..api_key_row()
            }])
            .state();
        let uid = find_user_credential(
            &state.db,
            3,
            "USERNAME",
            "alice",
            "h1EAUNtwVm48wiz7iW1sjw==",
            true,
        )
        .await
        .unwrap();
        assert_eq!(uid, 42);
        assert!(
            sql_log(&state.db)[0]
                .split("WHERE")
                .nth(1)
                .unwrap_or("")
                .contains(r#""tenant_id" = "#),
            "the check always runs inside a tenant scope"
        );
        // A malformed wire form is refused before any lookup.
        let state = Script::new().state();
        let err = find_user_credential(&state.db, 0, "USERNAME", "alice", "not-base64!!", true)
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "invalid credential format")
        );
        assert!(sql_log(&state.db).is_empty());

        // A miss, a disabled row, a credential-less row and a user-less
        // row all answer the same not-found.
        async fn find(state: &AppState, presented: &str) -> Result<i64, Status> {
            find_user_credential(&state.db, 0, "USERNAME", "alice", presented, false).await
        }
        async fn miss(state: &AppState) {
            let err = find(state, "k-123").await.unwrap_err();
            assert_eq!(
                (err.code(), err.message()),
                (tonic::Code::NotFound, "user not found")
            );
        }
        miss(&Script::new().none().state()).await;
        miss(
            &Script::new()
                .q([entity::Model {
                    status: Some("DISABLED".into()),
                    ..api_key_row()
                }])
                .state(),
        )
        .await;
        miss(
            &Script::new()
                .q([entity::Model {
                    credential: None,
                    ..api_key_row()
                }])
                .state(),
        )
        .await;
        miss(
            &Script::new()
                .q([entity::Model {
                    credential_type: None,
                    ..api_key_row()
                }])
                .state(),
        )
        .await;
        miss(
            &Script::new()
                .q([entity::Model {
                    user_id: None,
                    ..api_key_row()
                }])
                .state(),
        )
        .await;

        // A wrong presentation is the bad-request answer; an empty one
        // never matches either.
        let err = find(&Script::new().q([api_key_row()]).state(), "k-124")
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "incorrect password")
        );
        let err = find(&Script::new().q([api_key_row()]).state(), "")
            .await
            .unwrap_err();
        assert_eq!(err.message(), "incorrect password");

        // A bcrypt row verifies through the hash.
        let hash = store::crypto::hash_password("s3cret").unwrap();
        let state = Script::new().q([hashed_row(hash.clone())]).state();
        assert_eq!(find(&state, "s3cret").await.unwrap(), 42);
        let err = find(&Script::new().q([hashed_row(hash)]).state(), "wrong")
            .await
            .unwrap_err();
        assert_eq!(err.message(), "incorrect password");

        // A failing lookup answers Unavailable — not Internal.
        let err = find_user_credential(&state_bare().db, 0, "USERNAME", "alice", "k-123", false)
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::Unavailable, "db error")
        );
    }

    #[tokio::test]
    async fn change_credential_verifies_the_old_and_writes_the_new() {
        // The wire forms unwrap first; a malformed one is refused per side.
        let state = Script::new().state();
        let err = change_credential(&state.db, None, 0, "alice", "not-base64!!", "k-new", true)
            .await
            .unwrap_err();
        assert_eq!(err.message(), "invalid old credential format");
        let err = change_credential(
            &state.db,
            None,
            0,
            "alice",
            "h1EAUNtwVm48wiz7iW1sjw==",
            "not-base64!!",
            true,
        )
        .await
        .unwrap_err();
        assert_eq!(err.message(), "invalid new credential format");
        assert!(sql_log(&state.db).is_empty());

        // A missing row is not found.
        let state = Script::new().none().state();
        let err = change_credential(&state.db, Some(3), 0, "alice", "k-123", "k-new", false)
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "user credential not found")
        );
        // A wrong old credential is refused.
        let state = Script::new().q([api_key_row()]).state();
        let err = change_credential(&state.db, None, 0, "alice", "k-124", "k-new", false)
            .await
            .unwrap_err();
        assert_eq!(err.message(), "invalid old password");
        // A verbatim row cannot take an empty new credential.
        let state = Script::new().q([api_key_row()]).state();
        let err = change_credential(&state.db, None, 0, "alice", "k-123", "", false)
            .await
            .unwrap_err();
        assert_eq!(err.message(), "new credential cannot be empty");

        // The happy path: the lookup rides the tenant scope, then the write.
        let state = Script::new().q([api_key_row()]).q([api_key_row()]).state();
        change_credential(&state.db, Some(3), 0, "alice", "k-123", "k-new", false)
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains(r#""tenant_id" = "#), "{}", log[0]);
        assert!(
            log[1].starts_with("UPDATE \"sys_user_credentials\""),
            "{}",
            log[1]
        );
        // Both wire forms compare through the unwrap ("admin").
        let state = Script::new()
            .q([entity::Model {
                credential: Some("admin".into()),
                ..api_key_row()
            }])
            .q([api_key_row()])
            .state();
        change_credential(
            &state.db,
            None,
            0,
            "alice",
            "h1EAUNtwVm48wiz7iW1sjw==",
            "h1EAUNtwVm48wiz7iW1sjw==",
            true,
        )
        .await
        .unwrap();

        // A bcrypt row verifies the old against the hash and stores the
        // new as a hash.
        let hash = store::crypto::hash_password("old-pass").unwrap();
        let state = Script::new()
            .q([hashed_row(hash)])
            .q([hashed_row(String::new())])
            .state();
        change_credential(&state.db, None, 0, "alice", "old-pass", "new-pass", false)
            .await
            .unwrap();
        let bound = bound_values(&state.db).pop().unwrap();
        assert!(
            bound
                .iter()
                .any(|v| matches!(v, sea_orm::Value::String(Some(h)) if h.starts_with("$2"))),
            "{bound:?}"
        );
        // The write failing surfaces as Internal.
        let state = Script::new().q([api_key_row()]).state();
        let err = change_credential(&state.db, None, 0, "alice", "k-123", "k-new", false)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn reset_credential_writes_the_new_without_the_old_check() {
        let state = Script::new().state();
        let err = reset_credential(&state.db, None, 0, "alice", "not-base64!!", true)
            .await
            .unwrap_err();
        assert_eq!(err.message(), "invalid new credential format");
        let state = Script::new().none().state();
        let err = reset_credential(&state.db, None, 0, "alice", "k-new", false)
            .await
            .unwrap_err();
        assert_eq!(err.message(), "user credential not found");
        let state = Script::new().q([api_key_row()]).state();
        let err = reset_credential(&state.db, None, 0, "alice", "", false)
            .await
            .unwrap_err();
        assert_eq!(err.message(), "new credential cannot be empty");

        let state = Script::new().q([api_key_row()]).q([api_key_row()]).state();
        reset_credential(&state.db, Some(3), 0, "alice", "k-new", false)
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains(r#""tenant_id" = "#), "{}", log[0]);
        assert!(
            log[1].starts_with("UPDATE \"sys_user_credentials\""),
            "{}",
            log[1]
        );
        // An unknown identity-type number folds onto USERNAME; a failing
        // write surfaces as Internal.
        let state = Script::new().q([api_key_row()]).state();
        let err = reset_credential(&state.db, None, 999, "alice", "k-new", false)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn generated_crud_faces_answer_hit_miss_and_failure() {
        let state = Script::new().q([api_key_row()]).state();
        assert_eq!(user_credentials_by_id(&state.db, 9).await.unwrap().id, 9);
        let state = Script::new().none().state();
        let err = user_credentials_by_id(&state.db, 9).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "user credentials not found")
        );
        let err = user_credentials_by_id(&state_bare().db, 9)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);

        let fresh = entity::ActiveModel {
            identifier: Set(Some("alice".into())),
            ..Default::default()
        };
        let state = Script::new().q([api_key_row()]).state();
        assert_eq!(
            insert_user_credentials(&state.db, fresh.clone())
                .await
                .unwrap()
                .id,
            9
        );
        let err = insert_user_credentials(&state_bare().db, fresh)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);

        let patched = entity::ActiveModel {
            credential: Set(Some("k-456".into())),
            ..api_key_row().into()
        };
        let state = Script::new().q([api_key_row()]).state();
        assert_eq!(
            update_user_credentials(&state.db, patched.clone())
                .await
                .unwrap()
                .id,
            9
        );
        let err = update_user_credentials(&state_bare().db, patched)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);

        let state = Script::new().exec(1).state();
        delete_user_credentials(&state.db, 9).await.unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"sys_user_credentials\""));
        let err = delete_user_credentials(&state_bare().db, 9)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
