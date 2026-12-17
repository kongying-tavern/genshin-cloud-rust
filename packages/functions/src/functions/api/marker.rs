use anyhow::Result;
use chrono::Utc;

use sea_orm::{
    ActiveValue::{NotSet, Set},
    QueryOrder, QuerySelect, TransactionTrait,
    prelude::*,
};

use std::collections::HashSet;

use _database::{
    DatabaseConnectionMap, models::area::area as area_model, models::item::item as item_model,
    models::item::item_type_link as itl_model, models::marker::marker as marker_model,
    models::marker::marker_item_link as mil_model, models::marker::marker_linkage as linkage_model,
};
use _utils::{
    db_operations::SafeEntityTrait,
    errors::DomainError,
    jwt::AuthInfo,
    models::{
        marker::MarkerFilterRequest,
        marker::{
            MarkerAddRequest, MarkerItemLinkVo, MarkerTweakConfigPropEnum, MarkerTweakRequest,
            MarkerUpdateData,
        },
        marker::{MarkerListResponse, MarkerVO},
        wrapper::{CommonResponse, Pagination},
    },
};

/// Java `updateMarker` 的乐观锁冲突文案（`saveMarker` 影响行数 ≠ 1）。
/// 点位 id 缺省 / 点位不存在在 Java 里是 NPE 500，本实现也归到这条文案。
const MARKER_STALE_MESSAGE: &str = "该点位已更新，请重新提交";

/// 新增点位坐标校验：必须携带且为「x,y」两个数字（各自可带空白、允许负数 /
/// 小数 / 科学计数），非有限值（NaN / inf）同样拒绝。
///
/// 依据：库列 `marker.position` 为 NOT NULL 无默认值，Java 侧不带坐标的新增
/// 会在 `createMarker` 的 insert 处违反约束（HTTP 500 且事务回滚，不落任何
/// 行）；空请求体则更早死在 `itemList` 的 NPE 上。两种情况 Java 都不会建出
/// 点位——Rust 显式拒绝同样不落库，并把崩溃形态归为业务文案。
fn validate_add_position(position: Option<&str>) -> Result<String> {
    let Some(raw) = position else {
        return Err(DomainError::Business("点位坐标不能为空".into()).into());
    };
    let well_formed = raw.split(',').count() == 2
        && raw.split(',').all(|part| {
            part.trim()
                .parse::<f64>()
                .map(|v| v.is_finite())
                .unwrap_or(false)
        });
    if well_formed {
        Ok(raw.to_string())
    } else {
        Err(DomainError::Business("点位坐标格式不正确".into()).into())
    }
}

/// 批量读取点位物品关联（`marker_item_link` + item 的 `icon_id`），
/// 返回 marker_id → itemList。避免逐点查询的 N+1。
///
/// **每个点位的 itemList 按关联行主键 `id` 升序**（即插入顺序）。这不完全
/// 等同 Java，但是有意的取舍：
///
/// - Java 有两个不同的 itemList 生产路径。`refreshMarkerBinaryList` 走
///   `getMarkerVoGroups`，那里显式 `.sorted(comparingLong(itemId))`；
///   而 `list_markers` / `list_byid` 走 `MarkerDaoImpl.listMarkerById`，
///   **没有任何排序**，`generateMarkerItemInfo` 用
///   `parallelStream().compute(...)` 往 `ConcurrentHashMap` 里累积，顺序由线程
///   调度决定。实测同一份数据 Java 对 marker 120 返回 `[2509, 119]`，而库内
///   按 id 是 `[119, 2509]` —— 反序，且不受控。
/// - 因此「对齐 Java 的 list_markers itemList 顺序」在 Java 侧不是可判定的
///   目标。Rust 选一个确定顺序（关联行 id 升序）保证自身字节可复现；同时
///   它也是 PG 无 ORDER BY 时的物理返回顺序，最接近 Java 实际看到的序列。
/// - 前端 `ArchiveSelector` 取 `itemList[0].itemId` 推断存档缩略图地区，
///   这个取值在 Java 侧本来就不稳定，属于基线自身的缺陷，不在本仓库修复范围。
pub(crate) async fn marker_item_map<C: sea_orm::ConnectionTrait>(
    db: &C,
    marker_ids: &[i64],
) -> Result<std::collections::HashMap<i64, Vec<MarkerItemLinkVo>>> {
    let mut map: std::collections::HashMap<i64, Vec<MarkerItemLinkVo>> =
        std::collections::HashMap::new();
    if marker_ids.is_empty() {
        return Ok(map);
    }
    let mut links: Vec<mil_model::Model> = Vec::new();
    for chunk in marker_ids.chunks(1000) {
        links.extend(
            mil_model::Entity::find_safety()
                .filter(mil_model::Column::MarkerId.is_in(chunk))
                // 关联行主键升序 = 插入顺序 = PG 无 ORDER BY 时的物理返回顺序。
                .order_by_asc(mil_model::Column::Id)
                .all(db)
                .await?,
        );
    }
    // 同一物品被多个点位引用时只查一次：去重 + 升序，`IN` 参数与返回行序
    // 都确定（结果只按 id 取用，行序不影响输出）。
    let mut item_ids: Vec<i64> = links.iter().map(|l| l.item_id).collect();
    item_ids.sort_unstable();
    item_ids.dedup();
    let mut item_icon_ids: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
    if !item_ids.is_empty() {
        for chunk in item_ids.chunks(1000) {
            for it in item_model::Entity::find_safety()
                .filter(item_model::Column::Id.is_in(chunk))
                .all(db)
                .await?
            {
                item_icon_ids.insert(it.id, it.icon_id);
            }
        }
    }
    for l in links {
        let icon_id = item_icon_ids.get(&l.item_id).copied().unwrap_or(0);
        map.entry(l.marker_id).or_default().push(MarkerItemLinkVo {
            item_id: l.item_id,
            count: l.count,
            icon_id,
        });
    }
    // 每个 marker 的多条 link 一定落在同一个 chunk 内（chunk 以 marker_id
    // 为切分单位），因此上面的 `ORDER BY id` 已足够定序，无需二次排序。
    Ok(map)
}

/// 批量读取点位归属的连线组（`marker_linkage` 的 from_id/to_id），
/// 返回 marker_id → group_id（同一 marker 命中多组时取第一条）。避免逐点查询的 N+1。
pub(crate) async fn marker_linkage_map<C: sea_orm::ConnectionTrait>(
    db: &C,
    marker_ids: &[i64],
) -> Result<std::collections::HashMap<i64, String>> {
    let mut map: std::collections::HashMap<i64, String> = std::collections::HashMap::new();
    if marker_ids.is_empty() {
        return Ok(map);
    }
    let mut links: Vec<linkage_model::Model> = Vec::new();
    for chunk in marker_ids.chunks(1000) {
        links.extend(
            linkage_model::Entity::find_safety()
                .filter(
                    sea_orm::Condition::any()
                        .add(linkage_model::Column::FromId.is_in(chunk))
                        .add(linkage_model::Column::ToId.is_in(chunk)),
                )
                // 「命中多组时取第一条」依赖确定的行序：按主键升序。
                .order_by_asc(linkage_model::Column::Id)
                .all(db)
                .await?,
        );
    }
    for l in links {
        let gid = l.group_id;
        map.entry(l.from_id).or_insert_with(|| gid.clone());
        map.entry(l.to_id).or_insert_with(|| gid.clone());
    }
    Ok(map)
}

/// **生效可见点位集合**：与 JSON 端点 / `marker_doc` 档案同一口径——点位未删、
/// 原始 `hidden_flag ∈ allowed`，且至少有一条指向「未删且可见物品」的未删除
/// 关联（该物品所属地区也未删且可见）。等价于 Java `valid_id_list` CTE。
///
/// 为什么需要它（round-9 P1-02/P1-03）：本仓库对「可见」存在两套口径——JSON
/// 端点与 `marker_doc` 用上面这套生效判定，而 history 与 marker_link 的读侧
/// 只看了点位自身的原始 `hidden_flag`。原始 flag 可见、但关联物品或物品所属
/// 地区不可见的点位因此在档案里不可见，却能经 history 快照（标题/坐标/正文）
/// 与连线图（ID/坐标/拓扑）泄漏。所有读路径共用本函数。
pub(crate) async fn effectively_visible_marker_ids<C: sea_orm::ConnectionTrait>(
    db: &C,
    allowed: &[i32],
) -> Result<std::collections::HashSet<i64>> {
    let allowed_vals: Vec<sea_orm::Value> = allowed.iter().copied().map(Into::into).collect();
    let ids: Vec<(i64,)> = marker_model::Entity::find_safety()
        .filter(marker_model::Column::Id.in_subquery(valid_marker_ids_query(&allowed_vals, None)))
        .filter(marker_model::Column::HiddenFlag.is_in(allowed.to_vec()))
        .select_only()
        .column(marker_model::Column::Id)
        .into_tuple::<(i64,)>()
        .all(db)
        .await?;
    Ok(ids.into_iter().map(|(id,)| id).collect())
}

