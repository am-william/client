use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde_json::json;
use serde_json::Value;
use std::collections::HashMap;
use tauri::{AppHandle, Emitter, State};

use crate::api::{request::ApiRequestClient, session::ApiSessionStore};
use crate::commands::api_session::fresh_api_context;
use crate::commands::client_launcher::pull_up;
use crate::service::connect::{ConnectService, TokenRequestBody};

#[tauri::command]
pub async fn get_connect_token(
    app: AppHandle,
    session: State<'_, ApiSessionStore>,
    body: TokenRequestBody,
    rdp_params: Option<HashMap<String, String>>,
) -> Result<(), String> {
    let context = match fresh_api_context(&app, &session).await {
        Ok(context) => context,
        Err(e) => {
            let _ = app.emit(
                "get-token-failure",
                json!({ "status": 401, "data": e.to_string() }),
            );
            return Ok(());
        }
    };

    let api = match ApiRequestClient::from_session(&context) {
        Ok(api) => api,
        Err(error) => {
            let _ = app.emit(
                "get-token-failure",
                json!({ "status": 0, "data": error.to_string() }),
            );
            return Ok(());
        }
    };

    let token_service = ConnectService::new(api);
    let token_data = token_service.get_connect_token(&body).await;

    if token_data.status != 201 {
        let _ = app.emit(
            "get-token-failure",
            json!({ "status": token_data.status, "data": token_data.data }),
        );
        return Ok(());
    }

    let token_id = match parse_token_id(&token_data.data) {
        Ok(token_id) => token_id,
        Err(error) => {
            let _ = app.emit(
                "get-token-failure",
                json!({ "status": token_data.status, "data": error }),
            );
            return Ok(());
        }
    };

    let url_data = token_service
        .get_local_client_url(&token_id, rdp_params.as_ref())
        .await;
    log::info!("get_connect_token success: {:?}", url_data);

    let client_url = match parse_client_url(&url_data.data) {
        Ok(client_url) => client_url,
        Err(error) => {
            let _ = app.emit(
                "get-token-failure",
                json!({ "status": url_data.status, "data": error }),
            );
            return Ok(());
        }
    };

    let printers_redirect = rdp_params
        .as_ref()
        .and_then(|params| params.get("printers_redirect"))
        .map(|value| value == "1")
        .unwrap_or(false);
    let client_url = if printers_redirect {
        apply_printer_redirect(&client_url)
    } else {
        client_url
    };

    if let Err(error) = pull_up(app.clone(), client_url) {
        let _ = app.emit("pull-up-failure", json!({ "error": error }));
    }

    Ok(())
}

fn parse_token_id(data: &str) -> Result<String, String> {
    let value = serde_json::from_str::<Value>(data)
        .map_err(|error| format!("parse token response failed: {}", error))?;

    value
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "token response missing string field `id`".to_string())
}

fn parse_client_url(data: &str) -> Result<String, String> {
    let value = serde_json::from_str::<Value>(data)
        .map_err(|error| format!("parse client url response failed: {}", error))?;

    value
        .get("url")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "client url response missing string field `url`".to_string())
}

const RDP_PRINTERS_KEY: &str = "redirectprinters:i:";

/// Ativa o redirecionamento de impressoras no conteúdo .rdp gerado pelo servidor.
///
/// Servidores JumpServer < v5.2 fixam `redirectprinters:i:0` e ignoram o parâmetro
/// `printers_redirect`. A URL `jms://<base64(JSON)>` traz o .rdp em `file.content`;
/// aqui trocamos o valor para 1 antes de entregar ao go-client.
/// Qualquer falha devolve a URL original (nunca bloqueia a conexão).
fn apply_printer_redirect(url: &str) -> String {
    match try_apply_printer_redirect(url) {
        Ok(Some(new_url)) => {
            log::info!("printer redirection enabled in rdp content");
            new_url
        }
        Ok(None) => url.to_string(),
        Err(error) => {
            log::warn!("printer redirection skipped: {}", error);
            url.to_string()
        }
    }
}

