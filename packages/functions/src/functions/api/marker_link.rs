use anyhow::Result;

use sea_orm::{
    ActiveValue::{NotSet, Set},
    QueryFilter, QuerySelect, TransactionTrait,
    prelude::*,
};

use _database::{
    DatabaseConnectionMap,
    models::marker::{marker as marker_model, marker_linkage as linkage_model},
};
use _utils::types::MarkerLinkageLinkAction;
use _utils::{
    db_operations::SafeEntityTrait,
    errors::DomainError,
    jwt::AuthInfo,
    models::{
        marker_link::{
            MarkerLinkDeleteRequest, MarkerLinkGraphRequest, MarkerLinkListRequest, MarkerLinkVO,
            MarkerLinkage, MarkerLinkagePathEdge,
        },
        wrapper::CommonResponse,
    },
};

use std::collections::{BTreeMap, HashMap, HashSet};

/// Java `MarkerLinkageVo` wire 值（`LinkActionEnum`）。
fn action_str(action: MarkerLinkageLinkAction) -> String {
    serde_json::to_value(action)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "TRIGGER".into())
}

/// Java `MarkerLinkageDataHelper.reverseLinkageIds`：写入侧按 from<to 规范化
/// （`link_reverse=true` 记录「存储方向与逻辑方向相反」），读取侧据此交换回
/// from/to 并复位标记 —— 前端拿到的永远是逻辑方向。
pub(super) fn reverse_linkage_vos(vos: &mut [MarkerLinkVO]) {
    for vo in vos.iter_mut() {
        if vo.link_reverse.unwrap_or(false) {
            std::mem::swap(&mut vo.from_id, &mut vo.to_id);
            vo.link_reverse = Some(false);
        }
    }
}

/// Java `MarkerLinkageDataHelper.getPathMarkerIdsFromList`：收集路径边引用的
/// 全部点位 ID（id1/id2 > 0，去重）。
pub(super) fn path_marker_ids(vos: &[MarkerLinkVO]) -> Vec<i64> {
    let mut set: HashSet<i64> = HashSet::new();
    for vo in vos {
        for edge in vo.path.iter().flatten().flatten() {
            if edge.id1.unwrap_or(0) > 0 {
                set.insert(edge.id1.unwrap());
            }
            if edge.id2.unwrap_or(0) > 0 {
                set.insert(edge.id2.unwrap());
            }
        }
    }
    set.into_iter().collect()
}

/// Java `MarkerLinkageHelperService.getPathCoords`：解析 marker.position
///（"{x},{y}"）为坐标表。
pub(super) async fn path_marker_coords(
    db: &sea_orm::DatabaseConnection,
    ids: &[i64],
    allowed: &[i32],
    visible: &HashSet<i64>,
) -> Result<HashMap<i64, (f64, f64)>> {
    let mut coords: HashMap<i64, (f64, f64)> = HashMap::new();
    if ids.is_empty() {
        return Ok(coords);
    }
    // 只回填**生效可见**点位（round-9 P1-03）：原始 flag 之外还要过
    // item/area 覆盖后的生效 flag，否则隐藏/测试服的坐标会随连线图泄漏。
    for chunk in ids.chunks(1000) {
        let chunk: Vec<i64> = chunk
            .iter()
            .copied()
            .filter(|id| visible.contains(id))
            .collect();
        if chunk.is_empty() {
            continue;
        }
        for (id, position) in marker_model::Entity::find_safety()
            .filter(marker_model::Column::Id.is_in(chunk))
            .filter(marker_model::Column::HiddenFlag.is_in(allowed.to_vec()))
            .select_only()
            .column(marker_model::Column::Id)
            .column(marker_model::Column::Position)
            .into_tuple::<(i64, String)>()
            .all(db)
            .await?
        {
            let Some((x, y)) = position.split_once(',') else {
                continue;
            };
            let (Ok(x), Ok(y)) = (x.trim().parse::<f64>(), y.trim().parse::<f64>()) else {
                continue;
            };
            coords.insert(id, (x, y));
        }
    }
    Ok(coords)
}

/// 写路径可见性对称（#134 同款，补 marker_link 域；round-12 F12-01 对齐读侧）：
/// 只考虑**未软删**的点位（软删行当作不存在——旧实现用 `Entity::find()` 连软删
/// 行都算，软删的 Beta 点位会让涉及它的连线操作被拒），且要求它落在
/// `effectively_visible_marker_ids` 里（原始 flag ∈ allowed **且**存在未删
/// 可见物品关联，与读侧 `finish_vos` / JSON 端点 / marker_doc 同一口径）。
/// 任何一个「存在但不可见」的 marker 都拒绝整个操作。不存在的 id 跳过。
async fn assert_markers_visible(
    db: &sea_orm::DatabaseConnection,
    auth: &AuthInfo,
    ids: &HashSet<i64>,
) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);
    let id_vec: Vec<i64> = ids.iter().copied().collect();
    let mut live_ids: HashSet<i64> = HashSet::new();
    for chunk in id_vec.chunks(1000) {
        let found: Vec<(i64,)> = marker_model::Entity::find_safety()
            .filter(marker_model::Column::Id.is_in(chunk))
            .select_only()
            .column(marker_model::Column::Id)
            .into_tuple()
            .all(db)
            .await?;
        live_ids.extend(found.into_iter().map(|(id,)| id));
    }
    if live_ids.is_empty() {
        return Ok(());
    }
    let visible = super::marker::effectively_visible_marker_ids(db, &allowed).await?;
    if live_ids.iter().any(|id| !visible.contains(id)) {
        // 权限拒绝按 Business 而非 Forbidden：真实 403 会触发前端登出，这里的
        // 越权语义应展示文案而非强制下线。
        return Err(DomainError::Business("无权操作该点位".into()).into());
    }
    Ok(())
}

/// Java `MarkerLinkageDataHelper.patchPathMarkerCoordsInList`：按 id1/id2 回填
/// x1/y1/x2/y2。
pub(super) fn patch_path_coords(vos: &mut [MarkerLinkVO], coords: &HashMap<i64, (f64, f64)>) {
    for vo in vos.iter_mut() {
        for edge in vo.path.iter_mut().flatten().flatten() {
            if let Some(&(x, y)) = coords.get(&edge.id1.unwrap_or(0)) {
                edge.x1 = Some(x);
                edge.y1 = Some(y);
            }
            if let Some(&(x, y)) = coords.get(&edge.id2.unwrap_or(0)) {
                edge.x2 = Some(x);
                edge.y2 = Some(y);
            }
        }
    }
}