/// 批量调整点位数据，目前实现常用字段的替换/更新逻辑：
/// 对于复杂的 item_list 调整暂时跳过（可在后续增强）。
fn model_to_vo(
    it: marker_model::Model,
    item_map: &std::collections::HashMap<i64, Vec<MarkerItemLinkVo>>,
    linkage_map: Option<&std::collections::HashMap<i64, String>>,
) -> MarkerVO {
    MarkerVO {
        version: it.version,
        id: it.id,
        create_time: it.create_time.and_utc().timestamp_millis() as f64,
        update_time: it
            .update_time
            .map(|dt| dt.and_utc().timestamp_millis() as f64),
        creator_id: it.creator_id,
        updater_id: it.updater_id,
        marker_stamp: it.marker_stamp,
        marker_title: it.marker_title,
        position: it.position,
        content: it.content,
        picture: it.picture,
        marker_creator_id: it.marker_creator_id,
        picture_creator_id: it.picture_creator_id,
        video_path: it.video_path,
        refresh_time: it.refresh_time,
        hidden_flag: it.hidden_flag,
        extra: it.extra,
        item_list: item_map.get(&it.id).cloned().unwrap_or_default(),
        // 列表接口传入 marker_id → group_id map 回填；tweak 等场景可传 None
        linkage_id: linkage_map.and_then(|m| m.get(&it.id).cloned()),
    }
}

/// camelCase marker view for the BinaryMD5 pages (the wire contract of the
/// `marker_doc` blob is the Java `MarkerVo` naming).
pub(crate) fn model_to_vo_doc(
    it: &marker_model::Model,
    item_map: &std::collections::HashMap<i64, Vec<MarkerItemLinkVo>>,
    linkage_map: Option<&std::collections::HashMap<i64, String>>,
) -> MarkerVO {
    model_to_vo(it.clone(), item_map, linkage_map)
}

/// 文本类 tweak 的"新值"：meta.replace 优先，其次 meta.value 中的 String。
fn tweak_text_value(tweak: &_utils::models::marker::MarkerTweakConfig) -> Option<String> {
    if let Some(v) = &tweak.meta.replace {
        return Some(v.clone());
    }
    if let Some(_utils::models::marker::TweakValue::String(s)) = &tweak.meta.value {
        return Some(s.clone());
    }
    None
}

/// 文本类 tweak 的"检查文本"（待匹配/待处理子串）：meta.test 优先，其次 meta.value 中的 String。
/// 前端 RemoveLeft/RemoveRight/TrimLeft/TrimRight 只发 test（待处理子串），
/// Replace/Update/ReplaceRegex 的条件替换同样使用 test。
fn tweak_text_needle(tweak: &_utils::models::marker::MarkerTweakConfig) -> Option<String> {
    if let Some(v) = &tweak.meta.test {
        return Some(v.clone());
    }
    if let Some(_utils::models::marker::TweakValue::String(s)) = &tweak.meta.value {
        return Some(s.clone());
    }
    None
}

/// 数值类 tweak 的整数值：Integer 直接取；Double 且为整数值（如 1.0）时取整。
/// 前端可能发送 1.0 这类浮点字面量，仅匹配 Integer 会静默失效。
fn tweak_int_value(value: &_utils::models::marker::TweakValue) -> Option<i64> {
    match value {
        _utils::models::marker::TweakValue::Integer(i) => Some(*i),
        _utils::models::marker::TweakValue::Double(d) if d.fract() == 0.0 => Some(*d as i64),
        _ => None,
    }
}

/// 按 tweak 类型计算文本字段（title/content）的新值：
/// - Update：条件编辑 —— meta.test 命中（origin 包含 test）时，将 test 的全部出现处
///   替换为 meta.replace（或 value），未命中返回 None（不修改）；test 缺失时按 Replace 整值替换
/// - Replace：meta.test 存在时 replaceAll（origin 中所有 test 出现处 → 新值）；
///   test 缺失时整值替换（默认，前端标题编辑）
/// - ReplaceRegex：regex 仅为 Cargo.lock 传递依赖（无 crate 声明），以字面量替换近似
///   （test → 新值，全部出现），与前端真实正则预览不一致已知
/// - Prepend / Append：新值 + 原值 / 原值 + 新值
/// - RemoveLeft / RemoveRight：从开头/结尾移除 test（或 value）子串一次，未命中保持原值
/// - TrimLeft / TrimRight：无 test/value 时去除首/尾空白字符（对应 Java StrUtil.trimStart/End）；
///   有 test（或 value）时剥离开头/结尾重复出现的该子串
/// - 其余类型（InsertIfAbsent/InsertOrUpdate/Merge 等）对文本字段无意义，返回 None（不修改）
fn apply_text_tweak(
    tweak: &_utils::models::marker::MarkerTweakConfig,
    origin: Option<String>,
) -> Option<String> {
    let origin = origin.unwrap_or_default();
    match tweak.marker_tweak_config_type {
        _utils::models::marker::MarkerTweakConfigTypeEnum::Replace => {
            if let Some(needle) = tweak_text_needle(tweak)
                && !needle.is_empty()
                && let Some(rep) = tweak_text_value(tweak)
            {
                Some(origin.replace(needle.as_str(), rep.as_str()))
            } else {
                tweak_text_value(tweak)
            }
        },
        _utils::models::marker::MarkerTweakConfigTypeEnum::Update => {
            if let Some(needle) = tweak_text_needle(tweak)
                && !needle.is_empty()
            {
                if origin.contains(needle.as_str()) {
                    let rep = tweak_text_value(tweak)?;
                    Some(origin.replace(needle.as_str(), rep.as_str()))
                } else {
                    None
                }
            } else {
                tweak_text_value(tweak)
            }
        },
        // regex 仅存在于 Cargo.lock 传递依赖中（functions 未声明），无法使用真实正则，
        // 以字面量字符串替换近似（与 Replace 带 test 时语义一致）；前端正则预览不一致已知
        _utils::models::marker::MarkerTweakConfigTypeEnum::ReplaceRegex => {
            if let Some(needle) = tweak_text_needle(tweak)
                && !needle.is_empty()
                && let Some(rep) = tweak_text_value(tweak)
            {
                Some(origin.replace(needle.as_str(), rep.as_str()))
            } else {
                None
            }
        },
        _utils::models::marker::MarkerTweakConfigTypeEnum::Prepend => {
            tweak_text_value(tweak).map(|v| v + &origin)
        },
        _utils::models::marker::MarkerTweakConfigTypeEnum::Append => {
            tweak_text_value(tweak).map(|v| origin + &v)
        },
        _utils::models::marker::MarkerTweakConfigTypeEnum::RemoveLeft => {
            let needle = tweak_text_needle(tweak)?;
            Some(
                origin
                    .strip_prefix(needle.as_str())
                    .unwrap_or(origin.as_str())
                    .to_owned(),
            )
        },
        _utils::models::marker::MarkerTweakConfigTypeEnum::RemoveRight => {
            let needle = tweak_text_needle(tweak)?;
            Some(
                origin
                    .strip_suffix(needle.as_str())
                    .unwrap_or(origin.as_str())
                    .to_owned(),
            )
        },
        _utils::models::marker::MarkerTweakConfigTypeEnum::TrimLeft => {
            // 前端发空 meta 时按空白字符剥离（对应 Java StrUtil.trimStart）
            match tweak_text_needle(tweak) {
                Some(n) if !n.is_empty() => Some(origin.trim_start_matches(n.as_str()).to_owned()),
                _ => Some(origin.trim_start().to_owned()),
            }
        },
        _utils::models::marker::MarkerTweakConfigTypeEnum::TrimRight => {
            // 前端发空 meta 时按空白字符剥离（对应 Java StrUtil.trimEnd）
            match tweak_text_needle(tweak) {
                Some(n) if !n.is_empty() => Some(origin.trim_end_matches(n.as_str()).to_owned()),
                _ => Some(origin.trim_end().to_owned()),
            }
        },
        // InsertIfAbsent / InsertOrUpdate / Merge 等其余类型：对文本字段无意义，忽略
        _ => None,
    }
}

