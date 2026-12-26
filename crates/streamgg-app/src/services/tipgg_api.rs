//! The TipGG API calls the screens make, typed. The app uses three
//! operations, `listStreamggWidgets`, `listStreamggTemplates` and `controlStreamggAlerts`, so they are
//! written out here instead of generated from TipGG's OpenAPI document. Every call goes through
//! [`tipgg_auth::request`], which validates it and attaches the device token.
//!
//! Everything in a response is untrusted text: show it as plain text, never as markup.

use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::services::AppHandle;
use crate::services::error::ServiceError;
use crate::services::tipgg_alerts::AlertAction;
use crate::services::tipgg_auth::{self, TipggRequest, TipggResponse};

/// A failed TipGG call.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    /// No answer from TipGG: signed out, unreachable, refused by the request checks, or a bug.
    #[error(transparent)]
    Unavailable(#[from] ServiceError),
    /// TipGG answered with an error. Branch on `code` and `reason`, never on `message`.
    #[error("TipGG answered {status} {code}: {message}")]
    Api {
        status: u16,
        code: String,
        message: String,
        request_id: Option<String>,
        reason: Option<String>,
    },
}

/// A widget of the signed-in profile (`StreamggWidget`); the app turns each into a browser source.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamggWidget {
    pub id: String,
    /// The widget kind, for example `tip_alert`.
    pub kind: String,
    pub frame: WidgetFrame,
    /// The overlay page's credential. `None` until the owner makes the widget's link on TipGG.
    pub overlay_token: Option<String>,
}

/// The widget's own frame in CSS pixels, for a browser source that hugs the widget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct WidgetFrame {
    pub width: u32,
    pub height: u32,
}

/// An overlay pack that ships with TipGG (`Template`), free or sold. Buying one stays on TipGG.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Template {
    pub id: String,
    pub name: String,
    pub by: String,
    pub scope: TemplateScope,
    /// The widget kinds a `widget` pack styles; empty for a full template.
    pub widget_kinds: Vec<String>,
    pub description: String,
    pub includes: Vec<String>,
    pub look: Look,
    /// How many streamer profiles use the pack.
    pub installs: u64,
    pub price: Money,
    /// Whether the profile can use the pack.
    pub owned: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TemplateScope {
    /// Styles every widget.
    Full,
    /// Styles only its `widget_kinds`.
    Widget,
}

/// The part of a pack's look the Overlays library shows: its two colours, as `#rrggbb`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Look {
    pub accent_color: Option<String>,
    pub background: Option<String>,
}

/// An amount in minor units of `currency` (`IDR`, `MYR`, `PHP`…).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Money {
    pub amount: i64,
    pub currency: String,
}

/// `GET /api/streamgg/widgets`: the profile's widgets with their overlay tokens.
pub async fn list_widgets(app: &AppHandle) -> Result<Vec<StreamggWidget>, ApiError> {
    get(app, "/api/streamgg/widgets").await
}

/// `GET /api/streamgg/templates`: the overlay packs, with whether the profile owns each.
pub async fn list_templates(app: &AppHandle) -> Result<Vec<Template>, ApiError> {
    get(app, "/api/streamgg/templates").await
}

/// `POST /api/streamgg/alert-control`: replays, skips or pauses the profile's alerts on every overlay.
pub async fn control_alerts(app: &AppHandle, action: AlertAction) -> Result<(), ApiError> {
    accepted(tipgg_auth::request(app, control_request(action)).await?)
}

fn control_request(action: AlertAction) -> TipggRequest {
    TipggRequest {
        method: "POST".into(),
        path: "/api/streamgg/alert-control".into(),
        body: Some(serde_json::json!({ "action": action }).to_string()),
    }
}

/// An answer without a body (204) on success.
fn accepted(response: TipggResponse) -> Result<(), ApiError> {
    if (200..300).contains(&response.status) {
        return Ok(());
    }
    parse(response)
}

async fn get<T: DeserializeOwned>(app: &AppHandle, path: &str) -> Result<T, ApiError> {
    let request = TipggRequest {
        method: "GET".into(),
        path: path.into(),
        body: None,
    };
    parse(tipgg_auth::request(app, request).await?)
}

