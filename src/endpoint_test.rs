//! Settings "Test endpoint" probes. Portable: builds a plain HTTP GET on the
//! configured models URL (with the configured auth header) and parses the
//! returned model ids; for the escalation role it also checks the configured
//! effort/date placement with a tiny chat request. No vendor or model id is
//! hardcoded here: everything comes from the supplied config.

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::{
    BackendConfig, DecisionConfig, EscalationConfig, decision_models_url, escalation_chat_url,
    escalation_models_url, primary_models_url,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndpointRole {
    Primary,
    Escalation,
    Decision,
}

impl EndpointRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Escalation => "escalation",
            Self::Decision => "decision",
        }
    }
}

/// One small chat probe used to check a request-field placement.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlacementAttempt {
    /// `top_level`, `template_kwargs`, or `template_kwargs_date_only`.
    pub placement: &'static str,
    pub status: Option<u16>,
    pub ok: bool,
    pub latency_ms: u32,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EndpointTestReport {
    pub role: Option<EndpointRole>,
    pub url: String,
    pub status: Option<u16>,
    pub latency_ms: u32,
    pub models: Vec<String>,
    pub configured_model: String,
    pub model_note: Option<String>,
    pub auth_sent: bool,
    pub error: Option<String>,
    /// Escalation-only: the placement checks.
    pub attempts: Vec<PlacementAttempt>,
    pub recommendation: Option<String>,
}

fn auth(req: reqwest::RequestBuilder, key: Option<&str>) -> (reqwest::RequestBuilder, bool) {
    match key.map(str::trim).filter(|k| !k.is_empty()) {
        Some(k) => (req.bearer_auth(k), true),
        None => (req, false),
    }
}

fn ids_from_models_body(body: &Value) -> Vec<String> {
    body.get("data")
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|e| e.get("id").and_then(|i| i.as_str()).map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Resolve an env-var-named token without storing anything.
fn env_api_key(name: Option<&str>) -> Option<String> {
    let name = name.map(str::trim).filter(|s| !s.is_empty())?;
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn model_note(configured: &str, ids: &[String]) -> Option<String> {
    let wanted = configured.trim();
    if wanted.is_empty() {
        return None;
    }
    if ids.iter().any(|id| id == wanted) {
        None
    } else if ids.is_empty() {
        Some(format!(
            "configured model `{wanted}` cannot be checked: the endpoint listed no models"
        ))
    } else {
        Some(format!(
            "configured model `{wanted}` is not in the endpoint's list (have: {})",
            ids.join(", ")
        ))
    }
}

async fn fetch_models(
    url: &str,
    key: Option<&str>,
    connect_timeout_ms: u64,
    timeout_ms: u64,
    role: EndpointRole,
    configured_model: &str,
) -> EndpointTestReport {
    let client = match reqwest::Client::builder()
        .connect_timeout(Duration::from_millis(connect_timeout_ms.max(1)))
        .timeout(Duration::from_millis(timeout_ms.max(1)))
        .no_proxy()
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return EndpointTestReport {
                role: Some(role),
                url: url.to_string(),
                configured_model: configured_model.to_string(),
                error: Some(format!("HTTP client: {e}")),
                ..Default::default()
            };
        }
    };
    let (rb, auth_sent) = auth(client.get(url), key);
    let started = Instant::now();
    let mut report = EndpointTestReport {
        role: Some(role),
        url: url.to_string(),
        configured_model: configured_model.to_string(),
        auth_sent,
        ..Default::default()
    };
    match rb.send().await {
        Ok(resp) => {
            let status = resp.status();
            report.status = Some(status.as_u16());
            report.latency_ms = started.elapsed().as_millis().min(u32::MAX as u128) as u32;
            let text = resp.text().await.unwrap_or_default();
            if status.is_success() {
                match serde_json::from_str::<Value>(&text) {
                    Ok(v) => {
                        report.models = ids_from_models_body(&v);
                        report.model_note = model_note(configured_model, &report.models);
                    }
                    Err(e) => {
                        report.error = Some(format!("HTTP {} but the body is not JSON: {e}", status.as_u16()));
                    }
                }
            } else {
                let snippet: String = text.chars().take(160).collect();
                report.error = Some(format!(
                    "HTTP {}: {}",
                    status.as_u16(),
                    snippet.trim().replace('\n', " ")
                ));
            }
        }
        Err(e) => {
            report.latency_ms = started.elapsed().as_millis().min(u32::MAX as u128) as u32;
            report.error = Some(format!("request failed: {e}"));
        }
    }
    report
}

