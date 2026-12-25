//! Resource (image) upload endpoints.
//!
//! Images are stored in the MinIO `images` bucket under the **client-provided
//! `filePath` object key**（对齐 Java `ResourceService.uploadImage`：同路径
//! 复用、重复上传显式报错；bucket 由 Rust 启动期自动建好并挂匿名读策略，
//! 见 `build_minio_conn` in the database crate —— Java 侧等价配置是
//! `image.minio.bucket`，Rust 固定 `images`）。
//!
//! Two MinIO addresses are involved: `MINIO_BASE_URL` is the *internal*
//! endpoint the backend talks to for uploads, while the URLs returned to
//! clients are built from `MINIO_PUBLIC_BASE_URL` (the CDN/public endpoint;
//! falls back to `MINIO_BASE_URL` when unset). The two differ whenever a
//! CDN or reverse proxy rewrites the address between the backend and the
//! public internet.

use anyhow::Result;

use _database::DatabaseConnectionMap;
use _utils::{errors::DomainError, jwt::AuthInfo, models::wrapper::CommonResponse};
use serde::{Deserialize, Serialize};

/// 资源查询 / 上传返回值 VO（对齐 Java `ResourceUploadVo`：`filePath` 与
/// `fileUrl` 两个字符串字段默认均为空串 `""`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceUploadVo {
    /// 文件路径
    pub file_path: String,
    /// 文件地址
    pub file_url: String,
}

/// A file that passed the router's content-type/size gates and is ready to
/// be stored in MinIO.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadedFile {
    pub field_name: String,
    pub original_file_name: String,
    pub content_type: String,
    pub size: usize,
    pub md5: String,
    pub bytes: Vec<u8>,
}

/// 客户端提供的对象键安全校验（Java 无此防御；Rust 侧加固）：
/// 允许 `2025-09-09/abcdefg.png` 形式的相对子路径（字母/数字/`._-/`）。
/// 前导 `/` 剥离（规范化为相对键）而非拒绝；`..` 穿越、反斜杠、控制
/// 字符、空键与超长键一律拒绝。返回规范化键。
fn sanitize_object_key(raw: &str) -> Option<String> {
    let key = raw.trim().trim_start_matches('/');
    if key.is_empty() || key.len() > 512 {
        return None;
    }
    if key.contains("..") || key.contains('\\') || key.contains('\u{0}') {
        return None;
    }
    if !key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '/'))
    {
        return None;
    }
    Some(key.to_string())
}

/// 公开访问 URL 模板（Java `image.minio.static-url-template` 的直译：
/// 空模板回退 `[[entrypoint]]/[[bucket]]/[[path]]`）。
fn public_url(public_base: &str, bucket: &str, key: &str) -> String {
    format!("{}/{}/{}", public_base.trim_end_matches('/'), bucket, key)
}

