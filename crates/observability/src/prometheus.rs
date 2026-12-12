//! Prometheus exporter（F15-14 W9-F2）。
//!
//! 通过 [`prometheus`] crate 把 [`MetricsRecorder`]
//! 的 counter / histogram / gauge 调用转译成 prometheus 标准格式，再用
//! 最小 tokio TcpListener HTTP/1.1 服务挂到 `metrics_bind`，被
//! prometheus / Grafana Agent / VictoriaMetrics 拉取。
//!
//! ## 设计取舍
//!   - 用 [`prometheus`] 0.13 而非 metrics-rs 系列：前者是 Rust 社区
//!     prometheus 标准实现，单进程模型直接对齐我们的 CLI 进程模型；
//!     metrics-rs 偏好长生命周期 daemon 模型
//!   - 标签集合**动态**注册：counter / histogram 首次出现时按 label keys
//!     注册 `*Vec`；同名指标后续 label key 变化会拒绝（防止指标爆炸）
//!   - HTTP 服务用裸 tokio TCP：避免引入 hyper / axum 这种数千行依赖；
//!     `/metrics` 是 1 个 GET 端点，请求/响应模板极短，自己处理足够
//!
//! ## 已知边界
//!   - CLI startup 在 config.toml 读取之前，所以 `[observability]`
//!     字段（`enable_metrics`、`metrics_bind`）当前必须经 `--metrics-bind`
//!     标志透传。与 F15-13 `--log-file` 同源限制
//!   - prometheus 命名规范：metric name 必须匹配 `[a-zA-Z_:][a-zA-Z0-9_:]*`；
//!     label name 同 metric name 规则。本模块**不**做硬校验，prometheus
//!     crate 的 `register_*` 会在不合法时返 Err；调用方代码里出现的名字
//!     是 `&'static str`，PR review 时人工把关

mod endpoint;

use prometheus::{
    CounterVec, HistogramOpts, HistogramVec, IntGaugeVec, Opts, Registry, TextEncoder,
};
use smallvec::SmallVec;
use std::{collections::HashMap, sync::Mutex};

use crate::metrics::MetricsRecorder;
pub use endpoint::{MetricsEndpoint, serve_metrics};

/// prometheus::Registry 的可观测包装。
///
/// 通过 `MetricsRecorder` trait 暴露给业务代码——counter_inc 等调用以
/// `(&'static name, &[(label, value)])` 形式进入，本结构按 label keys 在
/// `metrics_*` map 中索引到对应的 `*Vec`，再 `with_label_values` 取
/// 具体 child。
///
/// 同名 metric 不允许在不同调用点使用不同 label keys——这与 prometheus
/// 模型矛盾（同 metric 的所有 series 必须共享 label keys）。本实现遇到
/// 不一致 key 会**静默回退**到 `NullMetrics` 行为：丢弃该次观测并发
/// `tracing::warn!`。理由：metric 观测不应让请求路径 panic 或阻塞。
pub struct PrometheusMetrics {
    registry: Registry,
    counters: Mutex<HashMap<&'static str, Registered<CounterVec>>>,
    histograms: Mutex<HashMap<&'static str, Registered<HistogramVec>>>,
    gauges: Mutex<HashMap<&'static str, Registered<IntGaugeVec>>>,
}

struct Registered<V> {
    vec: V,
    label_keys: Vec<String>,
}

impl<V> Registered<V> {
    fn new(vec: V, keys: &[&str]) -> Self {
        Self {
            vec,
            label_keys: keys.iter().map(|key| (*key).to_owned()).collect(),
        }
    }
}

// 当前业务指标最多带两个标签；更多标签仍可溢出到堆上。
type LabelRefs<'a> = SmallVec<[&'a str; 2]>;

impl PrometheusMetrics {
    pub fn new() -> Self {
        Self {
            registry: Registry::new(),
            counters: Mutex::new(HashMap::new()),
            histograms: Mutex::new(HashMap::new()),
            gauges: Mutex::new(HashMap::new()),
        }
    }