/// Primary role: GET the models URL with the resolved bearer token (env var
/// first, then the stored secret, matching `BackendConfig::resolve_api_key`).
pub async fn test_primary(cfg: &BackendConfig) -> EndpointTestReport {
    crate::ensure_tls_provider();
    let key = cfg.resolve_api_key();
    let report = fetch_models(
        &primary_models_url(cfg),
        key.as_deref(),
        cfg.connect_timeout_ms,
        cfg.request_timeout_ms.min(20_000),
        EndpointRole::Primary,
        &cfg.model,
    )
    .await;
    log_report(&report);
    report
}

/// Decision role: GET the models endpoint with the env-var token if named.
pub async fn test_decision(cfg: &DecisionConfig) -> EndpointTestReport {
    crate::ensure_tls_provider();
    let key = env_api_key(cfg.api_key_env.as_deref());
    let report = fetch_models(
        &decision_models_url(cfg),
        key.as_deref(),
        cfg.timeout_ms,
        cfg.timeout_ms.max(1000),
        EndpointRole::Decision,
        &cfg.model,
    )
    .await;
    log_report(&report);
    report
}

/// Escalation role: GET the models URL, then (when a model id is known and a
/// reasoning effort parameter is configured) POST a tiny chat request with the
/// effort top-level and again inside `chat_template_kwargs` (plus
/// `current_date` when session-date pinning is on) so a rejected placement is
/// visible immediately in the Settings panel.
pub async fn test_escalation(cfg: &EscalationConfig) -> EndpointTestReport {
    crate::ensure_tls_provider();
    let key = crate::escalation::resolve_api_key(cfg);
    let mut report = fetch_models(
        &escalation_models_url(cfg),
        key.as_deref(),
        cfg.connect_timeout_ms,
        cfg.request_timeout_ms.min(20_000),
        EndpointRole::Escalation,
        &cfg.model,
    )
    .await;

    let model = if !cfg.model.trim().is_empty() {
        cfg.model.trim().to_string()
    } else {
        report.models.first().cloned().unwrap_or_default()
    };
    let effort_param = cfg
        .reasoning_effort_param
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string);
    let effort = {
        let d = cfg.default_reasoning_effort.trim();
        if !d.is_empty() {
            d.to_string()
        } else {
            cfg.reasoning_effort_levels.first().cloned().unwrap_or_default()
        }
    };
    let date_on = cfg.pin_session_date;
    let date = crate::escalation::today_date();
    if model.is_empty() {
        report.recommendation = Some(
            "No model id configured or listed: set Model before testing chat fields.".into(),
        );
        log_report(&report);
        return report;
    }
    let has_effort = effort_param.is_some() && !effort.is_empty();
    if !has_effort && !date_on {
        report.recommendation = Some(
            "No reasoning-effort parameter configured: only the models URL was tested.".into(),
        );
        log_report(&report);
        return report;
    }

    let chat_url = escalation_chat_url(cfg);
    let client = match reqwest::Client::builder()
        .connect_timeout(Duration::from_millis(cfg.connect_timeout_ms.max(1)))
        .timeout(Duration::from_millis(cfg.first_token_timeout_ms.max(1000)))
        .no_proxy()
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            report.error = Some(format!("HTTP client: {e}"));
            log_report(&report);
            return report;
        }
    };
    let mut attempts = Vec::new();
    if effort_param.is_some() && !effort.is_empty() {
        attempts.push(
            post_probe(
                &client,
                &chat_url,
                key.as_deref(),
                cfg,
                &model,
                "top_level",
                effort_param.as_deref(),
                Some(&effort),
                false,
                date_on.then_some(date.as_str()),
            )
            .await,
        );
        attempts.push(
            post_probe(
                &client,
                &chat_url,
                key.as_deref(),
                cfg,
                &model,
                "template_kwargs",
                effort_param.as_deref(),
                Some(&effort),
                true,
                date_on.then_some(date.as_str()),
            )
            .await,
        );
    } else if date_on {
        attempts.push(
            post_probe(
                &client,
                &chat_url,
                key.as_deref(),
                cfg,
                &model,
                "template_kwargs_date_only",
                None,
                None,
                false,
                Some(date.as_str()),
            )
            .await,
        );
    }
    let top = attempts.iter().find(|a| a.placement == "top_level");
    let tmpl = attempts
        .iter()
        .find(|a| a.placement == "template_kwargs" || a.placement == "template_kwargs_date_only");
    report.recommendation = if cfg.reasoning_effort_in_template_kwargs {
        match (tmpl, top) {
            (Some(t), _) if t.ok => None,
            (Some(t), Some(x)) if x.ok => Some(format!(
                "`chat_template_kwargs` placement returned HTTP {} while top-level `{}` returned HTTP {}: uncheck \"Send the effort value inside chat_template_kwargs\".",
                t.status.map(|s| s.to_string()).unwrap_or_else(|| "error".into()),
                effort_param.clone().unwrap_or_default(),
                x.status.map(|s| s.to_string()).unwrap_or_else(|| "error".into()),
            )),
            (Some(t), Some(x)) => Some(format!(
                "Both placements failed (chat_template_kwargs HTTP {}, top-level HTTP {}): check the model id, URL and auth.",
                t.status.map(|s| s.to_string()).unwrap_or_else(|| "error".into()),
                x.status.map(|s| s.to_string()).unwrap_or_else(|| "error".into()),
            )),
            _ => None,
        }
    } else {
        match (top, tmpl) {
            (Some(t), _) if t.ok => None,
            (Some(t), Some(x)) if x.ok => Some(format!(
                "top-level `{}` returned HTTP {} while `chat_template_kwargs` returned HTTP {}: check \"Send the effort value inside chat_template_kwargs\".",
                effort_param.clone().unwrap_or_default(),
                t.status.map(|s| s.to_string()).unwrap_or_else(|| "error".into()),
                x.status.map(|s| s.to_string()).unwrap_or_else(|| "error".into()),
            )),
            (Some(t), Some(x)) => Some(format!(
                "Both placements failed (top-level HTTP {}, chat_template_kwargs HTTP {}): check the model id, URL and auth.",
                t.status.map(|s| s.to_string()).unwrap_or_else(|| "error".into()),
                x.status.map(|s| s.to_string()).unwrap_or_else(|| "error".into()),
            )),
            _ => None,
        }
    };
    report.attempts = attempts;
    log_report(&report);
    report
}