fn try_apply_printer_redirect(url: &str) -> Result<Option<String>, String> {
    let Some(payload) = url.strip_prefix("jms://") else {
        return Ok(None);
    };

    let decoded = BASE64
        .decode(payload.trim())
        .map_err(|error| format!("invalid base64: {}", error))?;
    let mut info: Value =
        serde_json::from_slice(&decoded).map_err(|error| format!("invalid json: {}", error))?;

    if info.get("protocol").and_then(Value::as_str) != Some("rdp") {
        return Ok(None);
    }

    let Some(content) = info
        .get("file")
        .and_then(|file| file.get("content"))
        .and_then(Value::as_str)
    else {
        return Ok(None);
    };

    if content.lines().any(|line| line.starts_with("signature:s:")) {
        return Err("rdp file is signed; editing it would invalidate the signature".into());
    }

    let new_content = set_printers_redirect(content);
    if new_content == content {
        return Ok(None);
    }

    info["file"]["content"] = Value::String(new_content);
    let encoded = serde_json::to_vec(&info).map_err(|error| error.to_string())?;
    Ok(Some(format!("jms://{}", BASE64.encode(encoded))))
}

fn set_printers_redirect(content: &str) -> String {
    let mut found = false;
    let mut lines: Vec<String> = content
        .lines()
        .map(|line| {
            if line.trim_start().starts_with(RDP_PRINTERS_KEY) {
                found = true;
                format!("{}1", RDP_PRINTERS_KEY)
            } else {
                line.to_string()
            }
        })
        .collect();

    if !found {
        lines.push(format!("{}1", RDP_PRINTERS_KEY));
    }

    let mut result = lines.join("\n");
    result.push('\n');
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_url(protocol: &str, content: &str) -> String {
        let info = json!({
            "protocol": protocol,
            "file": { "name": "user-asset", "content": content },
            "token": { "id": "t", "value": "v" }
        });
        format!("jms://{}", BASE64.encode(info.to_string()))
    }

    fn content_of(url: &str) -> String {
        let decoded = BASE64.decode(url.strip_prefix("jms://").unwrap()).unwrap();
        let info: Value = serde_json::from_slice(&decoded).unwrap();
        info["file"]["content"].as_str().unwrap().to_string()
    }

    #[test]
    fn switches_zero_to_one() {
        let url = make_url("rdp", "full address:s:h:3389\nredirectprinters:i:0\nsmart sizing:i:0\n");
        let out = apply_printer_redirect(&url);
        assert_eq!(
            content_of(&out),
            "full address:s:h:3389\nredirectprinters:i:1\nsmart sizing:i:0\n"
        );
    }

    #[test]
    fn appends_when_missing() {
        let url = make_url("rdp", "full address:s:h:3389\n");
        let out = apply_printer_redirect(&url);
        assert_eq!(content_of(&out), "full address:s:h:3389\nredirectprinters:i:1\n");
    }

    #[test]
    fn already_enabled_is_unchanged() {
        let url = make_url("rdp", "redirectprinters:i:1\n");
        assert_eq!(apply_printer_redirect(&url), url);
    }

    #[test]
    fn keeps_signed_file() {
        let url = make_url("rdp", "redirectprinters:i:0\nsignscope:s:x\nsignature:s:abc\n");
        assert_eq!(apply_printer_redirect(&url), url);
    }

    #[test]
    fn ignores_other_protocols() {
        let url = make_url("vnc", "redirectprinters:i:0\n");
        assert_eq!(apply_printer_redirect(&url), url);
    }

    #[test]
    fn invalid_payload_returns_original() {
        let url = "jms://@@not-base64@@".to_string();
        assert_eq!(apply_printer_redirect(&url), url);
        let http = "https://example.com".to_string();
        assert_eq!(apply_printer_redirect(&http), http);
    }
}