/// TipGG's `{ data }` envelope on success, its `{ error }` envelope otherwise.
fn parse<T: DeserializeOwned>(response: TipggResponse) -> Result<T, ApiError> {
    #[derive(Deserialize)]
    struct Data<T> {
        data: T,
    }
    #[derive(Deserialize)]
    struct Failure {
        error: Option<Detail>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Detail {
        code: Option<String>,
        message: Option<String>,
        request_id: Option<String>,
        reason: Option<String>,
    }

    let status = response.status;
    if (200..300).contains(&status) {
        // A proxy or gateway page instead of TipGG's JSON.
        return serde_json::from_str::<Data<T>>(&response.body)
            .map(|envelope| envelope.data)
            .map_err(|_| ApiError::Api {
                status,
                code: "INTERNAL".into(),
                message: "TipGG sent a response that is not JSON".into(),
                request_id: None,
                reason: None,
            });
    }
    let detail = serde_json::from_str::<Failure>(&response.body)
        .ok()
        .and_then(|failure| failure.error);
    let Detail {
        code,
        message,
        request_id,
        reason,
    } = detail.unwrap_or(Detail {
        code: None,
        message: None,
        request_id: None,
        reason: None,
    });
    Err(ApiError::Api {
        status,
        code: code.unwrap_or_else(|| "INTERNAL".into()),
        message: message.unwrap_or_else(|| format!("HTTP {status}")),
        request_id,
        reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(status: u16, body: &str) -> TipggResponse {
        TipggResponse {
            status,
            body: body.into(),
        }
    }

    #[test]
    fn reads_widgets_and_templates_from_their_envelopes() {
        let widgets: Vec<StreamggWidget> = parse(response(
            200,
            r#"{"data":[{"id":"wgt_1","kind":"tip_alert","frame":{"width":600,"height":240},"overlayToken":"t"},
                {"id":"wgt_2","kind":"live_chat","frame":{"width":400,"height":600},"overlayToken":null}]}"#,
        ))
        .unwrap();
        assert_eq!(widgets[0].overlay_token.as_deref(), Some("t"));
        assert_eq!(widgets[1].overlay_token, None);
        assert_eq!(
            widgets[1].frame,
            WidgetFrame {
                width: 400,
                height: 600
            }
        );

        let templates: Vec<Template> = parse(response(
            200,
            r##"{"data":[{"id":"studio","name":"Studio","by":"TipGG","scope":"full","widgetKinds":[],
                "description":"d","includes":["Tip alert"],"look":{"accentColor":"#ff0000","background":"#000000",
                "radius":8,"font":"inter"},"installs":3,"price":{"amount":0,"currency":"IDR"},"owned":true}]}"##,
        ))
        .unwrap();
        assert_eq!(templates[0].scope, TemplateScope::Full);
        assert_eq!(templates[0].look.accent_color.as_deref(), Some("#ff0000"));
        assert_eq!(templates[0].price.amount, 0);
    }

    #[test]
    fn an_alert_action_is_sent_as_tipgg_names_it_and_needs_no_body_back() {
        let sent = |action| control_request(action).body.unwrap();
        assert_eq!(sent(AlertAction::ReplayLast), r#"{"action":"replay_last"}"#);
        assert_eq!(sent(AlertAction::SkipMedia), r#"{"action":"skip_media"}"#);
        assert!(accepted(response(204, "")).is_ok());
        assert!(matches!(
            accepted(response(409, r#"{"error":{"code":"CONFLICT","message":"m"}}"#)),
            Err(ApiError::Api { status: 409, ref code, .. }) if code == "CONFLICT"
        ));
    }

    #[test]
    fn an_error_says_what_tipgg_said_and_a_page_that_is_not_json_is_an_error() {
        let error = parse::<Vec<Template>>(response(
            429,
            r#"{"error":{"code":"RATE_LIMITED","message":"slow down","requestId":"r1"}}"#,
        ))
        .unwrap_err();
        assert!(matches!(
            error,
            ApiError::Api { status: 429, ref code, ref request_id, .. }
                if code == "RATE_LIMITED" && request_id.as_deref() == Some("r1")
        ));

        let error = parse::<Vec<Template>>(response(502, "<html>bad gateway</html>")).unwrap_err();
        assert!(matches!(error, ApiError::Api { ref code, ref message, .. }
            if code == "INTERNAL" && message == "HTTP 502"));
        let error = parse::<Vec<Template>>(response(200, "<html></html>")).unwrap_err();
        assert!(matches!(error, ApiError::Api { status: 200, ref code, .. } if code == "INTERNAL"));
    }
}