    /// 渲染当前所有指标为 prometheus 文本格式（exposition format v0.0.4）。
    /// 直接当作 `/metrics` HTTP 端点的 body 返回。
    pub fn render(&self) -> String {
        let metric_families = self.registry.gather();
        let mut buffer = String::new();
        let encoder = TextEncoder::new();
        if let Err(error) = encoder.encode_utf8(&metric_families, &mut buffer) {
            // encode 失败极罕见（仅 utf-8 边界问题）；返一段可被 prometheus
            // 兼容的 comment 行让 scrape 端能看到症状。
            buffer.clear();
            buffer.push_str(&format!(
                "# encode_utf8 failed: {error}\n# HELP prom_render_error 1\n# TYPE prom_render_error counter\nprom_render_error 1\n"
            ));
        }
        buffer
    }

    fn ordered_labels<'a>(labels: &[(&'a str, &'a str)]) -> (LabelRefs<'a>, LabelRefs<'a>) {
        let mut pairs = SmallVec::<[(&str, &str); 2]>::from_slice(labels);
        pairs.sort_by(|left, right| left.0.cmp(right.0));
        pairs.into_iter().unzip()
    }
}

impl Default for PrometheusMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl MetricsRecorder for PrometheusMetrics {
    fn counter_inc(&self, name: &'static str, labels: &[(&str, &str)], value: u64) {
        let (keys, values) = Self::ordered_labels(labels);
        let mut guard = self
            .counters
            .lock()
            .expect("prometheus counters mutex poisoned");
        let entry = guard.entry(name).or_insert_with(|| {
            let vec = CounterVec::new(Opts::new(name, name), &keys)
                .expect("counter spec should be valid");
            if let Err(error) = self.registry.register(Box::new(vec.clone())) {
                tracing::warn!(metric = %name, ?error, "counter register failed");
            }
            Registered::new(vec, &keys)
        });
        if entry.label_keys.as_slice() != keys.as_slice() {
            tracing::warn!(
                metric = %name,
                expected = ?entry.label_keys,
                actual = ?keys,
                "counter label keys mismatch — observation dropped"
            );
            return;
        }
        entry.vec.with_label_values(&values).inc_by(value as f64);
    }

    fn histogram_observe(&self, name: &'static str, labels: &[(&str, &str)], value: f64) {
        let (keys, values) = Self::ordered_labels(labels);
        let mut guard = self
            .histograms
            .lock()
            .expect("prometheus histograms mutex poisoned");
        let entry = guard.entry(name).or_insert_with(|| {
            // 默认 bucket：覆盖 ms~分钟 量级延迟与 0~10k 计数量级；
            // 后续业务指标需要不同 bucket 时可以新增 named-bucket API。
            let opts = HistogramOpts::new(name, name).buckets(vec![
                0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
            ]);
            let vec = HistogramVec::new(opts, &keys).expect("histogram spec should be valid");
            if let Err(error) = self.registry.register(Box::new(vec.clone())) {
                tracing::warn!(metric = %name, ?error, "histogram register failed");
            }
            Registered::new(vec, &keys)
        });
        if entry.label_keys.as_slice() != keys.as_slice() {
            tracing::warn!(
                metric = %name,
                expected = ?entry.label_keys,
                actual = ?keys,
                "histogram label keys mismatch — observation dropped"
            );
            return;
        }
        entry.vec.with_label_values(&values).observe(value);
    }

