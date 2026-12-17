//! User device business logic — mirrors Java `SysUserDeviceService`.

use std::{net::Ipv4Addr, sync::OnceLock};

use anyhow::Result;
use sea_orm::{ActiveValue::Set, ColumnTrait, QueryFilter, QueryOrder, QuerySelect, prelude::*};

use _database::{DatabaseConnectionMap, models::system::sys_user_device as device_model};
use _utils::{
    db_operations::SafeEntityTrait,
    errors::DomainError,
    jwt::AuthInfo,
    models::{IpRegionVo, PageWindow, SysUserDeviceVo, wrapper::CommonResponse},
};

/// ip2region v2 xdb 文件头长度（字节）。
const XDB_HEADER_LEN: usize = 256;
/// ip2region v2 向量索引维度（256 × 256，每项 8 字节）。
const XDB_VECTOR_INDEX_COLS: usize = 256;
const XDB_VECTOR_INDEX_ENTRY_SIZE: usize = 8;
/// ip2region v2 段索引记录长度（start_ip u32 + end_ip u32 + data_len u16 + data_ptr u32）。
const XDB_SEGMENT_INDEX_SIZE: usize = 14;

/// 进程级懒加载的 ip2region.xdb 缓冲区（可选环境变量 `IP2REGION_XDB_PATH`）。
/// 未配置或读取失败时返回 `None`，调用方按 Java `Region.setUnknown(true)` 回退。
static IP2REGION_XDB: OnceLock<Option<Vec<u8>>> = OnceLock::new();

fn loaded_xdb() -> Option<&'static [u8]> {
    IP2REGION_XDB
        .get_or_init(|| {
            let path = std::env::var("IP2REGION_XDB_PATH").ok()?;
            let path = path.trim();
            if path.is_empty() {
                return None;
            }
            match std::fs::read(path) {
                Ok(bytes) => Some(bytes),
                Err(err) => {
                    log::warn!("failed to load IP2REGION_XDB_PATH ({path}): {err}");
                    None
                },
            }
        })
        .as_deref()
}

/// 纯 Rust ip2region v2 xdb 查询（对齐 Java `org.lionsoul.ip2region.xdb.Searcher`）。
///
/// 布局：256 字节文件头 + 256×256×8 字节向量索引 + 14 字节有序段索引 + UTF-8 地区串。
/// 非法 IPv4、截断数据或未命中均返回 `None`（不 panic）。
pub(crate) fn search_xdb_bytes(xdb: &[u8], ipv4: &str) -> Option<String> {
    let addr: Ipv4Addr = ipv4.trim().parse().ok()?;
    let ip = u32::from(addr);
    let il0 = ((ip >> 24) & 0xFF) as usize;
    let il1 = ((ip >> 16) & 0xFF) as usize;
    let vec_idx =
        XDB_HEADER_LEN + (il0 * XDB_VECTOR_INDEX_COLS + il1) * XDB_VECTOR_INDEX_ENTRY_SIZE;
    let entry = xdb.get(vec_idx..vec_idx.checked_add(XDB_VECTOR_INDEX_ENTRY_SIZE)?)?;
    let s_ptr = u32::from_le_bytes(entry[0..4].try_into().ok()?) as usize;
    let e_ptr = u32::from_le_bytes(entry[4..8].try_into().ok()?) as usize;
    if s_ptr == 0 || e_ptr == 0 || e_ptr < s_ptr {
        return None;
    }

    let mut l: usize = 0;
    let mut h: usize = (e_ptr - s_ptr) / XDB_SEGMENT_INDEX_SIZE;
    while l <= h {
        let m = l + (h - l) / 2;
        let p = s_ptr.checked_add(m.checked_mul(XDB_SEGMENT_INDEX_SIZE)?)?;
        let seg = xdb.get(p..p.checked_add(XDB_SEGMENT_INDEX_SIZE)?)?;
        let sip = u32::from_le_bytes(seg[0..4].try_into().ok()?);
        if ip < sip {
            if m == 0 {
                return None;
            }
            h = m - 1;
        } else {
            let eip = u32::from_le_bytes(seg[4..8].try_into().ok()?);
            if ip > eip {
                l = m + 1;
            } else {
                let data_len = u16::from_le_bytes(seg[8..10].try_into().ok()?) as usize;
                let data_ptr = u32::from_le_bytes(seg[10..14].try_into().ok()?) as usize;
                let data_end = data_ptr.checked_add(data_len)?;
                let raw = xdb.get(data_ptr..data_end)?;
                return std::str::from_utf8(raw).ok().map(str::to_string);
            }
        }
    }
    None
}