/// 可见点位集合：给定 id 中未删且 `hidden_flag ∈ allowed` 的集合。
async fn visible_marker_ids(
    db: &sea_orm::DatabaseConnection,
    ids: &HashSet<i64>,
    allowed: &[i32],
) -> Result<HashSet<i64>> {
    // 口径统一（round-9 P1-03）：`hidden_flag ∈ allowed` 只是必要条件，
    // 还要过「生效 flag」（被可见 item/area 覆盖后的等级）。此前只看原始
    // flag，导致生效隐藏的点位作为连线端点/路径节点泄漏 ID、坐标与拓扑。
    // `effectively_visible_marker_ids` 一次算出可见集，这里直接求交，
    // 与 history / JSON 端点 / marker_doc 共用同一份覆盖规则。
    let effectively_visible = super::marker::effectively_visible_marker_ids(db, allowed).await?;
    Ok(ids
        .iter()
        .copied()
        .filter(|id| effectively_visible.contains(id))
        .collect())
}

/// 读侧可见性过滤 + Java 读侧两步变换（reverse + 坐标回填）。
/// 只保留两端点位均对调用者可见的关联，路径边里不可见端点的边丢弃，坐标回填
/// 只针对可见且未删点位（防止隐藏/已删点位坐标经连线图泄漏）。
pub(super) async fn finish_vos(
    db: &sea_orm::DatabaseConnection,
    mut vos: Vec<MarkerLinkVO>,
    allowed: &[i32],
) -> Result<Vec<MarkerLinkVO>> {
    reverse_linkage_vos(&mut vos);
    let mut referenced: HashSet<i64> = HashSet::new();
    for vo in &vos {
        referenced.insert(vo.from_id);
        referenced.insert(vo.to_id);
        for edge in vo.path.iter().flatten().flatten() {
            if let Some(id) = edge.id1 {
                referenced.insert(id);
            }
            if let Some(id) = edge.id2 {
                referenced.insert(id);
            }
        }
    }
    let visible = visible_marker_ids(db, &referenced, allowed).await?;
    vos.retain(|vo| visible.contains(&vo.from_id) && visible.contains(&vo.to_id));
    for vo in &mut vos {
        if let Some(paths) = vo.path.as_mut() {
            paths.retain(|edge_opt| match edge_opt {
                Some(edge) => {
                    let id1_ok = edge.id1.is_none_or(|id| id <= 0 || visible.contains(&id));
                    let id2_ok = edge.id2.is_none_or(|id| id <= 0 || visible.contains(&id));
                    id1_ok && id2_ok
                },
                None => true,
            });
        }
    }
    let path_ids = path_marker_ids(&vos);
    let coords = path_marker_coords(db, &path_ids, allowed, &visible).await?;
    patch_path_coords(&mut vos, &coords);
    Ok(vos)
}

/// 载入分组关联并完成 Java 读侧两步变换（reverse + 坐标回填）。
async fn load_group_vos(
    db: &sea_orm::DatabaseConnection,
    group_ids: &[String],
    allowed: &[i32],
) -> Result<Vec<MarkerLinkVO>> {
    let mut vos: Vec<MarkerLinkVO> = Vec::new();
    for chunk in group_ids.chunks(1000) {
        for it in linkage_model::Entity::find_safety()
            .filter(linkage_model::Column::GroupId.is_in(chunk))
            .all(db)
            .await?
        {
            vos.push(model_to_vo(it));
        }
    }
    finish_vos(db, vos, allowed).await
}

/// 载入全部关联（Java `getLinkageList(isTraverse=true)` 的全表分支）。
async fn load_all_vos(
    db: &sea_orm::DatabaseConnection,
    allowed: &[i32],
) -> Result<Vec<MarkerLinkVO>> {
    let vos: Vec<MarkerLinkVO> = linkage_model::Entity::find_safety()
        .all(db)
        .await?
        .into_iter()
        .map(model_to_vo)
        .collect();
    finish_vos(db, vos, allowed).await
}

/// Java `MarkerLinkageHelperService.getLinkageList` 的取数分支：
/// `isTraverse` 优先（全量），否则按组查询，两者皆无 → 空。
async fn load_vos(
    db: &sea_orm::DatabaseConnection,
    is_traverse: bool,
    group_ids: &[String],
    allowed: &[i32],
) -> Result<Option<Vec<MarkerLinkVO>>> {
    if is_traverse {
        Ok(Some(load_all_vos(db, allowed).await?))
    } else if !group_ids.is_empty() {
        Ok(Some(load_group_vos(db, group_ids, allowed).await?))
    } else {
        Ok(None)
    }
}

/// 将数据库模型转换为前端 VO（字段与前端 `MarkerLinkageVo` 对齐）
pub(crate) fn model_to_vo(it: linkage_model::Model) -> MarkerLinkVO {
    MarkerLinkVO {
        version: it.version,
        id: it.id,
        updater_id: it.updater_id,
        // DB 更新时间为空时回退创建时间，保证前端增量判断（updateTime）可用
        update_time: it
            .update_time
            .or(Some(it.create_time))
            .map(|t| t.and_utc().timestamp_millis() as f64),
        group_id: Some(it.group_id),
        from_id: it.from_id,
        to_id: it.to_id,
        link_action: it.link_action,
        link_reverse: Some(it.link_reverse),
        path: it.path.and_then(|j| serde_json::from_value(j).ok()),
        extra: it.extra,
    }
}

/// Java `MarkerLinkageDataHelper.getIdHash` 的无序对键：pair → (min, max)。
fn pair_key(a: i64, b: i64) -> (i64, i64) {
    (a.min(b), a.max(b))
}