#[allow(clippy::too_many_arguments)]
async fn post_probe(
    client: &reqwest::Client,
    url: &str,
    key: Option<&str>,
    cfg: &EscalationConfig,
    model: &str,
    placement: &'static str,
    effort_param: Option<&str>,
    effort: Option<&str>,
    in_template_kwargs: bool,
    date: Option<&str>,
) -> PlacementAttempt {
    let mut body = json!({
        "model": model,
        "messages": [{"role": "user", "content": "ping"}],
        "stream": false,
        "max_tokens": cfg.max_tokens.clamp(1, 8),
    });
    if let (Some(param), Some(val)) = (effort_param, effort) {
        if in_template_kwargs {
            body["chat_template_kwargs"] = json!({ param: val });
        } else {
            body[param] = json!(val);
        }
    }
    if let Some(d) = date {
        if let Some(obj) = body.get_mut("chat_template_kwargs").and_then(|v| v.as_object_mut()) {
            obj.insert("current_date".to_string(), json!(d));
        } else {
            body["chat_template_kwargs"] = json!({"current_date": d});
        }
    }
    let mut rb = client.post(url).json(&body);
    for (k, v) in &cfg.extra_headers {
        if !k.trim().is_empty() && !v.trim().is_empty() {
            rb = rb.header(k.trim(), v.trim());
        }
    }
    let (rb, _) = auth(rb, key);
    let started = Instant::now();
    match rb.send().await {
        Ok(resp) => {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            PlacementAttempt {
                placement,
                status: Some(status.as_u16()),
                ok: status.is_success(),
                latency_ms: started.elapsed().as_millis().min(u32::MAX as u128) as u32,
                detail: if status.is_success() {
                    None
                } else {
                    Some(text.chars().take(160).collect::<String>().trim().replace('\n', " "))
                },
            }
        }
        Err(e) => PlacementAttempt {
            placement,
            status: None,
            ok: false,
            latency_ms: started.elapsed().as_millis().min(u32::MAX as u128) as u32,
            detail: Some(format!("request failed: {e}")),
        },
    }
}

