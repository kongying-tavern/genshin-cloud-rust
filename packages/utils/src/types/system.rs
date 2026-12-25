use serde::{Deserialize, Serialize};
use strum::{AsRefStr, Display, EnumIter, EnumString};

use sea_orm::{FromJsonQueryResult, prelude::*};

use super::HiddenFlag;

/// 本仓库写入 `sys_action_log.action` 的动作名。列本身是自由字符串（Java 实体
/// `String action`，共享库里还有其它系统写入的 `DSP_ISSUE` 等），模型不再用这个
/// 枚举解码；它只作为「登录日志写什么值」的单一事实源。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "String", db_type = "String(StringLen::None)")]
pub enum SystemActionLogAction {
    /// 登录
    #[serde(rename = "LOGIN")]
    #[sea_orm(string_value = "LOGIN")]
    Login,
}

/// `sys_action_log.extra_data` 按**任意 JSON 对象**解码（Java
/// `SysActionLog.extraData` 是 `Map<String, Object>`，任何对象都能读、列表接口
/// 原样回显全部键）。Java 登录日志写入的形态是
/// `{"accessPaths":[{policy, passed}]}`（`AccessPathVo` 两个字段），本仓库写
/// 登录日志时沿用该形态，见 `functions/system/oauth.rs` 的 `record_login_log`。

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, FromJsonQueryResult)]
pub struct AccessPolicyList(pub Vec<AccessPolicyItemEnum>);

#[derive(Debug, Clone, Copy, PartialEq, Serialize, EnumIter, AsRefStr, EnumString, Display)]
pub enum AccessPolicyItemEnum {
    /// 与最后一次登录 IP 相同
    #[strum(serialize = "ip:same_last_ip")]
    #[serde(rename = "ip:same_last_ip")]
    IpSameLastIp,
    /// 对列表中有效的 IP 放行
    #[strum(serialize = "ip:pass_allow_ip")]
    #[serde(rename = "ip:pass_allow_ip")]
    IpPassAllowIp,
    /// 对列表中禁用的 IP 拦截
    #[strum(serialize = "ip:block_disallow_ip")]
    #[serde(rename = "ip:block_disallow_ip")]
    IpBlockDisallowIp,
    /// 与最后一次登录地区相同
    #[strum(serialize = "ip:same_last_region")]
    #[serde(rename = "ip:same_last_region")]
    IpSameLastRegion,
    /// 对列表中有效的地区放行
    #[strum(serialize = "ip:pass_allow_region")]
    #[serde(rename = "ip:pass_allow_region")]
    IpPassAllowRegion,
    /// 对列表中禁用的地区拦截
    #[strum(serialize = "ip:block_disallow_region")]
    #[serde(rename = "ip:block_disallow_region")]
    IpBlockDisallowRegion,
    /// 与最后一次登录设备相同
    #[strum(serialize = "dev:same_last_device")]
    #[serde(rename = "dev:same_last_device")]
    DevSameLastDevice,
    /// 对列表中有效的设备放行
    #[strum(serialize = "dev:pass_allow_device")]
    #[serde(rename = "dev:pass_allow_device")]
    DevPassAllowDevice,
    /// 对列表中禁用的设备拦截
    #[strum(serialize = "dev:block_disallow_device")]
    #[serde(rename = "dev:block_disallow_device")]
    DevBlockDisallowDevice,
}