/// `GET /res/get?filePath=...`（Java `ResourceService.getResource`）：
/// 查询对象存储中同路径资源是否已存在；存在则返回其公开访问 URL，
/// 不存在（或未提供合法路径）返回空串 VO `{"filePath": "", "fileUrl": ""}`
/// （对齐 Java `ResourceUploadVo` 默认值；前端 `getOrUploadImage` 以
/// `data.fileUrl` 判定，空串即「未命中 → 走上传」）。
///
/// 前端把该端点用作**去重上传**的第一跳：命中则直接复用 URL，未命中才
/// `PUT /res/upload/image`。请求失败时前端自动降级为直接上传，因此
/// MinIO 未配置/不可达按业务错误返回（HTTP 200 + R 包装）而非 500。
pub async fn do_get(
    db: &DatabaseConnectionMap,
    file_path: Option<String>,
) -> Result<CommonResponse<ResourceUploadVo>> {
    let Some(raw_path) = file_path else {
        return Ok(CommonResponse::new(Ok(ResourceUploadVo::default())));
    };
    let Some(key) = sanitize_object_key(&raw_path) else {
        // 非法路径按「不存在」处理（Java 无此分支；Rust 侧路径校验的
        // 只读镜像——不把非法键回显给客户端）。
        return Ok(CommonResponse::new(Ok(ResourceUploadVo::default())));
    };
    let client = db.minio_conn.clone().ok_or_else(|| {
        // Java `getResource`：bucket 探测失败 → 业务文案「存储空间不存在，
        // 无法读取文件」。Rust 的 MinIO 未配置等价于 bucket 必然不可达，
        // 沿用同一文案（细节进日志供运维定位，不回显给客户端）。
        tracing::error!(
            "res get refused: MinIO is not configured (set MINIO_BASE_URL, MINIO_ACCESS_KEY, MINIO_SECRET_KEY)"
        );
        DomainError::Business("存储空间不存在，无法读取文件".into())
    })?;
    let public_base = std::env::var("MINIO_PUBLIC_BASE_URL").unwrap_or_else(|_| {
        std::env::var("MINIO_BASE_URL").unwrap_or_else(|_| "http://localhost:9000".into())
    });

    // 对象不存在（S3 NoSuchKey / 404）→ 未命中；bucket 缺失按 Java
    // `BucketNotFoundException` 文案；其他错误（网络/凭据）按业务错误
    // 上抛，前端降级为直接上传。
    let stat = client.stat_object("images", &key).map_err(|e| {
        tracing::error!("res get stat build failed: {e}");
        DomainError::Business("读取文件失败".into())
    })?;
    let exists = stat_build_send(stat, "存储空间不存在，无法读取文件").await?;

    let body = if exists {
        ResourceUploadVo {
            file_url: super::rewrite_image_url(&public_url(&public_base, "images", &key)),
            file_path: key,
        }
    } else {
        ResourceUploadVo::default()
    };
    Ok(CommonResponse::new(Ok(body)))
}

/// Verify the file-header magic number matches the declared content type.
/// The content type is fully client-controlled, so MIME alone can't stop a
/// fake `image/png` HTML/SVG from being stored and served publicly.
/// Only image types are validated; other types pass through.
fn magic_matches_content_type(content_type: &str, bytes: &[u8]) -> bool {
    match content_type {
        // PNG: \x89PNG
        "image/png" => bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]),
        // JPEG: \xFF\xD8
        "image/jpeg" => bytes.starts_with(&[0xFF, 0xD8]),
        // GIF: GIF8
        "image/gif" => bytes.starts_with(b"GIF8"),
        // WEBP: RIFF....WEBP
        "image/webp" => bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP",
        _ => true,
    }
}

/// `stat_object(...)?` 后的 builder 需要 S3Api trait 在作用域内才能
/// `build().send()`；两处调用共用的小封装，返回对象是否存在。
///
/// 错误分类对齐 Java：
/// - 对象不存在（S3 NoSuchKey / 404）→ `Ok(false)`（Java `objectExists`
///   对一切异常返回 false）；
/// - bucket 缺失（NoSuchBucket）→ Java `BucketNotFoundException` 的
///   业务文案（`bucket_missing`，读/上传两路径文案不同）；
/// - 其余（网络 / 凭据）→ 显式业务错误。Java 会静默吞掉继续往下走
///   （get 返回未命中、upload 直接覆盖写），Rust 选择停在探测一步并
///   报错——这是刻意偏离，避免瞬时故障演变成重复上传/静默覆盖。
///
/// 分类走结构化判定（[`classify_s3_error`]），不依赖错误文案的子串匹配。
async fn stat_build_send(
    stat: minio::s3::builders::StatObjectBldr,
    bucket_missing: &str,
) -> anyhow::Result<bool> {
    use minio::s3::types::S3Api;

    /// MinIO 单次请求死限（round-7 R-2）：minio crate 内部 reqwest 没有任何
    /// 请求/连接超时，accepts-but-hangs 的端点会把 /res 两端点每个请求拖满
    /// 60s TimeoutLayer。与 database 包启动期建桶同一时长口径。
    const MINIO_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    match tokio::time::timeout(MINIO_CALL_TIMEOUT, stat.build().send()).await {
        Ok(Ok(_)) => Ok(true),
        Ok(Err(e)) => match classify_s3_error(&e) {
            // 只有「不存在」算未命中；HEAD 上的 412 不是未命中，按失败上抛，
            // 由随后的条件写（If-None-Match）给出准确文案。
            S3ErrorKind::NotFound => Ok(false),
            S3ErrorKind::BucketMissing => Err(DomainError::Business(bucket_missing.into()).into()),
            S3ErrorKind::PreconditionFailed | S3ErrorKind::Other => {
                tracing::error!("res stat failed: {e}");
                Err(DomainError::Business("读取文件失败".into()).into())
            },
        },
        Err(_) => {
            tracing::error!("res stat timed out after {}s", MINIO_CALL_TIMEOUT.as_secs());
            Err(DomainError::Business("读取文件失败".into()).into())
        },
    }
}

