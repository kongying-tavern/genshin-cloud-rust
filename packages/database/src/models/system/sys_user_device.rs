use _utils::impl_safe_operation;
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "sys_user_device")]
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
    /// 设备编码
    /// 记录设备 User Agent 信息
    pub device_id: String,
    /// IPv4
    pub ipv4: Option<String>,
    /// 设备状态
    /// Java `DeviceStatusEnum`（DeviceStatusEnum.java:10-14）三态：
    /// 0 = 未知（登录时登记的默认态）/ 1 = 有效（白名单，`pass_allow_*`
    /// 只认它）/ 2 = 禁用（`block_disallow_*` 只拦它）。判定见 oauth.rs 的
    /// `test_policy` / `judge_device_access`。
    pub status: i32,
    /// 上次登录时间
    pub last_login_time: Option<DateTime>,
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