/// 落库的 `link_action`：Java 写入时做
/// `StrUtil.blankToDefault(linkageVo.getLinkAction(), "")`——缺省、null 与纯
/// 空白一律存空串（列默认值也是 `''`），非空白原样保留。读侧仍按可空处理，
/// 兼容早期由本仓库写入 NULL 的行；不能存 NULL：本仓库早期 `init_db` 建出的
/// 该列是 NOT NULL。
fn stored_link_action(action: Option<String>) -> Option<String> {
    Some(match action {
        Some(action) if !action.trim().is_empty() => action,
        _ => String::new(),
    })
}

/// do_link 的待落库行：既有关联行（含软删）或新建行，附提交值与删除标记。
struct PendingLink {
    existing: Option<linkage_model::Model>,
    from_id: i64,
    to_id: i64,
    link_reverse: bool,
    link_action: Option<String>,
    path: Option<serde_json::Value>,
    del: bool,
}

/// Java `MarkerLinkageHelperService.checkLinkList`（判定顺序与文案一致）：
/// 逐条校验端点——缺省 / null 与 `<= 0` 同为「无效的关联节点ID」（HTTP 200 +
/// 文案，而非 400），`fromId == toId` 为「不能将点位关联到自身」；全部通过后
/// 列表为空则报「关联数据不可为空」。返回与入参同序的 `(fromId, toId)`。
fn check_link_list(payload: &[MarkerLinkage]) -> Result<Vec<(i64, i64)>> {
    for p in payload {
        let (Some(from_id), Some(to_id)) = (p.from_id, p.to_id) else {
            return Err(DomainError::Business("无效的关联节点ID".into()).into());
        };
        if from_id <= 0 || to_id <= 0 {
            return Err(DomainError::Business("无效的关联节点ID".into()).into());
        }
        if from_id == to_id {
            return Err(DomainError::Business("不能将点位关联到自身".into()).into());
        }
    }
    if payload.is_empty() {
        return Err(DomainError::Business("关联数据不可为空".into()).into());
    }
    Ok(payload
        .iter()
        .map(|p| p.from_id.zip(p.to_id).expect("endpoints validated above"))
        .collect())
}

/// 建立关联（Java `MarkerLinkageService.linkMarker` + `patchLinkSearchMap`）：
/// - 存储方向规范化 from<to，`link_reverse` 记录逻辑反向；入参携带的
///   `linkReverse` 一律忽略，方向语义只看 fromId -> toId；
/// - 与提交端点相关的**全部**既有关联（含软删）进入置换集：未再次提交的
///   行被软删（缺席清理），再次提交的行复用/复活并划入新组；
/// - 同一无序对天然去重（同对只保留一行）。
pub async fn do_link(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: Vec<MarkerLinkage>,
) -> Result<CommonResponse<String>> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;

    let endpoints = check_link_list(&payload)?;

    let group_id = uuid::Uuid::new_v4().simple().to_string();

    // 变更集（Java LinkChangeVo）：先收提交端点，再补既有关联行的组与端点
    let mut affected_groups: Vec<String> = Vec::new();
    let mut affected_markers: HashSet<i64> = HashSet::new();
    for &(from_id, to_id) in &endpoints {
        affected_markers.insert(from_id);
        affected_markers.insert(to_id);
    }
    let endpoint_vec: Vec<i64> = affected_markers.iter().copied().collect();

    // 与提交端点相关的全部既有关联（含软删；Java getRelatedLinkageList(ids, true)）
    let mut related: Vec<linkage_model::Model> = Vec::new();
    for chunk in endpoint_vec.chunks(1000) {
        related.extend(
            linkage_model::Entity::find()
                .filter(
                    sea_orm::Condition::any()
                        .add(linkage_model::Column::FromId.is_in(chunk))
                        .add(linkage_model::Column::ToId.is_in(chunk)),
                )
                .all(pg)
                .await?,
        );
    }
    for r in &related {
        if !r.group_id.is_empty() && !affected_groups.contains(&r.group_id) {
            affected_groups.push(r.group_id.clone());
        }
        affected_markers.insert(r.from_id);
        affected_markers.insert(r.to_id);
    }
    // 写路径可见性对称（#134 同款）：提交端点与既有关联行并入的端点两层
    // 全部覆盖——related 行可能引用调用者不可见的 marker，对它建组/激活
    // 同样越权。此时 affected_markers 已定型，且尚未发生任何写库动作。
    assert_markers_visible(pg, &auth, &affected_markers).await?;

    // Java getLinkSearchMap + patchLinkSearchMap：无序对 → 行；
    // 先全部标记删除，再激活提交的无序对（复用既有行或新建）。
    let mut index: HashMap<(i64, i64), usize> = HashMap::new();
    let mut pending: Vec<PendingLink> = Vec::new();
    for r in related {
        let key = pair_key(r.from_id, r.to_id);
        index.insert(key, pending.len());
        pending.push(PendingLink {
            existing: Some(r),
            from_id: 0,
            to_id: 0,
            link_reverse: false,
            link_action: None,
            path: None,
            del: true,
        });
    }
    for (p, &(src_from, src_to)) in payload.iter().zip(&endpoints) {
        // 存储方向规范化：from>to 时交换并置反向标记
        let (from_id, to_id, link_reverse) = if src_from > src_to {
            (src_to, src_from, true)
        } else {
            (src_from, src_to, false)
        };
        let key = pair_key(src_from, src_to);
        // 业务默认值：path = []（客户端缺省路径时落空数组而非 NULL）
        let path_json = Some(
            p.path
                .as_ref()
                .and_then(|v| serde_json::to_value(v).ok())
                .unwrap_or_else(|| serde_json::json!([])),
        );
        if let Some(&i) = index.get(&key) {
            pending[i].del = false;
            pending[i].from_id = from_id;
            pending[i].to_id = to_id;
            pending[i].link_reverse = link_reverse;
            pending[i].link_action = stored_link_action(p.link_action.clone());
            pending[i].path = path_json;
        } else {
            index.insert(key, pending.len());
            pending.push(PendingLink {
                existing: None,
                from_id,
                to_id,
                link_reverse,
                link_action: stored_link_action(p.link_action.clone()),
                path: path_json,
                del: false,
            });
        }
    }

    // 落库（Java saveOrUpdateBatch：复活 → 插入/更新 → 软删缺席行）。
    // 整批包单一事务：任一行写入失败必须整体回滚，否则会留下「删了一半、
    // 插了一半」的连线状态（批量接口一次可提交多条边）。
    let txn = pg.begin().await?;
    for pl in pending {
        if pl.del {
            if let Some(m) = pl.existing {
                let mut am: linkage_model::ActiveModel = m.into();
                // 审计字段：软删也是修改，设置 update 组
                am.updater_id = Set(Some(auth.info.id));
                // 必须走 delete_safety（update_safety 固定 del_flag=NotSet）
                linkage_model::Entity::delete_safety(am)?.exec(&txn).await?;
            }
            continue;
        }
        if let Some(m) = pl.existing {
            let mut am: linkage_model::ActiveModel = m.into();
            // 审计字段：修改时设置 update 组（update_time 由 update_safety 刷新）
            am.updater_id = Set(Some(auth.info.id));
            am.group_id = Set(group_id.clone());
            am.from_id = Set(pl.from_id);
            am.to_id = Set(pl.to_id);
            am.link_action = Set(pl.link_action);
            am.link_reverse = Set(pl.link_reverse);
            am.path = Set(pl.path);
            // 复活已软删的关联行：update_safety 固定 del_flag=NotSet（防误复活），
            // 必须显式走 restore_safety 才能把 del_flag 置回 false。
            linkage_model::Entity::restore_safety(am)?
                .exec(&txn)
                .await?;
        } else {
            let now = chrono::Utc::now().naive_utc();
            let active = linkage_model::ActiveModel {
                version: Set(1),
                id: NotSet,
                // 审计字段：新增时 create/update 两组全部设置
                create_time: Set(now),
                update_time: Set(Some(now)),
                creator_id: Set(Some(auth.info.id)),
                updater_id: Set(Some(auth.info.id)),
                del_flag: Set(false),
                group_id: Set(group_id.clone()),
                from_id: Set(pl.from_id),
                to_id: Set(pl.to_id),
                link_action: Set(pl.link_action),
                link_reverse: Set(pl.link_reverse),
                path: Set(pl.path),
                // extra：Java 不设值，落列默认 `'{}'`；这里显式写同一个值。
                extra: Set(Some(serde_json::json!({}))),
            };
            active.insert(&txn).await?;
        }
    }

    txn.commit().await?;

    if !affected_groups.contains(&group_id) {
        affected_groups.push(group_id.clone());
    }
    let mut markers: Vec<i64> = affected_markers.into_iter().collect();
    markers.sort_unstable();
    super::binary_doc::invalidate_doc_cache(db).await;
    super::super::ws::ws_broadcast(
        "MarkerLinked",
        serde_json::json!({
            "groups": affected_groups,
            "markers": markers
        }),
    );
    super::super::ws::ws_broadcast_debounced(
        "MarkerBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    super::super::ws::ws_broadcast_debounced(
        "MarkerLinkageBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(group_id)))
}