pub async fn do_tweak(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payloads: Vec<MarkerTweakRequest>,
) -> Result<CommonResponse<Vec<MarkerVO>>> {
    auth.require_non_anonymous()?;
    // 写路径与读路径的 hidden_flag 可见性对称：可见集合之外的点位不可
    // 改写/删除/创建（如 MapPunctate 可见 0/1/3，不得改写 flag=2 的 Beta 点位）
    let allowed_flags = _utils::types::allowed_hidden_flags(auth.info.role_id);
    let pg = &db.pg_conn;

    let mut touched_ids: Vec<i64> = Vec::new();
    // Java 的单个 `TweakVo.markerIds` 批次是一个 `@Transactional`：批里任一 marker
    // 被拒（可见性 / 越权设置内容等级 / 乐观锁 / 外键）时整批回滚，不留「前几个
    // 点位已改、history 已写」的中间态。多个 `TweakVo` 之间仍是各自独立的事务
    // （Java `tweakMultiMarkers` 逐个调用 `tweakMarkers`）。
    for payload in payloads {
        // 空 tweaks = 没有要改的字段：跳过整批（round-9 P2）。旧实现会对每个
        // marker 照写一条 history、把 version+1 并失效缓存——调用方只要发一个
        // 空 tweaks 的请求就能无界刷历史表、把别人的表单一直撞「已更新」。
        if payload.tweaks.is_empty() {
            continue;
        }
        let txn = pg.begin().await?;
        // 同批重复的 marker_id 只处理一次（否则同一事务里成倍写 history）。
        let mut seen_markers: std::collections::HashSet<i64> = std::collections::HashSet::new();
        for marker_id in payload.marker_ids.iter() {
            if !seen_markers.insert(*marker_id) {
                continue;
            }
            let m = marker_model::Entity::find_safety_by_id(*marker_id)
                .one(&txn)
                .await?;
            if m.is_none() {
                // 跳过缺失的标记
                continue;
            }
            let m = m.unwrap();
            // 写路径可见性对称：不可见点位对调用者如同不存在
            // （权限拒绝按 Business 而非 Forbidden：真实 403 会触发前端登出，
            // 这里的越权/不可见语义应展示文案而非强制下线）
            if !allowed_flags.contains(&(m.hidden_flag as i32)) {
                return Err(DomainError::Business("无权操作该点位".into()).into());
            }
            // 历史（Java tweakMarkers.saveHistory(TWEAK)）：记录**改写前**原值。
            {
                let ids = [*marker_id];
                let items_before = marker_item_map(&txn, &ids).await?;
                let linkage_before = marker_linkage_map(&txn, &ids).await?;
                let content = marker_history_content(&m, &items_before, Some(&linkage_before));
                super::history::record(
                    &txn,
                    _utils::types::HistoryOperationType::Position,
                    _utils::types::HistoryEditType::Tweak,
                    *marker_id,
                    content,
                    Some(auth.info.id),
                )
                .await?;
            }
            let content = m.content.clone();
            let marker_title = m.marker_title.clone();
            let mut am: marker_model::ActiveModel = m.into();

            // 同一字段的多条 tweak 按顺序链式应用（前一条结果作为下一条的 origin）：
            // 先按字段分组，组内依次 apply（结果传递），避免每条都基于原值导致中间结果丢失。
            let mut groups: Vec<(
                MarkerTweakConfigPropEnum,
                Vec<&_utils::models::marker::MarkerTweakConfig>,
            )> = Vec::new();
            for tweak in payload.tweaks.iter() {
                match groups.iter_mut().find(|(prop, _)| *prop == tweak.prop) {
                    Some((_, list)) => list.push(tweak),
                    None => groups.push((tweak.prop.clone(), vec![tweak])),
                }
            }

            for (prop, tweaks) in groups {
                match prop {
                    MarkerTweakConfigPropEnum::Content => {
                        let mut cur = content.clone();
                        for tweak in tweaks {
                            if let Some(next) = apply_text_tweak(tweak, cur.clone()) {
                                cur = Some(next.clone());
                                am.content = Set(Some(next));
                            }
                        }
                    },
                    MarkerTweakConfigPropEnum::Title => {
                        let mut cur = marker_title.clone();
                        for tweak in tweaks {
                            if let Some(next) = apply_text_tweak(tweak, cur.clone()) {
                                cur = Some(next.clone());
                                am.marker_title = Set(Some(next));
                            }
                        }
                    },
                    MarkerTweakConfigPropEnum::Position => {
                        for tweak in tweaks {
                            if let Some(v) = &tweak.meta.replace {
                                am.position = Set(v.clone());
                            } else if let Some(_utils::models::marker::TweakValue::String(s)) =
                                &tweak.meta.value
                            {
                                // 前端拖拽移动发 meta.value（"x,y" 字符串，与 replace 同语义）
                                am.position = Set(s.clone());
                            }
                        }
                    },
                    MarkerTweakConfigPropEnum::VideoPath => {
                        for tweak in tweaks {
                            if let Some(v) = &tweak.meta.replace {
                                am.video_path = Set(Some(v.clone()));
                            }
                        }
                    },
                    MarkerTweakConfigPropEnum::RefreshTime => {
                        for tweak in tweaks {
                            if let Some(v) = &tweak.meta.value
                                && let Some(i) = tweak_int_value(v)
                            {
                                am.refresh_time = Set(i);
                            }
                        }
                    },
                    MarkerTweakConfigPropEnum::Extra => {
                        for tweak in tweaks {
                            if let Some(map) = &tweak.meta.map {
                                // 用序列化后的 map 完整替换 extra
                                am.extra = Set(Some(serde_json::to_value(map)?));
                            } else if let Some(_utils::models::marker::TweakValue::AnythingMap(m)) =
                                &tweak.meta.value
                            {
                                // 尝试设置任意 JSON 值
                                am.extra = Set(Some(serde_json::to_value(m)?));
                            }
                        }
                    },
                    MarkerTweakConfigPropEnum::HiddenFlag => {
                        for tweak in tweaks {
                            if let Some(val) = &tweak.meta.value
                                && let Some(i) = tweak_int_value(val)
                            {
                                // HiddenFlag 只接受 0..=3；越界值必须拒绝，不能静默
                                // 映射成最宽松的 Visible。
                                let hf = match i {
                                    0 => _utils::types::HiddenFlag::Visible,
                                    1 => _utils::types::HiddenFlag::Hidden,
                                    2 => _utils::types::HiddenFlag::Beta,
                                    3 => _utils::types::HiddenFlag::Suprise,
                                    _ => {
                                        return Err(
                                            DomainError::Business("无效的内容等级".into()).into()
                                        );
                                    },
                                };
                                // 写路径可见性对称：不可借 tweak 把点位改成可见
                                // 集合之外的等级（如 MapPunctate 不可自造 Beta 点位）
                                if !allowed_flags.contains(&(hf as i32)) {
                                    return Err(
                                        DomainError::Business("无权设置该内容等级".into()).into()
                                    );
                                }
                                am.hidden_flag = Set(hf);
                            }
                        }
                    },
                    MarkerTweakConfigPropEnum::ItemList => {
                        for tweak in tweaks {
                            tweak_item_list(&txn, auth.info.id, *marker_id, tweak).await?;
                        }
                    },
                }
            }

            // 文本 / extra 上限（round-10 复检 N-03）：tweak 走的是与 add /
            // update 不同的字段赋值分支，早前没有共用 `ensure_marker_text_sizes`，
            // 于是一条 tweak 就能把 16 MiB 正文写进 marker 并整份复制进 history。
            // 这里在落库前按**最终值**校验一次，覆盖 Content / Title / VideoPath /
            // Extra 四条分支（含链式 tweak 的累积结果）。
            ensure_marker_text_sizes(
                active_text(&am.content),
                active_text(&am.picture),
                active_text(&am.video_path),
                active_extra(&am.extra),
            )?;
            ensure_marker_title(active_text(&am.marker_title))?;
            // 审计字段：修改时设置 update 组（update_time 由 update_safety 刷新）
            am.updater_id = Set(Some(auth.info.id));
            marker_model::Entity::update_safety_strict(am, &txn).await?;
            touched_ids.push(*marker_id);
        }
        txn.commit().await?;
    }
    // 返回被修改 marker 的 VO 列表
    if touched_ids.is_empty() {
        return Ok(CommonResponse::new(Ok(vec![])));
    }
    super::binary_doc::invalidate_doc_cache(db).await;
    super::super::ws::ws_broadcast("MarkerTweaked", serde_json::json!(touched_ids));
    super::super::ws::ws_broadcast_debounced(
        "ItemBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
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
    let item_map = marker_item_map(pg, &touched_ids).await?;
    let mut arr = Vec::new();
    for chunk in touched_ids.chunks(1000) {
        let items = marker_model::Entity::find_safety()
            .filter(marker_model::Column::Id.is_in(chunk))
            .all(pg)
            .await?;
        for it in items {
            arr.push(model_to_vo(it, &item_map, None));
        }
    }
    Ok(CommonResponse::new(Ok(arr)))
}

/// 解析 tweak 的 item_list 元数据为 (item_id, count) 列表。
/// 支持裸数字 id 或 `{"id": n, "count": c}` 对象。
fn parse_item_entries(item_list: &[Option<serde_json::Value>]) -> Vec<(i64, i32)> {
    let mut ret = Vec::new();
    for v in item_list.iter().flatten() {
        match v {
            serde_json::Value::Number(n) => {
                if let Some(id) = n.as_i64() {
                    ret.push((id, 1));
                }
            },
            serde_json::Value::Object(obj) => {
                // 兼容 `id`（tweak 裸 id 对象）与 `itemId`（前端 MarkerItemLinkVo）
                if let Some(id) = obj
                    .get("id")
                    .or_else(|| obj.get("itemId"))
                    .and_then(|x| x.as_i64())
                {
                    let count =
                        obj.get("count")
                            .and_then(|x| x.as_i64())
                            .unwrap_or(1)
                            .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
                    ret.push((id, count));
                }
            },
            _ => {},
        }
    }
    ret
}

/// 批量调整某 marker 的 item 关联（marker_item_link 表）。
/// 支持的调整类型：Append / Prepend（仅插入缺失条目，去重）、
/// InsertIfAbsent / InsertOrUpdate / Merge / Update（追加或更新 count）、
/// Replace（整表替换）、RemoveLeft / RemoveRight（移除列出的关联）、
/// TrimLeft / TrimRight（只保留列出的关联）。
async fn tweak_item_list<C: sea_orm::ConnectionTrait + Send + Sync>(
    db: &C,
    operator_id: i64,
    marker_id: i64,
    tweak: &_utils::models::marker::MarkerTweakConfig,
) -> Result<()> {
    use _utils::models::marker::{MarkerTweakConfigTypeEnum, TweakMeta};

    let TweakMeta {
        item_list: Some(item_list),
        ..
    } = &tweak.meta
    else {
        return Ok(());
    };
    let entries = parse_item_entries(item_list);
    if entries.is_empty() {
        return Ok(());
    }

    let existing = mil_model::Entity::find_safety()
        .filter(mil_model::Column::MarkerId.eq(marker_id))
        .all(db)
        .await?;
    let mut existing_map: std::collections::HashMap<i64, mil_model::Model> =
        existing.into_iter().map(|l| (l.item_id, l)).collect();

    match tweak.marker_tweak_config_type {
        MarkerTweakConfigTypeEnum::Replace => {
            // 软删现有全部关联，然后插入新列表
            for (_item_id, mut link) in existing_map.drain() {
                // 审计字段：软删也是修改，设置 update 组（Model 原值随 into() 落库）
                link.updater_id = Some(operator_id);
                mil_model::Entity::delete_safety(link.into())?
                    .exec(db)
                    .await?;
            }
            for (item_id, count) in entries {
                insert_item_link(db, operator_id, marker_id, item_id, count).await?;
            }
        },
        // 删除列出的条目：itemList 侧的 removeItem（Java `applyRemoveItemListItem`）
        // 与文本侧的 RemoveLeft/RemoveRight 同语义——本请求列出的 item 一律软删。
        MarkerTweakConfigTypeEnum::RemoveItem
        | MarkerTweakConfigTypeEnum::RemoveLeft
        | MarkerTweakConfigTypeEnum::RemoveRight => {
            for (item_id, _count) in entries {
                if let Some(mut link) = existing_map.remove(&item_id) {
                    // 审计字段：软删也是修改，设置 update 组（Model 原值随 into() 落库）
                    link.updater_id = Some(operator_id);
                    mil_model::Entity::delete_safety(link.into())?
                        .exec(db)
                        .await?;
                }
            }
        },
        // Append / Prepend：仅插入缺失条目（去重），已存在的不动。
        // marker_item_link 无排序列，Prepend 与 Append 落库结果等价（顺序由查询方决定）。
        MarkerTweakConfigTypeEnum::Append | MarkerTweakConfigTypeEnum::Prepend => {
            for (item_id, count) in entries {
                if !existing_map.contains_key(&item_id) {
                    insert_item_link(db, operator_id, marker_id, item_id, count).await?;
                }
            }
        },
        // 只保留列出的条目：itemList 侧的 preserveItem（Java `applyPreserveItemListItem`）
        // 与文本侧的 TrimLeft/TrimRight 同语义——不在列表里的关联一律软删。
        MarkerTweakConfigTypeEnum::PreserveItem
        | MarkerTweakConfigTypeEnum::TrimLeft
        | MarkerTweakConfigTypeEnum::TrimRight => {
            let keep: HashSet<i64> = entries.iter().map(|(id, _)| *id).collect();
            for (item_id, link) in existing_map.iter() {
                if !keep.contains(item_id) {
                    let mut lam: mil_model::ActiveModel = link.clone().into();
                    // 审计字段：软删也是修改，设置 update 组
                    lam.updater_id = Set(Some(operator_id));
                    mil_model::Entity::delete_safety(lam)?.exec(db).await?;
                }
            }
        },
        // InsertIfAbsent / InsertOrUpdate / Merge / Update：
        // 追加或更新 count；InsertIfAbsent 对已存在条目跳过。
        // 其余类型（ReplaceRegex 等）对 item 列表无意义，忽略。
        MarkerTweakConfigTypeEnum::InsertIfAbsent
        | MarkerTweakConfigTypeEnum::InsertOrUpdate
        | MarkerTweakConfigTypeEnum::Merge
        | MarkerTweakConfigTypeEnum::Update => {
            for (item_id, count) in entries {
                if let Some(link) = existing_map.get(&item_id) {
                    // 已存在：仅 InsertIfAbsent 跳过；其余更新 count
                    if matches!(
                        tweak.marker_tweak_config_type,
                        MarkerTweakConfigTypeEnum::InsertIfAbsent
                    ) {
                        continue;
                    }
                    let mut am: mil_model::ActiveModel = link.clone().into();
                    am.count = Set(count);
                    // 审计字段：修改时设置 update 组
                    am.updater_id = Set(Some(operator_id));
                    mil_model::Entity::update_safety_strict(am, db).await?;
                } else {
                    insert_item_link(db, operator_id, marker_id, item_id, count).await?;
                }
            }
        },
        _ => {},
    }
    Ok(())
}

async fn insert_item_link<C: sea_orm::ConnectionTrait>(
    db: &C,
    operator_id: i64,
    marker_id: i64,
    item_id: i64,
    count: i32,
) -> Result<()> {
    let now = Utc::now().naive_utc();
    let am = mil_model::ActiveModel {
        version: Set(1),
        // id 为 IDENTITY 列：NotSet 走自增，避免多条插入共用 id=0 撞主键
        id: sea_orm::ActiveValue::NotSet,
        // 审计字段：新增时 create/update 两组全部设置
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(operator_id)),
        updater_id: Set(Some(operator_id)),
        del_flag: Set(false),
        item_id: Set(item_id),
        marker_id: Set(marker_id),
        count: Set(count),
    };
    mil_model::Entity::insert(am).exec(db).await?;
    Ok(())
}

