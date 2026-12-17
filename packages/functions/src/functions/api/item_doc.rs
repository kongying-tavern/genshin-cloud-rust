//! BinaryMD5 archive export for items.
//!
//! Mirrors Java `ItemDocController` / `ItemDaoImpl.refreshItemBinaryList`.
//! Items are grouped by `hidden_flag`, each group becomes one page (index 0),
//! serialized to JSON, GZIP-compressed, and keyed by the MD5 of the compressed
//! bytes.
//!
//! A result-level cache avoids re-scanning the whole table on every request:
//! a warm `get_result_cached("item:result", ...)` performs zero DB queries.

use anyhow::Result;
use std::collections::BTreeMap;

use _database::{DatabaseConnectionMap, models::item::item as item_model};
use _utils::{
    db_operations::SafeEntityTrait, errors::DomainError, jwt::AuthInfo,
    models::wrapper::CommonResponse,
};
use sea_orm::QuerySelect;

use super::binary_doc::{
    BinaryMd5Vo, CachedPage, ResultEntry, get_or_compute, get_result_cached, serialize_compress_md5,
};

use super::item::{item_to_vo, type_id_map};

/// `GET /item_doc/list_page_bin_md5`
///
/// Returns the MD5 list for all item pages. Each `hidden_flag` group is a
/// single page (index 0). Served from the result cache — no DB scan on a
/// warm hit.
pub async fn do_list_page_bin_md5(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    _payload: serde_json::Value,
) -> Result<CommonResponse<Vec<BinaryMd5Vo>>> {
    // 可见性（Java ItemDoc）：低等级用户拿不到高等级分组的 md5。
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);
    let entries = item_result(db).await?;
    Ok(CommonResponse::new(Ok(entries
        .iter()
        .filter(|e| allowed.contains(&entry_flag(&e.key)))
        .map(|e| e.vo.clone())
        .collect())))
}

/// `GET /item_doc/list_page_bin/{md5}`
///
/// Returns the GZIP-compressed JSON bytes for the page whose MD5 matches.
/// Served from the result cache — no DB scan on a warm hit.
pub async fn do_list_page_bin(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    md5: String,
) -> Result<Vec<u8>> {
    // 与 md5 清单同口径的角色过滤：知道 md5 也不能取到越权分组。
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);
    let entries = item_result(db).await?;
    entries
        .iter()
        .find(|e| e.vo.md5 == md5 && allowed.contains(&entry_flag(&e.key)))
        .map(|e| e.bytes.to_vec())
        .ok_or_else(|| DomainError::Business("分页数据未生成或超出获取范围".into()).into())
}

/// Cache key 形如 `item:{flag}` —— 解析其中的 flag。
fn entry_flag(key: &str) -> i32 {
    key.split(':')
        .nth(1)
        .and_then(|f| f.parse().ok())
        .unwrap_or(-1)
}

