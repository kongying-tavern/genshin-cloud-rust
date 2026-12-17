use anyhow::Result;

use axum::extract::{Json, State};
use axum::{extract::Multipart, http::StatusCode, response::IntoResponse};
use serde::Deserialize;

use crate::middlewares::ExtractPunctuate;
use _functions::functions::api::res::UploadedFile;

/// 允许上传的内容类型白名单。
///
/// 刻意偏离 Java：Java `ResourceService.uploadImage` 对 content type 无任何
/// 限制（任意文件都能落进对象存储并在其公开域名下直出）。Rust 只收位图
/// 四类——对象存储域名下直出 HTML / SVG 会成为存储型 XSS。白名单覆盖管理
/// 前端实际会产生的类型（点位截图与图标画布导出均为 png）。
const ALLOWED_IMAGE_TYPES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];
/// 单个上传字段的大小上限（16 MiB，与全局 DefaultBodyLimit 一致；Java 侧
/// minio `stream(is, -1, 10485760)` 等效约 10 MiB 上限，刻意放宽并登记）。
const MAX_FIELD_BYTES: usize = 16 * 1024 * 1024;

/// Java `@ModelAttribute ResourceUploadVo` 绑定的是请求参数：multipart 表单
/// 字段之外，`?filePath=` 同样生效。两个通道都带值时 Rust 取表单字段
/// （见 [`resolve_file_path`]）。
#[derive(Debug, Deserialize)]
pub struct UploadImageQuery {
    #[serde(rename = "filePath")]
    pub file_path: Option<String>,
}

/// filePath 的取值：Java `@ModelAttribute` 把 multipart 表单字段与 query
/// 参数都绑进模型，任一通道有值即生效；两者都缺省时为 null → 业务校验报
/// 「文件路径不能为空」。两通道同时有值时取表单字段——Java 在该情形下的
/// 绑定结果不构成可依赖的契约，前端也只走一个通道。表单字段空白时回落
/// query 参数。
fn resolve_file_path(form: Option<&str>, query: Option<&str>) -> Option<String> {
    if let Some(v) = form.map(str::trim).filter(|v| !v.is_empty()) {
        return Some(v.to_string());
    }
    query
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(|v| v.to_string())
}

/// 上传图片
///
/// Java 基线：`ResourceController.uploadImage`（`@RequestParam("file")` +
/// `@ModelAttribute ResourceUploadVo`）。只有字段名为 `file` 的 part 被
/// 当作文件（多余文件字段与 Java 一致地不参与绑定），`filePath` 取表单
/// 字段或 query 参数。
#[tracing::instrument(skip(db, auth))]
pub async fn upload_image(
    State(db): State<crate::routes::SharedDb>,
    ExtractPunctuate(auth): ExtractPunctuate,
    axum::extract::Query(query): axum::extract::Query<UploadImageQuery>,
    mut multipart: Multipart,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    // 收集文件字节与元数据，交给 functions 层落盘 MinIO。
    // 注意：这里不写临时文件——无主临时文件会泄漏磁盘，且字节最终
    // 需要原样上传。
    let mut files: Vec<UploadedFile> = Vec::new();
    let mut file_path: Option<String> = None;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| crate::routes::route_error(format!("multipart read error: {e}")))?
    {
        let name = field.name().map(|s| s.to_string()).unwrap_or_default();
        let file_name = field.file_name().map(|s| s.to_string()).unwrap_or_default();
        let content_type = field
            .content_type()
            .map(|ct| ct.to_string())
            .unwrap_or_default();

        // 无文件名的字段视为文本字段（如 filePath），直接读取并跳过白名单校验。
        if file_name.is_empty() {
            let text = field.text().await.map_err(|e| {
                crate::routes::route_error(format!("multipart read text error: {e}"))
            })?;
            if name == "filePath" && file_path.is_none() {
                file_path = Some(text);
            }
            continue;
        }

        // Java `@RequestParam("file")`：文件 part 只认字段名 file，其余
        // 文件字段不参与绑定（与 Java 一致地忽略）。
        if name != "file" {
            continue;
        }

        // 文件字段：内容类型白名单（防任意文件上传）+ 大小上限。
        if !ALLOWED_IMAGE_TYPES.contains(&content_type.as_str()) {
            return Err(crate::routes::route_error(format!(
                "不支持的文件类型：{content_type}（仅允许 png / jpeg / gif / webp）"
            )));
        }

        let data = field
            .bytes()
            .await
            .map_err(|e| crate::routes::route_error(format!("multipart read bytes error: {e}")))?;
        // 单字段大小上限（防内存/对象存储耗尽）。
        if data.len() > MAX_FIELD_BYTES {
            return Err(crate::routes::route_error(
                "文件过大，上传失败（单文件上限 16 MiB）".to_string(),
            ));
        }

        let size = data.len();
        let digest = md5::compute(&data);
        let md5_hex = format!("{:x}", digest);

        files.push(UploadedFile {
            field_name: name,
            original_file_name: file_name,
            content_type,
            size,
            md5: md5_hex,
            bytes: data.to_vec(),
        });
    }

    // 交给 functions 层（MinIO 未配置时按 Java 文案报业务错误）。
    match _functions::functions::api::res::do_upload_image(
        db.as_ref(),
        auth,
        files,
        resolve_file_path(file_path.as_deref(), query.file_path.as_deref()),
    )
    .await
    {
        Ok(v) => Ok((StatusCode::OK, Json(v))),
        Err(e) => Err(crate::routes::internal_error(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::resolve_file_path;

    /// 表单字段优先；query 参数仅作回退（Java `@ModelAttribute` 两个通道都绑定）。
    #[test]
    fn file_path_form_field_wins_over_query() {
        assert_eq!(
            resolve_file_path(Some("2025-09-09/a.png"), Some("2025-09-09/b.png")).as_deref(),
            Some("2025-09-09/a.png")
        );
        assert_eq!(
            resolve_file_path(None, Some("2025-09-09/b.png")).as_deref(),
            Some("2025-09-09/b.png")
        );
    }

    /// 空白表单字段不吞掉 query 回退；两通道都空白 → None（由 functions 层
    /// 报 Java 文案「文件路径不能为空」）。
    #[test]
    fn file_path_blank_form_falls_back_to_query() {
        assert_eq!(
            resolve_file_path(Some("  "), Some("2025-09-09/b.png")).as_deref(),
            Some("2025-09-09/b.png")
        );
        assert_eq!(resolve_file_path(Some(" "), Some("  ")), None);
        assert_eq!(resolve_file_path(None, None), None);
    }
}