/// itemList 按 itemId 去重，同 itemId 保留最后一次、保持首次出现的位置。
/// Java 的两参 `Collectors.toMap` 遇重复直接抛异常（500）；这里有意更宽容。
fn dedup_item_entries(entries: Vec<(i64, i32)>) -> Vec<(i64, i32)> {
    let mut order: Vec<i64> = Vec::new();
    let mut map: std::collections::HashMap<i64, i32> = std::collections::HashMap::new();
    for (item_id, count) in entries {
        if !map.contains_key(&item_id) {
            order.push(item_id);
        }
        map.insert(item_id, count);
    }
    order.into_iter().map(|id| (id, map[&id])).collect()
}

/// Java `JsonUtils.merge`：新数据中为 null 的键从旧数据删除，其余替换；
/// 新数据整体缺省（None）时返回 None（落库为 NULL——Java 对 null 的 extra
/// 同样整体清空，只是存成 `{}`）。
fn merge_extra(
    old: Option<serde_json::Value>,
    new: Option<&std::collections::HashMap<String, Option<serde_json::Value>>>,
) -> Option<serde_json::Value> {
    let new = new?;
    let mut obj = old.and_then(|v| v.as_object().cloned()).unwrap_or_default();
    for (k, v) in new {
        match v {
            Some(val) => {
                obj.insert(k.clone(), val.clone());
            },
            None => {
                obj.remove(k);
            },
        }
    }
    Some(serde_json::Value::Object(obj))
}

