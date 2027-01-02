//! The `dict_type` repository (dict_type_repo.go).

use sea_orm::{DatabaseConnection, EntityTrait};

use crate::state::{db_status, not_found_status, StatusResult};
use store::entities::sys_dict_types;

pub async fn dict_types_by_id(
    db: &DatabaseConnection,
    id: i64,
) -> StatusResult<sys_dict_types::Model> {
    sys_dict_types::Entity::find_by_id(id)
        .one(db)
        .await
        .map_err(db_status)?
        .ok_or_else(|| not_found_status("dict types"))
}

pub async fn insert_dict_types(
    db: &DatabaseConnection,
    a: sys_dict_types::ActiveModel,
) -> StatusResult<sys_dict_types::Model> {
    use sea_orm::ActiveModelTrait as _;
    a.insert(db).await.map_err(db_status)
}

pub async fn update_dict_types(
    db: &DatabaseConnection,
    a: sys_dict_types::ActiveModel,
) -> StatusResult<sys_dict_types::Model> {
    use sea_orm::ActiveModelTrait as _;
    a.update(db).await.map_err(db_status)
}

pub async fn delete_dict_types(db: &DatabaseConnection, id: i64) -> StatusResult<()> {
    sys_dict_types::Entity::delete_by_id(id)
        .exec(db)
        .await
        .map_err(db_status)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{sql_log, state_bare, Script};

    fn dt(id: i64) -> sys_dict_types::Model {
        sys_dict_types::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            is_enabled: Some(true),
            sort_order: None,
            tenant_id: Some(0),
            type_code: Some(format!("t{id}")),
            type_name: None,
        }
    }

    #[tokio::test]
    async fn dict_types_by_id_hits_misses_and_fails() {
        let state = Script::new().q([dt(1)]).state();
        let got = dict_types_by_id(&state.db, 1).await.unwrap();
        assert_eq!(got.id, 1);

        let state = Script::new().none().state();
        let err = dict_types_by_id(&state.db, 9).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "dict types not found")
        );
        let err = dict_types_by_id(&state_bare().db, 1).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn insert_and_update_ride_the_returning_queue() {
        let state = Script::new().q([dt(2)]).state();
        let got = insert_dict_types(
            &state.db,
            sys_dict_types::ActiveModel {
                type_code: sea_orm::Set(Some("c".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(got.id, 2);
        assert!(sql_log(&state.db)[0].starts_with("INSERT INTO \"sys_dict_types\""));
        let err = insert_dict_types(&state_bare().db, Default::default())
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);

        let mut ret = dt(3);
        ret.type_name = Some("新名".into());
        let state = Script::new().q([ret]).state();
        let mut a: sys_dict_types::ActiveModel = dt(3).into();
        a.type_name = sea_orm::Set(Some("新名".into()));
        let got = update_dict_types(&state.db, a).await.unwrap();
        assert_eq!(got.type_name.as_deref(), Some("新名"));
        assert!(sql_log(&state.db)[0].starts_with("UPDATE \"sys_dict_types\""));
    }

    #[tokio::test]
    async fn delete_dict_types_sweeps_one_row() {
        let state = Script::new().exec(1).state();
        delete_dict_types(&state.db, 1).await.unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"sys_dict_types\""));
        let err = delete_dict_types(&state_bare().db, 1).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