/// 反序列化兼容历史/远程数据：`sys_user.access_policy` / `sys_user_invitation.access_policy`
/// 中可能存无前缀格式（如 `same_last_ip`），与带前缀的 Java 契约（`ip:same_last_ip`）并存。
/// 先去掉 `ip:` / `dev:` / `area:` 前缀再匹配变体；序列化仍输出带前缀格式（Java 契约）。
impl<'de> Deserialize<'de> for AccessPolicyItemEnum {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        let bare = s
            .strip_prefix("ip:")
            .or_else(|| s.strip_prefix("dev:"))
            .or_else(|| s.strip_prefix("area:"))
            .unwrap_or(s.as_str());
        match bare {
            "same_last_ip" => Ok(Self::IpSameLastIp),
            "pass_allow_ip" => Ok(Self::IpPassAllowIp),
            "block_disallow_ip" => Ok(Self::IpBlockDisallowIp),
            "same_last_region" => Ok(Self::IpSameLastRegion),
            "pass_allow_region" => Ok(Self::IpPassAllowRegion),
            "block_disallow_region" => Ok(Self::IpBlockDisallowRegion),
            "same_last_device" => Ok(Self::DevSameLastDevice),
            "pass_allow_device" => Ok(Self::DevPassAllowDevice),
            "block_disallow_device" => Ok(Self::DevBlockDisallowDevice),
            _ => Err(serde::de::Error::custom(format!(
                "unknown access policy item: {s}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "i32", db_type = "Integer")]
pub enum SystemUserRole {
    /// 系统管理员
    Admin = 0,
    /// 地图管理员
    MapManager = 1,
    /// 测试服测试员（Beta）
    MapBeta = 2,
    /// 地图打点员
    MapPunctuate = 3,
    /// 地图用户
    MapUser = 4,
    /// 匿名用户
    Visitor = 5,
}

/// 序列化为**数字**（Java 契约；前端 `roleId` 为数字枚举值）。
impl Serialize for SystemUserRole {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_i32(*self as i32)
    }
}

/// 反序列化同时接受数字（新契约/前端）与枚举名（旧数据）。
impl<'de> Deserialize<'de> for SystemUserRole {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let v = serde_json::Value::deserialize(deserializer)?;
        match v {
            serde_json::Value::Number(n) => match n.as_i64() {
                Some(0) => Ok(SystemUserRole::Admin),
                Some(1) => Ok(SystemUserRole::MapManager),
                Some(2) => Ok(SystemUserRole::MapBeta),
                Some(3) => Ok(SystemUserRole::MapPunctuate),
                Some(4) => Ok(SystemUserRole::MapUser),
                Some(5) => Ok(SystemUserRole::Visitor),
                _ => Err(serde::de::Error::custom(format!("unknown roleId {n}"))),
            },
            serde_json::Value::String(s) => match s.as_str() {
                "Admin" => Ok(SystemUserRole::Admin),
                "MapManager" => Ok(SystemUserRole::MapManager),
                // "MapNeigui" 为历史名字（旧数据），与 MapBeta 等价。
                "MapNeigui" | "MapBeta" => Ok(SystemUserRole::MapBeta),
                "MapPunctuate" => Ok(SystemUserRole::MapPunctuate),
                "MapUser" => Ok(SystemUserRole::MapUser),
                "Visitor" => Ok(SystemUserRole::Visitor),
                _ => Err(serde::de::Error::custom(format!("unknown roleId {s}"))),
            },
            _ => Err(serde::de::Error::custom(
                "roleId must be an integer or enum name",
            )),
        }
    }
}

impl SystemUserRole {
    /// Java `RoleEnum` 的 code（前端 `RoleTypeEnum` 契约）——登录 / 刷新响应的
    /// `userRoles`、DSP 的 `DSP_ISSUE_ALLOWED_ROLES` 都按这组 code 比对。
    ///
    /// 必须与 Java `RoleEnum` 逐字一致：前端按 code 查权限掩码
    /// （`ROLE_MASK_MAP[role.code]`），对不上的 code 得到 `undefined` 掩码。
    /// `MAP_NEIGUI` 是测试打点员的历史名——Java 与前端（`RoleTypeEnum.MAP_BETA`，
    /// 2026-04 起）都已改用 `MAP_BETA`，这里不再签发。
    pub fn code(self) -> &'static str {
        match self {
            SystemUserRole::Admin => "ADMIN",
            SystemUserRole::MapManager => "MAP_MANAGER",
            SystemUserRole::MapBeta => "MAP_BETA",
            SystemUserRole::MapPunctuate => "MAP_PUNCTUATE",
            SystemUserRole::MapUser => "MAP_USER",
            SystemUserRole::Visitor => "VISITOR",
        }
    }

    /// [`code`](Self::code) 的反查（Java `RoleEnum.getRoleFromCode`，但返回
    /// `Option` 而不是抛异常）：code 精确匹配（大小写敏感），未知 code 为 `None`。
    pub fn from_code(code: &str) -> Option<Self> {
        use strum::IntoEnumIterator as _;

        Self::iter().find(|role| role.code() == code)
    }

    /// Check whether this role may access content tagged with `flag`.
    /// Kept for the role-gated query layer (RBAC); not yet wired into every route.
    #[allow(dead_code)]
    fn is_available(self, flag: HiddenFlag) -> bool {
        if matches!(flag, HiddenFlag::Visible | HiddenFlag::Suprise) {
            return true;
        }

        match self {
            SystemUserRole::Admin | SystemUserRole::MapBeta => {
                matches!(flag, HiddenFlag::Hidden | HiddenFlag::Beta)
            },
            SystemUserRole::MapManager | SystemUserRole::MapPunctuate => {
                matches!(flag, HiddenFlag::Hidden)
            },
            SystemUserRole::MapUser | SystemUserRole::Visitor => false,
        }
    }
}

#[cfg(test)]
mod role_code_tests {
    use super::SystemUserRole;
    use strum::IntoEnumIterator as _;

    /// `code` 与 Java `RoleEnum` 逐一对应，`from_code` 是它的精确反查
    /// （大小写敏感、历史名 `MAP_NEIGUI` 不再被接受）。
    #[test]
    fn role_codes_round_trip_and_match_java_role_enum() {
        let cases = [
            (SystemUserRole::Admin, "ADMIN"),
            (SystemUserRole::MapManager, "MAP_MANAGER"),
            (SystemUserRole::MapBeta, "MAP_BETA"),
            (SystemUserRole::MapPunctuate, "MAP_PUNCTUATE"),
            (SystemUserRole::MapUser, "MAP_USER"),
            (SystemUserRole::Visitor, "VISITOR"),
        ];
        assert_eq!(cases.len(), SystemUserRole::iter().count());
        for (role, code) in cases {
            assert_eq!(role.code(), code);
            assert_eq!(SystemUserRole::from_code(code), Some(role), "{code}");
        }
        assert_eq!(SystemUserRole::from_code("MAP_NEIGUI"), None);
        assert_eq!(SystemUserRole::from_code("admin"), None);
        assert_eq!(SystemUserRole::from_code(""), None);
    }
}