pub async fn do_get_list(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: MarkerLinkListRequest,
) -> Result<CommonResponse<serde_json::Value>> {
    let db = &db.pg_conn;
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);
    // 与 Java 实现一致：isTraverse 全量优先，否则按组，皆未指定时返回空 map
    let Some(vos) = load_vos(
        db,
        payload.is_traverse.unwrap_or(false),
        &payload.group_ids.unwrap_or_default(),
        &allowed,
    )
    .await?
    else {
        return Ok(CommonResponse::new(Ok(serde_json::json!({}))));
    };
    // 按组返回，前端期望 `Record<string, MarkerLinkageVo[]>`
    let mut map: HashMap<String, Vec<MarkerLinkVO>> = HashMap::new();
    for vo in vos {
        let group_id = vo.group_id.clone().unwrap_or_default();
        map.entry(group_id).or_default().push(vo);
    }
    Ok(CommonResponse::new(Ok(serde_json::to_value(map)?)))
}

/// 一个聚合缓存（Java `AccumulatorCache`）：一组关联引用 + 关联 ID → 路径边。
struct AccCache {
    cache_id: String,
    /// (from_id, to_id, linkage_id) —— Java `LinkRefDto`
    links: Vec<(i64, i64, i64)>,
    /// (linkage_id, edges) —— Java `pathMap`
    paths: Vec<(i64, Vec<MarkerLinkagePathEdge>)>,
}

impl AccCache {
    fn new(cache_id: String) -> Self {
        Self {
            cache_id,
            links: Vec::new(),
            paths: Vec::new(),
        }
    }

    /// Java `AccumulatorCache.inLinkage`。
    fn in_linkage(&self, src_from: i64, src_to: i64, use_from: bool, use_to: bool) -> bool {
        let valid_from = src_from > 0;
        let valid_to = src_to > 0;
        if !valid_from && !valid_to {
            return true;
        }
        for &(tar_from, tar_to, _) in &self.links {
            if use_from && valid_from && (tar_from == src_from || tar_from == src_to) {
                return true;
            }
            if use_to && valid_to && (tar_to == src_from || tar_to == src_to) {
                return true;
            }
        }
        false
    }
}