/// Compute (and cache) the full item page set.
async fn item_result(db: &DatabaseConnectionMap) -> Result<Vec<ResultEntry>> {
    get_result_cached(db, "item:result".into(), async {
        let map_db = db;
        let db = &db.pg_conn;
        // Query all non-deleted items (once per TTL window)
        let items = item_model::Entity::find_safety().all(db).await?;
        let type_map = type_id_map(db).await?;
        let count_map = marker_count_split(db).await?;
        let area_flags = area_flag_maps(db).await?;

        // 分组键 = area 覆盖后的生效 flag（Java `getItemVoGroups` 里
        // `itemOverrideFlagMap` 的值），不是 `item.hidden_flag` 本身。
        let mut groups: BTreeMap<i32, Vec<&item_model::Model>> = BTreeMap::new();
        for item in &items {
            let effective = area_flags.effective_flag(item.hidden_flag as i32, item.area_id);
            groups.entry(effective).or_default().push(item);
        }

        // 与 Java 相同的组内排序：sortIndex DESC → areaId ASC → id ASC。
        // `items` 来自无 ORDER BY 的全表扫描，不显式排序会让档案字节随
        // 物理顺序漂移，md5 无法跨副本稳定、更无法与 Java 交叉校验。
        for group in groups.values_mut() {
            group.sort_by(|a, b| {
                b.sort_index
                    .cmp(&a.sort_index)
                    .then(a.area_id.cmp(&b.area_id))
                    .then(a.id.cmp(&b.id))
            });
        }

        // Each group → one page → cached (serialize + compress + MD5).
        // The blob is serialized through the camelCase `ItemVO` (the wire
        // contract of the item_doc pages is the Java `ItemVo` naming —
        // snake_case models would break the frontend parser).
        let mut entries = Vec::with_capacity(groups.len());
        for (flag, group_items) in &groups {
            let key = format!("item:{flag}");
            let page = get_or_compute(map_db, key.clone(), async {
                let vos: Vec<_> = group_items
                    .iter()
                    .map(|m| {
                        // Java `ItemDaoImpl.getItemVoGroups:412-437`:
                        // 1. countSplit 先把「可被本组 flag 覆盖」的子项归并到 flag，再按 flag 升序；
                        // 2. count 只累加「可被本组 flag 覆盖」的子项（对 NORMAL 组即只计 NORMAL 桶）；
                        // 3. typeIdList 按 typeId 升序。
                        let mut vo = item_to_vo(m, &type_map, &count_map.flat);
                        vo.type_id_list.sort_unstable();
                        let split = count_map.normalized_split(*flag, m.id);
                        vo.count = Some(ItemCountSplit::count_from_normalized(*flag, &split));
                        vo.count_split = split.into_iter().collect();
                        vo
                    })
                    .collect();
                let (compressed, md5_hex) = serialize_compress_md5(&vos)?;
                Ok(CachedPage {
                    md5: md5_hex,
                    time: chrono::Utc::now().timestamp_millis(),
                    bytes: compressed.into(),
                })
            })
            .await?;
            entries.push(ResultEntry {
                key,
                vo: BinaryMd5Vo {
                    md5: page.md5,
                    time: page.time,
                },
                bytes: page.bytes,
            });
        }
        Ok(entries)
    })
    .await
}

/// 地区 flag 映射，供 item / marker 的 hidden_flag 覆盖使用。
///
/// 严格对齐 Java `getItemVoGroups` / `getMarkerVoGroups` 的两张表：
/// - **最终地区表**只收 `is_final = true` 的地区（Java `areaFinalFlagMap`）；
/// - **非最终地区表**只收 `is_final = false` 的地区（Java
///   `areaNonFinalFlagMap`），用于「一级（父）地区」那一级覆盖。
///
/// 注意 Java 的两级覆盖并不是「父地区」而是「is_final 与否」：一级地区在
/// 该 schema 里正是 `is_final = false` 的那些。用 `parent_id` 反查会把
/// 「父地区恰好是最终地区」这种数据算进来，与 Java 不一致。
pub(crate) struct AreaFlagMaps {
    /// area_id → 该地区自身 flag（只看 `is_final = true` 的地区）
    final_flag: std::collections::HashMap<i64, i32>,
    /// area_id → 该地区自身 flag（只看 `is_final = false` 的地区）
    non_final_flag: std::collections::HashMap<i64, i32>,
    /// area_id → 父地区 id（Java `areaParentMap`，全量未删地区）
    parent_of: std::collections::HashMap<i64, i64>,
}

impl AreaFlagMaps {
    /// 测试用构造器。
    #[cfg(test)]
    pub(crate) fn for_test(
        final_flag: std::collections::HashMap<i64, i32>,
        non_final_flag: std::collections::HashMap<i64, i32>,
        parent_of: std::collections::HashMap<i64, i64>,
    ) -> Self {
        Self {
            final_flag,
            non_final_flag,
            parent_of,
        }
    }

