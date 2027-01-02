//! The file storage face: the object store behind the streaming
//! transfer channel — the MinIO endpoint when the config selects one
//! (the reference's layout: the bucket policy, the key layout, the
//! public download link, the bucket materializing on demand), else the
//! local disk store — plus the files table metadata. `FileService`
//! proper stays the metadata CRUD; the object bytes ride the proto's
//! HttpBody streams only.

use std::sync::Arc;

use sea_orm::{EntityTrait, PaginatorTrait, Set};
use tonic::{Request, Response, Status};

use crate::data::file_repo;
use crate::service::context::{operator_of, tenant_of};
use crate::state::{bad, db_status, ts_to_proto, AppState};
use store::entities::files;
use store::paging::fetch_paged;

use proto::proto::storage::service::v1 as storagev1;

/// The local object root (mount a volume here in deployments).
const STORAGE_ROOT: &str = "/tmp/rushwind-cms-files";

fn file_proto(r: files::Model) -> storagev1::File {
    storagev1::File {
        id: Some(r.id),
        // The row's provider label maps back through the proto enum's
        // name table (the reference's registered converter pair);
        // unmapped labels land nil.
        provider: r
            .provider
            .as_deref()
            .and_then(storagev1::OssProvider::from_str_name)
            .map(|v| v as i32),
        bucket_name: r.bucket_name.clone(),
        file_directory: r.file_directory.clone(),
        file_guid: r.file_guid.clone(),
        save_file_name: r.save_file_name.clone(),
        file_name: r.file_name.clone(),
        extension: r.extension.clone(),
        size: r.size.map(|v| v as u64),
        size_format: r.size_format.clone(),
        link_url: r.link_url.clone(),
        content_hash: r.content_hash.clone(),
        tenant_id: r.tenant_id,
        created_by: r.created_by,
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

fn format_size(size: i64) -> String {
    if size <= 0 {
        return "0B".to_string();
    }
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut s = size as f64;
    let mut i = 0usize;
    while s >= 1024.0 && i < UNITS.len() - 1 {
        s /= 1024.0;
        i += 1;
    }
    if i == 0 {
        return format!("{size}{}", UNITS[0]);
    }
    let v = (s * 100.0).round() / 100.0;
    let t = format!("{v:.2}");
    format!(
        "{}{}",
        t.trim_end_matches('0').trim_end_matches('.'),
        UNITS[i]
    )
}

fn oss_provider_name(v: i32) -> Option<String> {
    Some(
        match v {
            0 => "MINIO",
            1 => "ALIYUN",
            2 => "AWS",
            3 => "AZURE",
            4 => "BAIDU",
            5 => "QINIU",
            6 => "TENCENT",
            7 => "GOOGLE",
            8 => "HUAWEI",
            10 => "LOCAL",
            _ => return None,
        }
        .to_string(),
    )
}

fn mime_of(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "txt" | "md" => "text/plain",
        "mp4" => "video/mp4",
        "mp3" => "audio/mpeg",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

fn metadata_str<T>(request: &tonic::Request<T>, name: &str) -> String {
    request
        .metadata()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

/// The media type's main/sub pair, lowercased and stripped of
/// parameters (the reference's mime.ParseMediaType preprocessing).
fn media_type_parts(mime: &str) -> Option<(String, String)> {
    let mt = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let (main, sub) = mt.split_once('/')?;
    if main.is_empty() || sub.is_empty() {
        return None;
    }
    Some((main.to_string(), sub.to_string()))
}

/// The content-type storage-bucket policy — the reference's
/// ContentTypeToBucketName table verbatim (media-type prefix routing;
/// text and the office/document family land in docs, the rest in
/// files).
fn content_type_to_bucket(mime: &str) -> &'static str {
    let Some((main, sub)) = media_type_parts(mime) else {
        return "files";
    };
    match main.as_str() {
        "image" => "images",
        "video" => "videos",
        "audio" => "audios",
        "text" => "docs",
        "application" => match sub.as_str() {
            "pdf" | "json" => "docs",
            _ => {
                if sub.starts_with("vnd.ms-")
                    || sub.contains("officedocument")
                    || sub.contains("word")
                    || sub.contains("excel")
                    || sub.contains("powerpoint")
                {
                    "docs"
                } else {
                    "files"
                }
            }
        },
        _ => "files",
    }
}

/// The content-type extension table — the reference's
/// ContentTypeToFileExtension verbatim (dots stripped; the stdlib
/// ExtensionsByType fallback ports as no extension).
fn content_type_to_file_extension(mime: &str) -> &'static str {
    let mt = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match mt.as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/bmp" => "bmp",
        "image/x-icon" | "image/vnd.microsoft.icon" => "ico",
        "image/svg+xml" => "svg",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/quicktime" => "mov",
        "video/x-matroska" | "video/mkv" => "mkv",
        "audio/mpeg" => "mp3",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/ogg" | "audio/vorbis" => "ogg",
        "audio/mp4" => "m4a",
        "text/plain" => "txt",
        "text/html" => "html",
        "text/css" => "css",
        "text/csv" => "csv",
        "text/xml" => "xml",
        "text/javascript" | "application/javascript" | "application/x-javascript" => "js",
        "text/x-lua" | "application/x-lua" => "lua",
        "text/x-python" | "application/x-python" | "text/python" => "py",
        "application/pdf" => "pdf",
        "application/json" => "json",
        "application/zip" => "zip",
        "application/x-tar" => "tar",
        "application/gzip" | "application/x-gzip" => "gz",
        "application/x-7z-compressed" | "application/7z" => "7z",
        _ => "",
    }
}

/// The trailing dot-separated segment of a file name (the reference's
/// ExtractFileExtension: a leading dot or no dot yields none).
fn extract_file_extension(file_name: &str) -> String {
    match file_name.rfind('.') {
        Some(idx) if idx > 0 => file_name[idx + 1..].to_ascii_lowercase(),
        _ => String::new(),
    }
}

/// The extension for a generated object name — the reference's
/// EnsureFileExtension: the source name's extension first, else the
/// content-type table, else "bin".
fn ensure_file_extension(file_name: &str, mime: &str) -> String {
    let ext = extract_file_extension(file_name);
    if !ext.is_empty() {
        return ext;
    }
    let ext = content_type_to_file_extension(mime);
    if !ext.is_empty() {
        return ext.to_string();
    }
    "bin".to_string()
}

/// The object URL join — the reference's JoinObjectUrl verbatim.
fn join_object_url(endpoint: &str, bucket_name: &str, object_name: &str) -> String {
    format!(
        "{}/{}/{}",
        endpoint.trim_end_matches('/'),
        bucket_name.trim_matches('/'),
        object_name.trim_start_matches('/')
    )
}

/// The object-store failure form.
fn minio_status(e: minio::s3::error::Error) -> Status {
    Status::internal(format!("object store: {e}"))
}

/// The object-store validation failure form.
fn minio_validation(e: minio::s3::error::ValidationErr) -> Status {
    Status::internal(format!("object store validation: {e:?}"))
}

pub struct FileService {
    pub state: Arc<AppState>,
}

impl FileService {
    /// Writes an object to the configured store + the metadata row —
    /// the streaming upload face's landing point. The object-store
    /// profile picks the backend: the MinIO endpoint when configured
    /// (the reference's layout — the bucket policy, the key layout,
    /// the public download link, the bucket materializing on demand),
    /// else the local disk store.
    #[allow(clippy::too_many_arguments)]
    pub async fn put(
        &self,
        uploader: i64,
        tenant: i64,
        file_name: &str,
        mime_type: &str,
        bucket_param: &str,
        dir_param: &str,
        bytes: Vec<u8>,
    ) -> Result<files::Model, Status> {
        let ext = ensure_file_extension(file_name, mime_type);
        // One guid names both the stored object and the row's
        // save_file_name — the download resolves the pair.
        let guid = uuid::Uuid::now_v7().simple().to_string();
        let save_name = format!("{guid}.{ext}");

        // The provider branch. The MinIO side mirrors the reference's
        // mc.UploadFile: the bucket is the client-supplied one when
        // present, else the content-type policy bucket; the key
        // prefixes the client-supplied directory when present; the
        // recorded link is the download host join.
        let (provider, bucket, dir, link_url) = match &self.state.oss {
            Some(oss) => {
                let bucket = if bucket_param.is_empty() {
                    content_type_to_bucket(mime_type).to_string()
                } else {
                    bucket_param.to_string()
                };
                let key = if dir_param.is_empty() {
                    save_name.clone()
                } else {
                    format!("{dir_param}/{save_name}")
                };
                use minio::s3::types::S3Api as _;
                let exists: minio::s3::response::BucketExistsResponse = oss
                    .client
                    .bucket_exists(bucket.as_str())
                    .map_err(minio_validation)?
                    .build()
                    .send()
                    .await
                    .map_err(minio_status)?;
                if !exists.exists() {
                    let _: minio::s3::response::CreateBucketResponse = oss
                        .client
                        .create_bucket(bucket.as_str())
                        .map_err(minio_validation)?
                        .build()
                        .send()
                        .await
                        .map_err(minio_status)?;
                }
                let _: minio::s3::response::PutObjectContentResponse = oss
                    .client
                    .put_object_content(
                        bucket.as_str(),
                        key.as_str(),
                        minio::s3::builders::ObjectContent::from(bytes.clone()),
                    )
                    .map_err(minio_validation)?
                    .build()
                    .send()
                    .await
                    .map_err(minio_status)?;
                (
                    "MINIO",
                    Some(bucket.clone()),
                    dir_param.to_string(),
                    Some(join_object_url(&oss.download_host, &bucket, &key)),
                )
            }
            None => {
                let dir = std::path::Path::new(STORAGE_ROOT)
                    .join(chrono::Utc::now().format("%Y%m%d").to_string());
                tokio::fs::create_dir_all(&dir)
                    .await
                    .map_err(|e| Status::internal(format!("storage dir: {e}")))?;
                let path = dir.join(&save_name);
                tokio::fs::write(&path, &bytes)
                    .await
                    .map_err(|e| Status::internal(format!("storage write: {e}")))?;
                (
                    "LOCAL",
                    None,
                    dir.to_string_lossy().to_string(),
                    Some(format!("/admin/v1/file/download?fileGuid={guid}")),
                )
            }
        };

        let now = store::now();
        let row = file_repo::insert_files(
            &self.state.db,
            files::ActiveModel {
                provider: Set(Some(provider.to_string())),
                bucket_name: Set(bucket),
                file_directory: Set(Some(dir)),
                file_guid: Set(Some(guid.clone())),
                save_file_name: Set(Some(save_name)),
                file_name: Set(Some(file_name.to_string())),
                extension: Set(Some(ext)),
                size: Set(Some(bytes.len() as i64)),
                size_format: Set(Some(format_size(bytes.len() as i64))),
                content_hash: Set(Some(format!("{:x}", {
                    use sha2::Digest as _;
                    sha2::Sha256::digest(&bytes)
                }))),
                link_url: Set(link_url),
                tenant_id: Set(Some(tenant)),
                created_by: Set(Some(uploader)),
                created_at: Set(Some(now)),
                updated_at: Set(Some(now)),
                ..Default::default()
            },
        )
        .await?;
        Ok(row)
    }

    /// Reads an object back (the download bridge) — the configured
    /// backend: the MinIO object off its recorded bucket/key, else the
    /// local disk store.
    pub async fn get_object(&self, file_id: i64) -> Result<(files::Model, Vec<u8>), Status> {
        let row = file_repo::files_by_id(&self.state.db, file_id).await?;
        if row.provider.as_deref() == Some("MINIO") {
            let Some(oss) = &self.state.oss else {
                return Err(Status::internal("object store not configured"));
            };
            let bucket = row.bucket_name.clone().unwrap_or_default();
            let dir = row.file_directory.clone().unwrap_or_default();
            let name = row.save_file_name.clone().unwrap_or_default();
            let key = if dir.is_empty() {
                name
            } else {
                format!("{dir}/{name}")
            };
            use minio::s3::types::S3Api as _;
            let resp: minio::s3::response::GetObjectResponse = oss
                .client
                .get_object(bucket.as_str(), key.as_str())
                .map_err(minio_validation)?
                .build()
                .send()
                .await
                .map_err(minio_status)?;
            let bytes = resp.into_bytes().await.map_err(minio_status)?.to_vec();
            return Ok((row, bytes));
        }
        let p = std::path::Path::new(&row.file_directory.clone().unwrap_or_default())
            .join(row.save_file_name.clone().unwrap_or_default());
        let bytes = tokio::fs::read(p)
            .await
            .map_err(|_| Status::not_found("object bytes missing"))?;
        Ok((row, bytes))
    }

    /// The upload streams' shared body: the bytes off the HttpBody
    /// chunks into the configured store; the file name, mime, and the
    /// client's storage-object placement (bucket/directory) ride the
    /// request metadata beside the operator headers.
    async fn upload_stream(
        &self,
        request: Request<tonic::Streaming<proto::proto::google::api::HttpBody>>,
    ) -> Result<Response<storagev1::UploadFileResponse>, Status> {
        let uploader = operator_of(&request)?;
        let tenant = tenant_of(&request);
        let file_name = metadata_str(&request, "x-file-name");
        let mime = metadata_str(&request, "x-mime");
        let bucket = metadata_str(&request, "x-file-bucket");
        let dir = metadata_str(&request, "x-file-dir");
        let mut bytes = Vec::new();
        let mut stream = request.into_inner();
        use tokio_stream::StreamExt as _;
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(b) => bytes.extend_from_slice(&b.data),
                Err(e) => return Err(e),
            }
        }
        if bytes.is_empty() {
            return Err(bad("empty payload"));
        }
        let row = self
            .put(uploader, tenant, &file_name, &mime, &bucket, &dir, bytes)
            .await?;
        let mut resp = Response::new(storagev1::UploadFileResponse {
            object_name: row.link_url.clone(),
            ..Default::default()
        });
        // The created row's reference fields ride the response metadata
        // — the wire response carries only the link, and the media
        // library flow's row linkage (id/size/storage location) needs
        // the rest. The storage location takes the provider's recorded
        // form: the object-store bucket/key join, or the local path.
        // ASCII-only; dropped on encoding failure.
        if let Ok(v) = tonic::metadata::MetadataValue::try_from(row.id.to_string().as_str()) {
            resp.metadata_mut().insert("x-file-id", v);
        }
        if let Some(size) = row.size {
            if let Ok(v) = tonic::metadata::MetadataValue::try_from(size.to_string().as_str()) {
                resp.metadata_mut().insert("x-file-size", v);
            }
        }
        let storage_path = if row.provider.as_deref() == Some("MINIO") {
            join_object_url(
                "",
                &row.bucket_name.clone().unwrap_or_default(),
                &format!(
                    "{}/{}",
                    row.file_directory.clone().unwrap_or_default(),
                    row.save_file_name.clone().unwrap_or_default()
                ),
            )
        } else {
            format!(
                "{}/{}",
                row.file_directory.clone().unwrap_or_default(),
                row.save_file_name.clone().unwrap_or_default()
            )
        };
        if let Ok(v) = tonic::metadata::MetadataValue::try_from(storage_path.as_str()) {
            resp.metadata_mut().insert("x-file-path", v);
        }
        Ok(resp)
    }
}

