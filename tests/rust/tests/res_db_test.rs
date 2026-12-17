//! MinIO-backed res-upload tests (PLAN.md M3 / F15 + wave-2 T3 对齐).
//!
//! Gated on `GCS_TEST_DB`: when unset, skips cleanly so `cargo test --workspace`
//! stays green without Postgres/MinIO. When `GCS_TEST_DB` is set, both Postgres
//! and a reachable MinIO (`MINIO_ACCESS_KEY` / `MINIO_SECRET_KEY` /
//! `MINIO_BASE_URL`, e.g. via `tests/docker/docker-compose.e2e.yml`) are
//! required — missing or unreachable Postgres/MinIO fails closed (panics). CI's
//! `DB integration` job provisions only Postgres + Redis (no MinIO) and
//! excludes `--test res_db`; run this binary locally against the full compose
//! stack.
//!
//! 对齐 Java `ResourceService.uploadImage` / `getResource` 的 wire 契约：
//! - 对象键 = 客户端 `filePath`（同路径复用、重复上传报
//!   「当前文件已存在，请更换文件路径」）；
//! - 失败文案走 Java 业务文案（请上传有效图片文件 / 文件路径不能为空 /
//!   存储空间不存在…），HTTP 200 + errorStatus 500 的映射由 router 层完成，
//!   这里断言 `DomainError::Business` 的文案本身；
//! - 返回 `ResourceUploadVo { filePath: 键, fileUrl: 公开地址（过
//!   `ICON_PROXY_BASE` 改写）}`。
//!
//! MIME 白名单 / 路径安全校验是 Rust 侧加固（Java 无类型限制、不清洗路径），
//! 用例一并钉住当前行为，防止无声放宽。

use std::sync::Arc;

use _database::DatabaseConnectionMap;
use _functions::functions::api::res::{UploadedFile, do_get, do_upload_image};
use _functions::functions::api::rewrite_image_url;
use _utils::{
    errors::DomainError,
    jwt::AuthInfo,
    models::SysUserVO,
    types::{AccessPolicyList, SystemUserRole},
};
use minio::s3::types::S3Api;

/// 每个测试**自建**连接映射（不写 `DB_CONN` 全局，也不跨测试共享）：
/// `#[tokio::test]` 每个用例各自建 runtime，共享的 MinIO/reqwest 连接池
/// 会在创建它的 runtime 结束后被拖垮（「runtime dropped the dispatch
/// task」），必须与 runtime 同生命周期。`GCS_TEST_DB` 已设置时连库失败
/// 直接 panic（fail-closed），不再静默跳过。
async fn map() -> Option<Arc<DatabaseConnectionMap>> {
    if std::env::var("GCS_TEST_DB").is_err() {
        eprintln!(
            "skipped: set GCS_TEST_DB=1 with Postgres+MinIO running \
             (tests/docker/docker-compose.e2e.yml) to run"
        );
        return None;
    }
    Some(Arc::new(
        _database::connect_db_map()
            .await
            .expect("GCS_TEST_DB is set, but connect_db_map failed"),
    ))
}

/// 返回自持映射与其中的 MinIO 客户端；`GCS_TEST_DB` 已设置但 MinIO 未配置或不可达时
/// 直接 panic（fail-closed），不再静默跳过。
async fn minio() -> Option<(Arc<DatabaseConnectionMap>, minio::s3::MinioClient)> {
    let map = map().await?;
    let client = map.minio_conn.clone().expect(
        "GCS_TEST_DB is set, but MinIO is not configured or unreachable — \
         start the full e2e compose stack (tests/docker/docker-compose.e2e.yml) with \
         MINIO_ACCESS_KEY / MINIO_SECRET_KEY / MINIO_BASE_URL, or unset GCS_TEST_DB to skip",
    );
    Some((map, client))
}

fn stub_auth() -> AuthInfo {
    let now = chrono::Utc::now();
    AuthInfo {
        info: SysUserVO {
            id: 1,
            username: "stub".into(),
            nickname: None,
            qq: None,
            phone: None,
            logo: None,
            role_id: SystemUserRole::Admin,
            access_policy: AccessPolicyList(vec![]),
            remark: None,
        },
        created_at: now,
        expires_at: now + chrono::Duration::days(1),
    }
}

