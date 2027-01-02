//! The media-asset face: full CRUD over the media library (the
//! reference's media service, asset type / processing status as
//! varchar enum names).
use std::sync::Arc;

use sea_orm::{EntityTrait, Set};
use tonic::{Request, Response, Status};

use crate::state::{bad, ts_to_proto, AppState};
use store::entities::media_assets;
use store::paging::fetch_paged;

use proto::proto::media::service::v1 as mediav1;

// ── MediaAsset ───────────────────────────────────────────────────────

fn asset_type_name(v: i32) -> Option<String> {
    Some(
        match v {
            1 => "ASSET_TYPE_IMAGE",
            2 => "ASSET_TYPE_VIDEO",
            3 => "ASSET_TYPE_DOCUMENT",
            4 => "ASSET_TYPE_AUDIO",
            5 => "ASSET_TYPE_ARCHIVE",
            100 => "ASSET_TYPE_OTHER",
            _ => return None,
        }
        .to_string(),
    )
}

fn processing_status_name(v: i32) -> Option<String> {
    Some(
        match v {
            1 => "PROCESSING_STATUS_UPLOADING",
            2 => "PROCESSING_STATUS_PROCESSING",
            3 => "PROCESSING_STATUS_COMPLETED",
            4 => "PROCESSING_STATUS_FAILED",
            _ => return None,
        }
        .to_string(),
    )
}