/// Java `MarkerLinkageDataHelper.buildLinkageGraph` 的移植：
/// 按 (groupId, linkAction) 聚合 →（TRIGGER 族合并策略）→（TRIGGER_ALL/ANY
/// 按起点集合再合并）→ 按端点分发 → 组装 `GraphVo{relations,relRefs,pathRefs}`。
/// BTreeMap 保证键序确定（blob MD5 稳定）。
pub(crate) fn build_linkage_graph(vos: &[MarkerLinkVO]) -> BTreeMap<String, serde_json::Value> {
    // 1. 有效过滤 + 按 (group, action) 分组（Java getGraphSearchMap）
    let mut search: BTreeMap<(String, String), Vec<&MarkerLinkVO>> = BTreeMap::new();
    for vo in vos {
        // Java `StrUtil.isBlank`：纯空白同样视为无组号。
        let Some(group_id) = vo.group_id.as_ref().filter(|g| !g.trim().is_empty()) else {
            continue;
        };
        if vo.from_id <= 0 || vo.to_id <= 0 {
            continue;
        }
        let Some(action) = vo
            .link_action
            .as_deref()
            .and_then(MarkerLinkageLinkAction::parse)
        else {
            continue;
        };
        search
            .entry((group_id.clone(), action_str(action)))
            .or_default()
            .push(vo);
    }

    // 2-3. 聚合 + 行为分组（Java accumulateGraphData + groupGraphData）
    // 全响应共享递增序号，避免同组不同 action 的 relationId 碰撞互相覆盖；
    // 不用随机 UUID，以保证 `/api/marker_link_doc/all_graph_bin` 的 MD5 确定可复现。
    let mut grouped: Vec<(String, String, Vec<AccCache>)> = Vec::new();
    let mut seq: u64 = 0;
    for ((group_id, action), list) in &search {
        let mut caches: Vec<AccCache> = Vec::new();
        for vo in list {
            let link_ref = (vo.from_id, vo.to_id, vo.id);
            let cache = match action.as_str() {
                // TRIGGER：一对一，每条关联一个独立缓存
                "TRIGGER" => {
                    seq += 1;
                    caches.push(AccCache::new(format!("c{seq}")));
                    caches.last_mut().expect("just pushed")
                },
                // TRIGGER_ALL / TRIGGER_ANY：任一缓存命中 toId 即并入
                "TRIGGER_ALL" | "TRIGGER_ANY" => {
                    if let Some(pos) = caches
                        .iter()
                        .position(|c| c.in_linkage(0, vo.to_id, false, true))
                    {
                        &mut caches[pos]
                    } else {
                        seq += 1;
                        caches.push(AccCache::new(format!("c{seq}")));
                        caches.last_mut().expect("just pushed")
                    }
                },
                // 分组族（RELATED/DIRECTED/PATH_*/EQUIVALENT）：同对并入同缓存
                _ => {
                    if let Some(pos) = caches
                        .iter()
                        .position(|c| c.in_linkage(vo.from_id, vo.to_id, true, true))
                    {
                        &mut caches[pos]
                    } else {
                        seq += 1;
                        caches.push(AccCache::new(format!("c{seq}")));
                        caches.last_mut().expect("just pushed")
                    }
                },
            };
            if !cache.links.contains(&link_ref) {
                cache.links.push(link_ref);
            }
            let edges = vo
                .path
                .as_ref()
                .map(|p| p.iter().flatten().cloned().collect())
                .unwrap_or_default();
            if !cache.paths.iter().any(|(id, _)| *id == vo.id) {
                cache.paths.push((vo.id, edges));
            }
        }
        // TRIGGER_ALL/ANY：共享起点集合的缓存再合并（Java groupByTriggers）
        let caches = if action == "TRIGGER_ALL" || action == "TRIGGER_ANY" {
            group_by_triggers(caches)
        } else {
            caches
        };
        grouped.push((group_id.clone(), action.clone(), caches));
    }

    // 4-5. 分发 + 组装（Java distributeGraphData + restructureGraphData）
    let mut graphs: BTreeMap<String, GraphBuilder> = BTreeMap::new();
    for (group_id, action, caches) in grouped {
        for cache in caches {
            let relation_id = cache.cache_id.clone();
            let mut relation = serde_json::Map::new();
            relation.insert("type".into(), serde_json::json!(action));
            let is_trigger_family =
                matches!(action.as_str(), "TRIGGER" | "TRIGGER_ALL" | "TRIGGER_ANY");
            if is_trigger_family {
                relation.insert(
                    "triggers".into(),
                    dedup_json(&cache.links, |(from, _, link_id)| {
                        serde_json::json!({ "markerId": from, "pathRefId": link_id })
                    }),
                );
                relation.insert(
                    "targets".into(),
                    dedup_json(&cache.links, |(_, to, link_id)| {
                        serde_json::json!({ "markerId": to, "pathRefId": link_id })
                    }),
                );
            } else {
                relation.insert(
                    "group".into(),
                    dedup_json(&cache.links, |(from, to, link_id)| {
                        serde_json::json!({ "srcId": from, "tarId": to, "pathRefId": link_id })
                    }),
                );
            }

            let builder = graphs.entry(group_id.clone()).or_default();
            // 同一 markerId 的重复端点去重后挂 relationId（Java distKey 语义）
            let mut endpoints: Vec<i64> = cache
                .links
                .iter()
                .flat_map(|(from, to, _)| [*from, *to])
                .collect();
            endpoints.sort_unstable();
            endpoints.dedup();
            for mid in endpoints {
                builder
                    .relations
                    .entry(mid)
                    .or_default()
                    .push(relation_id.clone());
            }
            builder
                .rel_refs
                .insert(relation_id, serde_json::Value::Object(relation));
            for (link_id, edges) in cache.paths {
                builder.path_refs.insert(link_id, edges);
            }
        }
    }

    graphs
        .into_iter()
        .map(|(group_id, builder)| {
            let vo = serde_json::json!({
                "relations": builder
                    .relations
                    .iter()
                    .map(|(mid, rels)| (mid.to_string(), serde_json::json!(rels)))
                    .collect::<serde_json::Map<String, serde_json::Value>>(),
                "relRefs": builder.rel_refs,
                "pathRefs": builder
                    .path_refs
                    .iter()
                    .map(|(lid, edges)| (lid.to_string(), serde_json::json!(edges)))
                    .collect::<serde_json::Map<String, serde_json::Value>>(),
            });
            (group_id, vo)
        })
        .collect()
}

/// Java `MarkerLinkageGraphGrouper.groupByTriggers`：起点集合（排序哈希）相同
/// 的缓存合并为一个。
///
/// 输出保持缓存首次出现的顺序（即 `cache_id` 的序号顺序）。不能收进
/// `HashMap` 再 `into_values()`：其迭代顺序每个进程都不同，会让
/// `relations[markerId].relationId` 列表与归档 MD5 随重启漂移。
fn group_by_triggers(caches: Vec<AccCache>) -> Vec<AccCache> {
    // 起点集合哈希 → 合并后缓存在 `merged` 里的下标
    let mut key_map: HashMap<String, usize> = HashMap::new();
    let mut merged: Vec<AccCache> = Vec::new();
    for cache in caches {
        let mut from_ids: Vec<i64> = cache
            .links
            .iter()
            .map(|(from, _, _)| *from)
            .filter(|id| *id > 0)
            .collect();
        from_ids.sort_unstable();
        from_ids.dedup();
        if from_ids.is_empty() {
            continue;
        }
        let hash = from_ids
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let pos = match key_map.get(&hash) {
            Some(pos) => *pos,
            None => {
                // 首次出现的 cache_id 成为合并后的规范 id
                merged.push(AccCache::new(cache.cache_id.clone()));
                key_map.insert(hash, merged.len() - 1);
                merged.len() - 1
            },
        };
        let entry = &mut merged[pos];
        for link in cache.links {
            if !entry.links.contains(&link) {
                entry.links.push(link);
            }
        }
        for path in cache.paths {
            if !entry.paths.iter().any(|(id, _)| *id == path.0) {
                entry.paths.push(path);
            }
        }
    }
    merged
}