/// 点位实体的历史内容序列化（Java `MarkerDto` 的 camelCase JSON 形态）。
///
/// 字段集对齐 Java `MarkerDto`（version/id/审计组/markerStamp/markerTitle/
/// position/itemList/content/picture/markerCreatorId/pictureCreatorId/
/// videoPath/refreshTime/hiddenFlag/extra/linkageId），score 生成端的
/// 字段级 diff 按这些键比较（忽略 version/id/markerCreatorId/
/// pictureCreatorId/itemList/log）。
fn marker_history_content(
    m: &marker_model::Model,
    item_map: &std::collections::HashMap<i64, Vec<MarkerItemLinkVo>>,
    linkage_map: Option<&std::collections::HashMap<i64, String>>,
) -> String {
    serde_json::to_string(&serde_json::json!({
        "version": m.version,
        "id": m.id,
        "creatorId": m.creator_id,
        "createTime": m.create_time.and_utc().timestamp_millis(),
        "updaterId": m.updater_id,
        "updateTime": m.update_time.map(|dt| dt.and_utc().timestamp_millis()),
        "markerStamp": m.marker_stamp,
        "markerTitle": m.marker_title,
        "position": m.position,
        "itemList": item_map.get(&m.id).cloned().unwrap_or_default(),
        "content": m.content,
        "picture": m.picture,
        "markerCreatorId": m.marker_creator_id,
        "pictureCreatorId": m.picture_creator_id,
        "videoPath": m.video_path,
        "refreshTime": m.refresh_time,
        "hiddenFlag": m.hidden_flag as i32,
        "extra": m.extra,
        "linkageId": linkage_map.and_then(|l| l.get(&m.id).cloned()),
    }))
    .unwrap_or_default()
}

pub async fn do_add_single(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: MarkerAddRequest,
) -> Result<CommonResponse<i64>> {
    auth.require_non_anonymous()?;
    // 入参校验先于任何查询：坐标缺失 / 非法的新增直接拒绝，不落任何行
    // （Java 同请求因 `marker.position` NOT NULL 约束失败回滚，同样建不出点位）。
    let position = validate_add_position(payload.position.as_deref())?;
    // 文本字段大小上限（round-9 P2）：与 update 同口径，避免 16 MiB 的 content
    // 直接落库并被后续每次写复制进 history。
    ensure_marker_text_sizes(
        payload.content.as_ref(),
        payload.picture.as_ref(),
        payload.video_path.as_ref(),
        payload.extra.as_ref(),
    )?;
    ensure_marker_title(Some(&payload.marker_title))?;
    // 写路径可见性对称：不可自造可见集合之外的点位（如 MapPunctuate 不可
    // 创建 flag=2 的 Beta 点位）。hiddenFlag 缺省 / null 时按 Java 语义落
    // 默认等级 Visible(0)。
    let allowed_flags = _utils::types::allowed_hidden_flags(auth.info.role_id);
    if !allowed_flags.contains(&(payload.hidden_flag as i32)) {
        return Err(DomainError::Business("无权创建该内容等级的点位".into()).into());
    }
    let now = Utc::now().naive_utc();
    let pg = &db.pg_conn;

    let active = marker_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        // 审计字段：新增时 create/update 两组全部设置
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(auth.info.id)),
        updater_id: Set(Some(auth.info.id)),
        del_flag: Set(false),

        // 保留字段：业务默认空字符串（仅兼容历史数据读取）
        marker_stamp: Set(Some(String::new())),
        marker_title: Set(Some(payload.marker_title)),
        position: Set(position),
        content: Set(payload.content.or(Some(String::new()))),
        picture: Set(payload.picture),
        // Java createMarker（2026-08-13 修复后）：markerCreatorId 恒为当前
        // 登录用户，请求体携带的值被忽略（匿名令牌已被上方守卫拒绝）。
        marker_creator_id: Set(auth.info.id),
        picture_creator_id: Set(payload.picture_creator_id),
        video_path: Set(payload.video_path),
        refresh_time: Set(payload.refresh_time.unwrap_or(0)),
        hidden_flag: Set(payload.hidden_flag),
        extra: Set(payload
            .extra
            .map(|m| serde_json::to_value(m).unwrap_or(serde_json::json!({})))),
    };

    // Java `createMarker` 是 `@Transactional`：点位行与 item_list 关联一起落库或
    // 一起回滚——itemId 不存在时不能留下一个没有任何关联的孤儿点位。
    let txn = pg.begin().await?;
    let res = active.insert(&txn).await?;
    // item_list 落库（parse_item_entries 支持裸数字 / {id|itemId, count}）；
    // 同一 itemId 重复提交时取最后一次——Java 的两参 Collectors.toMap 遇到
    // 重复会抛 IllegalStateException（500），这里有意更宽容。
    for (item_id, count) in dedup_item_entries(parse_item_entries(&payload.item_list)) {
        insert_item_link(&txn, auth.info.id, res.id, item_id, count).await?;
    }
    txn.commit().await?;
    super::binary_doc::invalidate_doc_cache(db).await;
    // 直接返回裸 id，前端期望 data 为 number
    super::super::ws::ws_broadcast("MarkerAdded", serde_json::json!(res.id));
    // 对齐 Java `MarkerController.createMarker`：仅清 item + marker 缓存，
    // 不触发 `MarkerLinkageBinaryPurged`（新建点位尚未产生关联）。
    super::super::ws::ws_broadcast_debounced(
        "ItemBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    super::super::ws::ws_broadcast_debounced(
        "MarkerBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(res.id)))
}

/// 单个点位文本字段的字节上限（round-9 P2）：`content` / `picture` / `videoPath` 在库里是 TEXT，写路径原先没有上限——16 MiB 的请求体能塞满一行，再被每次 update/tweak 复制进 `history`（TEXT，无保留策略），容易把表撑爆。64 KiB 足以覆盖真实点位描述（线上极值约 10 KB）。
const MARKER_TEXT_FIELD_MAX_BYTES: usize = 64 * 1024;

/// 单个点位 `extra` JSON 的字节上限（round-9 P2）：`extra` 是 `jsonb`，写路径
/// 原先只按请求体大小（16 MiB）兜底，一个点位就能塞进数 MB 的结构化数据，
/// 且每次 update/tweak 都会把它整份复制进 `history.content`。
const MARKER_EXTRA_MAX_BYTES: usize = 16 * 1024;

/// 点位标题上限（round-10 N-14）：`marker_title` 是 `VARCHAR(255)`，超长会以
/// PG `22001` 失败并回成通用「请求失败」。按**字符数**（PG varchar 的计数口径）
/// 校验，超限给业务文案。
const MARKER_TITLE_MAX_CHARS: usize = 255;

/// 取 `ActiveModel` 里**本次要写入**的文本值（用于落库前的大小校验）。
///
/// 只认 `Set`：`Unchanged` 是库里的存量值（可能是上限引入之前、或 Java 侧
/// 写入的超限行）——若也校验它，那些行连「只改 hiddenFlag / position」的
/// tweak 都会被拒，等于无法再维护（round-10 N-14）。
fn active_text(value: &sea_orm::ActiveValue<Option<String>>) -> Option<&String> {
    match value {
        sea_orm::ActiveValue::Set(Some(text)) => Some(text),
        _ => None,
    }
}

/// 取 `ActiveModel` 里本次要写入的 JSON 值（同样只认 `Set`，理由同上）。
fn active_extra(
    value: &sea_orm::ActiveValue<Option<serde_json::Value>>,
) -> Option<&serde_json::Value> {
    match value {
        sea_orm::ActiveValue::Set(Some(json)) => Some(json),
        _ => None,
    }
}

/// 校验点位标题（`marker_title` 为 `VARCHAR(255)`，按字符数）。
fn ensure_marker_title(title: Option<&String>) -> Result<()> {
    if let Some(title) = title
        && title.chars().count() > MARKER_TITLE_MAX_CHARS
    {
        return Err(DomainError::Business(format!(
            "title 超过长度上限（{MARKER_TITLE_MAX_CHARS} 字符），请精简后再试"
        ))
        .into());
    }
    Ok(())
}

