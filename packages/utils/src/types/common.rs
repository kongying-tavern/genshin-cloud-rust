use serde::{Deserialize, Serialize};
use strum::EnumIter;

use sea_orm::prelude::*;

/// 序列化为**数字**（Java 契约）——前端 `checkHiddenFlag` 做 `1 << hiddenFlag`
/// 位掩码运算，枚举名字符串（"Visible"）会变成 NaN 导致全部被过滤。
impl Serialize for HiddenFlag {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_i32(*self as i32)
    }
}

/// 反序列化同时接受数字（新契约/前端）与枚举名（旧数据）。
impl<'de> Deserialize<'de> for HiddenFlag {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let v = serde_json::Value::deserialize(deserializer)?;
        match v {
            serde_json::Value::Number(n) => match n.as_i64() {
                Some(0) => Ok(HiddenFlag::Visible),
                Some(1) => Ok(HiddenFlag::Hidden),
                Some(2) => Ok(HiddenFlag::Beta),
                Some(3) => Ok(HiddenFlag::Suprise),
                _ => Err(serde::de::Error::custom(format!("unknown hiddenFlag {n}"))),
            },
            serde_json::Value::String(s) => match s.as_str() {
                "Visible" => Ok(HiddenFlag::Visible),
                "Hidden" => Ok(HiddenFlag::Hidden),
                // "Spy" 为历史名字（旧数据），与 Beta 等价。
                "Spy" | "Beta" => Ok(HiddenFlag::Beta),
                "Suprise" => Ok(HiddenFlag::Suprise),
                _ => Err(serde::de::Error::custom(format!("unknown hiddenFlag {s}"))),
            },
            _ => Err(serde::de::Error::custom(
                "hiddenFlag must be an integer or enum name",
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "i32", db_type = "Integer")]
/// 权限可见层级
pub enum HiddenFlag {
    /// 可见
    #[sea_orm(num_value = 0)]
    #[default]
    Visible = 0,
    /// 隐藏
    #[sea_orm(num_value = 1)]
    Hidden = 1,
    /// 测试服（Beta）
    #[sea_orm(num_value = 2)]
    Beta = 2,
    /// 彩蛋
    #[sea_orm(num_value = 3)]
    Suprise = 3,
}

/// 该角色可见的 hiddenFlag 集合（Java `RoleEnum.userDataLevel` 语义）：
/// - ADMIN / MAP_BETA（等级 15）：0 显示、1 隐藏、2 测试服、3 彩蛋 全部可见；
/// - MAP_MANAGER / MAP_PUNCTUATE（等级 11）：无测试服点位（0/1/3）；
/// - MAP_USER / VISITOR（等级 9）：仅 0 显示与 3 彩蛋。
///
/// 所有读路径（area/item/item_type/icon_type/marker 查询族与 *_doc 分页）
/// 必须按此集合过滤，否则隐藏/测试服数据会泄露给普通用户。
pub fn allowed_hidden_flags(role: crate::types::system::SystemUserRole) -> Vec<i32> {
    use crate::types::system::SystemUserRole;
    match role {
        SystemUserRole::Admin | SystemUserRole::MapBeta => vec![0, 1, 2, 3],
        SystemUserRole::MapManager | SystemUserRole::MapPunctuate => vec![0, 1, 3],
        SystemUserRole::MapUser | SystemUserRole::Visitor => vec![0, 3],
    }
}

/// 某个 hiddenFlag 可以覆盖（吞并）哪些其它 flag —— Java
/// `HiddenFlagEnum.canOverrideMask` 的位掩码语义（`code` 就是位号）：
///
/// | flag | 名称 | canOverrideMask | 可覆盖 |
/// |------|------|-----------------|--------|
/// | 0 | NORMAL | `1` | {0} |
/// | 1 | INVISIBLE | `1\|2\|4` | {0,1,2} |
/// | 2 | BETA | `1\|2\|4\|8` | {0,1,2,3} |
/// | 3 | EASTER_EGG | `1\|8` | {0,3} |
///
/// 二进制档案（`marker_doc` / `item_doc`）在分组**之前**用物品 / 点位所属
/// area 的 flag 去覆盖它们自身的 flag：若 `override(area_flag)` 包含
/// `entity_flag`，则实体按 `area_flag` 归组。Java
/// `ItemDaoImpl.getItemVoGroups` 与 `MarkerDaoImpl.getMarkerVoGroups` 都做这
/// 一步，缺失会让 1/2 类实体无法并入 0/3 组，分片数与内容随之不同。
pub fn hidden_flag_override_mask(flag: i32) -> u8 {
    match flag {
        0 => 0b0000_0001, // {0}
        1 => 0b0000_0111, // {0,1,2}
        2 => 0b0000_1111, // {0,1,2,3}
        3 => 0b0000_1001, // {0,3}
        _ => 0,
    }
}

/// `area_flag` 是否可以覆盖 `entity_flag`（Java
/// `overrideFlagMap.get(areaFlag).contains(entityFlag)`）。
pub fn hidden_flag_can_override(area_flag: i32, entity_flag: i32) -> bool {
    if !(0..=3).contains(&entity_flag) {
        return false;
    }
    hidden_flag_override_mask(area_flag) & (1 << entity_flag) != 0
}

#[derive(Debug, Clone, Copy, PartialEq, Default, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "i32", db_type = "Integer")]
pub enum HistoryEditType {
    /// 未知
    #[sea_orm(num_value = 0)]
    #[default]
    Unknown = 0,
    /// 新增
    #[sea_orm(num_value = 1)]
    Added = 1,
    /// 修改
    #[sea_orm(num_value = 2)]
    Modified = 2,
    /// 删除
    #[sea_orm(num_value = 3)]
    Deleted = 3,
    /// Java `HistoryEditType.TWEAK`（=10；旧名 Initialized，数值不变）
    #[sea_orm(num_value = 10)]
    Tweak = 10,
}

/// 序列化为**数字**（Java 契约）。
impl Serialize for HistoryEditType {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_i32(*self as i32)
    }
}

/// 反序列化同时接受数字、数字字符串（'0'|'1'|... 前端 editType）与枚举名。
impl<'de> Deserialize<'de> for HistoryEditType {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let v = serde_json::Value::deserialize(deserializer)?;
        match v {
            serde_json::Value::Number(n) => match n.as_i64() {
                Some(0) => Ok(HistoryEditType::Unknown),
                Some(1) => Ok(HistoryEditType::Added),
                Some(2) => Ok(HistoryEditType::Modified),
                Some(3) => Ok(HistoryEditType::Deleted),
                Some(10) => Ok(HistoryEditType::Tweak),
                _ => Err(serde::de::Error::custom(format!("unknown editType {n}"))),
            },
            serde_json::Value::String(s) => match s.as_str() {
                "0" | "Unknown" => Ok(HistoryEditType::Unknown),
                "1" | "Added" => Ok(HistoryEditType::Added),
                "2" | "Modified" => Ok(HistoryEditType::Modified),
                "3" | "Deleted" => Ok(HistoryEditType::Deleted),
                "10" | "Initialized" | "Tweak" => Ok(HistoryEditType::Tweak),
                _ => Err(serde::de::Error::custom(format!("unknown editType {s}"))),
            },
            _ => Err(serde::de::Error::custom(
                "editType must be an integer, numeric string or enum name",
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "i32", db_type = "Integer")]
pub enum HistoryOperationType {
    /// 地区
    #[sea_orm(num_value = 1)]
    Area = 1,
    /// 图标
    #[sea_orm(num_value = 2)]
    Icon = 2,
    /// 物品
    #[sea_orm(num_value = 3)]
    Item = 3,
    /// 点位
    #[sea_orm(num_value = 4)]
    Position = 4,
    /// 图标标签（Java `HistoryEnum.ICONTAG`；前端 `shared/history.ts`
    /// 已定义 type=5，当前 UI 未发送但契约必须可解析）
    #[sea_orm(num_value = 5)]
    IconTag = 5,
}

/// 序列化为**数字**（Java 契约；前端 `type: 4|3` 数字消费）。
impl Serialize for HistoryOperationType {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_i32(*self as i32)
    }
}

/// 反序列化同时接受数字（新契约/前端）与枚举名（旧数据）。
impl<'de> Deserialize<'de> for HistoryOperationType {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let v = serde_json::Value::deserialize(deserializer)?;
        match v {
            serde_json::Value::Number(n) => match n.as_i64() {
                Some(1) => Ok(HistoryOperationType::Area),
                Some(2) => Ok(HistoryOperationType::Icon),
                Some(3) => Ok(HistoryOperationType::Item),
                Some(4) => Ok(HistoryOperationType::Position),
                Some(5) => Ok(HistoryOperationType::IconTag),
                _ => Err(serde::de::Error::custom(format!(
                    "unknown operationType {n}"
                ))),
            },
            serde_json::Value::String(s) => match s.as_str() {
                "Area" => Ok(HistoryOperationType::Area),
                "Icon" => Ok(HistoryOperationType::Icon),
                "Item" => Ok(HistoryOperationType::Item),
                "Position" => Ok(HistoryOperationType::Position),
                "IconTag" | "ICONTAG" => Ok(HistoryOperationType::IconTag),
                _ => Err(serde::de::Error::custom(format!(
                    "unknown operationType {s}"
                ))),
            },
            _ => Err(serde::de::Error::custom(
                "operationType must be an integer or enum name",
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "String", db_type = "String(StringLen::None)")]
pub enum ScopeStatType {
    /// 按天统计
    #[sea_orm(string_value = "DAY")]
    DAY,
}

#[cfg(test)]
mod tests {
    use super::{allowed_hidden_flags, hidden_flag_can_override, hidden_flag_override_mask};
    use crate::types::system::SystemUserRole;

    /// Java RoleEnum.userDataLevel 的可见集合（回归防线上限）：
    /// 15 级全见、11 级无测试服、9 级仅显示+彩蛋。
    #[test]
    fn allowed_hidden_flags_match_java_user_data_levels() {
        assert_eq!(
            allowed_hidden_flags(SystemUserRole::Admin),
            vec![0, 1, 2, 3]
        );
        assert_eq!(
            allowed_hidden_flags(SystemUserRole::MapBeta),
            vec![0, 1, 2, 3]
        );
        assert_eq!(
            allowed_hidden_flags(SystemUserRole::MapManager),
            vec![0, 1, 3]
        );
        assert_eq!(
            allowed_hidden_flags(SystemUserRole::MapPunctuate),
            vec![0, 1, 3]
        );
        assert_eq!(allowed_hidden_flags(SystemUserRole::MapUser), vec![0, 3]);
        assert_eq!(allowed_hidden_flags(SystemUserRole::Visitor), vec![0, 3]);
    }

    /// Java `HiddenFlagEnum.canOverrideMask` 逐位对齐：
    /// NORMAL=1、INVISIBLE=1|2|4、BETA=1|2|4|8、EASTER_EGG=1|8。
    #[test]
    fn override_masks_match_java_hidden_flag_enum() {
        assert_eq!(hidden_flag_override_mask(0), 0b0001);
        assert_eq!(hidden_flag_override_mask(1), 0b0111);
        assert_eq!(hidden_flag_override_mask(2), 0b1111);
        assert_eq!(hidden_flag_override_mask(3), 0b1001);
        // 越界 flag 不覆盖任何东西（Java `getFlagListByPos` 返回 null → 空集合）。
        assert_eq!(hidden_flag_override_mask(4), 0);
        assert_eq!(hidden_flag_override_mask(-1), 0);
    }

    /// 覆盖矩阵展开成 4×4 表格断言，避免掩码写错时只测到一组。
    #[test]
    fn override_matrix_is_exactly_java() {
        // 行 = area flag，列 = entity flag，true 表示 area 能把 entity 吞并。
        let expected = [
            // entity:      0      1      2      3
            /* area 0 */
            [true, false, false, false],
            /* area 1 */ [true, true, true, false],
            /* area 2 */ [true, true, true, true],
            /* area 3 */ [true, false, false, true],
        ];
        for (area, row) in expected.iter().enumerate() {
            for (entity, want) in row.iter().enumerate() {
                assert_eq!(
                    hidden_flag_can_override(area as i32, entity as i32),
                    *want,
                    "area_flag={area} entity_flag={entity}"
                );
            }
        }
        // 越界 entity 一律拒绝。
        assert!(!hidden_flag_can_override(2, 4));
        assert!(!hidden_flag_can_override(2, -1));
    }
}
