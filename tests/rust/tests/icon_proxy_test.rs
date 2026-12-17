//! `ICON_PROXY_BASE` 图片直链代理改写辅助的纯函数单测（无 DB / MinIO 依赖）。
//!
//! 改写是 Rust 独有功能（Java 无对应物），验收语义为**自洽且幂等**：
//! - 未设置 `ICON_PROXY_BASE` → 任何输入原样返回；
//! - 源站地址（含触发 host）→ 包裹为本后端 `/cdn/img-proxy?u=` 地址；
//! - 已是代理形态的地址（含历史缺陷留下的多层包裹）→ 收敛为恰好一层；
//! - `urlVariants` 的每个字符串值与主 `url` 同一规则；
//! - 非法输入不 panic。
//!
//! 纯函数测试全部走 [`rewrite_image_url_with_base`]（base 显式注入，不改
//! 环境变量、可并行）。两个入口函数（`rewrite_image_url` /
//! `rewrite_image_url_value`）读环境变量，涉及它们的测试共享一把锁串行
//! 执行（edition 2024 的 `set_var` 为 unsafe，二进制内没有其他测试触碰
//! 该变量，锁仅为串行化同一变量的读写）。期望值不借助被测函数生成，
//! 编码用测试本地的 [`enc`] 手工展开，避免循环论证。
//!
//! 夹具里的源站地址从被测常量 [`IMAGE_PROXY_TRIGGER_HOST`] 拼出，不在
//! 测试里再抄一份图床域名；「触发 host 必须在 img-proxy 白名单内」的契约
//! 在 router 的 `routes::cdn` 单测里断言（白名单常量在那边）。

use _functions::functions::api::{
    IMAGE_PROXY_TRIGGER_HOST, rewrite_image_url, rewrite_image_url_value,
    rewrite_image_url_with_base,
};

/// 源站直链夹具。
fn source() -> String {
    format!("https://{IMAGE_PROXY_TRIGGER_HOST}/images/2025-09-09/abc.png")
}

/// 触发 host 上任意 path / query 的地址（伪装、畸形形态夹具）。
fn at_trigger_host(tail: &str) -> String {
    format!("https://{IMAGE_PROXY_TRIGGER_HOST}{tail}")
}

const BASE: &str = "https://icon-proxy.example.com";
/// 单层代理地址（`url` 为**未编码**形态，内部先编码再拼进 `u=`）。
fn wrapped(url: &str, base: &str) -> String {
    format!(
        "{}/cdn/img-proxy?u={}",
        base.trim_end_matches('/'),
        enc(url)
    )
}

/// 测试本地的确定性 pct-encoding（覆盖夹具 URL 中出现的保留字符即可；
/// urlencoding::encode 对其余 unreserved 字符原样保留）。
fn enc(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    for c in url.chars() {
        match c {
            ':' => out.push_str("%3A"),
            '/' => out.push_str("%2F"),
            '?' => out.push_str("%3F"),
            '=' => out.push_str("%3D"),
            '@' => out.push_str("%40"),
            c => out.push(c),
        }
    }
    out
}

/// 共享环境变量锁：所有读/写 `ICON_PROXY_BASE` 的测试串行执行。
/// 忽略毒化（某断言失败后其余 env 测试仍可继续执行）。
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// 未设置 base：源站地址、代理形态地址、垃圾输入全部原样返回。
#[test]
fn unset_base_returns_input_unchanged() {
    let source = source();
    for input in [
        source.as_str(),
        wrapped(&source, BASE).as_str(),
        "",
        "%",
        "https://",
        "not a url",
    ] {
        assert_eq!(rewrite_image_url_with_base(input, None), input);
    }
}

/// 设置 base：源站地址包裹为代理地址；非触发 host 的地址原样返回。
#[test]
fn source_url_is_wrapped_and_foreign_untouched() {
    let source = source();
    assert_eq!(
        rewrite_image_url_with_base(&source, Some(BASE)),
        format!("{BASE}/cdn/img-proxy?u={}", enc(&source))
    );
    // 尾斜杠的 base 规范化后等价。
    assert_eq!(
        rewrite_image_url_with_base(&source, Some("https://icon-proxy.example.com/")),
        format!("{BASE}/cdn/img-proxy?u={}", enc(&source))
    );
    // 不含触发 host 的地址（即使 path 与代理路由同名）不包裹。
    let foreign = "https://assets.example.com/cdn/img-proxy?u=x.png";
    assert_eq!(rewrite_image_url_with_base(foreign, Some(BASE)), foreign);
    // 触发 host 出现在 query 子串也触发（与既有部署语义一致：子串匹配）。
    let query_hit = format!("https://assets.example.com/i.png?from={IMAGE_PROXY_TRIGGER_HOST}");
    assert_eq!(
        rewrite_image_url_with_base(&query_hit, Some(BASE)),
        wrapped(&query_hit, BASE)
    );
}

/// 幂等：单层代理地址是改写的**不动点**——再次提交（前端把上传返回的
/// fileUrl 直接当 icon url 提交）不再二次包裹。
#[test]
fn already_wrapped_url_is_a_fixpoint() {
    let once = wrapped(&source(), BASE);
    let twice = rewrite_image_url_with_base(&once, Some(BASE));
    assert_eq!(once, twice, "rewrite(rewrite(x)) must equal rewrite(x)");
}