#[async_trait::async_trait]
impl storagev1::file_service_server::FileService for FileService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<storagev1::ListFileResponse>, Status> {
        let (rows, total) =
            fetch_paged(&self.state.db, files::Entity::find(), &request.into_inner())
                .await
                .map_err(|e| Status::internal(e.message))?;
        Ok(Response::new(storagev1::ListFileResponse {
            items: rows.into_iter().map(file_proto).collect(),
            total: total as i64,
        }))
    }

    async fn count(
        &self,
        _request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<storagev1::CountFileResponse>, Status> {
        let total = files::Entity::find()
            .count(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(storagev1::CountFileResponse {
            count: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<storagev1::GetFileRequest>,
    ) -> Result<Response<storagev1::File>, Status> {
        let req = request.into_inner();
        let id = match req.query_by {
            Some(storagev1::get_file_request::QueryBy::Id(id)) => id,
            _ => return Err(bad("query_by required")),
        };
        let row = file_repo::files_by_id(&self.state.db, id).await?;
        Ok(Response::new(file_proto(row)))
    }

    async fn create(
        &self,
        request: Request<storagev1::CreateFileRequest>,
    ) -> Result<Response<storagev1::File>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        // The plain metadata insert (the reference's FileRepo.Create) —
        // the object bytes ride the streaming channel, never this face.
        let size = data.size;
        let row = file_repo::insert_files(
            &self.state.db,
            files::ActiveModel {
                provider: Set(data.provider.and_then(oss_provider_name)),
                bucket_name: Set(data.bucket_name),
                file_directory: Set(data.file_directory),
                file_guid: Set(data.file_guid),
                save_file_name: Set(data.save_file_name),
                file_name: Set(data.file_name),
                extension: Set(data.extension),
                size: Set(size.map(|v| v as i64)),
                size_format: Set(size.map(|v| format_size(v as i64))),
                link_url: Set(data.link_url),
                content_hash: Set(data.content_hash),
                tenant_id: Set(data.tenant_id),
                created_by: Set(data.created_by),
                created_at: Set(Some(store::now())),
                ..Default::default()
            },
        )
        .await?;
        Ok(Response::new(file_proto(row)))
    }

    async fn update(
        &self,
        request: Request<storagev1::UpdateFileRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let row = file_repo::files_by_id(&self.state.db, req.id).await?;
        let mut a: files::ActiveModel = row.into();
        if let Some(data) = req.data {
            if let Some(v) = data.provider {
                a.provider = Set(oss_provider_name(v));
            }
            if let Some(v) = data.bucket_name {
                a.bucket_name = Set(Some(v));
            }
            if let Some(v) = data.file_directory {
                a.file_directory = Set(Some(v));
            }
            if let Some(v) = data.file_guid {
                a.file_guid = Set(Some(v));
            }
            if let Some(v) = data.save_file_name {
                a.save_file_name = Set(Some(v));
            }
            if let Some(v) = data.file_name {
                a.file_name = Set(Some(v));
            }
            if let Some(v) = data.extension {
                a.extension = Set(Some(v));
            }
            // The size re-derives the formatted label (the reference's
            // coupling).
            if let Some(v) = data.size {
                a.size = Set(Some(v as i64));
                a.size_format = Set(Some(format_size(v as i64)));
            } else if let Some(v) = data.size_format {
                a.size_format = Set(Some(v));
            }
            if let Some(v) = data.link_url {
                a.link_url = Set(Some(v));
            }
            if let Some(v) = data.content_hash {
                a.content_hash = Set(Some(v));
            }
        }
        a.updated_at = Set(Some(store::now()));
        file_repo::update_files(&self.state.db, a).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn delete(
        &self,
        request: Request<storagev1::DeleteFileRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let id = match req.query_by {
            Some(storagev1::delete_file_request::QueryBy::Id(id)) => id,
            _ => return Err(bad("query_by required")),
        };
        if let Ok(row) = file_repo::files_by_id(&self.state.db, id).await {
            if row.provider.as_deref() == Some("MINIO") {
                // The MinIO object goes with the row (the reference's
                // FileService.Delete tail).
                if let Some(oss) = &self.state.oss {
                    let bucket = row.bucket_name.clone().unwrap_or_default();
                    let dir = row.file_directory.clone().unwrap_or_default();
                    let name = row.save_file_name.clone().unwrap_or_default();
                    let key = if dir.is_empty() {
                        name
                    } else {
                        format!("{dir}/{name}")
                    };
                    use minio::s3::types::S3Api as _;
                    let _: minio::s3::response::DeleteObjectResponse = oss
                        .client
                        .delete_object(bucket.as_str(), key.as_str())
                        .map_err(minio_validation)?
                        .build()
                        .send()
                        .await
                        .map_err(minio_status)?;
                }
            } else {
                let p = std::path::Path::new(&row.file_directory.clone().unwrap_or_default())
                    .join(row.save_file_name.clone().unwrap_or_default());
                let _ = tokio::fs::remove_file(p).await;
            }
        }
        file_repo::delete_files(&self.state.db, id).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}

// ── FileTransferService (the streaming transport face) ──────────────

#[async_trait::async_trait]
impl storagev1::file_transfer_service_server::FileTransferService for FileService {
    /// The download stream: the object bytes + the extension-derived
    /// content type as one HttpBody; the recorded display name rides
    /// the response metadata for the BFF's disposition header. The
    /// tenant ownership gate (the reference's DownloadFile check) sits
    /// here — the row never leaves this service.
    async fn download_file(
        &self,
        request: Request<storagev1::DownloadFileRequest>,
    ) -> Result<Response<tonic::codegen::BoxStream<proto::proto::google::api::HttpBody>>, Status>
    {
        let tenant = tenant_of(&request);
        let req = request.into_inner();
        let Some(storagev1::download_file_request::Selector::FileId(id)) = req.selector else {
            return Err(bad("file_id required"));
        };
        let (row, bytes) = self.get_object(id).await?;
        if row.tenant_id.unwrap_or(0) != tenant {
            return Err(Status::permission_denied(
                "forbidden: file does not belong to caller's tenant",
            ));
        }
        let body = proto::proto::google::api::HttpBody {
            content_type: mime_of(&row.extension.clone().unwrap_or_default()).to_string(),
            data: bytes,
            ..Default::default()
        };
        let stream: tonic::codegen::BoxStream<proto::proto::google::api::HttpBody> =
            Box::pin(tokio_stream::iter(std::iter::once(Ok(body))));
        let mut resp = Response::new(stream);
        if let Ok(v) = tonic::metadata::MetadataValue::try_from(
            row.file_name.clone().unwrap_or_default().as_str(),
        ) {
            resp.metadata_mut().insert("x-file-name", v);
        }
        Ok(resp)
    }

    async fn put_upload_file(
        &self,
        request: Request<tonic::Streaming<proto::proto::google::api::HttpBody>>,
    ) -> Result<Response<storagev1::UploadFileResponse>, Status> {
        self.upload_stream(request).await
    }

    async fn post_upload_file(
        &self,
        request: Request<tonic::Streaming<proto::proto::google::api::HttpBody>>,
    ) -> Result<Response<storagev1::UploadFileResponse>, Status> {
        self.upload_stream(request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── format_size ─────────────────────────────────────────────────

    #[test]
    fn format_size_zero_and_negative_read_as_zero() {
        assert_eq!(format_size(0), "0B");
        assert_eq!(format_size(-1), "0B");
        assert_eq!(format_size(-1024), "0B");
    }

    #[test]
    fn format_size_byte_range_stays_whole() {
        assert_eq!(format_size(1), "1B");
        assert_eq!(format_size(512), "512B");
        // The byte rung never formats through the float path.
        assert_eq!(format_size(1023), "1023B");
    }

    #[test]
    fn format_size_higher_rungs_trim_trailing_zeros() {
        assert_eq!(format_size(1024), "1KB");
        assert_eq!(format_size(1536), "1.5KB");
        assert_eq!(format_size(2048), "2KB");
        // 1100 / 1024 = 1.07421875 → rounds to 1.07.
        assert_eq!(format_size(1100), "1.07KB");
        assert_eq!(format_size(1024 * 1024), "1MB");
        assert_eq!(format_size(1536 * 1024), "1.5MB");
        assert_eq!(format_size(1024 * 1024 * 1024), "1GB");
        assert_eq!(format_size(1024_i64.pow(4)), "1TB");
        assert_eq!(format_size(1024_i64.pow(5)), "1PB");
        // The rung table caps at PB.
        assert_eq!(format_size(1024_i64.pow(6)), "1024PB");
    }

    // ── oss_provider_name ───────────────────────────────────────────

    #[test]
    fn oss_provider_name_covers_every_proto_member() {
        let table = [
            (0, "MINIO"),
            (1, "ALIYUN"),
            (2, "AWS"),
            (3, "AZURE"),
            (4, "BAIDU"),
            (5, "QINIU"),
            (6, "TENCENT"),
            (7, "GOOGLE"),
            (8, "HUAWEI"),
            (10, "LOCAL"),
        ];
        for (v, want) in table {
            assert_eq!(oss_provider_name(v).as_deref(), Some(want), "v={v}");
        }
    }

    #[test]
    fn oss_provider_name_unknown_lands_none() {
        assert_eq!(oss_provider_name(9), None);
        assert_eq!(oss_provider_name(11), None);
        assert_eq!(oss_provider_name(-1), None);
        assert_eq!(oss_provider_name(100), None);
    }

    // ── mime_of ─────────────────────────────────────────────────────

    #[test]
    fn mime_of_maps_the_known_table_case_insensitively() {
        let table = [
            ("png", "image/png"),
            ("PNG", "image/png"),
            ("jpg", "image/jpeg"),
            ("jpeg", "image/jpeg"),
            ("JPG", "image/jpeg"),
            ("gif", "image/gif"),
            ("svg", "image/svg+xml"),
            ("webp", "image/webp"),
            ("pdf", "application/pdf"),
            ("json", "application/json"),
            ("txt", "text/plain"),
            ("md", "text/plain"),
            ("mp4", "video/mp4"),
            ("mp3", "audio/mpeg"),
            ("zip", "application/zip"),
        ];
        for (ext, want) in table {
            assert_eq!(mime_of(ext), want, "ext={ext}");
        }
    }

    #[test]
    fn mime_of_unknown_falls_back_to_octet_stream() {
        assert_eq!(mime_of("xyz"), "application/octet-stream");
        assert_eq!(mime_of(""), "application/octet-stream");
        assert_eq!(mime_of("7z"), "application/octet-stream");
    }

    // ── media_type_parts ────────────────────────────────────────────

    #[test]
    fn media_type_parts_strips_parameters_and_folds_case() {
        assert_eq!(
            media_type_parts("text/plain; charset=utf-8"),
            Some(("text".into(), "plain".into()))
        );
        assert_eq!(
            media_type_parts("IMAGE/JPEG"),
            Some(("image".into(), "jpeg".into()))
        );
        assert_eq!(
            media_type_parts("  application/pdf "),
            Some(("application".into(), "pdf".into()))
        );
    }

    #[test]
    fn media_type_parts_rejects_malformed_media_types() {
        assert_eq!(media_type_parts(""), None);
        assert_eq!(media_type_parts("invalid-type"), None);
        assert_eq!(media_type_parts("image/"), None);
        assert_eq!(media_type_parts("/png"), None);
        assert_eq!(media_type_parts("; charset=utf-8"), None);
    }

    // ── content_type_to_bucket ──────────────────────────────────────
    // Mirrors the reference's ContentTypeToBucketName test table
    // (go-wind-cms pkg/oss/utils_test.go).

    #[test]
    fn content_type_to_bucket_matches_reference_table() {
        let table = [
            ("image jpeg", "image/jpeg", "images"),
            ("image uppercase", "IMAGE/JPEG", "images"),
            ("image svg xml", "image/svg+xml", "images"),
            (
                "text plain with charset",
                "text/plain; charset=utf-8",
                "docs",
            ),
            ("text html mixed case", "Text/HTML; Charset=UTF-8", "docs"),
            ("application pdf", "application/pdf", "docs"),
            ("application json", "application/json", "docs"),
            (
                "application word (openxml)",
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                "docs",
            ),
            ("application ms-excel", "application/vnd.ms-excel", "docs"),
            ("video mp4", "video/mp4", "videos"),
            ("audio mpeg", "audio/mpeg", "audios"),
            (
                "application octet-stream",
                "application/octet-stream",
                "files",
            ),
            ("unknown no slash", "invalid-type", "files"),
            (
                "application unknown subtype",
                "application/unknown",
                "files",
            ),
            ("empty input", "", "files"),
        ];
        for (name, mime, want) in table {
            assert_eq!(content_type_to_bucket(mime), want, "{name}");
        }
    }

    #[test]
    fn content_type_to_bucket_office_family_lands_in_docs() {
        assert_eq!(
            content_type_to_bucket("application/vnd.ms-powerpoint"),
            "docs"
        );
        assert_eq!(
            content_type_to_bucket(
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
            ),
            "docs"
        );
        assert_eq!(content_type_to_bucket("application/msword"), "docs");
        assert_eq!(
            content_type_to_bucket("application/vnd.apple.numbers"),
            "files"
        );
    }

    // ── content_type_to_file_extension ──────────────────────────────
    // Mirrors the reference's ContentTypeToFileExtension test table
    // (dots stripped); the mime.ExtensionsByType fallback ports as the
    // empty extension, so the octet-stream / shell entries differ from
    // the Go expectations (".bin" / ".sh") by design.

    #[test]
    fn content_type_to_file_extension_matches_reference_table() {
        let table = [
            ("image jpeg", "image/jpeg", "jpg"),
            ("image jpeg uppercase", "IMAGE/JPEG", "jpg"),
            ("image svg xml", "image/svg+xml", "svg"),
            ("image x-icon", "image/x-icon", "ico"),
            ("image ms icon", "image/vnd.microsoft.icon", "ico"),
            (
                "text plain with charset",
                "text/plain; charset=utf-8",
                "txt",
            ),
            ("text html", "text/html", "html"),
            ("text css", "text/css", "css"),
            ("text csv", "text/csv", "csv"),
            ("text xml fallback", "text/xml", "xml"),
            ("js text/javascript", "text/javascript", "js"),
            ("js application/javascript", "application/javascript", "js"),
            ("js x-javascript", "application/x-javascript", "js"),
            ("lua text/x-lua", "text/x-lua", "lua"),
            ("lua application/x-lua", "application/x-lua", "lua"),
            ("python text/x-python", "text/x-python", "py"),
            ("python application/x-python", "application/x-python", "py"),
            ("video mp4", "video/mp4", "mp4"),
            ("video webm", "video/webm", "webm"),
            ("video quicktime", "video/quicktime", "mov"),
            ("video matroska", "video/x-matroska", "mkv"),
            ("audio mpeg", "audio/mpeg", "mp3"),
            ("audio wav", "audio/wav", "wav"),
            ("audio x-wav", "audio/x-wav", "wav"),
            ("audio ogg", "audio/ogg", "ogg"),
            ("audio mp4", "audio/mp4", "m4a"),
            ("application pdf", "application/pdf", "pdf"),
            ("application json", "application/json", "json"),
            ("application zip", "application/zip", "zip"),
            ("application x-tar", "application/x-tar", "tar"),
            ("application gzip", "application/gzip", "gz"),
            ("application x-gzip", "application/x-gzip", "gz"),
            ("application 7z", "application/x-7z-compressed", "7z"),
            // The stdlib-fallback cases port as no extension.
            ("octet stream", "application/octet-stream", ""),
            ("shell script (Go fallback .sh)", "text/x-shellscript", ""),
            ("unknown application subtype", "application/unknown", ""),
            ("invalid mime without slash", "not-a-mime", ""),
            ("empty input", "", ""),
        ];
        for (name, mime, want) in table {
            assert_eq!(content_type_to_file_extension(mime), want, "{name}");
        }
    }

    // ── extract_file_extension ──────────────────────────────────────

    #[test]
    fn extract_file_extension_takes_last_segment_lowercased() {
        assert_eq!(extract_file_extension("photo.JPG"), "jpg");
        assert_eq!(extract_file_extension("archive.tar.gz"), "gz");
        assert_eq!(extract_file_extension("a.b.C"), "c");
        assert_eq!(extract_file_extension("no-ext.name"), "name");
        assert_eq!(extract_file_extension("README"), "");
    }

    #[test]
    fn extract_file_extension_dot_leading_and_trailing_yield_none() {
        // A leading dot is a dot-file, not a separator.
        assert_eq!(extract_file_extension(".gitignore"), "");
        assert_eq!(extract_file_extension("."), "");
        assert_eq!(extract_file_extension("trailing."), "");
    }

    // ── ensure_file_extension ───────────────────────────────────────

    #[test]
    fn ensure_file_extension_prefers_the_source_name() {
        assert_eq!(ensure_file_extension("report.pdf", "image/png"), "pdf");
        assert_eq!(ensure_file_extension("UPPER.WEBP", ""), "webp");
    }

    #[test]
    fn ensure_file_extension_falls_back_to_content_type_then_bin() {
        assert_eq!(ensure_file_extension("blob", "image/png"), "png");
        // A dot-file name contributes no extension.
        assert_eq!(ensure_file_extension(".hidden", "text/plain"), "txt");
        assert_eq!(ensure_file_extension("blob", "application/unknown"), "bin");
        assert_eq!(ensure_file_extension("blob", ""), "bin");
        assert_eq!(ensure_file_extension("", ""), "bin");
    }

    // ── join_object_url ─────────────────────────────────────────────

    #[test]
    fn join_object_url_joins_the_three_parts() {
        assert_eq!(
            join_object_url("http://127.0.0.1:9000", "images", "a/b.png"),
            "http://127.0.0.1:9000/images/a/b.png"
        );
    }

    #[test]
    fn join_object_url_trims_stray_slashes() {
        assert_eq!(
            join_object_url("http://host/", "/bucket/", "/key"),
            "http://host/bucket/key"
        );
        assert_eq!(
            join_object_url("http://host///", "bucket", "dir//key"),
            "http://host/bucket/dir//key"
        );
    }

    #[test]
    fn join_object_url_empty_endpoint_yields_leading_slash() {
        // The storage-path metadata form (the upload stream's
        // /bucket/dir/name join with a blank host).
        assert_eq!(join_object_url("", "bucket", "dir/key"), "/bucket/dir/key");
        assert_eq!(join_object_url("", "bucket", "key"), "/bucket/key");
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use proto::proto::google::api::HttpBody;
    use proto::proto::pagination::PagingRequest;
    use std::path::{Path, PathBuf};
    use storagev1::delete_file_request::QueryBy as DeleteBy;
    use storagev1::download_file_request::Selector;
    use storagev1::file_service_server::FileService as _;
    use storagev1::file_transfer_service_client::FileTransferServiceClient;
    use storagev1::file_transfer_service_server::FileTransferService as _;
    use storagev1::file_transfer_service_server::FileTransferServiceServer;
    use storagev1::get_file_request::QueryBy as GetBy;
    use storagev1::{CreateFileRequest, DeleteFileRequest, DownloadFileRequest, UpdateFileRequest};
    use tokio_stream::StreamExt as _;

    use sha2::Digest as _;

    // ── the fixtures ─────────────────────────────────────────────────

    /// A timestamp `seconds` after the epoch, UTC.
    fn at(seconds: i64) -> chrono::DateTime<chrono::FixedOffset> {
        use chrono::TimeZone as _;
        chrono::FixedOffset::east_opt(0)
            .unwrap()
            .timestamp_opt(seconds, 0)
            .single()
            .unwrap()
    }

    /// A files row as the local-disk store records it (tenant 3, owned
    /// by operator 7).
    fn file_row(id: i64) -> files::Model {
        files::Model {
            id,
            created_at: Some(at(1_700_000_000)),
            updated_at: None,
            deleted_at: None,
            created_by: Some(7),
            updated_by: None,
            deleted_by: None,
            remark: None,
            tenant_id: Some(3),
            provider: Some("LOCAL".into()),
            bucket_name: None,
            file_directory: Some("/tmp/rushwind-cms-files/20260102".into()),
            file_guid: Some(format!("guid-{id}")),
            save_file_name: Some(format!("{id}.bin")),
            file_name: Some("report.pdf".into()),
            extension: Some("pdf".into()),
            size: Some(1536),
            size_format: Some("1.5KB".into()),
            link_url: Some("/admin/v1/file/download?fileGuid=guid".into()),
            content_hash: Some("deadbeef".into()),
        }
    }

    /// A files row as the object store records it (no size recorded).
    fn minio_row(id: i64) -> files::Model {
        files::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: Some(7),
            updated_by: None,
            deleted_by: None,
            remark: None,
            tenant_id: Some(0),
            provider: Some("MINIO".into()),
            bucket_name: Some("images".into()),
            file_directory: Some("dir".into()),
            file_guid: Some(format!("guid-{id}")),
            save_file_name: Some("obj.png".into()),
            file_name: Some("pic.png".into()),
            extension: Some("png".into()),
            size: None,
            size_format: None,
            link_url: Some("http://host/images/dir/obj.png".into()),
            content_hash: None,
        }
    }

    fn svc_of(state: &Arc<AppState>) -> FileService {
        FileService {
            state: Arc::clone(state),
        }
    }

    /// Every statement executed so far, drained from the mock's log in
    /// execution order: its SQL and its bound values.
    fn statements(db: &sea_orm::DatabaseConnection) -> Vec<(String, Vec<sea_orm::Value>)> {
        db.clone()
            .into_transaction_log()
            .iter()
            .flat_map(|t| t.statements())
            .map(|s| {
                (
                    s.sql.clone(),
                    s.values
                        .as_ref()
                        .map(|v| v.iter().cloned().collect())
                        .unwrap_or_default(),
                )
            })
            .collect()
    }

    /// The bound values of every statement so far (drains the log).
    fn bound(db: &sea_orm::DatabaseConnection) -> Vec<Vec<sea_orm::Value>> {
        statements(db)
            .into_iter()
            .map(|(_, values)| values)
            .collect()
    }

    /// The string values a statement bound.
    fn strings_of(values: &[sea_orm::Value]) -> Vec<String> {
        values
            .iter()
            .filter_map(|v| match v {
                sea_orm::Value::String(Some(s)) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    /// The integer values a statement bound.
    fn ints_of(values: &[sea_orm::Value]) -> Vec<i64> {
        values
            .iter()
            .filter_map(|v| match v {
                sea_orm::Value::BigInt(Some(n)) => Some(*n),
                _ => None,
            })
            .collect()
    }

    /// A directory under the system temp root, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "rushwind-file-service-{}",
                uuid::Uuid::now_v7().simple()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn text(&self) -> String {
            self.0.to_string_lossy().to_string()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The local object root as the service sees it: the same constant,
    /// resolved against the process's drive on Windows.
    fn storage_root() -> PathBuf {
        Path::new(STORAGE_ROOT).to_path_buf()
    }

    /// Every regular file under a directory, recursively.
    fn files_under(root: &Path) -> Vec<PathBuf> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, out);
                } else {
                    out.push(path);
                }
            }
        }
        let mut out = Vec::new();
        walk(root, &mut out);
        out
    }

    /// Snapshots the local object root and removes, on drop, exactly the
    /// objects a test identified as its own (the root and its dated
    /// directories stay; concurrent tests' objects are never touched).
    struct Sweep {
        before: Vec<PathBuf>,
        mine: Vec<PathBuf>,
    }

    impl Sweep {
        fn begin() -> Self {
            Self {
                before: files_under(&storage_root()),
                mine: Vec::new(),
            }
        }

        /// The one object written since the snapshot whose bytes are the
        /// given payload.
        fn object_of(&mut self, payload: &[u8]) -> PathBuf {
            let hits: Vec<PathBuf> = files_under(&storage_root())
                .into_iter()
                .filter(|p| !self.before.contains(p))
                .filter(|p| std::fs::read(p).map(|b| b == payload).unwrap_or(false))
                .collect();
            assert_eq!(hits.len(), 1, "exactly one object carries the payload");
            self.mine.push(hits[0].clone());
            hits[0].clone()
        }
    }

    impl Drop for Sweep {
        fn drop(&mut self) {
            for path in &self.mine {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// An in-process transfer client: the generated client dialing the
    /// generated server over the service itself (no transport).
    type Transfer = FileTransferServiceClient<FileTransferServiceServer<FileService>>;

    fn transfer(state: Arc<AppState>) -> Transfer {
        FileTransferServiceClient::new(FileTransferServiceServer::new(FileService { state }))
    }

    /// A client-streaming upload request: the payload chunks as
    /// `HttpBody` messages, the placement and operator headers as
    /// metadata.
    fn upload(
        payload: Vec<Vec<u8>>,
        headers: &[(&'static str, &'static str)],
    ) -> Request<tokio_stream::Iter<std::vec::IntoIter<HttpBody>>> {
        let chunks: Vec<HttpBody> = payload
            .into_iter()
            .map(|data| HttpBody {
                data,
                ..Default::default()
            })
            .collect();
        let mut request = Request::new(tokio_stream::iter(chunks));
        for (name, value) in headers {
            request.metadata_mut().insert(*name, value.parse().unwrap());
        }
        request
    }

    /// A download request for the file id, carrying the caller's tenant.
    fn download(selector: Option<Selector>, tenant: i64) -> Request<DownloadFileRequest> {
        let mut request = Request::new(DownloadFileRequest {
            selector,
            ..Default::default()
        });
        request
            .metadata_mut()
            .insert("x-tenant-id", tenant.to_string().parse().unwrap());
        request
    }

    /// A response header off the metadata.
    fn header<'a>(meta: &'a tonic::metadata::MetadataMap, name: &str) -> Option<&'a str> {
        meta.get(name).and_then(|v| v.to_str().ok())
    }

    /// The failure of a download call (the streamed Ok type carries no
    /// Debug, so `unwrap_err` is out).
    async fn download_err(svc: &FileService, request: Request<DownloadFileRequest>) -> Status {
        match svc.download_file(request).await {
            Ok(_) => panic!("the download unexpectedly streamed"),
            Err(status) => status,
        }
    }

    // ── metadata_str / the object-store failure forms ────────────────

    #[test]
    fn metadata_str_reads_the_header_or_answers_empty() {
        let mut request = Request::new(());
        request
            .metadata_mut()
            .insert("x-file-name", "a b.pdf".parse().unwrap());
        assert_eq!(metadata_str(&request, "x-file-name"), "a b.pdf");
        // An absent header reads as the empty string (the default
        // placement the upload face relies on).
        assert_eq!(metadata_str(&request, "x-mime"), "");
        assert_eq!(metadata_str(&Request::new(()), "x-file-name"), "");
    }

    #[test]
    fn minio_failures_take_the_internal_form() {
        let e = minio_validation(minio::s3::error::ValidationErr::MissingBucketName);
        assert_eq!(e.code(), tonic::Code::Internal);
        assert!(
            e.message()
                .starts_with("object store validation: MissingBucketName"),
            "{}",
            e.message()
        );
        let e = minio_status(minio::s3::error::Error::Validation(
            minio::s3::error::ValidationErr::MissingBucketName,
        ));
        assert_eq!(
            (e.code(), e.message()),
            (
                tonic::Code::Internal,
                "object store: Validation error occurred"
            )
        );
    }

    // ── the metadata CRUD faces ──────────────────────────────────────

    #[tokio::test]
    async fn list_maps_the_paged_rows_and_their_total() {
        let state = Script::new()
            .q([count_row(2)])
            .q([file_row(1), file_row(2)])
            .state();
        let svc = svc_of(&state);
        let resp = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 2);
        assert_eq!(resp.items.len(), 2);
        let item = &resp.items[0];
        assert_eq!(item.id, Some(1));
        // The stored provider label maps back onto the proto enum; the
        // size widens to u64 with its label beside it.
        assert_eq!(item.provider, Some(storagev1::OssProvider::Local as i32));
        assert_eq!(item.size, Some(1536));
        assert_eq!(item.size_format.as_deref(), Some("1.5KB"));
        assert_eq!(item.file_guid.as_deref(), Some("guid-1"));
        assert_eq!(item.extension.as_deref(), Some("pdf"));
        assert_eq!(item.tenant_id, Some(3));
        assert_eq!(item.created_by, Some(7));
        assert_eq!(item.created_at.map(|t| t.seconds), Some(1_700_000_000));
        // The count precedes the page select.
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains("COUNT(*)"), "{}", log[0]);
        assert!(log[1].contains(r#"FROM "files""#), "{}", log[1]);
        // A failing page answers Internal.
        let svc = svc_of(&Script::new().q_err(db_err()).state());
        let err = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn count_reads_the_aggregate() {
        let svc = svc_of(&Script::new().q([count_row(7)]).state());
        let resp = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.count, 7);
        // The aggregate failing answers Internal.
        let svc = svc_of(&Script::new().q_err(db_err()).state());
        let err = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn file_proto_leaves_unmapped_provider_labels_nil() {
        let mut aws = file_row(3);
        aws.provider = Some("AWS".into());
        let mut odd = file_row(4);
        odd.provider = Some("BOGUS".into());
        odd.size = None;
        odd.updated_at = Some(at(1_700_000_001));
        let mut bare = file_row(5);
        bare.provider = None;
        let svc = svc_of(&Script::new().q([count_row(3)]).q([aws, odd, bare]).state());
        let resp = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        let providers: Vec<Option<i32>> = resp.items.iter().map(|i| i.provider).collect();
        assert_eq!(
            providers,
            [Some(storagev1::OssProvider::Aws as i32), None, None]
        );
        // An unmapped label still maps the rest of the row.
        assert_eq!(resp.items[1].size, None);
        assert_eq!(resp.items[1].bucket_name, None);
        assert_eq!(
            resp.items[1].updated_at.map(|t| t.seconds),
            Some(1_700_000_001)
        );
        assert_eq!(
            resp.items[2].link_url.as_deref(),
            Some("/admin/v1/file/download?fileGuid=guid")
        );
    }

    #[tokio::test]
    async fn get_requires_the_id_discriminator_and_maps_the_row() {
        let req = |q: Option<GetBy>| {
            Request::new(storagev1::GetFileRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let svc = svc_of(&Script::new().q([file_row(5)]).state());
        let got = svc.get(req(Some(GetBy::Id(5)))).await.unwrap().into_inner();
        assert_eq!(got.id, Some(5));
        assert_eq!(
            got.file_directory.as_deref(),
            Some("/tmp/rushwind-cms-files/20260102")
        );
        // No discriminator: a bad request.
        let svc = svc_of(&state_bare());
        let err = svc.get(req(None)).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        // A miss is the not-found answer; a failing lookup answers Internal.
        let svc = svc_of(&Script::new().none().state());
        let err = svc.get(req(Some(GetBy::Id(9)))).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
        let svc = svc_of(&Script::new().q_err(db_err()).state());
        let err = svc.get(req(Some(GetBy::Id(9)))).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn create_inserts_the_metadata_and_requires_the_data() {
        let svc = svc_of(&state_bare());
        let err = svc
            .create(Request::new(CreateFileRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        // The insert answers through RETURNING (the PostgreSQL dialect);
        // the provider enum lands as its name and the size carries its
        // derived label.
        let state = Script::new().q([file_row(9)]).state();
        let svc = svc_of(&state);
        let created = svc
            .create(Request::new(CreateFileRequest {
                data: Some(storagev1::File {
                    provider: Some(storagev1::OssProvider::Local as i32),
                    size: Some(1536),
                    file_name: Some("a.pdf".into()),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(created.id, Some(9));
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 1);
        assert!(
            stmts[0].0.starts_with("INSERT INTO \"files\""),
            "{}",
            stmts[0].0
        );
        let strings = strings_of(&stmts[0].1);
        for want in ["LOCAL", "a.pdf", "1.5KB"] {
            assert!(
                strings.contains(&want.to_string()),
                "{strings:?} lacks {want}"
            );
        }
        assert_eq!(ints_of(&stmts[0].1), [1536]);

        // An out-of-table provider value lands NULL.
        let state = Script::new().q([file_row(9)]).state();
        let svc = svc_of(&state);
        svc.create(Request::new(CreateFileRequest {
            data: Some(storagev1::File {
                provider: Some(99),
                ..Default::default()
            }),
        }))
        .await
        .unwrap();
        assert!(!strings_of(&bound(&state.db).remove(0)).contains(&"99".to_string()));

        // A failing insert surfaces as Internal.
        let svc = svc_of(&state_bare());
        let err = svc
            .create(Request::new(CreateFileRequest {
                data: Some(storagev1::File::default()),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_patches_each_present_field_and_rederives_the_size_label() {
        let state = Script::new().q([file_row(4)]).q([file_row(4)]).state();
        let svc = svc_of(&state);
        svc.update(Request::new(UpdateFileRequest {
            id: 4,
            data: Some(storagev1::File {
                provider: Some(storagev1::OssProvider::Minio as i32),
                bucket_name: Some("images".into()),
                file_directory: Some("dir".into()),
                file_guid: Some("g".into()),
                save_file_name: Some("g.png".into()),
                file_name: Some("pic.png".into()),
                extension: Some("png".into()),
                // The size re-derives the formatted label.
                size: Some(2048),
                link_url: Some("/x".into()),
                content_hash: Some("h".into()),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await
        .unwrap();
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 2);
        assert!(
            stmts[0].0.contains(r#"WHERE "files"."id" = $1"#),
            "{}",
            stmts[0].0
        );
        assert!(stmts[1].0.starts_with("UPDATE \"files\""), "{}", stmts[1].0);
        let strings = strings_of(&stmts[1].1);
        for want in [
            "MINIO", "images", "dir", "g", "g.png", "pic.png", "png", "2KB", "/x", "h",
        ] {
            assert!(
                strings.contains(&want.to_string()),
                "{strings:?} lacks {want}"
            );
        }
        // The new size and the row id ride as integers.
        let ints = ints_of(&stmts[1].1);
        assert!(ints.contains(&2048), "{ints:?}");
        assert!(ints.contains(&4), "{ints:?}");
    }

    #[tokio::test]
    async fn update_follows_the_size_label_switch_and_the_missing_row() {
        // No size: the explicit label is taken as-is; an out-of-table
        // provider lands NULL.
        let state = Script::new().q([file_row(4)]).q([file_row(4)]).state();
        let svc = svc_of(&state);
        svc.update(Request::new(UpdateFileRequest {
            id: 4,
            data: Some(storagev1::File {
                provider: Some(99),
                size_format: Some("big".into()),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await
        .unwrap();
        let values = bound(&state.db).pop().unwrap();
        let strings = strings_of(&values);
        assert!(strings.contains(&"big".to_string()), "{strings:?}");
        assert!(
            !strings.iter().any(|s| s == "MINIO" || s == "LOCAL"),
            "{strings:?}"
        );

        // No data: the timestamp-only write.
        let state = Script::new().q([file_row(4)]).q([file_row(4)]).state();
        let svc = svc_of(&state);
        svc.update(Request::new(UpdateFileRequest {
            id: 4,
            ..Default::default()
        }))
        .await
        .unwrap();
        assert_eq!(sql_log(&state.db).len(), 2);

        // A missing row is not found.
        let svc = svc_of(&Script::new().none().state());
        let err = svc
            .update(Request::new(UpdateFileRequest {
                id: 4,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
        // The write answering no row (a vanished id) surfaces as Internal.
        let svc = svc_of(&Script::new().q([file_row(4)]).none().state());
        let err = svc
            .update(Request::new(UpdateFileRequest {
                id: 4,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn delete_removes_the_local_object_with_the_row() {
        let del = |q: Option<DeleteBy>| Request::new(DeleteFileRequest { query_by: q });
        // No discriminator: a bad request.
        let svc = svc_of(&state_bare());
        let err = svc.delete(del(None)).await.unwrap_err();
        assert_eq!(err.message(), "query_by required");

        // The local object goes with the row.
        let dir = TempDir::new();
        std::fs::write(dir.0.join("4.bin"), b"bytes").unwrap();
        let mut row = file_row(4);
        row.file_directory = Some(dir.text());
        let state = Script::new().q([row]).exec(1).state();
        let svc = svc_of(&state);
        svc.delete(del(Some(DeleteBy::Id(4)))).await.unwrap();
        assert!(!dir.0.join("4.bin").exists());
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].starts_with("SELECT"), "{}", log[0]);
        assert!(log[1].starts_with("DELETE FROM \"files\""), "{}", log[1]);

        // The object sweep is best-effort: a missing object file still
        // deletes the row.
        let state = Script::new().q([file_row(4)]).exec(0).state();
        let svc = svc_of(&state);
        svc.delete(del(Some(DeleteBy::Id(4)))).await.unwrap();
        assert!(sql_log(&state.db)[1].starts_with("DELETE FROM \"files\""));

        // The delete failing answers Internal.
        let svc = svc_of(&state_bare());
        let err = svc.delete(del(Some(DeleteBy::Id(4)))).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn delete_skips_the_object_sweep_without_a_store_or_a_lookup() {
        let del = || {
            Request::new(DeleteFileRequest {
                query_by: Some(DeleteBy::Id(4)),
            })
        };
        // A MINIO row with no configured store: the object is left alone
        // and the row still goes.
        let state = Script::new().q([minio_row(4)]).exec(1).state();
        let svc = svc_of(&state);
        svc.delete(del()).await.unwrap();
        assert_eq!(sql_log(&state.db).len(), 2);
        // A failed lookup skips the sweep altogether and still deletes.
        let state = Script::new().q_err(db_err()).exec(1).state();
        let svc = svc_of(&state);
        svc.delete(del()).await.unwrap();
        assert!(sql_log(&state.db)[1].starts_with("DELETE FROM \"files\""));
    }

    // ── get_object / download_file ───────────────────────────────────

    #[tokio::test]
    async fn get_object_reads_the_local_disk_and_refuses_a_minio_row_without_a_store() {
        let dir = TempDir::new();
        std::fs::write(dir.0.join("4.bin"), b"payload").unwrap();
        let mut row = file_row(4);
        row.file_directory = Some(dir.text());
        let svc = svc_of(&Script::new().q([row.clone()]).state());
        let (got, bytes) = svc.get_object(4).await.unwrap();
        assert_eq!(got.id, 4);
        assert_eq!(bytes, b"payload".to_vec());

        // The object bytes missing on disk is a not-found answer.
        row.save_file_name = Some("gone.bin".into());
        let svc = svc_of(&Script::new().q([row]).state());
        let err = svc.get_object(4).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "object bytes missing")
        );
        // A missing row is not found; a failing lookup answers Internal.
        let svc = svc_of(&Script::new().none().state());
        let err = svc.get_object(4).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
        let svc = svc_of(&Script::new().q_err(db_err()).state());
        let err = svc.get_object(4).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);

        // A MINIO row needs the configured store.
        let svc = svc_of(&Script::new().q([minio_row(4)]).state());
        let err = svc.get_object(4).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::Internal, "object store not configured")
        );
    }

    #[tokio::test]
    async fn download_file_streams_the_object_with_its_content_type_and_display_name() {
        let dir = TempDir::new();
        std::fs::write(dir.0.join("4.bin"), b"%PDF-1.4").unwrap();
        let mut row = file_row(4);
        row.file_directory = Some(dir.text());

        // One HttpBody frame: the stored extension decides the content
        // type; the display name rides the response metadata.
        let svc = svc_of(&Script::new().q([row.clone()]).state());
        let resp = svc
            .download_file(download(Some(Selector::FileId(4)), 3))
            .await
            .unwrap();
        assert_eq!(header(resp.metadata(), "x-file-name"), Some("report.pdf"));
        let chunks = resp.into_inner().collect::<Vec<_>>().await;
        assert_eq!(chunks.len(), 1);
        let body = chunks[0].as_ref().unwrap();
        assert_eq!(body.content_type, "application/pdf");
        assert_eq!(body.data, b"%PDF-1.4".to_vec());
        assert!(body.extensions.is_empty());

        // The extension match folds case; a tenant-less caller reads as
        // tenant 0.
        row.extension = Some("PNG".into());
        row.tenant_id = Some(0);
        let svc = svc_of(&Script::new().q([row.clone()]).state());
        let resp = svc
            .download_file(download(Some(Selector::FileId(4)), 0))
            .await
            .unwrap();
        assert_eq!(
            resp.into_inner()
                .next()
                .await
                .unwrap()
                .unwrap()
                .content_type,
            "image/png"
        );

        // A display name outside the ASCII alphabet: tonic's metadata
        // check accepts or drops it depending on encoding; either way
        // the bytes still stream.
        row.file_name = Some("报告.pdf".into());
        let svc = svc_of(&Script::new().q([row]).state());
        let resp = svc
            .download_file(download(Some(Selector::FileId(4)), 0))
            .await
            .unwrap();
        assert_eq!(
            resp.into_inner().next().await.unwrap().unwrap().data,
            b"%PDF-1.4".to_vec()
        );
    }

    #[tokio::test]
    async fn download_file_gates_the_selector_the_lookup_and_the_tenant() {
        // No file id: a bad request (the object and url selectors are
        // not served here).
        let svc = svc_of(&state_bare());
        let selectors = [
            None,
            Some(Selector::StorageObject(storagev1::StorageObject::default())),
            Some(Selector::DownloadUrl("http://x".into())),
        ];
        for selector in selectors {
            let err = download_err(&svc, download(selector, 0)).await;
            assert_eq!(
                (err.code(), err.message()),
                (tonic::Code::InvalidArgument, "file_id required")
            );
        }
        // A missing row is not found; a failing lookup answers Internal.
        let svc = svc_of(&Script::new().none().state());
        let err = download_err(&svc, download(Some(Selector::FileId(4)), 3)).await;
        assert_eq!(err.code(), tonic::Code::NotFound);
        let svc = svc_of(&Script::new().q_err(db_err()).state());
        let err = download_err(&svc, download(Some(Selector::FileId(4)), 3)).await;
        assert_eq!(err.code(), tonic::Code::Internal);
        // The tenant ownership gate: a foreign tenant (and the tenant-less
        // caller reading as tenant 0) is refused the tenant 3 row.
        let dir = TempDir::new();
        std::fs::write(dir.0.join("4.bin"), b"%PDF-1.4").unwrap();
        let mut owned = file_row(4);
        owned.file_directory = Some(dir.text());
        for tenant in [7, 0] {
            let svc = svc_of(&Script::new().q([owned.clone()]).state());
            let err = download_err(&svc, download(Some(Selector::FileId(4)), tenant)).await;
            assert_eq!(
                (err.code(), err.message()),
                (
                    tonic::Code::PermissionDenied,
                    "forbidden: file does not belong to caller's tenant"
                )
            );
        }
        // A row of no tenant reads as tenant 0.
        let mut orphan = owned;
        orphan.tenant_id = None;
        let svc = svc_of(&Script::new().q([orphan]).state());
        let err = download_err(&svc, download(Some(Selector::FileId(4)), 3)).await;
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
    }

    // ── put / upload_stream ──────────────────────────────────────────

    #[tokio::test]
    async fn put_writes_the_local_object_then_the_metadata_row() {
        let mut sweep = Sweep::begin();
        let payload = b"%PDF-1.4 local-object";
        let state = Script::new().q([file_row(9)]).state();
        let svc = svc_of(&state);
        let row = svc
            .put(7, 3, "a b.pdf", "application/pdf", "", "", payload.to_vec())
            .await
            .unwrap();
        // The row is the insert's RETURNING answer.
        assert_eq!(row.id, 9);
        // The object landed in the dated directory of the local root,
        // named after a fresh guid and the source name's extension.
        let object = sweep.object_of(payload);
        let name = object.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.ends_with(".pdf"), "{name}");
        assert_eq!(
            object.parent().unwrap().parent(),
            Some(storage_root().as_path())
        );
        // The metadata insert carries the derived fields.
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 1, "{stmts:?}");
        assert!(
            stmts[0].0.starts_with("INSERT INTO \"files\""),
            "{}",
            stmts[0].0
        );
        let values = &stmts[0].1;
        let strings = strings_of(values);
        let guid = name.trim_end_matches(".pdf").to_string();
        let directory = object.parent().unwrap().to_string_lossy().to_string();
        for want in [
            "LOCAL",
            guid.as_str(),
            name.as_str(),
            "a b.pdf",
            "pdf",
            format!("{}B", payload.len()).as_str(),
            format!("/admin/v1/file/download?fileGuid={guid}").as_str(),
            format!("{:x}", sha2::Sha256::digest(payload)).as_str(),
            directory.as_str(),
        ] {
            assert!(
                strings.contains(&want.to_string()),
                "{strings:?} lacks {want}"
            );
        }
        // The size, the tenant, and the uploader ride as integers; the
        // local store records no bucket.
        assert_eq!(ints_of(values), [7, 3, payload.len() as i64]);
        assert!(values.contains(&sea_orm::Value::String(None)), "{values:?}");

        // The metadata insert failing surfaces as Internal (the object
        // is already stored by then).
        let svc = svc_of(&state_bare());
        let err = svc
            .put(7, 3, "x.pdf", "", "", "", b"second-object".to_vec())
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
        sweep.object_of(b"second-object");
    }

    #[tokio::test]
    async fn upload_streams_the_chunks_into_the_store_and_stamps_the_response_metadata() {
        let mut sweep = Sweep::begin();
        // A local row: the storage path is the directory/name join.
        let state = Script::new().q([file_row(9)]).state();
        let mut client = transfer(Arc::clone(&state));
        let resp = client
            .put_upload_file(upload(
                vec![b"%PDF".to_vec(), b"-1.4".to_vec()],
                &[
                    ("x-user-id", "7"),
                    ("x-tenant-id", "3"),
                    ("x-file-name", "a b.pdf"),
                    ("x-mime", "application/pdf"),
                ],
            ))
            .await
            .unwrap();
        let meta = resp.metadata();
        assert_eq!(header(meta, "x-file-id"), Some("9"));
        assert_eq!(header(meta, "x-file-size"), Some("1536"));
        assert_eq!(
            header(meta, "x-file-path"),
            Some("/tmp/rushwind-cms-files/20260102/9.bin")
        );
        assert_eq!(
            resp.get_ref().object_name.as_deref(),
            Some("/admin/v1/file/download?fileGuid=guid")
        );
        // The chunks concatenated into one object.
        let object = sweep.object_of(b"%PDF-1.4");
        assert!(object
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".pdf"));
        // The metadata insert records the size, the tenant, and the
        // operator off the headers, and the display name off its own.
        let values = bound(&state.db).remove(0);
        assert_eq!(ints_of(&values), [7, 3, 8]);
        assert!(strings_of(&values).contains(&"a b.pdf".to_string()));

        // A MINIO row: the storage path is the bucket/key join over a
        // blank host, and no size means no size header.
        let state = Script::new().q([minio_row(10)]).state();
        let mut client = transfer(state);
        let resp = client
            .post_upload_file(upload(
                vec![b"zip".to_vec()],
                &[("x-user-id", "7"), ("x-mime", "application/zip")],
            ))
            .await
            .unwrap();
        assert_eq!(
            header(resp.metadata(), "x-file-path"),
            Some("/images/dir/obj.png")
        );
        assert_eq!(header(resp.metadata(), "x-file-size"), None);
        assert_eq!(header(resp.metadata(), "x-file-id"), Some("10"));
        assert_eq!(
            resp.get_ref().object_name.as_deref(),
            Some("http://host/images/dir/obj.png")
        );
        sweep.object_of(b"zip");
    }

    #[tokio::test]
    async fn upload_streams_require_the_operator_and_a_payload() {
        // No operator identity: refused before the stream is read.
        let state = state_bare();
        let mut client = transfer(Arc::clone(&state));
        let err = client
            .put_upload_file(upload(vec![b"x".to_vec()], &[]))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::Unauthenticated, "user identity required")
        );
        // An operator of 0 reads as anonymous too.
        let err = client
            .put_upload_file(upload(vec![b"x".to_vec()], &[("x-user-id", "0")]))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
        // An empty stream — no chunks at all, or only empty chunks — is
        // a bad request.
        let err = client
            .put_upload_file(upload(vec![], &[("x-user-id", "7")]))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "empty payload")
        );
        let err = client
            .post_upload_file(upload(vec![Vec::new()], &[("x-user-id", "7")]))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "empty payload");
        assert!(sql_log(&state.db).is_empty());
        // A failing chunk surfaces as the stream's own status (the
        // decoder refuses an oversized message).
        let err = client
            .put_upload_file(upload(
                vec![b"ok".to_vec(), vec![0u8; 4 * 1024 * 1024 + 1]],
                &[("x-user-id", "7")],
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::OutOfRange);
        assert!(sql_log(&state.db).is_empty());
    }
}