    /// 按 Java 的两步覆盖规则得出实体生效 flag：
    /// 1. 实体的 `area_id` 若是一个**最终地区**，其 flag 可覆盖；
    /// 2. 该最终地区的父地区若是一个**非最终地区**，其 flag 再覆盖一次。
    ///
    /// 与 `getItemVoGroups` 的两段
    /// `areaFinalFlagMap` / `areaNonFinalFlagMap` 判断一一对应。
    pub(crate) fn effective_flag(&self, entity_flag: i32, area_id: i64) -> i32 {
        let mut flag = entity_flag;
        if let Some(area_flag) = self.final_flag.get(&area_id).copied()
            && _utils::types::hidden_flag_can_override(area_flag, flag)
        {
            flag = area_flag;
        }
        if let Some(parent_id) = self.parent_of.get(&area_id).copied()
            && let Some(area_flag) = self.non_final_flag.get(&parent_id).copied()
            && _utils::types::hidden_flag_can_override(area_flag, flag)
        {
            flag = area_flag;
        }
        flag
    }
}

pub(crate) async fn area_flag_maps<C: sea_orm::ConnectionTrait>(db: &C) -> Result<AreaFlagMaps> {
    use _database::models::area::area as area_model;
    let rows: Vec<(i64, i64, i32, bool)> = area_model::Entity::find_safety()
        .select_only()
        .column(area_model::Column::Id)
        .column(area_model::Column::ParentId)
        .column(area_model::Column::HiddenFlag)
        .column(area_model::Column::IsFinal)
        .into_tuple::<(i64, i64, i32, bool)>()
        .all(db)
        .await?;
    let mut final_flag = std::collections::HashMap::new();
    let mut non_final_flag = std::collections::HashMap::new();
    let mut parent_of = std::collections::HashMap::new();
    for (id, parent_id, flag, is_final) in &rows {
        if *is_final {
            final_flag.insert(*id, *flag);
        } else {
            non_final_flag.insert(*id, *flag);
        }
        parent_of.insert(*id, *parent_id);
    }
    Ok(AreaFlagMaps {
        final_flag,
        non_final_flag,
        parent_of,
    })
}

/// `item_id → (marker_flag → count 之和)`。Java
/// `generateItemMarkerInfo` 先按「关联所在点位的 hidden_flag」把数量分组，
/// 再在 `getItemVoGroups` 里做覆盖归并。这里保留原始分组，归并在序列化
/// 时按当前组的 flag 现算。
pub(crate) struct ItemCountSplit {
    /// item_id → 全部关联的 count 总和（`count_split` 归一后的兜底）
    pub flat: std::collections::HashMap<i64, i64>,
    /// item_id → {marker_flag → count 之和}
    split: std::collections::HashMap<i64, std::collections::BTreeMap<i32, i64>>,
}

impl ItemCountSplit {
    /// 与 Java 一致：把「可被 `group_flag` 覆盖」的子项合并到 `group_flag`，
    /// 其余子项原样保留，最后按 flag 升序输出。
    pub(crate) fn normalized_split(&self, group_flag: i32, item_id: i64) -> Vec<(i64, i64)> {
        let Some(raw) = self.split.get(&item_id) else {
            return Vec::new();
        };
        let mut merged: std::collections::BTreeMap<i32, i64> = std::collections::BTreeMap::new();
        for (flag, count) in raw {
            let key = if _utils::types::hidden_flag_can_override(group_flag, *flag) {
                group_flag
            } else {
                *flag
            };
            *merged.entry(key).or_default() += *count;
        }
        merged.into_iter().map(|(k, v)| (k as i64, v)).collect()
    }

    /// Java `ItemDaoImpl.getItemVoGroups:424-429`：`count` 只累加 `normalized_split`
    /// 中可被 `group_flag` 覆盖的桶（例如 NORMAL 组只计 flag=0，不含 INVISIBLE/EASTER_EGG）。
    pub(crate) fn count_from_normalized(group_flag: i32, split: &[(i64, i64)]) -> i64 {
        split
            .iter()
            .filter(|(k, _)| _utils::types::hidden_flag_can_override(group_flag, *k as i32))
            .map(|(_, v)| *v)
            .sum()
    }
}

