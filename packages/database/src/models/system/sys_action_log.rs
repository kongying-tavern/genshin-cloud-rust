use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use _utils::impl_safe_operation;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "sys_action_log")]
pub struct Model {
    /// 乐观锁
    pub version: i64,
    /// ID
    #[sea_orm(primary_key)]
    pub id: i64,
    /// 创建时间
    pub create_time: DateTime,
    /// 更新时间
    pub update_time: Option<DateTime>,
    /// 创建人
    pub creator_id: Option<i64>,
    /// 更新人
    pub updater_id: Option<i64>,
    /// 逻辑删除
    pub del_flag: bool,

    /// 用户 ID
    pub user_id: Option<i64>,
    /// IPv4
    pub ipv4: Option<String>,
    /// 设备编码
    pub device_id: String,
    /// 操作名：自由字符串（Java 实体 `String action`）。共享库里有其它系统写入的
    /// 动作（如 `DSP_ISSUE`），按枚举解码会让整页列表失败；本仓库自己只写
    /// `"LOGIN"`（`SystemActionLogAction::Login`）。
    pub action: String,
    /// 是否发生错误
    pub is_error: bool,
    /// 附加信息：任意 JSON 对象（Java `SysActionLog.extraData` 是
    /// `Map<String, Object>`，`MBPJsonObjectTypeHandler` 不做结构校验）。共享库
    /// 里有 Java 网关写入的 `DSP_ISSUE` 记录（`{"sign","exp","traceTag"}`），
    /// 按强类型解码会让含该记录的整页列表失败；本仓库自己写登录日志时写入
    /// Java 形态的 `{"accessPaths":[{policy, passed}]}`。
    #[sea_orm(column_type = "Json")]
    pub extra_data: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Copy, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::super::system::sys_user::Entity",
        from = "Column::CreatorId",
        to = "super::super::system::sys_user::Column::Id"
    )]
    CreatorId,
    #[sea_orm(
        belongs_to = "super::super::system::sys_user::Entity",
        from = "Column::UpdaterId",
        to = "super::super::system::sys_user::Column::Id"
    )]
    UpdaterId,

    #[sea_orm(
        belongs_to = "super::super::system::sys_user::Entity",
        from = "Column::UserId",
        to = "super::super::system::sys_user::Column::Id"
    )]
    UserId,
}

impl_safe_operation! {
    active_model_ty: ActiveModel,
    updated_at_column_name: update_time,
    updated_at_column_init_expr: chrono::Utc::now().naive_utc(),
    del_flag_column: Column::DelFlag
}