/// 校验点位文本字段大小；超限按业务错误拒绝（而不是让 DB 报 22001）。
fn ensure_marker_text_sizes<Extra: serde::Serialize>(
    content: Option<&String>,
    picture: Option<&String>,
    video_path: Option<&String>,
    extra: Option<&Extra>,
) -> Result<()> {
    if let Some(extra) = extra {
        // 序列化长度等价于落库的字节量级（jsonb 会压缩键名但不改数量级）。
        let bytes = serde_json::to_string(extra).map_or(usize::MAX, |text| text.len());
        if bytes > MARKER_EXTRA_MAX_BYTES {
            return Err(DomainError::Business(format!(
                "extra 超过大小上限（{} KiB），请精简后再试",
                MARKER_EXTRA_MAX_BYTES / 1024
            ))
            .into());
        }
    }
    for (field, value) in [
        ("content", content),
        ("picture", picture),
        ("videoPath", video_path),
    ] {
        if let Some(value) = value
            && value.len() > MARKER_TEXT_FIELD_MAX_BYTES
        {
            return Err(DomainError::Business(format!(
                "{field} 超过大小上限（{} KiB），请精简后再试",
                MARKER_TEXT_FIELD_MAX_BYTES / 1024
            ))
            .into());
        }
    }
    Ok(())
}

pub async fn do_update_single(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: MarkerUpdateData,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;

    // Java：id 缺省 / 点位不存在时 buildMarkerDto 得到 null，随后 NPE（HTTP
    // 500）；本实现不复制该崩溃，统一走乐观锁分支的同文案报错。
    let Some(id) = payload.id else {
        return Err(DomainError::Business(MARKER_STALE_MESSAGE.into()).into());
    };
    let m = marker_model::Entity::find_safety_by_id(id).one(pg).await?;
    let Some(m) = m else {
        return Err(DomainError::Business(MARKER_STALE_MESSAGE.into()).into());
    };
    // 写路径可见性对称：不可见点位不可改写，也不可借更新把点位改成可见
    // 集合之外的等级（改写与新建同一套 hidden_flag 门槛）。请求未携带
    // hiddenFlag（Java 跳过 null 字段）时只校验点位自身的可见性。
    let allowed_flags = _utils::types::allowed_hidden_flags(auth.info.role_id);
    if !allowed_flags.contains(&(m.hidden_flag as i32))
        || payload
            .hidden_flag
            .is_some_and(|flag| !allowed_flags.contains(&(flag as i32)))
    {
        return Err(DomainError::Business("无权操作该点位".into()).into());
    }
    // 文本字段大小上限（round-9 P2）：放进 history 之前先拒绝超大内容。
    ensure_marker_text_sizes(
        payload.content.as_ref(),
        payload.picture.as_ref(),
        payload.video_path.as_ref(),
        payload.extra.as_ref(),
    )?;
    ensure_marker_title(payload.marker_title.as_ref())?;
    let old_extra = m.extra.clone();
    let old_version = m.version;
    // 乐观锁（Java @Version）：携带版本时先比对当前库内版本，冲突同文案报错；
    // update_safety_strict 的 version 条件更新兜底并发窗口。
    if let Some(v) = payload.version
        && v != old_version
    {
        return Err(DomainError::Business(MARKER_STALE_MESSAGE.into()).into());
    }
    // Java updateMarker 带 @Transactional：history 行、点位行与物品关联要么
    // 一起提交，要么都不落库——被乐观锁拒绝的更新不会留下孤儿 history。
    let txn = pg.begin().await?;
    // 历史（Java updateMarker.saveHistory）：记录**变更前**状态。
    {
        let items_before = marker_item_map(&txn, std::slice::from_ref(&id)).await?;
        let linkage_before = marker_linkage_map(&txn, std::slice::from_ref(&id)).await?;
        let content = marker_history_content(&m, &items_before, Some(&linkage_before));
        super::history::record(
            &txn,
            _utils::types::HistoryOperationType::Position,
            _utils::types::HistoryEditType::Modified,
            id,
            content,
            Some(auth.info.id),
        )
        .await?;
    }
    let mut am: marker_model::ActiveModel = m.into();

    if let Some(content) = payload.content {
        am.content = Set(Some(content));
    }
    // Java JsonUtils.merge：新数据中为 null 的键从旧数据删除，其余替换；新数据
    // 整体缺省时写 NULL（Java 对 null 的 extra 同样整体清空）。
    am.extra = Set(merge_extra(old_extra, payload.extra.as_ref()));
    if let Some(v) = payload.version {
        am.version = Set(v);
    }
    // Java `update(entity, wrapper)` 跳过 null 字段：请求里缺省 / null 的
    // markerTitle / position / hiddenFlag / picture / pictureCreatorId 保持
    // 库中原值。
    if let Some(marker_title) = payload.marker_title {
        am.marker_title = Set(Some(marker_title));
    }
    if let Some(position) = payload.position {
        am.position = Set(position);
    }
    if let Some(hidden_flag) = payload.hidden_flag {
        am.hidden_flag = Set(hidden_flag);
    }
    if let Some(picture) = payload.picture {
        am.picture = Set(Some(picture));
    }
    if let Some(picture_creator_id) = payload.picture_creator_id {
        am.picture_creator_id = Set(Some(picture_creator_id));
    }
    if let Some(refresh_time) = payload.refresh_time {
        am.refresh_time = Set(refresh_time);
    }
    if let Some(video_path) = payload.video_path {
        am.video_path = Set(Some(video_path));
    }

    // 审计字段：修改时设置 update 组（update_time 由 update_safety 刷新）
    am.updater_id = Set(Some(auth.info.id));
    marker_model::Entity::update_safety_strict(am, &txn).await?;

    // item_list 全量替换（先删后插）：请求体显式提交了 itemList 才动关联——
    // 编辑表单始终携带完整列表，空列表视为清空全部关联；缺省 / null 保持
    // 现有关联不动（Java saveMarkers 对 null 的 itemList 不做删除，否则一份
    // 不带 itemList 的局部更新会悄悄抹掉点位的全部物品）。与点位行同事务，
    // 失败整体回滚，避免留下半更新状态（点位已改、关联已丢）。
    if let Some(item_list) = payload.item_list {
        let existing = mil_model::Entity::find_safety()
            .filter(mil_model::Column::MarkerId.eq(id))
            .all(&txn)
            .await?;
        for mut link in existing {
            // 审计字段：软删也是修改，设置 update 组（Model 原值随 into() 落库）
            link.updater_id = Some(auth.info.id);
            mil_model::Entity::delete_safety(link.into())?
                .exec(&txn)
                .await?;
        }
        for (item_id, count) in dedup_item_entries(parse_item_entries(&item_list)) {
            insert_item_link(&txn, auth.info.id, id, item_id, count).await?;
        }
    }
    txn.commit().await?;

    super::binary_doc::invalidate_doc_cache(db).await;
    super::super::ws::ws_broadcast("MarkerUpdated", serde_json::json!(id));
    super::super::ws::ws_broadcast_debounced(
        "ItemBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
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
    Ok(CommonResponse::new(Ok(true)))
}

/// Java `MarkerService.searchMarkerId` 的等价实现（对齐契约）：
/// - areaIdList / itemIdList / typeIdList 三条件**互斥**，并存即报「条件冲突」；
/// - 过滤发生在 **item.hidden_flag**（物品可见性），Java 不在此步过滤点位可见性；
/// - 无任何条件、或物品集为空时返回**空列表**（Java 不做全量回退）；
/// - 最终经 marker_item_link 映射为点位 ID（去重、升序）。
async fn search_marker_ids(
    db: &sea_orm::DatabaseConnection,
    auth: &AuthInfo,
    payload: &MarkerFilterRequest,
) -> Result<Vec<i64>> {
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);

    let is_area = payload.area_id_list.as_ref().is_some_and(|v| !v.is_empty());
    let is_item = payload.item_id_list.as_ref().is_some_and(|v| !v.is_empty());
    let is_type = payload.type_id_list.as_ref().is_some_and(|v| !v.is_empty());
    if (is_area && is_item) || (is_area && is_type) || (is_type && is_item) {
        return Err(DomainError::Business("条件冲突".into()).into());
    }
    if !is_area && !is_item && !is_type {
        return Ok(vec![]);
    }

    // 三互斥条件下确定参与映射的物品 ID 集合（均带 item.hidden_flag 过滤）
    let mut item_id_set: HashSet<i64> = HashSet::new();
    if is_area || is_item {
        let source_ids: Vec<i64> = if is_area {
            payload.area_id_list.as_deref().unwrap_or_default().to_vec()
        } else {
            payload.item_id_list.as_deref().unwrap_or_default().to_vec()
        };
        let column = if is_area {
            item_model::Column::AreaId
        } else {
            item_model::Column::Id
        };
        for chunk in source_ids.chunks(1000) {
            for it in item_model::Entity::find_safety()
                .filter(column.is_in(chunk))
                .filter(item_model::Column::HiddenFlag.is_in(allowed.clone()))
                .select_only()
                .column(item_model::Column::Id)
                .into_tuple::<i64>()
                .all(db)
                .await?
            {
                item_id_set.insert(it);
            }
        }
    } else {
        // typeIdList → item_type_link → item（Java：类型映射为空直接返回空列表）
        let type_ids = payload.type_id_list.as_deref().unwrap_or_default();
        let mut linked: HashSet<i64> = HashSet::new();
        for chunk in type_ids.chunks(1000) {
            for it in itl_model::Entity::find_safety()
                .filter(itl_model::Column::TypeId.is_in(chunk))
                .select_only()
                .column(itl_model::Column::ItemId)
                .into_tuple::<i64>()
                .all(db)
                .await?
            {
                linked.insert(it);
            }
        }
        if linked.is_empty() {
            return Ok(vec![]);
        }
        let linked_vec: Vec<i64> = linked.into_iter().collect();
        for chunk in linked_vec.chunks(1000) {
            for it in item_model::Entity::find_safety()
                .filter(item_model::Column::Id.is_in(chunk))
                .filter(item_model::Column::HiddenFlag.is_in(allowed.clone()))
                .select_only()
                .column(item_model::Column::Id)
                .into_tuple::<i64>()
                .all(db)
                .await?
            {
                item_id_set.insert(it);
            }
        }
    }

    if item_id_set.is_empty() {
        return Ok(vec![]);
    }
    let mut marker_ids: HashSet<i64> = HashSet::new();
    let item_vec: Vec<i64> = item_id_set.into_iter().collect();
    for chunk in item_vec.chunks(1000) {
        for marker_id in mil_model::Entity::find_safety()
            .filter(mil_model::Column::ItemId.is_in(chunk))
            .select_only()
            .column(mil_model::Column::MarkerId)
            .into_tuple::<i64>()
            .all(db)
            .await?
        {
            marker_ids.insert(marker_id);
        }
    }
    // 点位自身也按角色可见性收窄（隐藏/测试服点位 ID 不得经 searchMarkerId
    // 暴露给低权限角色；Java 只滤 item.hidden_flag，但本仓库的可见性模型要求
    // 点位侧对称过滤）。
    let marker_ids: Vec<i64> = marker_ids.into_iter().collect();
    let mut visible_ids: Vec<i64> = Vec::new();
    for chunk in marker_ids.chunks(1000) {
        for marker_id in marker_model::Entity::find_safety()
            .filter(marker_model::Column::Id.is_in(chunk))
            .filter(marker_model::Column::HiddenFlag.is_in(allowed.clone()))
            .select_only()
            .column(marker_model::Column::Id)
            .into_tuple::<i64>()
            .all(db)
            .await?
        {
            visible_ids.push(marker_id);
        }
    }
    visible_ids.sort_unstable();
    Ok(visible_ids)
}