pub(crate) async fn marker_count_split(db: &sea_orm::DatabaseConnection) -> Result<ItemCountSplit> {
    use _database::models::marker::{marker as marker_model, marker_item_link as mil_model};
    // 关联行（未删）与点位 flag（未删）分两次读取再在内存里 join。
    // 拆成两次查询是为了避免 sea-orm 里对 join 后另一张表的列写限定条件
    // （`Expr::col((Entity, Column))` 不能直接作为 `QueryFilter`）。
    // 点位表只有 id / hidden_flag 两列参与，全表扫的代价远小于档案重建。
    let marker_flags: std::collections::HashMap<i64, i32> = marker_model::Entity::find_safety()
        .select_only()
        .column(marker_model::Column::Id)
        .column(marker_model::Column::HiddenFlag)
        .into_tuple::<(i64, i32)>()
        .all(db)
        .await?
        .into_iter()
        .collect();
    let links: Vec<(i64, i64, i32)> = mil_model::Entity::find_safety()
        .select_only()
        .column(mil_model::Column::ItemId)
        .column(mil_model::Column::MarkerId)
        .column(mil_model::Column::Count)
        .into_tuple::<(i64, i64, i32)>()
        .all(db)
        .await?;

    let mut split: std::collections::HashMap<i64, std::collections::BTreeMap<i32, i64>> =
        std::collections::HashMap::new();
    let mut flat: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
    for (item_id, marker_id, count) in links {
        // 点位已软删 → 不计入（Java `markerList` 只查 del_flag=false）
        let Some(flag) = marker_flags.get(&marker_id).copied() else {
            continue;
        };
        *split.entry(item_id).or_default().entry(flag).or_default() += count as i64;
        *flat.entry(item_id).or_default() += count as i64;
    }
    Ok(ItemCountSplit { flat, split })
}

#[cfg(test)]
mod tests {
    use super::{AreaFlagMaps, ItemCountSplit, serialize_compress_md5};

    fn area_maps(rows: &[(i64, i64, i32, bool)]) -> AreaFlagMaps {
        // rows: (id, parent_id, hidden_flag, is_final)
        let mut final_flag = std::collections::HashMap::new();
        let mut non_final_flag = std::collections::HashMap::new();
        let mut parent_of = std::collections::HashMap::new();
        for (id, parent, flag, is_final) in rows {
            if *is_final {
                final_flag.insert(*id, *flag);
            } else {
                non_final_flag.insert(*id, *flag);
            }
            parent_of.insert(*id, *parent);
        }
        AreaFlagMaps::for_test(final_flag, non_final_flag, parent_of)
    }

    /// 物品分组键必须是 area 覆盖后的 flag，否则 1/2 类物品无法并入 0/3 组
    /// （实测 Java item_doc 2 页、Rust 4 页的直接原因）。
    #[test]
    fn item_grouping_uses_area_override() {
        // (id, parent_id, flag, is_final)
        // area 100 是最终地区 flag=1，父 200 是非最终地区 flag=0
        let maps = area_maps(&[(100, 200, 1, true), (200, -1, 0, false)]);
        // 物品 flag=0 被最终地区 flag=1 覆盖（掩码 1|2|4 含 0）→ 1
        assert_eq!(maps.effective_flag(0, 100), 1);
        // 物品 flag=2 也被 area 1 覆盖 → 1
        assert_eq!(maps.effective_flag(2, 100), 1);
        // 物品 flag=3 不被 area 1 覆盖（掩码不含 3）→ 保持 3
        assert_eq!(maps.effective_flag(3, 100), 3);

        // 最终地区 flag=3、父地区 flag=2：物品 0 → 3 → 2（两步都命中）
        let maps = area_maps(&[(100, 200, 3, true), (200, -1, 2, false)]);
        assert_eq!(maps.effective_flag(0, 100), 2);

        // 关键反例：物品 flag=2、所属 area flag=0 且该 area 是最终地区。
        // NORMAL 的掩码只有 {0}，覆盖不了 2 → 必须保持 2，不能并进 0 组。
        let maps = area_maps(&[(100, 200, 0, true), (200, -1, 0, false)]);
        assert_eq!(maps.effective_flag(2, 100), 2);
    }