/// Safe one-line log entry for an endpoint test (never includes headers or keys).
pub fn log_report(report: &EndpointTestReport) {
    let role = report.role.map(|r| r.as_str()).unwrap_or("-");
    let status = report.status.map(|s| s.to_string()).unwrap_or_else(|| "-".into());
    let placements: String = report
        .attempts
        .iter()
        .map(|a| {
            format!(
                "{}={}",
                a.placement,
                a.status.map(|s| s.to_string()).unwrap_or_else(|| "err".into())
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    crate::logging::info(&format!(
        "endpoint test: role={role} host={} status={status} latency_ms={} models={} auth={} placement={} match={}",
        crate::escalation::host_of(&report.url),
        report.latency_ms,
        report.models.len(),
        report.auth_sent,
        if placements.is_empty() { "-" } else { &placements },
        match &report.model_note {
            None => "yes",
            Some(_) => "no",
        },
    ));
}

/// Short human-readable summary lines for the Settings panel.
pub fn summary_lines(report: &EndpointTestReport) -> Vec<String> {
    let mut out = Vec::new();
    let head = match (report.status, &report.error) {
        (Some(s), None) => format!(
            "HTTP {s} · {} ms · {} model id(s): {}",
            report.latency_ms,
            report.models.len(),
            if report.models.is_empty() {
                "(none)".to_string()
            } else {
                report.models.join(", ")
            }
        ),
        (_, Some(e)) => format!("{} ms · {e}", report.latency_ms),
        (None, None) => format!("{} ms", report.latency_ms),
    };
    out.push(head);
    if let Some(n) = &report.model_note {
        out.push(format!("Warning: {n}"));
    }
    for a in &report.attempts {
        let status = a
            .status
            .map(|s| format!("HTTP {s}"))
            .unwrap_or_else(|| "error".into());
        let detail = a
            .detail
            .as_deref()
            .filter(|d| !d.is_empty())
            .map(|d| format!(" — {d}"))
            .unwrap_or_default();
        out.push(format!(
            "{}: {} ({} ms){}",
            a.placement, status, a.latency_ms, detail
        ));
    }
    if let Some(rec) = &report.recommendation {
        out.push(rec.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_note_only_warns_on_real_mismatch() {
        let ids = vec!["a".to_string(), "b".to_string()];
        assert!(model_note("a", &ids).is_none());
        assert!(model_note("", &ids).is_none());
        assert!(model_note("c", &ids).unwrap().contains("not in the endpoint's list"));
        assert!(model_note("c", &[]).unwrap().contains("listed no models"));
    }

    #[test]
    fn reports_are_serializable_safe_summaries() {
        let r = EndpointTestReport {
            role: Some(EndpointRole::Escalation),
            url: "http://example.test:1/v1/models".into(),
            status: Some(200),
            latency_ms: 12,
            models: vec!["m1".into()],
            configured_model: "m1".into(),
            model_note: None,
            auth_sent: true,
            error: None,
            attempts: vec![PlacementAttempt {
                placement: "top_level",
                status: Some(200),
                ok: true,
                latency_ms: 5,
                detail: None,
            }],
            recommendation: None,
        };
        let lines = summary_lines(&r);
        assert!(lines[0].contains("HTTP 200"));
        assert!(lines[1].contains("top_level"));
        assert!(!lines.join(" ").contains("Bearer"));
    }
}