pub async fn do_get_id(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: MarkerFilterRequest,
) -> Result<CommonResponse<Vec<i64>>> {
    let db = &db.pg_conn;
    // Java searchMarkerId：条件互斥 + 物品侧可见性过滤 + 空条件返回空列表。
    // 点位侧同样按角色可见性收窄——`search_marker_ids` 末段对 marker.hidden_flag
    // 做了对称过滤（Java 只滤 item.hidden_flag；本仓库的有意偏离，防止隐藏 /
    // 测试服点位 ID 经本接口暴露给低权限角色；round-8 P3-04 更正注释）。
    let ids = search_marker_ids(db, &auth, &payload).await?;
    Ok(CommonResponse::new(Ok(ids)))
}

pub async fn do_get_list_by_info(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: MarkerFilterRequest,
) -> Result<CommonResponse<Vec<MarkerVO>>> {
    let db = &db.pg_conn;
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);

    // Java searchMarker = searchMarkerId + listMarkerById：
    // 先按条件（物品侧过滤）取点位 ID，再按点位可见性载入详情。
    let ids = search_marker_ids(db, &auth, &payload).await?;
    if ids.is_empty() {
        return Ok(CommonResponse::new(Ok(vec![])));
    }

    // Chunk the IDs to avoid exceeding sqlx's 65535 parameter limit
    // (104K markers would create 104K bind params).
    let item_map = marker_item_map(db, &ids).await?;
    let linkage_map = marker_linkage_map(db, &ids).await?;
    let mut user_ids: HashSet<i64> = HashSet::new();
    let mut arr = Vec::new();
    for chunk in ids.chunks(10000) {
        let items = marker_model::Entity::find_safety()
            .filter(marker_model::Column::Id.is_in(chunk))
            .filter(marker_model::Column::HiddenFlag.is_in(allowed.clone()))
            .all(db)
            .await?;
        user_ids.extend(items.iter().filter_map(|m| m.creator_id));
        user_ids.extend(items.iter().filter_map(|m| m.updater_id));
        for it in items {
            arr.push(model_to_vo(it, &item_map, Some(&linkage_map)));
        }
    }
    let users = super::sys_user_map(db, &user_ids, auth.info.role_id).await?;
    Ok(CommonResponse::new(Ok(arr)).with_users(users))
}

pub async fn do_get_list_by_id(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: Vec<i64>,
) -> Result<CommonResponse<Vec<MarkerVO>>> {
    const MAX_BATCH: usize = 1000;
    if payload.len() > MAX_BATCH {
        {
            return Err(DomainError::Business(format!(
                "batch too large: {} > {}",
                payload.len(),
                MAX_BATCH
            ))
            .into());
        }
    }

    let db = &db.pg_conn;
    if payload.is_empty() {
        return Ok(CommonResponse::new(Ok(vec![])));
    }
    // 越权 ID 与关联有效性过滤（Java `MarkerMapper.xml`
    // `selectListWithLargeInFilterByHiddenFlag`）。
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);
    let allowed_vals: Vec<sea_orm::Value> = allowed.iter().copied().map(Into::into).collect();
    let valid_ids_subquery = valid_marker_ids_query(&allowed_vals, Some(&payload));

    let items = marker_model::Entity::find_safety()
        .filter(marker_model::Column::Id.in_subquery(valid_ids_subquery))
        .filter(marker_model::Column::HiddenFlag.is_in(allowed))
        .all(db)
        .await?;
    let ids: Vec<i64> = items.iter().map(|m| m.id).collect();
    let item_map = marker_item_map(db, &ids).await?;
    let linkage_map = marker_linkage_map(db, &ids).await?;
    let mut user_ids: HashSet<i64> = items.iter().filter_map(|m| m.creator_id).collect();
    user_ids.extend(items.iter().filter_map(|m| m.updater_id));
    let mut arr = Vec::with_capacity(items.len());
    for it in items {
        arr.push(model_to_vo(it, &item_map, Some(&linkage_map)));
    }
    let users = super::sys_user_map(db, &user_ids, auth.info.role_id).await?;
    Ok(CommonResponse::new(Ok(arr)).with_users(users))
}

