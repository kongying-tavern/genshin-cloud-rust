//! BinaryMD5 archive export for icons.
//!
//! Mirrors Java `IconDocController` / `IconDaoImpl`: the whole icon set is
//! one GZIP-compressed JSON blob (each icon carrying its `typeIdList` from
//! `icon_type_link`), keyed by the MD5 of the compressed bytes.
//!
//! Cached at the result level, so warm requests perform no database scan.

use anyhow::Result;
use sea_orm::{ColumnTrait, QueryFilter, QueryOrder};
use serde::Serialize;

use _database::{
    DatabaseConnectionMap, models::icon::icon as icon_model,
    models::icon::icon_type_link as itl_model,
};
use _utils::{
    db_operations::SafeEntityTrait, errors::DomainError, jwt::AuthInfo,
    models::wrapper::CommonResponse,
};

use super::binary_doc::{
    BinaryMd5Vo, CachedPage, ResultEntry, get_or_compute, get_result_cached, serialize_compress_md5,
};

/// camelCase icon view for the BinaryMD5 blob (aligned with Java `IconVo` 11 fields).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IconDocVo {
    pub version: i64,
    pub id: i64,
    pub creator_id: Option<i64>,
    pub create_time: i64,
    pub updater_id: Option<i64>,
    pub update_time: Option<i64>,
    pub tag: String,
    pub type_id_list: Vec<i64>,
    pub url: String,
    pub url_variants: Option<serde_json::Value>,
    pub description: String,
}

/// `GET /icon_doc/all_bin_md5` — MD5 of the single all-icons blob.
pub async fn do_all_bin_md5(
    db: &DatabaseConnectionMap,
    _auth: AuthInfo,
    _payload: serde_json::Value,
) -> Result<CommonResponse<BinaryMd5Vo>> {
    let entry = icon_result(db).await?;
    Ok(CommonResponse::new(Ok(entry.vo)))
}

/// `GET /icon_doc/all_bin` — the all-icons blob (compressed bytes).
pub async fn do_all_bin(db: &DatabaseConnectionMap, _auth: AuthInfo) -> Result<Vec<u8>> {
    let entry = icon_result(db).await?;
    Ok(entry.bytes.to_vec())
}

/// Compute (and cache) the single icon blob.
async fn icon_result(db: &DatabaseConnectionMap) -> Result<ResultEntry> {
    let entries = get_result_cached(db, "icon:result".into(), async {
        let map_db = db;
        let db = &db.pg_conn;
        // 主键升序：无 ORDER BY 时行序取决于物理布局，同一份数据在不同进程 /
        // VACUUM 之后可能不同，blob 的 MD5 会无故漂移。
        let icons = icon_model::Entity::find_safety()
            .order_by_asc(icon_model::Column::Id)
            .all(db)
            .await?;
        let ids: Vec<i64> = icons.iter().map(|i| i.id).collect();

        // typeIdList per icon (Java: `IconTypeLink` by icon_id)；关联行按主键
        // （插入顺序）升序，typeIdList 的元素顺序才是确定的。
        let mut type_map: std::collections::BTreeMap<i64, Vec<i64>> =
            std::collections::BTreeMap::new();
        if !ids.is_empty() {
            for link in itl_model::Entity::find_safety()
                .filter(itl_model::Column::IconId.is_in(ids))
                .order_by_asc(itl_model::Column::Id)
                .all(db)
                .await?
            {
                type_map.entry(link.icon_id).or_default().push(link.type_id);
            }
        }

        let vos: Vec<IconDocVo> = icons
            .into_iter()
            .map(|i| IconDocVo {
                version: i.version,
                id: i.id,
                creator_id: i.creator_id,
                create_time: i.create_time.and_utc().timestamp_millis(),
                updater_id: i.updater_id,
                update_time: i.update_time.map(|dt| dt.and_utc().timestamp_millis()),
                tag: i.tag,
                type_id_list: type_map.remove(&i.id).unwrap_or_default(),
                // 与 icon 响应、tag_doc 档案同一规则：url 与 urlVariants 的
                // 每个字符串值过一遍 `ICON_PROXY_BASE` 代理改写（幂等——
                // 已是代理地址的原样保留）。注意改写发生在 blob 构建期，
                // 结果随档案缓存（moka/Redis 各 1h）：改 base 后旧 md5 最长
                // 滞留一个 TTL 或到下一次图标写路径失效为止。
                url: super::rewrite_image_url(&i.url),
                url_variants: super::rewrite_image_url_value(i.url_variants),
                description: i.description,
            })
            .collect();
        let (compressed, md5_hex) = serialize_compress_md5(&vos)?;
        let page = get_or_compute(map_db, "icon:all".to_string(), async {
            Ok(CachedPage {
                md5: md5_hex,
                time: chrono::Utc::now().timestamp_millis(),
                bytes: compressed.into(),
            })
        })
        .await?;
        Ok(vec![ResultEntry {
            key: "icon:all".to_string(),
            vo: BinaryMd5Vo {
                md5: page.md5,
                time: page.time,
            },
            bytes: page.bytes,
        }])
    })
    .await?;

    entries
        .into_iter()
        .next()
        .ok_or_else(|| DomainError::Business("empty icon result".into()).into())
}

#[cfg(test)]
mod tests {
    use super::IconDocVo;

    /// Java `IconVo` 11 字段契约：必须输出 `tag`（而非旧 `name`）及完整审计/变体/描述字段。
    #[test]
    fn icon_doc_vo_matches_java_icon_vo_schema() {
        let vo = IconDocVo {
            version: 1,
            id: 42,
            creator_id: Some(7),
            create_time: 1_700_000_000_000,
            updater_id: Some(8),
            update_time: Some(1_700_000_001_000),
            tag: "宝箱".to_string(),
            type_id_list: vec![1, 2],
            url: "https://example.com/chest.png".to_string(),
            url_variants: Some(serde_json::json!({"2x": "https://example.com/chest@2x.png"})),
            description: "普通宝箱".to_string(),
        };
        let val = serde_json::to_value(&vo).expect("serialize IconDocVo");
        let obj = val.as_object().expect("JSON object");
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "createTime",
                "creatorId",
                "description",
                "id",
                "tag",
                "typeIdList",
                "updateTime",
                "updaterId",
                "url",
                "urlVariants",
                "version",
            ]
        );
        assert!(obj.get("name").is_none());
        assert_eq!(obj["tag"], "宝箱");
    }
}