fn media_asset_proto(r: media_assets::Model) -> mediav1::MediaAsset {
    mediav1::MediaAsset {
        id: Some(r.id),
        filename: r.filename.clone(),
        // The varchar enum columns ride the proto enum value names — the
        // same names `asset_type_name` / `processing_status_name` write.
        r#type: r
            .r#type
            .as_deref()
            .and_then(mediav1::media_asset::AssetType::from_str_name)
            .map(|e| e as i32),
        mime_type: r.mime_type.clone(),
        size: r.size.map(|v| v as u64),
        storage_path: r.storage_path.clone(),
        url: r.url.clone(),
        width: r.width.map(|v| v as u32),
        height: r.height.map(|v| v as u32),
        duration: r.duration.map(|v| v as u32),
        alt_text: r.alt_text.clone(),
        title: r.title.clone(),
        caption: r.caption.clone(),
        processing_status: r
            .processing_status
            .as_deref()
            .and_then(mediav1::media_asset::ProcessingStatus::from_str_name)
            .map(|e| e as i32),
        processing_error: r.processing_error.clone(),
        file_hash: r.file_hash.clone(),
        file_id: r.file_id,
        reference_count: r.reference_count.map(|v| v as u32),
        is_private: r.is_private,
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

pub struct MediaAssetService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl mediav1::media_asset_service_server::MediaAssetService for MediaAssetService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<mediav1::ListMediaAssetResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            media_assets::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        Ok(Response::new(mediav1::ListMediaAssetResponse {
            items: rows.into_iter().map(media_asset_proto).collect(),
            total: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<mediav1::GetMediaAssetRequest>,
    ) -> Result<Response<mediav1::MediaAsset>, Status> {
        let req = request.into_inner();
        let id = req.id;
        let row = media_asset_repo::media_assets_by_id(&self.state.db, id).await?;
        Ok(Response::new(media_asset_proto(row)))
    }

    async fn create(
        &self,
        request: Request<mediav1::CreateMediaAssetRequest>,
    ) -> Result<Response<mediav1::MediaAsset>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let row = media_asset_repo::insert_media_assets(
            &self.state.db,
            media_assets::ActiveModel {
                filename: Set(data.filename),
                r#type: Set(data.r#type.and_then(asset_type_name)),
                mime_type: Set(data.mime_type),
                size: Set(data.size.map(|v| v as i64)),
                storage_path: Set(data.storage_path),
                url: Set(data.url),
                width: Set(data.width.map(|v| v as i64)),
                height: Set(data.height.map(|v| v as i64)),
                duration: Set(data.duration.map(|v| v as i64)),
                alt_text: Set(data.alt_text),
                title: Set(data.title),
                caption: Set(data.caption),
                processing_status: Set(data.processing_status.and_then(processing_status_name)),
                processing_error: Set(data.processing_error),
                file_hash: Set(data.file_hash),
                file_id: Set(data.file_id),
                folder_id: Set(data.folder_id),
                is_private: Set(data.is_private),
                created_by: Set(data.created_by),
                created_at: Set(Some(store::now())),
                ..Default::default()
            },
        )
        .await?;
        Ok(Response::new(media_asset_proto(row)))
    }

    async fn update(
        &self,
        request: Request<mediav1::UpdateMediaAssetRequest>,
    ) -> Result<Response<mediav1::MediaAsset>, Status> {
        let req = request.into_inner();
        let row = media_asset_repo::media_assets_by_id(&self.state.db, req.id).await?;
        let mut a: media_assets::ActiveModel = row.into();
        if let Some(data) = req.data {
            if let Some(v) = data.r#type {
                a.r#type = Set(asset_type_name(v));
            }
            if let Some(v) = data.filename {
                a.filename = Set(Some(v));
            }
            if let Some(v) = data.mime_type {
                a.mime_type = Set(Some(v));
            }
            if let Some(v) = data.size {
                a.size = Set(Some(v as i64));
            }
            if let Some(v) = data.storage_path {
                a.storage_path = Set(Some(v));
            }
            if let Some(v) = data.url {
                a.url = Set(Some(v));
            }
            if let Some(v) = data.width {
                a.width = Set(Some(v as i64));
            }
            if let Some(v) = data.height {
                a.height = Set(Some(v as i64));
            }
            if let Some(v) = data.duration {
                a.duration = Set(Some(v as i64));
            }
            if let Some(v) = data.alt_text {
                a.alt_text = Set(Some(v));
            }
            if let Some(v) = data.title {
                a.title = Set(Some(v));
            }
            if let Some(v) = data.caption {
                a.caption = Set(Some(v));
            }
            if let Some(v) = data.processing_status {
                a.processing_status = Set(processing_status_name(v));
            }
            if let Some(v) = data.processing_error {
                a.processing_error = Set(Some(v));
            }
            if let Some(v) = data.file_hash {
                a.file_hash = Set(Some(v));
            }
            if let Some(v) = data.file_id {
                a.file_id = Set(Some(v));
            }
            if let Some(v) = data.folder_id {
                a.folder_id = Set(Some(v));
            }
            if let Some(v) = data.is_private {
                a.is_private = Set(Some(v));
            }
        }
        a.updated_at = Set(Some(store::now()));
        let row = media_asset_repo::update_media_assets(&self.state.db, a).await?;
        Ok(Response::new(media_asset_proto(row)))
    }

    async fn delete(
        &self,
        request: Request<mediav1::DeleteMediaAssetRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let id = match req.query_by {
            Some(mediav1::delete_media_asset_request::QueryBy::Id(id)) => id,
            _ => return Err(bad("query_by required")),
        };
        media_asset_repo::delete_media_assets(&self.state.db, id).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}
use crate::data::media_asset_repo;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_type_names_follow_the_proto_numbers_and_reject_the_rest() {
        for (v, name) in [
            (1, "ASSET_TYPE_IMAGE"),
            (2, "ASSET_TYPE_VIDEO"),
            (3, "ASSET_TYPE_DOCUMENT"),
            (4, "ASSET_TYPE_AUDIO"),
            (5, "ASSET_TYPE_ARCHIVE"),
            (100, "ASSET_TYPE_OTHER"),
        ] {
            assert_eq!(asset_type_name(v).as_deref(), Some(name), "{v}");
            assert_eq!(
                mediav1::media_asset::AssetType::from_str_name(name).map(|e| e as i32),
                Some(v)
            );
        }
        // The unspecified ordinal is not a storage name, and neither is
        // anything undeclared.
        for v in [-1, 0, 6, 99, 101] {
            assert_eq!(asset_type_name(v), None, "{v}");
        }
    }

    #[test]
    fn processing_status_names_follow_the_proto_numbers_and_reject_the_rest() {
        for (v, name) in [
            (1, "PROCESSING_STATUS_UPLOADING"),
            (2, "PROCESSING_STATUS_PROCESSING"),
            (3, "PROCESSING_STATUS_COMPLETED"),
            (4, "PROCESSING_STATUS_FAILED"),
        ] {
            assert_eq!(processing_status_name(v).as_deref(), Some(name), "{v}");
            assert_eq!(
                mediav1::media_asset::ProcessingStatus::from_str_name(name).map(|e| e as i32),
                Some(v)
            );
        }
        for v in [-1, 0, 5, 99] {
            assert_eq!(processing_status_name(v), None, "{v}");
        }
    }

    /// A media row; `r#type` / `processing_status` are the column's raw
    /// varchars.
    fn asset(r#type: Option<&str>, processing_status: Option<&str>) -> media_assets::Model {
        media_assets::Model {
            id: 4,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: Some(1),
            filename: Some("cover.png".into()),
            r#type: r#type.map(str::to_string),
            mime_type: Some("image/png".into()),
            size: Some(2048),
            storage_path: Some("/tmp/cover.png".into()),
            url: None,
            width: Some(640),
            height: Some(480),
            duration: None,
            alt_text: None,
            title: None,
            caption: None,
            processing_status: processing_status.map(str::to_string),
            processing_error: None,
            file_hash: None,
            folder_id: None,
            file_id: None,
            reference_count: Some(3),
            is_private: Some(false),
        }
    }

    #[test]
    fn media_asset_proto_parses_the_stored_enum_names() {
        // The demo seed stores exactly these names; each reads its own
        // ordinal — not the presence-folded IMAGE/UPLOADING pair the
        // pre-fix reader produced.
        let p = media_asset_proto(asset(
            Some("ASSET_TYPE_VIDEO"),
            Some("PROCESSING_STATUS_FAILED"),
        ));
        assert_eq!(p.id, Some(4));
        assert_eq!(
            p.r#type,
            mediav1::media_asset::AssetType::from_str_name("ASSET_TYPE_VIDEO").map(|e| e as i32)
        );
        assert_eq!(
            p.processing_status,
            mediav1::media_asset::ProcessingStatus::from_str_name("PROCESSING_STATUS_FAILED")
                .map(|e| e as i32)
        );
        assert_eq!(p.size, Some(2048));
        assert_eq!(p.width, Some(640));
        assert_eq!(p.reference_count, Some(3));

        // A name outside the table (or an absent column) reads absent.
        let p = media_asset_proto(asset(Some("IMAGE"), None));
        assert_eq!(p.r#type, None);
        assert_eq!(p.processing_status, None);
        let p = media_asset_proto(asset(None, Some("PROCESSING_STATUS_DONE")));
        assert_eq!(p.r#type, None);
        assert_eq!(p.processing_status, None);
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use mediav1::delete_media_asset_request::QueryBy;
    use mediav1::media_asset_service_server::MediaAssetService as _;
    use mediav1::{
        CreateMediaAssetRequest, DeleteMediaAssetRequest, GetMediaAssetRequest,
        UpdateMediaAssetRequest,
    };
    use proto::proto::pagination::PagingRequest;

    fn svc_of(state: &Arc<AppState>) -> MediaAssetService {
        MediaAssetService {
            state: Arc::clone(state),
        }
    }

    /// A media row; `r#type` / `processing_status` are the raw varchars.
    fn asset_row(id: i64) -> media_assets::Model {
        media_assets::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: Some(1),
            filename: Some("cover.png".into()),
            r#type: Some("ASSET_TYPE_IMAGE".into()),
            mime_type: Some("image/png".into()),
            size: Some(2048),
            storage_path: Some("/tmp/cover.png".into()),
            url: None,
            width: Some(640),
            height: Some(480),
            duration: None,
            alt_text: None,
            title: None,
            caption: None,
            processing_status: Some("PROCESSING_STATUS_COMPLETED".into()),
            processing_error: None,
            file_hash: None,
            folder_id: None,
            file_id: None,
            reference_count: Some(3),
            is_private: Some(false),
        }
    }

    #[tokio::test]
    async fn list_maps_the_paged_rows_and_their_total() {
        let state = Script::new().q([count_row(1)]).q([asset_row(4)]).state();
        let svc = svc_of(&state);
        let resp = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 1);
        let item = &resp.items[0];
        assert_eq!(item.id, Some(4));
        assert_eq!(
            item.r#type,
            Some(mediav1::media_asset::AssetType::Image as i32)
        );
        assert_eq!(
            item.processing_status,
            Some(mediav1::media_asset::ProcessingStatus::Completed as i32)
        );
        assert_eq!(item.size, Some(2048));
        // The page query failing answers Internal.
        let svc = svc_of(&Script::new().q_err(db_err()).state());
        let err = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_resolves_the_row_or_not_found() {
        let got = svc_of(&Script::new().q([asset_row(4)]).state())
            .get(Request::new(GetMediaAssetRequest {
                id: 4,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(4));
        assert_eq!(got.filename.as_deref(), Some("cover.png"));
        let err = svc_of(&Script::new().none().state())
            .get(Request::new(GetMediaAssetRequest {
                id: 4,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "media assets not found")
        );
    }

    #[tokio::test]
    async fn create_requires_the_data_and_writes_the_row() {
        let svc = svc_of(&state_bare());
        let err = svc
            .create(Request::new(CreateMediaAssetRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        // The enum ordinals store their varchar names; the insert rides
        // RETURNING.
        let state = Script::new().q([asset_row(9)]).state();
        let svc = svc_of(&state);
        let created = svc
            .create(Request::new(CreateMediaAssetRequest {
                data: Some(mediav1::MediaAsset {
                    filename: Some("cover.png".into()),
                    r#type: Some(mediav1::media_asset::AssetType::Image as i32),
                    mime_type: Some("image/png".into()),
                    size: Some(2048),
                    processing_status: Some(
                        mediav1::media_asset::ProcessingStatus::Completed as i32,
                    ),
                    is_private: Some(false),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(created.id, Some(9));
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"media_assets\""),
            "{}",
            log[0]
        );
        // A failing insert surfaces as Internal.
        let svc = svc_of(&state_bare());
        let err = svc
            .create(Request::new(CreateMediaAssetRequest {
                data: Some(mediav1::MediaAsset::default()),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_patches_the_present_fields() {
        let state = Script::new().q([asset_row(4)]).q([asset_row(4)]).state();
        let svc = svc_of(&state);
        let updated = svc
            .update(Request::new(UpdateMediaAssetRequest {
                id: 4,
                data: Some(mediav1::MediaAsset {
                    title: Some("封面".into()),
                    alt_text: Some("a photo".into()),
                    size: Some(4096),
                    processing_status: Some(mediav1::media_asset::ProcessingStatus::Failed as i32),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(updated.reference_count, Some(3)); // the RETURNING row
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains(r#""media_assets"."id" = $1"#), "{}", log[0]);
        assert!(log[1].starts_with("UPDATE \"media_assets\""), "{}", log[1]);
        assert!(log[1].contains("\"title\""), "{}", log[1]);

        // A missing row is not found.
        let svc = svc_of(&Script::new().none().state());
        let err = svc
            .update(Request::new(UpdateMediaAssetRequest {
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
            .delete(Request::new(DeleteMediaAssetRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "query_by required");

        let state = Script::new().exec(1).state();
        let svc = svc_of(&state);
        svc.delete(Request::new(DeleteMediaAssetRequest {
            query_by: Some(QueryBy::Id(4)),
        }))
        .await
        .unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"media_assets\""));
        // The statement failing surfaces as Internal.
        let err = svc_of(&state_bare())
            .delete(Request::new(DeleteMediaAssetRequest {
                query_by: Some(QueryBy::Id(4)),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