    fn gauge_set(&self, name: &'static str, labels: &[(&str, &str)], value: f64) {
        let (keys, values) = Self::ordered_labels(labels);
        let mut guard = self
            .gauges
            .lock()
            .expect("prometheus gauges mutex poisoned");
        let entry = guard.entry(name).or_insert_with(|| {
            let vec =
                IntGaugeVec::new(Opts::new(name, name), &keys).expect("gauge spec should be valid");
            if let Err(error) = self.registry.register(Box::new(vec.clone())) {
                tracing::warn!(metric = %name, ?error, "gauge register failed");
            }
            Registered::new(vec, &keys)
        });
        if entry.label_keys.as_slice() != keys.as_slice() {
            tracing::warn!(
                metric = %name,
                expected = ?entry.label_keys,
                actual = ?keys,
                "gauge label keys mismatch — observation dropped"
            );
            return;
        }
        // gauge_set 接 f64，prometheus IntGauge 用 i64：四舍五入；
        // 业务侧目前的 gauge 值（lease 余量、in-flight 计数）天然整型。
        entry.vec.with_label_values(&values).set(value as i64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_inc_renders_to_prometheus_text() {
        let metrics = PrometheusMetrics::new();
        metrics.counter_inc("ingest_total", &[("category", "ai")], 3);
        metrics.counter_inc("ingest_total", &[("category", "ai")], 2);
        let text = metrics.render();
        assert!(
            text.contains("ingest_total"),
            "render 应包含 metric name：\n{text}"
        );
        assert!(
            text.contains("category=\"ai\""),
            "render 应包含 label：\n{text}"
        );
        // counter 累积为 5
        assert!(
            text.lines()
                .any(|line| line.starts_with("ingest_total{") && line.ends_with(" 5")),
            "counter 累积值应为 5：\n{text}"
        );
    }

    #[test]
    fn histogram_observe_renders_buckets_and_count() {
        let metrics = PrometheusMetrics::new();
        metrics.histogram_observe("ingest_duration_seconds", &[("stage", "fetch")], 0.04);
        metrics.histogram_observe("ingest_duration_seconds", &[("stage", "fetch")], 0.3);
        let text = metrics.render();
        assert!(text.contains("ingest_duration_seconds_bucket"));
        assert!(text.contains("ingest_duration_seconds_count"));
        assert!(text.contains("ingest_duration_seconds_sum"));
    }

    #[test]
    fn gauge_set_uses_latest_value() {
        let metrics = PrometheusMetrics::new();
        metrics.gauge_set("in_flight", &[], 5.0);
        metrics.gauge_set("in_flight", &[], 7.0);
        let text = metrics.render();
        assert!(
            text.lines()
                .any(|line| line.starts_with("in_flight") && line.ends_with(" 7")),
            "gauge 应取最近一次 set：\n{text}"
        );
    }

    #[test]
    fn reordered_and_mismatched_labels_preserve_registered_series() {
        let labels = [("z", "4"), ("b", "2"), ("c", "3"), ("a", "1")];
        for (len, expected) in [(2, r#"b="2",z="4""#), (4, r#"a="1",b="2",c="3",z="4""#)] {
            let metrics = PrometheusMetrics::new();
            let record = |labels: &[(&str, &str)], value: u64| {
                metrics.counter_inc("events", labels, value);
                metrics.histogram_observe("duration", labels, value as f64);
                metrics.gauge_set("load", labels, value as f64);
            };

            let mut reordered = labels[..len].to_vec();
            record(&reordered, 1);
            reordered.reverse();
            record(&reordered, 2);
            reordered[0].0 = "unexpected";
            record(&reordered, 9);
            record(&labels[..len], 4);

            let text = metrics.render();
            for (name, value) in [
                ("events", 7),
                ("duration_count", 3),
                ("duration_sum", 7),
                ("load", 4),
            ] {
                let expected_line = format!("{name}{{{expected}}} {value}");
                assert!(text.lines().any(|line| line == expected_line), "{text}");
            }
            assert!(!text.contains("unexpected"), "{text}");
        }
    }

    #[test]
    fn label_keys_mismatch_drops_observation_silently() {
        // 同 metric 第二次出现不同 label keys → observation 丢弃、不 panic。
        // counter 仍保持第一次注册的 label set。
        let metrics = PrometheusMetrics::new();
        metrics.counter_inc("conflict_metric", &[("a", "1")], 1);
        metrics.counter_inc("conflict_metric", &[("b", "2")], 9);
        let text = metrics.render();
        assert!(text.contains("a=\"1\""));
        assert!(!text.contains("b=\"2\""));
    }
}