/// 历史缺陷产生的双层包裹收敛回单层（读路径自愈）。
#[test]
fn double_wrapped_history_collapses_to_single_wrap() {
    let once = wrapped(&source(), BASE);
    let double = wrapped(&once, BASE);
    let healed = rewrite_image_url_with_base(&double, Some(BASE));
    assert_eq!(
        healed, once,
        "double wrap must collapse to exactly one layer"
    );
    // 收敛结果自身仍是不动点。
    assert_eq!(rewrite_image_url_with_base(&healed, Some(BASE)), healed);
}

/// 历史缺陷产生的多层包裹：解包上限内（≤4 层）收敛回单层，超出上限
/// （≥5 层的病态嵌套）原样返回、不再叠加。
#[test]
fn nested_wraps_heal_within_limit_and_stop_beyond() {
    let source = source();
    let single = wrapped(&source, BASE);
    // 4 层嵌套仍收敛为恰好一层。
    let mut url = source.clone();
    for _ in 0..4 {
        url = wrapped(&url, BASE);
    }
    assert_eq!(rewrite_image_url_with_base(&url, Some(BASE)), single);

    // 5 层起超出解包上限：原样返回（已是代理地址，不再叠加包裹）。
    let mut url = source;
    for _ in 0..5 {
        url = wrapped(&url, BASE);
    }
    assert_eq!(rewrite_image_url_with_base(&url, Some(BASE)), url);
}

/// 伪装成代理路由的垃圾输入不 panic、不产生多层嵌套。
#[test]
fn malformed_proxy_shapes_do_not_panic() {
    let mut inputs = [
        "/cdn/img-proxy",         // 无 query
        "/cdn/img-proxy?other=1", // 无 u=
        "/cdn/img-proxy?u=",      // 空 u=
        "/cdn/img-proxy?u=%ZZ",   // 非法 pct 编码
        "/not-cdn/img-proxy?u=x", // path 不同
    ]
    .map(at_trigger_host)
    .to_vec();
    // 无 scheme；空串；控制字符。
    inputs.extend([
        format!("://{IMAGE_PROXY_TRIGGER_HOST}/cdn/img-proxy?u=x"),
        String::new(),
        "\u{0}\u{7}".to_string(),
    ]);
    for input in inputs {
        let out = rewrite_image_url_with_base(&input, Some(BASE));
        // 不 panic 即达意；有触发 host 的输入允许被包裹，但绝不能多层嵌套。
        let layers = out.matches("/cdn/img-proxy?u=").count();
        assert!(
            layers <= 1,
            "input {input:?} must not gain nested wraps: {out:?}"
        );
    }
}

/// `urlVariants`：每个字符串值与主 url 同一规则；非字符串值、非对象值、
/// None 原样保留；已包裹的变体值同样幂等。
#[test]
fn url_variants_values_are_rewritten_like_main_url() {
    let _guard = env_lock();
    unsafe { std::env::set_var("ICON_PROXY_BASE", BASE) };

    let source = source();
    let input = serde_json::json!({
        "2x": source,
        "1x": "https://assets.example.com/keep.png",
        "nested": {"deep": source},
        "num": 3,
        "null": null,
    });
    let out = rewrite_image_url_value(Some(input)).expect("object maps to object");
    assert_eq!(
        out,
        serde_json::json!({
            "2x": wrapped(&source, BASE),
            "1x": "https://assets.example.com/keep.png",
            "nested": {"deep": source},
            "num": 3,
            "null": null,
        })
    );

    // 已包裹的变体值幂等。
    let once = rewrite_image_url_value(Some(serde_json::json!({ "2x": source })))
        .expect("object maps to object");
    let twice = rewrite_image_url_value(Some(once.clone())).expect("object maps to object");
    assert_eq!(once, twice);

    // 非对象与 None 原样保留。
    assert_eq!(
        rewrite_image_url_value(Some(serde_json::json!([source]))),
        Some(serde_json::json!([source]))
    );
    assert_eq!(rewrite_image_url_value(None), None);

    unsafe { std::env::remove_var("ICON_PROXY_BASE") };
}

/// base 未设置时 `urlVariants` 直通（读路径在任何环境配置下都不丢数据）。
#[test]
fn url_variants_pass_through_without_base() {
    let _guard = env_lock();
    unsafe { std::env::remove_var("ICON_PROXY_BASE") };

    let raw = serde_json::json!({ "2x": source(), "num": 1 });
    assert_eq!(rewrite_image_url_value(Some(raw.clone())), Some(raw));
    assert_eq!(rewrite_image_url_value(None), None);

    unsafe { std::env::remove_var("ICON_PROXY_BASE") };
}

/// 环境变量入口：设置了 `ICON_PROXY_BASE` 时与显式 base 的行为一致；
/// 未设置时原样返回；空白值视同未设置。
#[test]
fn env_entry_matches_explicit_base() {
    let _guard = env_lock();

    let source = source();
    unsafe { std::env::set_var("ICON_PROXY_BASE", BASE) };
    assert_eq!(rewrite_image_url(&source), wrapped(&source, BASE));
    let once = rewrite_image_url(&source);
    assert_eq!(
        rewrite_image_url(&once),
        once,
        "env entry must be idempotent"
    );
    assert_eq!(
        rewrite_image_url("https://assets.example.com/x.png"),
        "https://assets.example.com/x.png"
    );

    // 空白值视同未设置。
    unsafe { std::env::set_var("ICON_PROXY_BASE", "  ") };
    assert_eq!(rewrite_image_url(&source), source);

    unsafe { std::env::remove_var("ICON_PROXY_BASE") };
    assert_eq!(rewrite_image_url(&source), source);
}