    /// 父地区只在它是非最终地区时才参与第二级覆盖（Java
    /// `areaNonFinalFlagMap`）。若父地区本身是最终地区，则不应被当作一级地区。
    #[test]
    fn parent_step_only_uses_non_final_areas() {
        // 父 200 是最终地区（is_final=true）→ 不进 non_final 表 → 不参与第二级
        let maps = area_maps(&[(100, 200, 3, true), (200, -1, 2, true)]);
        assert_eq!(maps.effective_flag(0, 100), 3);

        // 父 200 是非最终地区 → 参与第二级，2 可覆盖 3 → 2
        let maps = area_maps(&[(100, 200, 3, true), (200, -1, 2, false)]);
        assert_eq!(maps.effective_flag(0, 100), 2);
    }

    /// countSplit 归并：可被组 flag 覆盖的子项并入组 flag，其余保留，
    /// 输出按 flag 升序；count 只累加可被组 flag 覆盖的桶（Java :424-429）。
    #[test]
    fn count_split_merges_overridable_buckets() {
        let mut split = std::collections::HashMap::new();
        let mut buckets = std::collections::BTreeMap::new();
        buckets.insert(0i32, 5i64);
        buckets.insert(1i32, 2i64);
        buckets.insert(3i32, 7i64);
        split.insert(42i64, buckets);
        let counts = ItemCountSplit {
            flat: std::collections::HashMap::new(),
            split,
        };
        // 组 flag=2（BETA，掩码 1|2|4|8 → 可覆盖 {0,1,2,3}）：全部并入 2
        assert_eq!(counts.normalized_split(2, 42), vec![(2, 14)]);
        // 组 flag=1（INVISIBLE，掩码 {0,1,2}）：0/1 并入 1，3 保留
        assert_eq!(counts.normalized_split(1, 42), vec![(1, 7), (3, 7)]);
        // 组 flag=3（EASTER_EGG，掩码 {0,3}）：0 与 3 并入 3，1 保留
        assert_eq!(counts.normalized_split(3, 42), vec![(1, 2), (3, 12)]);
        // 组 flag=0（NORMAL，掩码 {0}）：只有 0 是本体，1/3 保留
        let normal_split = counts.normalized_split(0, 42);
        assert_eq!(normal_split, vec![(0, 5), (1, 2), (3, 7)]);
        // Java ItemDaoImpl.getItemVoGroups:424-429：count 只累加可被组 flag 覆盖的桶
        assert_eq!(ItemCountSplit::count_from_normalized(0, &normal_split), 5);
        assert_eq!(
            ItemCountSplit::count_from_normalized(1, &counts.normalized_split(1, 42)),
            7
        );
        assert_eq!(
            ItemCountSplit::count_from_normalized(3, &counts.normalized_split(3, 42)),
            12
        );
        assert_eq!(
            ItemCountSplit::count_from_normalized(2, &counts.normalized_split(2, 42)),
            14
        );
        // 无关联 → 空
        assert!(counts.normalized_split(0, 999).is_empty());
    }

    /// 档案序列化必须按 key 字母序（fastjson2 默认），否则结构体声明顺序
    /// 会静默改变每一页的 md5。
    #[test]
    fn archive_json_keys_are_alphabetical() {
        #[derive(serde::Serialize)]
        struct Z {
            zeta: u8,
            alpha: u8,
            mid: u8,
        }
        let (compressed, md5) = serialize_compress_md5(&vec![Z {
            zeta: 3,
            alpha: 1,
            mid: 2,
        }])
        .expect("serialize");
        use std::io::Read;
        let mut raw = String::new();
        flate2::read::GzDecoder::new(&compressed[..])
            .read_to_string(&mut raw)
            .expect("gunzip");
        assert_eq!(raw, r#"[{"alpha":1,"mid":2,"zeta":3}]"#);
        assert_eq!(md5.len(), 32);
        // 同样输入两次得到同样字节（缓存键必须可复现）
        let (c2, m2) = serialize_compress_md5(&vec![Z {
            zeta: 3,
            alpha: 1,
            mid: 2,
        }])
        .expect("serialize");
        assert_eq!(compressed, c2);
        assert_eq!(md5, m2);
    }
}
