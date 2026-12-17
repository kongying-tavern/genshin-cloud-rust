mod data;
mod generate;

use anyhow::Result;
use axum::{Router, routing::post};
use serde::{Deserialize, Serialize};

use _utils::models::marker::jackson;

/// Java `ScoreSpanEnum`（当前仅有 `DAY`）：其他取值在反序列化阶段被拒绝
/// （Java 侧是 Jackson 枚举反序列化失败 → 400）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScoreSpanParam {
    #[serde(rename = "DAY")]
    Day,
}

impl ScoreSpanParam {
    /// 落库 / 查询使用的颗粒度名（Java `ScoreSpanEnum.name()`）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Day => "DAY",
        }
    }
}

/// `POST /score/generate` 与 `POST /score/data` 的请求体（Java `ScoreParamsVo`）。
///
/// Jackson 语义：字段缺省与显式 `null` 等价，数字字符串按数值强制转换。
/// 时间范围 / 颗粒度缺省由函数层按 Java 文案拒绝（HTTP 200 + 文案）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScoreParams {
    /// 开始时间（毫秒时间戳；缺省 →「无效的时间范围」）
    #[serde(default, deserialize_with = "jackson::optional_f64")]
    pub start_time: Option<f64>,
    /// 结束时间（毫秒时间戳；缺省 →「无效的时间范围」）
    #[serde(default, deserialize_with = "jackson::optional_f64")]
    pub end_time: Option<f64>,
    /// 统计范围（缺省 / 未知范围：generate 不做任何事，data 返回空列表）
    #[serde(default)]
    pub scope: Option<String>,
    /// 统计颗粒度（缺省 →「无效的时间颗粒度」）
    #[serde(default)]
    pub span: Option<ScoreSpanParam>,
    /// 创建人：Java 忽略请求值（改用网关传入的当前用户），仅为兼容保留解析。
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub generator_id: Option<i64>,
}

pub async fn router() -> Result<Router<crate::routes::SharedDb>> {
    // `/generate` 会按时间窗扫 `history` 并做 O(|a|·|b|) 编辑距离，因此吃写限流桶
    //（round-10 N-13：`score/generate` 此前是唯一没有限流的写域）。`/data` 是
    // 只读查询，不套写桶。
    let compute = Router::new()
        .route("/generate", post(generate::generate_score))
        .route_layer(axum::middleware::from_fn(super::write_limit_layer));
    let ret = Router::new()
        .route("/data", post(data::get_score_data))
        .merge(compute);

    Ok(ret)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Java `ScoreParamsVo`：时间范围 / 颗粒度缺省不再被提取器以 422 拒绝，
    /// 而是由函数层返回「无效的时间范围」/「无效的时间颗粒度」。
    #[test]
    fn score_params_time_range_and_span_are_optional() {
        for body in [
            serde_json::json!({}),
            serde_json::json!({"startTime": null, "endTime": null, "span": null}),
        ] {
            let params: ScoreParams = serde_json::from_value(body.clone()).unwrap();
            assert_eq!(params.start_time, None, "{body}");
            assert_eq!(params.end_time, None, "{body}");
            assert_eq!(params.span, None, "{body}");
            assert_eq!(params.scope, None, "{body}");
            assert_eq!(params.generator_id, None, "{body}");
        }
    }

    /// 前端形态（毫秒数字 + DAY）与 Jackson 的数字字符串强制转换都能解析。
    #[test]
    fn score_params_parse_frontend_shape_and_numeric_strings() {
        let params: ScoreParams = serde_json::from_value(serde_json::json!({
            "startTime": 1762992000000i64, "endTime": 1763078399000i64,
            "span": "DAY", "scope": "PUNCTUATE",
        }))
        .unwrap();
        assert_eq!(params.start_time, Some(1_762_992_000_000.0));
        assert_eq!(params.end_time, Some(1_763_078_399_000.0));
        assert_eq!(params.span, Some(ScoreSpanParam::Day));
        assert_eq!(params.span.map(ScoreSpanParam::as_str), Some("DAY"));
        assert_eq!(params.scope.as_deref(), Some("PUNCTUATE"));

        let params: ScoreParams = serde_json::from_value(serde_json::json!({
            "startTime": "1762992000000", "endTime": "", "span": "DAY",
        }))
        .unwrap();
        assert_eq!(params.start_time, Some(1_762_992_000_000.0));
        assert_eq!(params.end_time, None);
    }

    /// 非法时间 / 颗粒度与 Jackson 一样在反序列化阶段失败（Spring 400）：
    /// 非数字字符串、布尔、对象，以及 DAY 之外的颗粒度。
    #[test]
    fn score_params_reject_shapes_jackson_rejects() {
        for body in [
            serde_json::json!({"startTime": "abc"}),
            serde_json::json!({"startTime": true}),
            serde_json::json!({"startTime": {}}),
            serde_json::json!({"endTime": []}),
            serde_json::json!({"span": "WEEK"}),
            serde_json::json!({"span": "day"}),
            serde_json::json!({"span": 1}),
        ] {
            assert!(
                serde_json::from_value::<ScoreParams>(body.clone()).is_err(),
                "must be rejected: {body}"
            );
        }
    }
}
