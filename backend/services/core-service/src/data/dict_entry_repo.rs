//! The `dict_entry` repository (dict_entry_repo.go).

use sea_orm::{DatabaseConnection, EntityTrait};

use crate::state::{db_status, not_found_status, StatusResult};
use store::entities::sys_dict_entries;

pub async fn dict_entries_by_id(
    db: &DatabaseConnection,
    id: i64,
) -> StatusResult<sys_dict_entries::Model> {
    sys_dict_entries::Entity::find_by_id(id)
        .one(db)
        .await
        .map_err(db_status)?
        .ok_or_else(|| not_found_status("dict entries"))
}

pub async fn insert_dict_entries(
    db: &DatabaseConnection,
    a: sys_dict_entries::ActiveModel,
) -> StatusResult<sys_dict_entries::Model> {
    use sea_orm::ActiveModelTrait as _;
    a.insert(db).await.map_err(db_status)
}

pub async fn update_dict_entries(
    db: &DatabaseConnection,
    a: sys_dict_entries::ActiveModel,
) -> StatusResult<sys_dict_entries::Model> {
    use sea_orm::ActiveModelTrait as _;
    a.update(db).await.map_err(db_status)
}

pub async fn delete_dict_entries(db: &DatabaseConnection, id: i64) -> StatusResult<()> {
    sys_dict_entries::Entity::delete_by_id(id)
        .exec(db)
        .await
        .map_err(db_status)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{sql_log, state_bare, Script};

    fn de(id: i64) -> sys_dict_entries::Model {
        sys_dict_entries::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            sort_order: None,
            is_enabled: Some(true),
            tenant_id: Some(0),
            entry_value: format!("v{id}"),
            numeric_value: None,
            type_id: Some(5),
        }
    }

    #[tokio::test]
    async fn dict_entries_by_id_hits_misses_and_fails() {
        let state = Script::new().q([de(1)]).state();
        let got = dict_entries_by_id(&state.db, 1).await.unwrap();
        assert_eq!(got.entry_value, "v1");

        let state = Script::new().none().state();
        let err = dict_entries_by_id(&state.db, 9).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "dict entries not found")
        );
        let err = dict_entries_by_id(&state_bare().db, 1).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn insert_and_update_ride_the_returning_queue() {
        let state = Script::new().q([de(2)]).state();
        let got = insert_dict_entries(
            &state.db,
            sys_dict_entries::ActiveModel {
                entry_value: sea_orm::Set("v".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(got.id, 2);
        assert!(sql_log(&state.db)[0].starts_with("INSERT INTO \"sys_dict_entries\""));
        let err = insert_dict_entries(&state_bare().db, Default::default())
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);

        let mut ret = de(3);
        ret.entry_value = "new".into();
        let state = Script::new().q([ret]).state();
        let mut a: sys_dict_entries::ActiveModel = de(3).into();
        a.entry_value = sea_orm::Set("new".into());
        let got = update_dict_entries(&state.db, a).await.unwrap();
        assert_eq!(got.entry_value, "new");
        assert!(sql_log(&state.db)[0].starts_with("UPDATE \"sys_dict_entries\""));
    }

    #[tokio::test]
    async fn delete_dict_entries_sweeps_one_row() {
        let state = Script::new().exec(1).state();
        delete_dict_entries(&state.db, 1).await.unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"sys_dict_entries\""));
        let err = delete_dict_entries(&state_bare().db, 1).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