/// 对 minio crate 请求错误的结构化分类。
///
/// - `S3Server::S3Error(resp)`：服务端返回了 S3 XML 错误体，看解析出的 code；
/// - `S3Server::InvalidServerResponse{http_status_code,..}`：非 XML / 缺 Content-Type 的
///   错误响应，crate 只保留了状态码；
/// - `S3Server::HttpError(status, ..)`：带状态码的 HTTP 错误；
/// - `Network::ServerError(status)`：无 body 响应按状态码推断的分类；
/// - 其余一律 `Other`。
fn classify_s3_error(err: &minio::s3::error::Error) -> S3ErrorKind {
    use minio::s3::error::{Error, NetworkError, S3ServerError};
    match err {
        Error::S3Server(S3ServerError::S3Error(resp)) => classify_minio_error(resp),
        Error::S3Server(S3ServerError::InvalidServerResponse {
            http_status_code, ..
        }) => classify_status(*http_status_code),
        Error::S3Server(S3ServerError::HttpError(status, _)) => classify_status(*status),
        Error::Network(NetworkError::ServerError(status)) => classify_status(*status),
        _ => S3ErrorKind::Other,
    }
}

/// 从服务端 XML 错误体（[`MinioErrorResponse`]）分类。minio crate 0.4.0 的
/// `MinioErrorCode` 未收录 `PreconditionFailed` / `NotFound`，RustFS / MinIO 的
/// 412 响应解析为 `OtherError("preconditionfailed")`——未知 code 按**整串**
/// 等值识别（crate 解析时已转小写），不再对文案做子串匹配。
fn classify_minio_error(resp: &minio::s3::minio_error_response::MinioErrorResponse) -> S3ErrorKind {
    use minio::s3::minio_error_response::MinioErrorCode;
    match resp.code() {
        MinioErrorCode::NoSuchKey | MinioErrorCode::ResourceNotFound => S3ErrorKind::NotFound,
        MinioErrorCode::NoSuchBucket => S3ErrorKind::BucketMissing,
        MinioErrorCode::OtherError(code) => {
            if code.eq_ignore_ascii_case("preconditionfailed") {
                S3ErrorKind::PreconditionFailed
            } else if code.eq_ignore_ascii_case("nosuchkey")
                || code.eq_ignore_ascii_case("notfound")
            {
                S3ErrorKind::NotFound
            } else if code.eq_ignore_ascii_case("nosuchbucket") {
                S3ErrorKind::BucketMissing
            } else {
                S3ErrorKind::Other
            }
        },
        _ => S3ErrorKind::Other,
    }
}

/// 仅凭 HTTP 状态码分类（无 XML body 的响应，如 HEAD 404 / 裸 412）。
fn classify_status(status: u16) -> S3ErrorKind {
    match status {
        404 => S3ErrorKind::NotFound,
        412 => S3ErrorKind::PreconditionFailed,
        _ => S3ErrorKind::Other,
    }
}

/// S3 错误的语义分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum S3ErrorKind {
    /// 对象不存在（key 404）。
    NotFound,
    /// 桶不存在。
    BucketMissing,
    /// 条件写失败（`If-None-Match: *` 撞上已存在对象）。
    PreconditionFailed,
    /// 其余（网络、凭据、未知）。
    Other,
}