/// 组装中的 GraphVo（Java `GraphDto`）。
#[derive(Default)]
struct GraphBuilder {
    relations: BTreeMap<i64, Vec<String>>,
    rel_refs: serde_json::Map<String, serde_json::Value>,
    path_refs: BTreeMap<i64, Vec<MarkerLinkagePathEdge>>,
}

/// 关联引用集 → 去重后的 JSON 数组（Java `Set<LinkRefVo>` 语义）。
fn dedup_json(
    links: &[(i64, i64, i64)],
    project: impl Fn(&(i64, i64, i64)) -> serde_json::Value,
) -> serde_json::Value {
    let mut seen: Vec<serde_json::Value> = Vec::new();
    for link in links {
        let v = project(link);
        if !seen.contains(&v) {
            seen.push(v);
        }
    }
    serde_json::Value::Array(seen)
}

/// 图数据中的路径边坐标回填（Java `patchPathMarkerCoordsInGraph`）。
fn patch_graph_coords(
    graphs: &mut BTreeMap<String, serde_json::Value>,
    coords: &HashMap<i64, (f64, f64)>,
) {
    for graph in graphs.values_mut() {
        let Some(path_refs) = graph.get_mut("pathRefs").and_then(|v| v.as_object_mut()) else {
            continue;
        };
        for edges in path_refs.values_mut() {
            let Some(arr) = edges.as_array_mut() else {
                continue;
            };
            for edge in arr.iter_mut() {
                patch_edge_coords(edge, coords);
            }
        }
    }
}

fn patch_edge_coords(edge: &mut serde_json::Value, coords: &HashMap<i64, (f64, f64)>) {
    let Some(obj) = edge.as_object_mut() else {
        return;
    };
    let id1 = obj.get("id1").and_then(|v| v.as_i64()).unwrap_or(0);
    let id2 = obj.get("id2").and_then(|v| v.as_i64()).unwrap_or(0);
    if let Some(&(x, y)) = coords.get(&id1) {
        obj.insert("x1".into(), serde_json::json!(x));
        obj.insert("y1".into(), serde_json::json!(y));
    }
    if let Some(&(x, y)) = coords.get(&id2) {
        obj.insert("x2".into(), serde_json::json!(x));
        obj.insert("y2".into(), serde_json::json!(y));
    }
}

pub async fn do_get_graph(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: MarkerLinkGraphRequest,
) -> Result<CommonResponse<serde_json::Value>> {
    let db = &db.pg_conn;
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);
    // 与 Java 实现一致：isTraverse 全量优先，否则按组，皆未指定时返回空 map
    let Some(vos) = load_vos(
        db,
        payload.is_traverse.unwrap_or(false),
        &payload.group_ids.unwrap_or_default(),
        &allowed,
    )
    .await?
    else {
        return Ok(CommonResponse::new(Ok(serde_json::json!({}))));
    };
    let mut graphs = build_linkage_graph(&vos);
    // 坐标回填（Java graphMarkerLinkage 末段）
    let mut path_ids: Vec<i64> = Vec::new();
    for vo in &vos {
        for edge in vo.path.iter().flatten().flatten() {
            for id in [edge.id1.unwrap_or(0), edge.id2.unwrap_or(0)] {
                if id > 0 && !path_ids.contains(&id) {
                    path_ids.push(id);
                }
            }
        }
    }
    // 坐标回填同样只对生效可见点位（round-9 P1-03）。`load_vos` 已按同一
    // 口径过滤过连线，这里沿用可见集即可。
    let referenced: HashSet<i64> = {
        let mut set: HashSet<i64> = HashSet::new();
        for id in &path_ids {
            set.insert(*id);
        }
        set
    };
    let visible = visible_marker_ids(db, &referenced, &allowed).await?;
    let coords = path_marker_coords(db, &path_ids, &allowed, &visible).await?;
    patch_graph_coords(&mut graphs, &coords);
    Ok(CommonResponse::new(Ok(serde_json::to_value(graphs)?)))
}

