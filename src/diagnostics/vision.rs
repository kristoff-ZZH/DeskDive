use crate::{
    config::{AppConfig, CredentialsStore, SecretValue},
    models::{
        BrainPlan, Catalog, ModelError, RoutePlan, SessionMeter, WireProtocol, routing::Transport,
    },
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{io::Cursor, time::Duration};

#[derive(serde::Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum VisionProbe {
    Matched,
    Mismatch,
    Unsupported,
    Rejected { http_status: u16 },
    InvalidResponse,
    TransportError,
    Timeout,
}

fn test_card() -> Result<(String, String), ModelError> {
    let colors = [
        ("red", [255, 0, 0]),
        ("blue", [0, 0, 255]),
        ("green", [0, 255, 0]),
        ("yellow", [255, 255, 0]),
        ("black", [0, 0, 0]),
        ("white", [255, 255, 255]),
    ];
    let seed = uuid::Uuid::new_v4().into_bytes();
    let left = usize::from(seed[0]) % colors.len();
    let right = (left + 1 + usize::from(seed[1]) % (colors.len() - 1)) % colors.len();
    let image = image::RgbImage::from_fn(128, 64, |x, _| {
        image::Rgb(colors[if x < 64 { left } else { right }].1)
    });
    let mut png = Cursor::new(Vec::new());
    image
        .write_to(&mut png, image::ImageFormat::Png)
        .map_err(|_| ModelError::Unavailable("Cannot encode vision test image".into()))?;
    let expected = format!("{} {}", colors[left].0, colors[right].0);
    Ok((STANDARD.encode(png.into_inner()), expected))
}

pub(crate) async fn probe(
    app: &AppConfig,
    name: &str,
    store: &dyn CredentialsStore,
) -> Result<VisionProbe, ModelError> {
    let BrainPlan::Remote(route) = RoutePlan::resolve(app, &Catalog::builtin())?.brain else {
        return Ok(VisionProbe::Unsupported);
    };
    if route.provider_name != name {
        return Err(ModelError::Config(
            "Select the active Brain provider".into(),
        ));
    }
    if route.protocol != WireProtocol::OpenAiChat {
        return Ok(VisionProbe::Unsupported);
    }
    SessionMeter::new(app.control.max_session_micro_usd).reserve(&route)?;
    let mut provider = app.providers[name].clone();
    route.project_provider(&mut provider);
    let (key, _) = store.resolve(&provider)?;
    let url = route.endpoint.parse_url()?;
    let transport = Transport::diagnostic(
        &url,
        key.as_ref().map(SecretValue::expose),
        route.protocol.profile_adapter(),
        &route.http_headers,
    )?;
    let (image, expected) = test_card()?;
    let mut body = json!({
        "messages": [{"role":"user","content":[
            {"type":"text","text":"Name the left and right colors, in that order. Reply with two English words only."},
            {"type":"image_url","image_url":{"url":format!("data:image/png;base64,{image}")}}
        ]}],
        "stream": false
    });
    if let Some(model) = route.model {
        body["model"] = json!(model);
    }
    if crate::models::routing::disable_thinking(&provider.profile()) {
        body["chat_template_kwargs"] = json!({"enable_thinking":false});
    }
    let effort = provider
        .reasoning_effort
        .as_deref()
        .map(str::trim)
        .filter(|e| !e.is_empty());
    if let Some(effort) = effort {
        body["reasoning_effort"] = json!(effort);
    }
    if url.host_str() == Some("api.openai.com") || effort.is_some() {
        body["max_completion_tokens"] = json!(128);
    } else {
        body["max_tokens"] = json!(128);
    }
    let request = transport
        .post("/chat/completions")
        .timeout(Duration::from_secs(route.timeout_secs.min(30)))
        .json(&body);
    Ok(match check(request, &expected).await {
        Ok(outcome) => outcome,
        Err(e) if e.is_timeout() => VisionProbe::Timeout,
        Err(_) => VisionProbe::TransportError,
    })
}

async fn check(
    request: reqwest::RequestBuilder,
    expected: &str,
) -> Result<VisionProbe, reqwest::Error> {
    let mut response = request.send().await?;
    if !response.status().is_success() {
        return Ok(VisionProbe::Rejected {
            http_status: response.status().as_u16(),
        });
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > 64 * 1024 {
            return Ok(VisionProbe::InvalidResponse);
        }
        body.extend_from_slice(&chunk);
    }
    let Ok(value) = serde_json::from_slice::<Value>(&body) else {
        return Ok(VisionProbe::InvalidResponse);
    };
    let Some(text) = value["choices"][0]["message"]["content"].as_str() else {
        return Ok(VisionProbe::InvalidResponse);
    };
    let answer = text
        .split(|c: char| c.is_ascii_whitespace() || matches!(c, ',' | '.'))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    Ok(if answer.is_empty() {
        VisionProbe::InvalidResponse
    } else if answer.eq_ignore_ascii_case(expected) {
        VisionProbe::Matched
    } else {
        VisionProbe::Mismatch
    })
}