/// 解析设备 IPv4 的地区信息（对齐 Java `SysUserDeviceDto` 构造器里调用的
/// `ClientUtils.getClientIpRegion(this.ipv4)`）。
fn resolve_ip_region(ipv4: Option<&str>) -> IpRegionVo {
    let full = ipv4.and_then(|ip| loaded_xdb().and_then(|xdb| search_xdb_bytes(xdb, ip)));
    IpRegionVo::from_full_region(full.as_deref())
}

/// Java `SysUserDeviceSearchVo` 的字符串过滤条件：空白值（null / 全空白）
/// 不参与过滤（`StrUtil.isNotBlank`）。
fn like_filter(text: Option<String>) -> Option<String> {
    text.filter(|value| !value.trim().is_empty())
}

/// List user devices with optional filtering.
///
/// 对齐 Java `searchPage` + `listPage`：
/// - `userId` 必填：缺省 / null →「用户ID不能为空」（HTTP 200 + 文案）；
/// - `deviceId` / `ipv4` 非空白时模糊匹配（`LIKE '%值%'`），`status` 非空时
///   精确匹配。
#[allow(clippy::too_many_arguments)]
pub async fn do_list(
    db: &DatabaseConnectionMap,
    _auth: AuthInfo,
    user_id: Option<i64>,
    device_id: Option<String>,
    ipv4: Option<String>,
    status: Option<i32>,
    sort: Option<Vec<String>>,
    window: PageWindow,
) -> Result<CommonResponse<serde_json::Value>> {
    let Some(user_id) = user_id else {
        return Err(DomainError::Business("用户ID不能为空".into()).into());
    };
    let db = &db.pg_conn;
    let mut query =
        device_model::Entity::find_safety().filter(device_model::Column::UserId.eq(user_id));

    if let Some(did) = like_filter(device_id) {
        query = query.filter(device_model::Column::DeviceId.like(format!("%{did}%")));
    }
    if let Some(ip) = like_filter(ipv4) {
        query = query.filter(device_model::Column::Ipv4.like(format!("%{ip}%")));
    }
    if let Some(s) = status {
        query = query.filter(device_model::Column::Status.eq(s));
    }

    // 排序（Java SysUserDeviceService.listPage 的 SortConfig 注册了 id /
    // deviceId / ipv4 / status / lastLoginTime / updateTime）。wire 形态为
    // "字段+" / "字段-"：`PgsqlUtils.toSortConfigurations` 对未知键、无
    // +/- 后缀的串一律忽略（不报错），这里同样 continue。
    if let Some(sorts) = sort {
        for s in sorts {
            let (column, desc) = match s.as_str() {
                "deviceId+" => (device_model::Column::DeviceId, false),
                "deviceId-" => (device_model::Column::DeviceId, true),
                "id+" => (device_model::Column::Id, false),
                "id-" => (device_model::Column::Id, true),
                "ipv4+" => (device_model::Column::Ipv4, false),
                "ipv4-" => (device_model::Column::Ipv4, true),
                "lastLoginTime+" => (device_model::Column::LastLoginTime, false),
                "lastLoginTime-" => (device_model::Column::LastLoginTime, true),
                "status+" => (device_model::Column::Status, false),
                "status-" => (device_model::Column::Status, true),
                "updateTime+" => (device_model::Column::UpdateTime, false),
                "updateTime-" => (device_model::Column::UpdateTime, true),
                _ => continue,
            };
            query = if desc {
                query.order_by(column, sea_orm::Order::Desc)
            } else {
                query.order_by(column, sea_orm::Order::Asc)
            };
        }
    }

    let total = query.clone().count(db).await?;
    let items = query
        .limit(window.limit)
        .offset(window.offset)
        .all(db)
        .await?;
    let record: Vec<SysUserDeviceVo> = items
        .into_iter()
        .map(|d| {
            let ip_region = resolve_ip_region(d.ipv4.as_deref());
            SysUserDeviceVo {
                version: d.version,
                id: d.id,
                creator_id: d.creator_id,
                create_time: d.create_time.and_utc().timestamp_millis() as f64,
                updater_id: d.updater_id,
                update_time: d.update_time.map(|t| t.and_utc().timestamp_millis() as f64),
                user_id: d.user_id,
                device_id: d.device_id,
                ipv4: d.ipv4,
                ip_region,
                status: d.status,
                last_login_time: d
                    .last_login_time
                    .map(|t| t.and_utc().timestamp_millis() as f64),
            }
        })
        .collect();

    Ok(CommonResponse::new(Ok(serde_json::json!({
        "total": total,
        "size": window.size,
        "record": record,
    }))))
}