/// Store uploaded images in MinIO and return their public URLs.
///
/// Returns [`ResourceUploadVo`] (`{"filePath": ..., "fileUrl": ...}`) for the
/// first uploaded file (对齐 Java `ResourceUploadVo` 契约：`filePath` 回显
/// 对象键，`fileUrl` 为公开访问地址、过 `ICON_PROXY_BASE` 代理改写）。
///
/// MinIO 未配置时按 Java 文案显式报错——静默成功会把上传丢在地上并返回
/// 一个不存在的 URL。
pub async fn do_upload_image(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: Vec<UploadedFile>,
    file_path: Option<String>,
) -> Result<CommonResponse<ResourceUploadVo>> {
    auth.require_non_anonymous()?;

    // 校验顺序对齐 Java `uploadImage`：file == null →「请上传有效图片文件」；
    // 配置缺失 →「服务器参数错误，无法上传图片」；filePath 空白 →
    // 「文件路径不能为空」。多错并存时两端给同一个文案。
    // Java `@RequestParam("file")`：只认名为 file 的文件字段，缺文件报
    // 「请上传有效图片文件」（router 层已按字段名过滤，这里兜底空载荷）。
    let f = payload
        .into_iter()
        .next()
        .ok_or_else(|| DomainError::Business("请上传有效图片文件".into()))?;

    // 配置缺失走 Java 同款业务文案（HTTP 200 + errorStatus 500）；细节进
    // 日志供运维定位。
    let client = db.minio_conn.clone().ok_or_else(|| {
        tracing::error!(
            "res upload refused: MinIO is not configured (set MINIO_BASE_URL, MINIO_ACCESS_KEY, MINIO_SECRET_KEY)"
        );
        DomainError::Business("服务器参数错误，无法上传图片".into())
    })?;
    // Public base for the URLs returned to clients. Distinct from the
    // internal `MINIO_BASE_URL` used for the upload itself: a CDN may
    // rewrite the address between the backend and the public internet.
    let public_base = std::env::var("MINIO_PUBLIC_BASE_URL").unwrap_or_else(|_| {
        std::env::var("MINIO_BASE_URL").unwrap_or_else(|_| "http://localhost:9000".into())
    });

    // MIME 白名单（含魔数校验）是 Rust 侧安全加固：对象存储域名下直出
    // HTML / SVG 会成为存储型 XSS，Java 无任何类型限制。刻意偏离，保留。
    if !magic_matches_content_type(&f.content_type, &f.bytes) {
        return Err(DomainError::Business(format!(
            "上传文件内容与声明的类型不符：{}",
            f.content_type
        ))
        .into());
    }

    // 对象键 = 客户端提供的 filePath（Java `uploadImage` 契约：同路径
    // 复用、重复上传显式报错）。这是前端 `getOrUploadImage` 去重语义的
    // 另一半——`GET /res/get` 未命中后按原路径落盘，下次同路径即命中。
    let raw_path = file_path.as_deref().map(str::trim).unwrap_or_default();
    if raw_path.is_empty() {
        return Err(DomainError::Business("文件路径不能为空".into()).into());
    }
    let Some(key) = sanitize_object_key(raw_path) else {
        return Err(DomainError::Business(
            "文件路径仅允许字母、数字与 . _ - / 组成的相对子路径".into(),
        )
        .into());
    };

    // 同路径已存在 → 显式拒绝（Java「当前文件已存在，请更换文件路径」）。
    // 前端依赖该报错兜底 `GET /res/get` 未命中后的并发/重试重复上传。
    // bucket 缺失对齐 Java `BucketNotFoundException` 文案。
    let stat = client.stat_object("images", &key).map_err(|e| {
        tracing::error!("res upload stat build failed: {e}");
        DomainError::Business("文件上传失败".into())
    })?;
    if stat_build_send(stat, "存储空间不存在，无法上传文件").await? {
        return Err(DomainError::Business("当前文件已存在，请更换文件路径".into()).into());
    }

    // 落盘失败对齐 Java `ObjectPutException` 缺省文案「文件上传失败」
    // （MinIO 错误细节进日志，不回显给客户端）。
    // Conditional write closes the stat→put race: two concurrent uploads for
    // the same key can both pass stat_object; MinIO honors If-None-Match: * and
    // rejects the second writer with 412 PreconditionFailed.
    let mut condition_headers = minio::s3::multimap_ext::Multimap::new();
    condition_headers.insert("If-None-Match".to_string(), "*".to_string());
    // 落盘同样受 MinIO 请求死限约束（round-7 R-2）。
    const MINIO_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
    let put_fut = client
        .put_object_content("images", &key, f.bytes)
        .map_err(|e| {
            tracing::error!("res upload build failed: {e}");
            DomainError::Business("文件上传失败".into())
        })?
        .extra_headers(Some(condition_headers))
        .content_type(f.content_type.clone())
        .build()
        .send();
    match tokio::time::timeout(MINIO_CALL_TIMEOUT, put_fut).await {
        Ok(Ok(_)) => {},
        Ok(Err(e)) => {
            // 412 也可能是服务端无 XML body 的裸响应，或 crate 未收录的 status 推断。
            if matches!(classify_s3_error(&e), S3ErrorKind::PreconditionFailed) {
                return Err(DomainError::Business("当前文件已存在，请更换文件路径".into()).into());
            }
            tracing::error!("res upload to MinIO failed for key '{key}': {e}");
            return Err(DomainError::Business("文件上传失败".into()).into());
        },
        Err(_) => {
            tracing::error!("res upload to MinIO timed out for key '{key}'");
            return Err(DomainError::Business("文件上传失败".into()).into());
        },
    }

    let file_url = super::rewrite_image_url(&public_url(&public_base, "images", &key));
    Ok(CommonResponse::new(Ok(ResourceUploadVo {
        file_path: key,
        file_url,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use minio::s3::error::{Error, NetworkError, S3ServerError, ValidationErr};
    use minio::s3::minio_error_response::{MinioErrorCode, MinioErrorResponse};

    /// Java `ResourceUploadVo`：固定含 `filePath` / `fileUrl` 两键，默认值均为 `""`。
    #[test]
    fn resource_upload_vo_default_has_empty_strings() {
        let wire = serde_json::to_value(ResourceUploadVo::default()).expect("serialize vo");
        assert_eq!(wire, serde_json::json!({"filePath": "", "fileUrl": ""}));
    }

    /// 对象键清洗（Rust 加固，无 Java 基线）：前端形态 `YYYY-MM-DD/hash.png`
    /// 直通；穿越 / 反斜杠 / 控制字符 / 空白与超长键拒绝；前导 `/` 规范化。
    #[test]
    fn sanitize_object_key_accepts_relative_paths_only() {
        // 直通形态。
        assert_eq!(
            sanitize_object_key("2025-09-09/abcdefg.png").as_deref(),
            Some("2025-09-09/abcdefg.png")
        );
        assert_eq!(
            sanitize_object_key(" a_b-c.png ").as_deref(),
            Some("a_b-c.png")
        );
        // 前导 / 规范化为相对键（不是拒绝条件）。
        assert_eq!(sanitize_object_key("/abs.png").as_deref(), Some("abs.png"));
        // 拒绝形态。
        for bad in [
            "",
            "   ",
            "/",
            "a/../b.png",
            "..",
            "a\\b.png",
            "a\u{0}b.png",
            "a b.png",
            "键.png",
            &"x".repeat(513),
        ] {
            assert!(
                sanitize_object_key(bad).is_none(),
                "key {bad:?} must be rejected"
            );
        }
    }

    /// 构造一个带指定 S3 错误码的服务端错误（XML 错误体解析后的形态）。
    fn s3_err(code: MinioErrorCode) -> Error {
        let resp = MinioErrorResponse::new(
            reqwest::header::HeaderMap::new(),
            code,
            None,
            String::new(),
            String::new(),
            String::new(),
            None,
            None,
        );
        Error::S3Server(S3ServerError::S3Error(Box::new(resp)))
    }

    /// 状态码 / 服务端 code 的分类矩阵：NoSuchKey→NotFound，NoSuchBucket→BucketMissing，
    /// PreconditionFailed（crate 0.4.0 解析为 OtherError("preconditionfailed")）→ 条件写失败。
    #[test]
    fn classify_s3_error_maps_structured_codes() {
        assert_eq!(classify_status(404), S3ErrorKind::NotFound);
        assert_eq!(classify_status(412), S3ErrorKind::PreconditionFailed);
        assert_eq!(classify_status(500), S3ErrorKind::Other);
        assert_eq!(
            classify_s3_error(&s3_err(MinioErrorCode::NoSuchKey)),
            S3ErrorKind::NotFound
        );
        assert_eq!(
            classify_s3_error(&s3_err(MinioErrorCode::NoSuchBucket)),
            S3ErrorKind::BucketMissing
        );
        assert_eq!(
            classify_s3_error(&s3_err(MinioErrorCode::OtherError(
                "preconditionfailed".into()
            ))),
            S3ErrorKind::PreconditionFailed
        );
        assert_eq!(
            classify_s3_error(&s3_err(MinioErrorCode::AccessDenied)),
            S3ErrorKind::Other
        );
        // crate 未收录的 NotFound（部分 S3 实现的 404 code）与 ResourceNotFound
        // 都按「不存在」处理，与旧文案匹配的语义一致。
        assert_eq!(
            classify_s3_error(&s3_err(MinioErrorCode::OtherError("notfound".into()))),
            S3ErrorKind::NotFound
        );
        assert_eq!(
            classify_s3_error(&s3_err(MinioErrorCode::ResourceNotFound)),
            S3ErrorKind::NotFound
        );
        // 对象键含 "404" 的 AccessDenied：旧子串匹配会把 Display 里的键名当成
        // 状态码误判为不存在；结构化判定不受影响。
        let mut resp = MinioErrorResponse::new(
            reqwest::header::HeaderMap::new(),
            MinioErrorCode::AccessDenied,
            None,
            String::new(),
            String::new(),
            String::new(),
            Some(minio::s3::types::BucketName::new("images").expect("bucket")),
            Some(minio::s3::types::ObjectKey::new("2025-09-09/a404b.png").expect("key")),
        );
        resp.set_message("Access Denied".into());
        let err = Error::S3Server(S3ServerError::S3Error(Box::new(resp)));
        assert!(
            err.to_string().contains("404"),
            "fixture must contain the trap substring"
        );
        assert_eq!(classify_s3_error(&err), S3ErrorKind::Other);
    }

    /// 非 XML 响应与网络层状态码也要被正确分类（crate 对无 body 的响应会走
    /// InvalidServerResponse / Network::ServerError，而不是 S3Error）。
    #[test]
    fn classify_s3_error_falls_back_to_http_status() {
        let invalid = Error::S3Server(S3ServerError::InvalidServerResponse {
            message: "expected application/xml".into(),
            http_status_code: 412,
            content_type: "text/plain".into(),
        });
        assert_eq!(classify_s3_error(&invalid), S3ErrorKind::PreconditionFailed);
        let http = Error::S3Server(S3ServerError::HttpError(404, "not found".into()));
        assert_eq!(classify_s3_error(&http), S3ErrorKind::NotFound);
        let net = Error::Network(NetworkError::ServerError(412));
        assert_eq!(classify_s3_error(&net), S3ErrorKind::PreconditionFailed);
        let net500 = Error::Network(NetworkError::ServerError(500));
        assert_eq!(classify_s3_error(&net500), S3ErrorKind::Other);
        let validation = Error::Validation(ValidationErr::MissingBucketName);
        assert_eq!(classify_s3_error(&validation), S3ErrorKind::Other);
    }
}