pub async fn do_delete(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: MarkerLinkDeleteRequest,
) -> Result<CommonResponse<serde_json::Value>> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;
    // 收集被删除关联涉及的组 ID 与点位 ID，返回给前端刷新本地数据
    let mut groups: Vec<String> = Vec::new();
    let mut markers: Vec<i64> = Vec::new();
    let mut collect_affected = |it: &linkage_model::Model| {
        if !it.group_id.is_empty() && !groups.contains(&it.group_id) {
            groups.push(it.group_id.clone());
        }
        if it.from_id > 0 && !markers.contains(&it.from_id) {
            markers.push(it.from_id);
        }
        if it.to_id > 0 && !markers.contains(&it.to_id) {
            markers.push(it.to_id);
        }
    };
    // 收集与删除拆成两段：ids / group_ids 两个分支先遍历收集涉及的关联行
    // （组 ID 与点位 ID 一并收集），写库前统一做可见性校验，再执行删除
    let mut rows: Vec<linkage_model::Model> = Vec::new();
    if let Some(ids) = payload.ids {
        for id in ids {
            if let Some(item) = linkage_model::Entity::find_safety_by_id(id).one(pg).await? {
                collect_affected(&item);
                rows.push(item);
            }
        }
    }

    if let Some(group_ids) = payload.group_ids {
        for gid in group_ids {
            let items = linkage_model::Entity::find_safety()
                .filter(linkage_model::Column::GroupId.eq(gid))
                .all(pg)
                .await?;
            for it in items {
                collect_affected(&it);
                rows.push(it);
            }
        }
    }

    // 写路径可见性对称（#134 同款）：两个分支收集到的全部涉及点位在任何
    // 删除动作开始前统一校验——不可见点位的关联对调用者如同不存在，删除
    // 同样越权，任何一个不可见即拒绝整个操作
    let affected: HashSet<i64> = markers.iter().copied().collect();
    assert_markers_visible(pg, &auth, &affected).await?;

    // Java `deleteMarkerLinkage` 是 `@Transactional`（单条 `deleteByIds`）：整组 /
    // 整批关联一起软删，中途数据库错误不会留下删了一半的组。
    let txn = pg.begin().await?;
    for item in rows {
        let mut am: linkage_model::ActiveModel = item.into();
        am.del_flag = Set(true);
        // 审计字段：软删也是修改，设置 update 组
        am.updater_id = Set(Some(auth.info.id));
        linkage_model::Entity::delete_safety(am)?.exec(&txn).await?;
    }
    txn.commit().await?;
    super::binary_doc::invalidate_doc_cache(db).await;
    super::super::ws::ws_broadcast(
        "MarkerLinkageDeleted",
        serde_json::json!({
            "groups": groups,
            "markers": markers
        }),
    );
    super::super::ws::ws_broadcast_debounced(
        "MarkerBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    super::super::ws::ws_broadcast_debounced(
        "MarkerLinkageBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(serde_json::json!({
        "groups": groups,
        "markers": markers
    }))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vo(
        group: &str,
        id: i64,
        from: i64,
        to: i64,
        action: MarkerLinkageLinkAction,
    ) -> MarkerLinkVO {
        MarkerLinkVO {
            version: 0,
            id,
            updater_id: None,
            update_time: None,
            group_id: Some(group.into()),
            from_id: from,
            to_id: to,
            link_action: Some(action_str(action)),
            link_reverse: Some(false),
            path: None,
            extra: None,
        }
    }

    /// Java `StrUtil.blankToDefault(linkAction, "")`：缺省 / null / 空白一律存
    /// 空串（绝不落 NULL），非空白原样保留、不做 trim。
    #[test]
    fn stored_link_action_never_stores_null_or_blank() {
        assert_eq!(stored_link_action(None).as_deref(), Some(""));
        assert_eq!(stored_link_action(Some(String::new())).as_deref(), Some(""));
        assert_eq!(stored_link_action(Some("  \t".into())).as_deref(), Some(""));
        assert_eq!(
            stored_link_action(Some(" TRIGGER ".into())).as_deref(),
            Some(" TRIGGER ")
        );
    }

    #[test]
    fn graph_skips_unknown_blank_and_null_link_actions() {
        let mut unknown = vo("g", 1, 100, 200, MarkerLinkageLinkAction::Trigger);
        unknown.link_action = Some("LINE".into());
        let mut blank = vo("g", 2, 100, 201, MarkerLinkageLinkAction::Trigger);
        blank.link_action = Some(String::new());
        let mut none = vo("g", 3, 100, 202, MarkerLinkageLinkAction::Trigger);
        none.link_action = None;
        let valid = vo("g", 4, 100, 203, MarkerLinkageLinkAction::Trigger);

        let graph = build_linkage_graph(&[unknown, blank, none, valid]);
        assert!(graph.contains_key("g"));
        // 仅 valid 一条边进入图数据，未知/空白/NULL 全部按 Java LinkActionEnum.find == null 跳过
        let g = &graph["g"];
        let relations = g.get("relations").unwrap();
        assert_eq!(relations.get("100").unwrap().as_array().unwrap().len(), 1);
        assert_eq!(relations.get("203").unwrap().as_array().unwrap().len(), 1);
        assert!(relations.get("200").is_none());
        assert!(relations.get("201").is_none());
        assert!(relations.get("202").is_none());
    }

    #[test]
    fn marker_linkage_serde_roundtrips_unknown_and_omitted_link_action() {
        let unknown: MarkerLinkage =
            serde_json::from_str(r#"{"fromId":1,"toId":2,"linkAction":"LINE"}"#)
                .expect("unknown linkAction deserializes");
        assert_eq!(unknown.link_action.as_deref(), Some("LINE"));
        let re = serde_json::to_value(&unknown).unwrap();
        assert_eq!(re["linkAction"], serde_json::json!("LINE"));

        let omitted: MarkerLinkage =
            serde_json::from_str(r#"{"fromId":1,"toId":2}"#).expect("omitted linkAction");
        assert_eq!(omitted.link_action, None);

        let explicit_null: MarkerLinkage =
            serde_json::from_str(r#"{"fromId":1,"toId":2,"linkAction":null}"#)
                .expect("null linkAction");
        assert_eq!(explicit_null.link_action, None);
    }

    #[test]
    fn reverse_swaps_and_resets_flag() {
        let mut v = vo("g", 1, 5, 9, MarkerLinkageLinkAction::Trigger);
        v.link_reverse = Some(true);
        reverse_linkage_vos(std::slice::from_mut(&mut v));
        assert_eq!((v.from_id, v.to_id), (9, 5));
        assert_eq!(v.link_reverse, Some(false));
    }

    #[test]
    fn pair_key_is_order_insensitive() {
        assert_eq!(pair_key(9, 5), pair_key(5, 9));
        assert_eq!(pair_key(9, 5), (5, 9));
    }

    #[test]
    fn graph_trigger_is_one_relation_per_link() {
        let vos = vec![
            vo("g", 1, 100, 200, MarkerLinkageLinkAction::Trigger),
            vo("g", 2, 100, 300, MarkerLinkageLinkAction::Trigger),
        ];
        let graphs = build_linkage_graph(&vos);
        let g = &graphs["g"];
        let relations = g.get("relations").unwrap();
        // 每个 markerId 恰好挂两条 relation（一对一语义）
        assert_eq!(relations.get("100").unwrap().as_array().unwrap().len(), 2);
        assert_eq!(relations.get("200").unwrap().as_array().unwrap().len(), 1);
        // relRefs：trigger 族含 triggers/targets，无 group
        let rel_refs = g.get("relRefs").unwrap().as_object().unwrap();
        assert_eq!(rel_refs.len(), 2);
        for rel in rel_refs.values() {
            assert!(rel.get("triggers").is_some());
            assert!(rel.get("targets").is_some());
            assert!(rel.get("group").is_none());
        }
    }

    #[test]
    fn graph_group_family_shares_one_relation_per_pair_group() {
        let vos = vec![
            vo("g", 1, 100, 200, MarkerLinkageLinkAction::Related),
            vo("g", 2, 200, 300, MarkerLinkageLinkAction::Related),
        ];
        let graphs = build_linkage_graph(&vos);
        let g = &graphs["g"];
        // 两条 Related 关联共享 fromId=200 的匹配 → 并入同一缓存 → 单 relation
        let rel_refs = g.get("relRefs").unwrap().as_object().unwrap();
        assert_eq!(rel_refs.len(), 1);
        let rel = rel_refs.values().next().unwrap();
        assert_eq!(rel.get("type").unwrap(), "RELATED");
        let group = rel.get("group").unwrap().as_array().unwrap();
        assert_eq!(group.len(), 2);
    }

    /// 同一关联组内存在多种 linkAction 时，每个 relation 必须拿到全响应唯一的 id，
    /// 不能按 (group, action) 重置序号导致 relRefs 互相覆盖塌缩成 c1。
    #[test]
    fn graph_same_group_multiple_actions_have_distinct_relation_ids() {
        let vos = vec![
            vo("g", 1, 100, 200, MarkerLinkageLinkAction::Trigger),
            vo("g", 2, 100, 300, MarkerLinkageLinkAction::Related),
            vo("g", 3, 100, 400, MarkerLinkageLinkAction::Directed),
            vo("g2", 4, 500, 600, MarkerLinkageLinkAction::Trigger),
        ];
        let graphs = build_linkage_graph(&vos);
        let g = &graphs["g"];
        let rel_refs = g.get("relRefs").unwrap().as_object().unwrap();
        assert_eq!(
            rel_refs.len(),
            3,
            "three distinct actions must produce 3 relRefs"
        );

        let mut types: Vec<&str> = rel_refs
            .values()
            .filter_map(|v| v.get("type").and_then(|t| t.as_str()))
            .collect();
        types.sort_unstable();
        assert_eq!(types, vec!["DIRECTED", "RELATED", "TRIGGER"]);

        let rels_100: Vec<&str> = g["relations"]["100"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(rels_100.len(), 3);
        let unique_100: std::collections::HashSet<&str> = rels_100.iter().copied().collect();
        assert_eq!(
            unique_100.len(),
            3,
            "marker 100 must reference 3 distinct relation ids"
        );

        // 跨组也不应复用相同 relationId
        let g2_refs = graphs["g2"].get("relRefs").unwrap().as_object().unwrap();
        for k in g2_refs.keys() {
            assert!(
                !rel_refs.contains_key(k),
                "relation id {k} collided across groups"
            );
        }
    }

    #[test]
    fn graph_trigger_all_merges_by_shared_target_then_from_set() {
        let vos = vec![
            vo("g", 1, 100, 300, MarkerLinkageLinkAction::TriggerAll),
            vo("g", 2, 100, 301, MarkerLinkageLinkAction::TriggerAll),
            vo("g", 3, 200, 302, MarkerLinkageLinkAction::TriggerAll),
        ];
        let graphs = build_linkage_graph(&vos);
        let g = &graphs["g"];
        // 前两条 toId 不同、起点集合相同（{100}）→ grouper 合并为一个 relation；
        // 第三条起点集合不同 → 另一个 relation。
        let rel_refs = g.get("relRefs").unwrap().as_object().unwrap();
        assert_eq!(rel_refs.len(), 2);
        let merged = rel_refs
            .values()
            .map(|r| r.get("triggers").unwrap().as_array().unwrap().len())
            .collect::<Vec<_>>();
        assert!(
            merged.contains(&2),
            "merged cache holds 2 triggers: {merged:?}"
        );
    }

    fn link(body: serde_json::Value) -> MarkerLinkage {
        serde_json::from_value(body).expect("link body must parse")
    }

    fn business_message(err: anyhow::Error) -> String {
        match err.downcast_ref::<DomainError>() {
            Some(DomainError::Business(message)) => message.clone(),
            _ => panic!("expected a business error, got {err:?}"),
        }
    }

    /// Java checkLinkList：端点缺省 / null / <= 0 都是「无效的关联节点ID」
    /// （HTTP 200 + 文案，而不是反序列化 400）；自关联单独一条文案。
    #[test]
    fn check_link_list_rejects_missing_and_non_positive_endpoints() {
        // fromId / toId 缺省（请求体里根本没带端点）
        assert_eq!(
            business_message(check_link_list(&[link(serde_json::json!({}))]).unwrap_err()),
            "无效的关联节点ID"
        );
        // 显式 null
        assert_eq!(
            business_message(
                check_link_list(&[link(serde_json::json!({"fromId": null, "toId": 5}))])
                    .unwrap_err()
            ),
            "无效的关联节点ID"
        );
        // 0 / 负数
        for (from, to) in [(0, 5), (5, 0), (-1, 5), (5, -3)] {
            assert_eq!(
                business_message(
                    check_link_list(&[link(serde_json::json!({"fromId": from, "toId": to}))])
                        .unwrap_err()
                ),
                "无效的关联节点ID",
                "from={from} to={to}"
            );
        }
        assert_eq!(
            business_message(
                check_link_list(&[link(serde_json::json!({"fromId": 9, "toId": 9}))]).unwrap_err()
            ),
            "不能将点位关联到自身"
        );
        assert_eq!(
            business_message(check_link_list(&[]).unwrap_err()),
            "关联数据不可为空"
        );
    }

    /// 端点校验通过后按入参顺序返回 (fromId, toId)，数字字符串按 Jackson
    /// 语义强制转换；未知字段（groupId / extra）被忽略。
    #[test]
    fn check_link_list_returns_endpoints_in_order() {
        let payload = [
            link(serde_json::json!({"fromId": "12", "toId": 7.0, "groupId": "g"})),
            link(serde_json::json!({"fromId": 30, "toId": 12, "extra": {"k": 1}})),
        ];
        assert_eq!(check_link_list(&payload).unwrap(), vec![(12, 7), (30, 12)]);
    }
}