/// 构造通过魔数校验的 png 载荷（内容类型与文件头一致）。
fn png_payload() -> Vec<UploadedFile> {
    let bytes = b"\x89PNG\r\n\x1a\n fake png body".to_vec();
    vec![UploadedFile {
        field_name: "file".into(),
        original_file_name: "icon.png".into(),
        content_type: "image/png".into(),
        size: bytes.len(),
        md5: format!("{:x}", md5::compute(&bytes)),
        bytes,
    }]
}

/// 从 anyhow 错误链里取 `DomainError::Business` 文案（router 层把它映射为
/// HTTP 200 + errorStatus 500 + message，即 Java `GenshinApiException` 形态）。
fn business_message(err: anyhow::Error) -> String {
    for cause in err.chain() {
        if let Some(DomainError::Business(msg)) = cause.downcast_ref::<DomainError>() {
            return msg.clone();
        }
    }
    panic!("expected DomainError::Business, got: {err:#}");
}

/// 客户端可见 URL 的期望值：`{公开 base}/images/{key}` 过 `ICON_PROXY_BASE`
/// 改写——无论测试环境是否设置该变量，断言都与实现共享同一入口。
fn expected_public_url(key: &str) -> String {
    let base = std::env::var("MINIO_PUBLIC_BASE_URL").unwrap_or_else(|_| {
        std::env::var("MINIO_BASE_URL").unwrap_or_else(|_| "http://localhost:9000".into())
    });
    rewrite_image_url(&format!("{}/images/{}", base.trim_end_matches('/'), key))
}

/// 各测试用独立键前缀（同一测试二进制并行运行，互不覆盖），结束后清理对象。
fn test_key(prefix: &str) -> String {
    format!("2026-12-09/{prefix}/res-db-test.png")
}

#[tokio::test]
async fn res_upload_stores_image_at_client_file_path() {
    let Some((map, client)) = minio().await else {
        return;
    };
    let key = test_key("upload");
    let bytes = b"\x89PNG\r\n\x1a\n fake png body".to_vec();

    let resp = do_upload_image(&map, stub_auth(), png_payload(), Some(key.clone()))
        .await
        .expect("upload should succeed");
    assert!(!resp.error, "response flagged an error: {}", resp.message);
    let data = resp.data.as_ref().expect("upload response carries data");

    // Java 契约：filePath 回显对象键（去前导 /），fileUrl 为公开访问地址。
    assert_eq!(data.file_path, key, "filePath echoes the object key");
    assert_eq!(data.file_url, expected_public_url(&key));

    // Round-trip: the object must exist in MinIO with the original bytes.
    let get_resp = client
        .get_object("images", key.as_str())
        .expect("build get-object request")
        .build()
        .send()
        .await
        .expect("object should be retrievable");
    assert_eq!(
        get_resp.object_size().expect("object size"),
        bytes.len() as u64,
        "stored object size must match the upload"
    );

    // Cleanup.
    client
        .delete_object("images", key.as_str())
        .expect("build delete-object request")
        .build()
        .send()
        .await
        .expect("cleanup delete should succeed");
}

/// Java `getResource` 命中：前端 `getOrUploadImage` 第一跳拿复用地址。
#[tokio::test]
async fn res_get_hit_returns_reuse_url() {
    let Some((map, client)) = minio().await else {
        return;
    };
    let key = test_key("get-hit");
    do_upload_image(&map, stub_auth(), png_payload(), Some(key.clone()))
        .await
        .expect("seed upload should succeed");

    let resp = do_get(&map, Some(key.clone()))
        .await
        .expect("get should succeed");
    assert!(!resp.error, "response flagged an error: {}", resp.message);
    let data = resp.data.as_ref().expect("get response carries data");
    assert_eq!(data.file_path, key);
    assert_eq!(data.file_url, expected_public_url(&key));

    client
        .delete_object("images", key.as_str())
        .expect("build delete-object request")
        .build()
        .send()
        .await
        .expect("cleanup delete should succeed");
}

