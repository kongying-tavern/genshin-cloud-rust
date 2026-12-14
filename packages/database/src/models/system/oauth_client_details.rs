use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use _utils::impl_safe_operation;

/// Spring 默认 OAuth2 客户端表（Java `OauthClientDetails`，`@TableName("oauth_client_details")`）。
///
/// `/oauth/token` 的**客户端鉴权**数据源：Java 用 `clients.withClientDetails(clientDetailsServiceImpl)`
/// 把客户端凭据从这张表读出来，本仓库对齐同一张表（线上库与 Java 共用，行已存在）。
///
/// 建表 DDL 的唯一事实源是迁移 `m20261129_000001_oauth_client_details`（Java PDManer
/// 模型原样：`int8` / `int4` / `varchar(256|4096)` / `timestamp` 与列默认值）。本实体
/// **不**进 baseline 的 `for_each_entity!` 清单——baseline 已冻结，且由实体推导的 DDL
/// 带不出 Java 的列默认值；这里只保证列名 / 类型 / 可空性与 Java DDL 一致，供查询与
/// `Schema::create_table_from_entity`（DB 集成测试）使用。
///
/// 可空性对照 Java DDL：`version` / `id` / `create_time` / `del_flag` / `client_id` /
/// `client_secret` 为 NOT NULL，其余可空。本仓库只读这张表（客户端行是运维用
/// SQL 写入的部署凭据），客户端鉴权只用得到 [`ClientAuthRow`] 投影里的三列
/// （见该类型文档）。
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Deserialize, Serialize)]
#[sea_orm(table_name = "oauth_client_details")]
pub struct Model {
    /// 乐观锁
    pub version: i64,
    /// ID
    #[sea_orm(primary_key)]
    pub id: i64,
    /// 创建人
    pub creator_id: Option<i64>,
    /// 更新人
    pub updater_id: Option<i64>,
    /// 创建时间
    pub create_time: DateTime,
    /// 更新时间
    pub update_time: Option<DateTime>,
    /// 逻辑删除（Java `BaseEntity.@TableLogic`：`selectOne` 自动过滤 `del_flag = false`）
    pub del_flag: bool,

    /// 客户端 ID
    #[sea_orm(column_type = "String(StringLen::N(256))")]
    pub client_id: String,
    /// 客户端密钥（Spring 委托式 PasswordEncoder 编码：`{noop}…` / `{bcrypt}…`）
    #[sea_orm(column_type = "String(StringLen::N(256))")]
    pub client_secret: String,
    /// 权限范围
    #[sea_orm(column_type = "String(StringLen::N(256))")]
    pub scope: Option<String>,
    /// 鉴权类型（逗号分隔的 grant 列表，如 `client_credentials,password,refresh_token`）
    #[sea_orm(column_type = "String(StringLen::N(256))")]
    pub authorized_grant_types: Option<String>,
    /// 重定向地址
    #[sea_orm(column_type = "String(StringLen::N(256))")]
    pub web_server_redirect_uri: Option<String>,
    /// 权限
    #[sea_orm(column_type = "String(StringLen::N(256))")]
    pub authorities: Option<String>,
    /// 授权密钥过期时间（秒）
    pub access_token_validity: Option<i32>,
    /// 刷新密钥过期时间（秒）
    pub refresh_token_validity: Option<i32>,
    /// 额外信息
    #[sea_orm(column_type = "String(StringLen::N(4096))")]
    pub additional_information: Option<String>,
    /// 自动同意
    #[sea_orm(column_type = "String(StringLen::N(256))")]
    pub auto_approve: Option<String>,
}

/// 表内无外键（Java PDManer 模型 `correlations: []`）。写路径不在本仓库
/// （客户端行由运维用 SQL 写入），但与其它带 `version` / `del_flag` 的实体一样
/// 接入 `SafeEntityTrait`：读取走 `find_safety()`（自动过滤 `del_flag = false`），
/// 硬删除被拒。
#[derive(Debug, Clone, Copy, EnumIter, DeriveRelation)]
pub enum Relation {}

impl_safe_operation! {
    active_model_ty: ActiveModel,
    updated_at_column_name: update_time,
    updated_at_column_init_expr: chrono::Utc::now().naive_utc(),
    del_flag_column: Column::DelFlag
}

/// 客户端鉴权所需的列投影——只取这四列是有意的：
///
/// 线上表由 Java 建出并与 Java 共用，本仓库不迁移它。SELECT 若带上全部 17 列，
/// 任何一列的可空性 / 类型与实体不符都会让整次查询反序列化失败，表现为「全体客户端
/// 401」的登录中断；而鉴权与令牌签发判定只依赖 `client_id` / `client_secret` /
/// `authorized_grant_types` / `scope`（Java `OauthClientDetailsDto` 与 scope 校验
/// 用到的字段），`del_flag` 只出现在 WHERE 里。收窄投影把故障面限制在这四列上。
///
/// `DerivePartialModel` 同时生成 `FromQueryResult`，与 `Select::into_partial_model`
/// 配套使用（自动把 SELECT 列表收窄到这四个字段）。
#[derive(Debug, DerivePartialModel)]
#[sea_orm(entity = "Entity")]
pub struct ClientAuthRow {
    pub client_id: String,
    pub client_secret: String,
    pub authorized_grant_types: Option<String>,
    /// 客户端登记的 scope 原始逗号串（Java `BaseClientDetails.scope`）。
    pub scope: Option<String>,
}
