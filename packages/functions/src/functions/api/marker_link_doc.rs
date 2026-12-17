//! BinaryMD5 archive export for marker linkages.
//!
//! Mirrors Java `MarkerLinkageDaoImpl.listAllMarkerLinkage` /
//! `graphAllMarkerLinkage`. Single-blob shape (no per-flag paging): the entire
//! dataset is one GZIP-compressed JSON blob. Two views, both byte-compatible
//! with the Java wire contract:
//! - `list`: `{groupId: [MarkerLinkageVo]}`（已 reverse + 路径坐标回填）
//! - `graph`: `{groupId: GraphVo{relations, relRefs, pathRefs}}`
//!
//! Both are cached at the result level, so warm requests perform no database
//! scan.

use anyhow::Result;
use sea_orm::QueryOrder;

use _database::{DatabaseConnectionMap, models::marker::marker_linkage as ml_model};
use _utils::{
    db_operations::SafeEntityTrait, errors::DomainError, jwt::AuthInfo,
    models::wrapper::CommonResponse,
};

use super::binary_doc::{
    BinaryMd5Vo, CachedPage, ResultEntry, get_or_compute, get_result_cached, serialize_compress_md5,
};
use super::marker_link::build_linkage_graph;
use _utils::models::marker_link::MarkerLinkVO;

/// `GET /marker_link_doc/all_list_bin_md5` — MD5 of the flat linkage list blob.
pub async fn do_all_list_bin_md5(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    _payload: serde_json::Value,
) -> Result<CommonResponse<BinaryMd5Vo>> {
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);
    let entry = linkage_result(db, "link:list-result", false, &allowed).await?;
    Ok(CommonResponse::new(Ok(entry.vo)))
}

/// `GET /marker_link_doc/all_list_bin` — the flat linkage list blob (compressed bytes).
pub async fn do_all_list_bin(db: &DatabaseConnectionMap, auth: AuthInfo) -> Result<Vec<u8>> {
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);
    let entry = linkage_result(db, "link:list-result", false, &allowed).await?;
    Ok(entry.bytes.to_vec())
}

/// `GET /marker_link_doc/all_graph_bin_md5` — MD5 of the graph blob.
pub async fn do_all_graph_bin_md5(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    _payload: serde_json::Value,
) -> Result<CommonResponse<BinaryMd5Vo>> {
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);
    let entry = linkage_result(db, "link:graph-result", true, &allowed).await?;
    Ok(CommonResponse::new(Ok(entry.vo)))
}

/// `GET /marker_link_doc/all_graph_bin` — the graph blob (compressed bytes).
pub async fn do_all_graph_bin(db: &DatabaseConnectionMap, auth: AuthInfo) -> Result<Vec<u8>> {
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);
    let entry = linkage_result(db, "link:graph-result", true, &allowed).await?;
    Ok(entry.bytes.to_vec())
}

/// Compute (and cache) one linkage blob view, keyed by the caller's visible
/// hidden-flag set (same pattern as marker_doc/item_doc).
async fn linkage_result(
    db: &DatabaseConnectionMap,
    base_key: &'static str,
    graph: bool,
    allowed: &[i32],
) -> Result<ResultEntry> {
    let mut flags = allowed.to_vec();
    flags.sort_unstable();
    flags.dedup();
    let suffix = flags
        .iter()
        .map(|f| f.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let key = format!("{base_key}:{suffix}");
    let entries = get_result_cached(db, key.clone(), async {
        let map_db = db;
        let db = &db.pg_conn;
        // 主键升序：无 ORDER BY 时行序取决于物理布局，同一份数据在不同进程 /
        // VACUUM 之后可能不同，blob 的 MD5 会无故漂移。
        let linkages = ml_model::Entity::find_safety()
            .order_by_asc(ml_model::Column::Id)
            .all(db)
            .await?;
        // 读侧变换（Java getAllMarkerLinkage）：可见性过滤 + reverse + 坐标回填。
        // blob 内字段为 camelCase `MarkerLinkageVo` 命名（Java wire contract），
        // 前端解压后直接按 Record<string, MarkerLinkageVo[]> / GraphVo 消费。
        let vos: Vec<MarkerLinkVO> = linkages
            .into_iter()
            .map(super::marker_link::model_to_vo)
            .collect();
        let vos = super::marker_link::finish_vos(db, vos, allowed).await?;
        let data: serde_json::Value = if graph {
            serde_json::to_value(build_linkage_graph(&vos))?
        } else {
            // BTreeMap → 键序确定，保证数据未变时序列化结果（MD5）稳定
            let mut map: std::collections::BTreeMap<String, Vec<MarkerLinkVO>> =
                std::collections::BTreeMap::new();
            for vo in vos {
                let group_id = vo.group_id.clone().unwrap_or_default();
                map.entry(group_id).or_default().push(vo);
            }
            serde_json::to_value(&map)?
        };
        let (compressed, md5_hex) = serialize_compress_md5(&data)?;
        let page = get_or_compute(map_db, key.clone(), async {
            Ok(CachedPage {
                md5: md5_hex,
                time: chrono::Utc::now().timestamp_millis(),
                bytes: compressed.into(),
            })
        })
        .await?;
        Ok(vec![ResultEntry {
            key: key.clone(),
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
        .ok_or_else(|| DomainError::Business("empty linkage result".into()).into())
}