/// Java `getResource` 未命中（含对象不存在）：空串 VO，不是错误。
#[tokio::test]
async fn res_get_miss_returns_empty_vo() {
    let Some((map, _client)) = minio().await else {
        return;
    };
    let key = test_key("get-miss");
    let resp = do_get(&map, Some(key)).await.expect("get should succeed");
    let data = resp.data.expect("get response carries data");
    assert_eq!(data.file_path, "", "miss keeps Java default empty filePath");
    assert_eq!(data.file_url, "", "miss keeps Java default empty fileUrl");
}

/// Java `uploadImage`：重复路径显式拒绝「当前文件已存在，请更换文件路径」。
#[tokio::test]
async fn res_upload_duplicate_path_reports_java_message() {
    let Some((map, client)) = minio().await else {
        return;
    };
    let key = test_key("duplicate");
    do_upload_image(&map, stub_auth(), png_payload(), Some(key.clone()))
        .await
        .expect("first upload should succeed");

    let err = do_upload_image(&map, stub_auth(), png_payload(), Some(key.clone()))
        .await
        .expect_err("duplicate upload must fail");
    assert_eq!(
        business_message(err),
        "当前文件已存在，请更换文件路径",
        "must carry the Java duplicate-path message"
    );

    client
        .delete_object("images", key.as_str())
        .expect("build delete-object request")
        .build()
        .send()
        .await
        .expect("cleanup delete should succeed");
}

/// Java「请上传有效图片文件」（file == null）。
#[tokio::test]
async fn res_upload_without_file_reports_java_message() {
    let Some((map, _client)) = minio().await else {
        return;
    };
    let err = do_upload_image(&map, stub_auth(), vec![], Some(test_key("nofile")))
        .await
        .expect_err("empty payload must fail");
    assert_eq!(business_message(err), "请上传有效图片文件");
}

/// Java「文件路径不能为空」（filePath 缺省 / 空白）。
#[tokio::test]
async fn res_upload_blank_file_path_reports_java_message() {
    let Some((map, _client)) = minio().await else {
        return;
    };
    for file_path in [None, Some("   ".to_string())] {
        let err = do_upload_image(&map, stub_auth(), png_payload(), file_path)
            .await
            .expect_err("blank file path must fail");
        assert_eq!(business_message(err), "文件路径不能为空");
    }
}

/// Rust 侧加固：`..` 穿越与非法字符被拒（Java 不清洗路径，刻意偏离）。
/// 前导 `/` 属规范化而非拒绝（见 `sanitize_object_key` 单测），不在此列。
#[tokio::test]
async fn res_upload_unsafe_file_path_is_rejected() {
    let Some((map, _client)) = minio().await else {
        return;
    };
    for file_path in ["a/../b.png", "a\\b.png", "a b.png"] {
        let err = do_upload_image(
            &map,
            stub_auth(),
            png_payload(),
            Some(file_path.to_string()),
        )
        .await
        .expect_err("unsafe path must fail");
        assert_eq!(
            business_message(err),
            "文件路径仅允许字母、数字与 . _ - / 组成的相对子路径",
            "path {file_path:?} must hit the sanitize gate"
        );
    }
}

/// Rust 侧加固：魔数与声明类型不符（伪 png 的 HTML/SVG）被拒。
#[tokio::test]
async fn res_upload_magic_mismatch_is_rejected() {
    let Some((map, _client)) = minio().await else {
        return;
    };
    let payload = vec![UploadedFile {
        field_name: "file".into(),
        original_file_name: "fake.png".into(),
        content_type: "image/png".into(),
        size: 6,
        md5: "unused".into(),
        bytes: b"<html>".to_vec(),
    }];
    let err = do_upload_image(&map, stub_auth(), payload, Some(test_key("magic")))
        .await
        .expect_err("magic mismatch must fail");
    assert!(
        business_message(err).starts_with("上传文件内容与声明的类型不符"),
        "must carry the content/type mismatch message"
    );
}