/// Java `MarkerMapper.xml` 的 `valid_id_list`：至少存在一条**未删**的
/// `marker_item_link` 指向未删且对该角色可见的 `item`、且该物品所属 `area`
/// 未删且可见的点位 ID。
///
/// 关于 `marker_item_link` 的软删谓词：XML 里字面上没有写 `mil.del_flag`，
/// 但 Java 的 `MarkerItemLink` 继承 `BaseEntity`，其 `delFlag` 带
/// `@TableLogic(value = "false", delval = "true")` —— MyBatis-Plus 会给**所有**
/// 走该 mapper 的查询自动追加 `del_flag = false`。所以语义上它确实过滤了软删
/// 关联行；此处必须同样过滤，否则会多导出「只有已删关联」的点位（实测：不过
/// 滤得 102,122 条，过滤后得 Java 同款的 101,920 条）。
///
/// `ids` 为 `Some` 时再按点位 ID 收窄（`selectListWithLargeInFilterByHiddenFlag`），
/// `None` 即全量（`selectPageFilterByHiddenFlag`）。
///
/// `marker_doc` 的档案端点（`list_markers` / `list_diff_snapshot`）必须复用这一份
/// 口径：Java 的两个 marker select 共用同一个 `valid_id_list` CTE，档案端点经
/// `searchMarker(areaIdList = 全部地区)` 走的也是这段 SQL。曾经的实现只在 JSON
/// 端点用了本函数、档案端点自行 join `marker_item_link ⋈ item` 而漏掉 area，
/// 于是 area 已删除的点位会被写进档案。
pub(crate) fn valid_marker_ids_query(
    allowed: &[sea_orm::Value],
    ids: Option<&[i64]>,
) -> sea_orm::sea_query::SelectStatement {
    use sea_orm::ExprTrait;
    let mut query = sea_orm::sea_query::Query::select()
        .distinct()
        .column((mil_model::Entity, mil_model::Column::MarkerId))
        .from(mil_model::Entity)
        // `mil.del_flag = false`：Java 侧由 `@TableLogic` 自动追加（见上方注释）。
        .and_where(Expr::col((mil_model::Entity, mil_model::Column::DelFlag)).eq(false))
        .inner_join(
            item_model::Entity,
            Expr::col((item_model::Entity, item_model::Column::Id))
                .equals((mil_model::Entity, mil_model::Column::ItemId))
                .and(Expr::col((item_model::Entity, item_model::Column::DelFlag)).eq(false)),
        )
        .inner_join(
            area_model::Entity,
            Expr::col((area_model::Entity, area_model::Column::Id))
                .equals((item_model::Entity, item_model::Column::AreaId))
                .and(Expr::col((area_model::Entity, area_model::Column::DelFlag)).eq(false)),
        )
        .and_where(
            Expr::col((item_model::Entity, item_model::Column::HiddenFlag)).is_in(allowed.to_vec()),
        )
        .and_where(
            Expr::col((area_model::Entity, area_model::Column::HiddenFlag)).is_in(allowed.to_vec()),
        )
        .to_owned();
    if let Some(ids) = ids {
        query.and_where(
            Expr::col((mil_model::Entity, mil_model::Column::MarkerId)).is_in(ids.to_vec()),
        );
    }
    query
}

pub async fn do_get_page(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: Pagination,
) -> Result<CommonResponse<MarkerListResponse>> {
    let db = &db.pg_conn;
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);

    // 分页（Java PageSearchDto：current=0、size=10；MyBatis-Plus `size<0` 不拼
    // LIMIT —— Rust 用 MAX_PAGE_SIZE 防护上限封顶，登记偏离）。
    let win = payload.resolve();

    // 可见性（Java selectPageFilterByHiddenFlag：valid_id_list 联表 + 点位自身的
    // hidden_flag / del_flag 谓词）：分页与计数同口径过滤，与 list_byid 一致。
    // 注：Java 的该接口实测返回 500（MarkerMapper.xml 里 `selectPageFilterByHiddenFlag`
    // 的 `${ew.customSqlSegment}` 之后直接接 `marker.hidden_flag`，缺 `and`），本仓库
    // 按该 SQL 的语义实现、不复刻 Java 的 500 崩溃。
    let allowed_vals: Vec<sea_orm::Value> = allowed.iter().copied().map(Into::into).collect();
    let valid_ids_subquery = valid_marker_ids_query(&allowed_vals, None);
    let query = marker_model::Entity::find_safety()
        .filter(marker_model::Column::Id.in_subquery(valid_ids_subquery))
        .filter(marker_model::Column::HiddenFlag.is_in(allowed));
    let total = query.clone().count(db).await?;
    let items = query.limit(win.limit).offset(win.offset).all(db).await?;

    let ids: Vec<i64> = items.iter().map(|m| m.id).collect();
    let item_map = marker_item_map(db, &ids).await?;
    let linkage_map = marker_linkage_map(db, &ids).await?;
    let mut user_ids: HashSet<i64> = items.iter().filter_map(|m| m.creator_id).collect();
    user_ids.extend(items.iter().filter_map(|m| m.updater_id));
    let mut arr = Vec::with_capacity(items.len());
    for it in items {
        arr.push(model_to_vo(it, &item_map, Some(&linkage_map)));
    }
    let users = super::sys_user_map(db, &user_ids, auth.info.role_id).await?;
    Ok(CommonResponse::new(Ok(MarkerListResponse {
        total: total as usize,
        size: Some(win.size),
        items: arr,
    }))
    .with_users(users))
}

pub async fn do_delete(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    id: i64,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;
    // 写路径可见性对称：可见集合之外的点位不可删除（整个操作失败，不静默跳过）
    let allowed_flags = _utils::types::allowed_hidden_flags(auth.info.role_id);
    // Java deleteMarker：不存在的 id 同样返回 true（0 行删除）。
    // 软删本体 + item 关联 + 连线包单一事务：级联逐行写入中途失败不能留下
    // 「点位已删、连线还在」的半删状态。
    let txn = pg.begin().await?;
    if let Some(m) = marker_model::Entity::find_safety_by_id(id)
        .one(&txn)
        .await?
    {
        if !allowed_flags.contains(&(m.hidden_flag as i32)) {
            return Err(DomainError::Business("无权操作该点位".into()).into());
        }
        // 历史（Java deleteMarker.saveHistory）：在删除事务内记录**删除前**状态，
        // 避免后续级联失败回滚时遗留孤立的 Deleted 历史行。
        {
            let items_before = marker_item_map(&txn, std::slice::from_ref(&id)).await?;
            let linkage_before = marker_linkage_map(&txn, std::slice::from_ref(&id)).await?;
            let content = marker_history_content(&m, &items_before, Some(&linkage_before));
            super::history::record(
                &txn,
                _utils::types::HistoryOperationType::Position,
                _utils::types::HistoryEditType::Deleted,
                id,
                content,
                Some(auth.info.id),
            )
            .await?;
        }
        let mut am: marker_model::ActiveModel = m.into();
        am.del_flag = Set(true);
        // 审计字段：软删也是修改，设置 update 组
        am.updater_id = Set(Some(auth.info.id));
        marker_model::Entity::delete_safety(am)?.exec(&txn).await?;
    }
    // 级联软删该 marker 的 item 关联
    let item_links = mil_model::Entity::find_safety()
        .filter(mil_model::Column::MarkerId.eq(id))
        .all(&txn)
        .await?;
    for mut link in item_links {
        // 审计字段：软删也是修改，设置 update 组（Model 原值随 into() 落库）
        link.updater_id = Some(auth.info.id);
        mil_model::Entity::delete_safety(link.into())?
            .exec(&txn)
            .await?;
    }

    // 级联软删该 marker 参与的连线（from_id 或 to_id 命中）
    let linkages = linkage_model::Entity::find_safety()
        .filter(
            sea_orm::Condition::any()
                .add(linkage_model::Column::FromId.eq(id))
                .add(linkage_model::Column::ToId.eq(id)),
        )
        .all(&txn)
        .await?;
    for mut linkage in linkages {
        // 审计字段：软删也是修改，设置 update 组（Model 原值随 into() 落库）
        linkage.updater_id = Some(auth.info.id);
        linkage_model::Entity::delete_safety(linkage.into())?
            .exec(&txn)
            .await?;
    }

    txn.commit().await?;

    super::binary_doc::invalidate_doc_cache(db).await;
    super::super::ws::ws_broadcast("MarkerDeleted", serde_json::json!(id));
    super::super::ws::ws_broadcast_debounced(
        "ItemBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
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
    Ok(CommonResponse::new(Ok(true)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// round-10 N-14：tweak 的文本/标题上限必须覆盖 Title，且只对本次写入的
    /// 字段（`Set`）校验——存量超限行仍可只改 hiddenFlag / position。
    #[test]
    fn active_text_validates_only_newly_set_values() {
        let set = sea_orm::ActiveValue::Set(Some("x".repeat(MARKER_TEXT_FIELD_MAX_BYTES + 1)));
        assert!(active_text(&set).is_some(), "Set values are candidates");
        let unchanged = sea_orm::ActiveValue::Unchanged(Some("x".repeat(10)));
        assert!(
            active_text(&unchanged).is_none(),
            "legacy Unchanged rows are skipped"
        );
    }

    #[test]
    fn marker_title_is_capped_by_characters() {
        let ok = "字".repeat(MARKER_TITLE_MAX_CHARS);
        assert!(ensure_marker_title(Some(&ok)).is_ok());
        let too_long = "字".repeat(MARKER_TITLE_MAX_CHARS + 1);
        assert!(ensure_marker_title(Some(&too_long)).is_err());
    }

    #[test]
    fn marker_text_sizes_reject_oversize_fields() {
        let big = "a".repeat(MARKER_TEXT_FIELD_MAX_BYTES + 1);
        assert!(
            ensure_marker_text_sizes(Some(&big), None, None, None::<&serde_json::Value>).is_err()
        );
        let ok = "a".repeat(MARKER_TEXT_FIELD_MAX_BYTES);
        assert!(
            ensure_marker_text_sizes(Some(&ok), None, None, None::<&serde_json::Value>).is_ok()
        );
    }
}
