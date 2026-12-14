use anyhow::Result;

use axum::{extract::Json, response::IntoResponse};

use crate::middlewares::ExtractMapUser;
use _utils::models::SysRoleVo;

/// 角色列表（Java `SysRoleController.listRole`：`RoleEnum` 按层级导出，`id`
/// 取 ordinal；前端用 `code` 映射权限掩码）。
fn role_list() -> Vec<SysRoleVo> {
    vec![
        SysRoleVo {
            id: 0,
            name: "系统管理员".into(),
            code: "ADMIN".into(),
            sort: None,
        },
        SysRoleVo {
            id: 1,
            name: "地图管理员".into(),
            code: "MAP_MANAGER".into(),
            sort: None,
        },
        // 契约（Java ↔ 前端）以 Java `RoleEnum.MAP_BETA("MAP_BETA", "测试打点员", …)`
        // 的代码串为准，前端 `RoleTypeEnum.MAP_BETA` 同名，并按
        // `ROLE_MASK_MAP[role.code]` / `HIDDEN_FLAG_BINARY_MASK[role.code]` 查
        // 权限掩码表。`MAP_NEIGUI` 是该角色的**旧名**（Rust 早期沿用的历史
        // 代码串，前端自 map_register_v3@157d60fa 起已不再识别）：查不到表项
        // 会让测试打点员掉到访客权限。令牌里的 `userRoles` 应与此处一致。
        SysRoleVo {
            id: 2,
            name: "测试打点员".into(),
            code: "MAP_BETA".into(),
            sort: None,
        },
        SysRoleVo {
            id: 3,
            name: "地图打点员".into(),
            code: "MAP_PUNCTUATE".into(),
            sort: None,
        },
        SysRoleVo {
            id: 4,
            name: "地图用户".into(),
            code: "MAP_USER".into(),
            sort: None,
        },
        SysRoleVo {
            id: 5,
            name: "匿名用户".into(),
            code: "VISITOR".into(),
            sort: None,
        },
    ]
}

/// GET /role/list
/// Java 网关把本路径划给 MAP_USER 及以上（bootstrap.yml MAP_USER 组），
/// VISITOR / 匿名令牌一律空体 403（`ExtractMapUser`）。
#[tracing::instrument(skip(_auth))]
pub async fn list(
    ExtractMapUser(_auth): ExtractMapUser,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    Ok(Json(_utils::models::wrapper::CommonResponse::new(
        Ok(role_list()),
    ))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 线上形态与 Java 一致：六个角色按 ordinal 排列，`code` 取 `RoleEnum` 的
    /// 代码串，`sort` 恒为 `null`（键在），信封带成功文案。
    #[test]
    fn role_list_matches_the_java_wire_shape() {
        let wire = serde_json::to_value(_utils::models::CommonResponse::new(Ok(role_list())))
            .expect("serialize role list envelope");
        assert_eq!(wire["error"], false);
        assert_eq!(wire["message"], "成功");
        assert_eq!(wire["users"], serde_json::json!({}));

        let data = wire["data"].as_array().expect("data is an array");
        let shape: Vec<(i64, &str, &str)> = data
            .iter()
            .map(|role| {
                (
                    role["id"].as_i64().expect("id"),
                    role["name"].as_str().expect("name"),
                    role["code"].as_str().expect("code"),
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                (0, "系统管理员", "ADMIN"),
                (1, "地图管理员", "MAP_MANAGER"),
                (2, "测试打点员", "MAP_BETA"),
                (3, "地图打点员", "MAP_PUNCTUATE"),
                (4, "地图用户", "MAP_USER"),
                (5, "匿名用户", "VISITOR"),
            ]
        );
        for role in data {
            assert_eq!(role["sort"], serde_json::Value::Null, "{role}");
            let mut keys: Vec<&str> = role
                .as_object()
                .expect("object")
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            assert_eq!(keys, ["code", "id", "name", "sort"]);
        }
    }
}