/// Update device status (e.g. block/unblock a device).
///
/// 对齐 Java `updateDevice`：`id` 缺省或设备不存在 → `data:false`（不报错）；
/// `status` 缺省 / null 时只刷新更新人 / 更新时间（Java 的条件 `set` 会跳过
/// 该列）。
pub async fn do_update(
    db: &DatabaseConnectionMap,
    _auth: AuthInfo,
    id: Option<i64>,
    status: Option<i32>,
) -> Result<CommonResponse<bool>> {
    let Some(id) = id else {
        return Ok(CommonResponse::new(Ok(false)));
    };
    let pg = &db.pg_conn;
    let Some(d) = device_model::Entity::find_safety_by_id(id).one(pg).await? else {
        return Ok(CommonResponse::new(Ok(false)));
    };
    let user_id = d.user_id;
    let old_status = d.status;
    let mut am: device_model::ActiveModel = d.into();
    if let Some(status) = status {
        am.status = Set(status);
    }
    // 审计字段：修改时设置 update 组（update_time 由 update_safety 刷新）
    am.updater_id = Set(Some(_auth.info.id));
    // 严格更新：行在本次读取之后被并发软删时不静默返回成功，而是按乐观锁
    // 冲突走业务错误（其余 update 端点同口径）。
    device_model::Entity::update_safety_strict(am, pg).await?;

    // 封禁/解封状态变化后吊销该用户**全部** Redis 会话（粗粒度：踢全端，不
    // 区分设备——会话 key 是 `jwt:access/refresh:{uid}:{jti}`，没有设备→jti
    // 映射，无法按设备精确吊销）。封禁场景是安全必须：已签发的 access（15
    // 天）/refresh（30 天）若不吊销，`block_disallow_*` 只挡新登录、旧 token
    // 在 Redis 会话缓存有效期内照常可用；解封场景同样强制重新登录。封禁是
    // 低频管理动作，踢全端可接受。
    //
    // 失败语义（round-10 N-15）：与 user.rs 的四处调用点一致——
    // `revoke_user_sessions` 在 `REDIS_REQUIRED` 开启时把 Redis 故障向上传播，
    // 这里不能再 `let _ =` 吞掉（否则封禁报成功、令牌却未吊销）；
    // `REDIS_REQUIRED` 关闭时它自身降级并记 ERROR。
    if let Some(status) = status
        && old_status != status
        && let Some(uid) = user_id
    {
        crate::functions::system::user::revoke_user_sessions(db, uid).await?;
    }

    Ok(CommonResponse::new(Ok(true)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Java `StrUtil.isNotBlank`：null 与全空白都不参与模糊过滤。
    #[test]
    fn like_filter_drops_null_and_blank_values() {
        assert_eq!(like_filter(None), None);
        assert_eq!(like_filter(Some("   ".into())), None);
        assert_eq!(like_filter(Some("".into())), None);
        assert_eq!(
            like_filter(Some(" 1.2.3.4 ".into())),
            Some(" 1.2.3.4 ".into())
        );
    }

    /// 构造最小可用的 ip2region v2 xdb 内存镜像，验证二分查表、边界、未命中与
    /// 异常输入的安全性（不 panic、零第三方依赖）。
    #[test]
    fn search_xdb_bytes_resolves_segments_and_handles_edge_cases() {
        let vec_table_len =
            XDB_VECTOR_INDEX_COLS * XDB_VECTOR_INDEX_COLS * XDB_VECTOR_INDEX_ENTRY_SIZE;
        let mut buf = vec![0u8; XDB_HEADER_LEN + vec_table_len];

        // 写入两条地区文本：RFC 5737 文档网段 203.0.113.0–203.0.113.10 与 203.0.113.20–203.0.113.30
        let region_a = b"China|0|Jiangsu|Nanjing|Telecom";
        let ptr_a = buf.len() as u32;
        buf.extend_from_slice(region_a);
        let region_b = b"0|0|0|Internal|Internal";
        let ptr_b = buf.len() as u32;
        buf.extend_from_slice(region_b);

        // 写入 2 条 14 字节段索引（落在 (203, 0) 向量槽位内）
        let s_ptr = buf.len() as u32;
        let push_seg = |buf: &mut Vec<u8>, start: Ipv4Addr, end: Ipv4Addr, len: usize, ptr: u32| {
            buf.extend_from_slice(&u32::from(start).to_le_bytes());
            buf.extend_from_slice(&u32::from(end).to_le_bytes());
            buf.extend_from_slice(&(len as u16).to_le_bytes());
            buf.extend_from_slice(&ptr.to_le_bytes());
        };
        push_seg(
            &mut buf,
            Ipv4Addr::new(203, 0, 113, 0),
            Ipv4Addr::new(203, 0, 113, 10),
            region_a.len(),
            ptr_a,
        );
        let e_ptr = buf.len() as u32;
        push_seg(
            &mut buf,
            Ipv4Addr::new(203, 0, 113, 20),
            Ipv4Addr::new(203, 0, 113, 30),
            region_b.len(),
            ptr_b,
        );

        let vec_idx = XDB_HEADER_LEN + (203 * XDB_VECTOR_INDEX_COLS) * XDB_VECTOR_INDEX_ENTRY_SIZE;
        buf[vec_idx..vec_idx + 4].copy_from_slice(&s_ptr.to_le_bytes());
        buf[vec_idx + 4..vec_idx + 8].copy_from_slice(&e_ptr.to_le_bytes());

        assert_eq!(
            search_xdb_bytes(&buf, "203.0.113.0").as_deref(),
            Some("China|0|Jiangsu|Nanjing|Telecom")
        );
        assert_eq!(
            search_xdb_bytes(&buf, "203.0.113.5").as_deref(),
            Some("China|0|Jiangsu|Nanjing|Telecom")
        );
        assert_eq!(
            search_xdb_bytes(&buf, "203.0.113.25").as_deref(),
            Some("0|0|0|Internal|Internal")
        );
        // 段区间两端闭区间：恰好等于 end_ip 的地址仍命中本段。
        assert_eq!(
            search_xdb_bytes(&buf, "203.0.113.10").as_deref(),
            Some("China|0|Jiangsu|Nanjing|Telecom")
        );
        assert_eq!(
            search_xdb_bytes(&buf, "203.0.113.30").as_deref(),
            Some("0|0|0|Internal|Internal")
        );
        // 低于首段起点：二分走到 m == 0 仍未命中 → None（不下溢、不 panic）。
        assert_eq!(search_xdb_bytes(&buf, "203.0.0.1"), None);
        // 缝隙与范围外 → None → 上层回退 IpRegionVo::unknown()
        assert_eq!(search_xdb_bytes(&buf, "203.0.113.15"), None);
        assert_eq!(search_xdb_bytes(&buf, "198.51.100.1"), None);
        assert_eq!(search_xdb_bytes(&buf, "not-an-ip"), None);
        // 截断文件不 panic
        assert_eq!(search_xdb_bytes(&[0u8; 16], "203.0.113.5"), None);
    }
}
