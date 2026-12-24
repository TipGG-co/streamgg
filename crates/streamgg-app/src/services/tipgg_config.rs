//! Where this build reaches TipGG. Each value comes from a build-time environment variable (`option_env!`, so a
//! change needs a rebuild) so a staging or local build points elsewhere without code changes. None is a secret.
//!
//! Running against a local TipGG (`make dev`): `STREAMGG_TIPGG_API_URL=http://localhost:8080 cargo run -p streamgg-app`.
//! The web origin then defaults to `http://localhost:3000`, the overlay origin to `http://localhost:5173` and realtime
//! to `ws://localhost:8081/studio`.

use url::Url;

/// The public TipGG API. Only the services talk to it, through `tipgg_auth`.
const API_URL: &str = match option_env!("STREAMGG_TIPGG_API_URL") {
    Some(url) => url,
    None => "https://api.tipgg.co",
};
/// TipGG's web app: the pairing approval page and the integrations page live here.
const WEB_URL: Option<&str> = option_env!("STREAMGG_TIPGG_WEB_URL");
const DEFAULT_WEB_URL: &str = "https://tipgg.co";
/// TipGG's local `make dev` web app, the default when the API is on this machine.
const LOCAL_WEB_URL: &str = "http://localhost:3000";
/// Where TipGG serves its widget overlay pages (TipGG's `apps/overlay`).
const OVERLAY_URL: Option<&str> = option_env!("STREAMGG_TIPGG_OVERLAY_URL");
/// TipGG's local overlay dev server, the default when the API is on this machine.
const LOCAL_OVERLAY_URL: &str = "http://localhost:5173";
/// TipGG realtime's StreamGG endpoint (`GET /studio`, device token in a header).
const REALTIME_URL: Option<&str> = option_env!("STREAMGG_TIPGG_REALTIME_URL");
/// TipGG's local `make dev` realtime server, the default when the API is on this machine.
const LOCAL_REALTIME_URL: &str = "ws://localhost:8081/studio";

pub fn api_url() -> Option<Url> {
    secure(API_URL)
}

pub fn web_url() -> Option<Url> {
    secure(web_url_for(WEB_URL, API_URL))
}

/// TipGG's page where a streamer links, relinks or unlinks YouTube and TikTok.
pub fn integrations_url() -> Option<Url> {
    web_url()?.join("/dashboard/integrations").ok()
}

/// TipGG's editor for the streamer's Creator Page, the public tip page.
pub fn creator_page_url() -> Option<Url> {
    web_url()?.join("/dashboard/creator-page").ok()
}

/// TipGG's widget editor, where a streamer makes a widget's overlay link.
pub fn studio_url() -> Option<Url> {
    web_url()?.join("/dashboard/studio").ok()
}

fn web_url_for(configured: Option<&'static str>, api: &str) -> &'static str {
    match configured.filter(|url| !url.is_empty()) {
        Some(url) => url,
        None if is_local(api) => LOCAL_WEB_URL,
        None => DEFAULT_WEB_URL,
    }
}

/// A plain-HTTP API on this machine: TipGG's `make dev`.
fn is_local(api: &str) -> bool {
    secure(api).is_some_and(|url| is_loopback(&url)) && api.starts_with("http:")
}

pub fn overlay_url() -> Option<Url> {
    overlay_url_for(OVERLAY_URL, API_URL, &web_url()?)
}

/// The configured overlay origin; else TipGG's local overlay server when the API is local; else
/// `overlay.` in front of the web host (`https://tipgg.co` serves overlays from `https://overlay.tipgg.co`).
fn overlay_url_for(configured: Option<&str>, api: &str, web: &Url) -> Option<Url> {
    match configured.filter(|url| !url.is_empty()) {
        Some(url) => secure(url),
        None if is_local(api) => secure(LOCAL_OVERLAY_URL),
        None => {
            let mut url = web.clone();
            url.set_host(Some(&format!("overlay.{}", web.host_str()?)))
                .ok()?;
            url.set_path("/");
            url.set_query(None);
            url.set_fragment(None);
            secure(url.as_str())
        }
    }
}

/// A widget's overlay page, `<overlay>/<slug>?token=<token>`, built the way TipGG's studio builds it
/// (`apps/web/src/lib/studio.ts`). The slug only names the page; the token alone decides what renders, so
/// the result is a credential: keep it in memory, never log or save it. `None` for a kind that is not a
/// plain word, since it comes from TipGG and lands in the path.
pub fn overlay_page(overlay: &Url, kind: &str, token: &str) -> Option<Url> {
    let slug = match kind {
        "tip_alert" => "alert",
        "activity_feed" => "activity",
        "tip_goal" => "goal",
        "spin_wheel" => "wheel",
        "running_text" => "running-text",
        "live_chat" => "chat",
        other => other,
    };
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-';
    if slug.is_empty() || !slug.bytes().all(plain) || token.is_empty() {
        return None;
    }
    let mut url = overlay.join(&format!("/{slug}")).ok()?;
    url.query_pairs_mut().clear().append_pair("token", token);
    Some(url)
}

/// A widget page in TipGG's widget frame mode (`&frame=widget`): the page lays the widget out in its own frame,
/// the size `GET /api/streamgg/widgets` gives, instead of the whole 1280x720 stage, for a source made at that size
/// so it hugs the widget. Still a credential, like the page it extends.
pub fn framed_page(page: &str) -> Option<String> {
    let mut url = Url::parse(page).ok()?;
    url.query_pairs_mut().append_pair("frame", "widget");
    Some(url.into())
}

pub fn realtime_url() -> Option<Url> {
    realtime_url_for(REALTIME_URL, API_URL, &overlay_url()?)
}

/// The configured realtime URL; else TipGG's local realtime server when the API is local; else `/studio` on the
/// overlay host, where TipGG's Caddy routes its realtime paths (`deploy/caddy/Caddyfile`).
fn realtime_url_for(configured: Option<&str>, api: &str, overlay: &Url) -> Option<Url> {
    match configured.filter(|url| !url.is_empty()) {
        Some(url) => secure(url),
        None if is_local(api) => secure(LOCAL_REALTIME_URL),
        None => {
            let mut url = connector_on(overlay)?;
            url.set_path("/studio");
            secure(url.as_str())
        }
    }
}

/// TipGG realtime's chat connector endpoint, `/connector` on the realtime origin. Live Chat lines go there.
pub fn connector_url() -> Option<Url> {
    connector_on(&realtime_url()?)
}

fn connector_on(realtime: &Url) -> Option<Url> {
    let mut url = realtime.clone();
    let scheme = match url.scheme() {
        "https" => "wss",
        "http" => "ws",
        other => other,
    }
    .to_owned();
    url.set_scheme(&scheme).ok()?;
    url.set_path("/connector");
    url.set_query(None);
    url.set_fragment(None);
    Some(url)
}

/// Accepts TLS URLs only, except plain HTTP or WS to the local machine for running TipGG locally.
fn secure(raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    match url.scheme() {
        "https" | "wss" => Some(url),
        "http" | "ws" if is_loopback(&url) => Some(url),
        _ => None,
    }
}

fn is_loopback(url: &Url) -> bool {
    matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_tls_or_loopback_urls_are_accepted() {
        assert!(secure("https://api.tipgg.co").is_some());
        assert!(secure("wss://overlay.tipgg.co/x").is_some());
        assert!(secure("http://localhost:8080").is_some());
        assert!(secure("http://api.tipgg.co").is_none());
        assert!(secure("ws://evil.example/x").is_none());
        assert!(secure("file:///etc/passwd").is_none());
        assert!(secure("not a url").is_none());
    }

    #[test]
    fn web_url_follows_the_api_unless_configured() {
        assert_eq!(web_url_for(None, "https://api.tipgg.co"), DEFAULT_WEB_URL);
        assert_eq!(web_url_for(None, "http://localhost:8080"), LOCAL_WEB_URL);
        assert_eq!(
            web_url_for(Some("https://staging.tipgg.co"), "http://localhost:8080"),
            "https://staging.tipgg.co"
        );
        assert_eq!(
            web_url_for(Some(""), "https://api.tipgg.co"),
            DEFAULT_WEB_URL
        );
        assert_eq!(
            integrations_url().unwrap().path(),
            "/dashboard/integrations"
        );
        assert_eq!(
            creator_page_url().unwrap().path(),
            "/dashboard/creator-page"
        );
    }

    #[test]
    fn the_overlay_origin_is_configured_local_or_next_to_the_web_app() {
        let web = |raw: &str| Url::parse(raw).unwrap();
        let on = |configured, api, site: &str| {
            overlay_url_for(configured, api, &web(site)).map(String::from)
        };
        assert_eq!(
            on(None, "https://api.tipgg.co", "https://tipgg.co").as_deref(),
            Some("https://overlay.tipgg.co/")
        );
        assert_eq!(
            on(
                None,
                "https://api.tipgg.co",
                "https://staging.tipgg.co/x?y=1"
            )
            .as_deref(),
            Some("https://overlay.staging.tipgg.co/")
        );
        assert_eq!(
            on(None, "http://localhost:8080", "http://localhost:3000").as_deref(),
            Some("http://localhost:5173/")
        );
        assert_eq!(
            on(
                Some("https://cdn.example.com"),
                "http://localhost:8080",
                "http://localhost:3000"
            )
            .as_deref(),
            Some("https://cdn.example.com/")
        );
        assert_eq!(
            on(Some(""), "https://api.tipgg.co", "https://tipgg.co").as_deref(),
            Some("https://overlay.tipgg.co/")
        );
        // Still TLS or loopback only.
        assert_eq!(
            on(
                Some("http://cdn.example.com"),
                "https://api.tipgg.co",
                "https://tipgg.co"
            ),
            None
        );
        assert_eq!(studio_url().unwrap().path(), "/dashboard/studio");
    }

    #[test]
    fn overlay_pages_use_tipggs_slugs_and_an_encoded_token() {
        let origin = Url::parse("https://overlay.tipgg.co").unwrap();
        let page = |kind, token| overlay_page(&origin, kind, token).map(String::from);
        assert_eq!(
            page("tip_alert", "abc").as_deref(),
            Some("https://overlay.tipgg.co/alert?token=abc")
        );
        assert_eq!(
            page("spin_wheel", "a/b+c&d=e").as_deref(),
            Some("https://overlay.tipgg.co/wheel?token=a%2Fb%2Bc%26d%3De")
        );
        assert_eq!(
            page("running_text", "t").as_deref(),
            Some("https://overlay.tipgg.co/running-text?token=t")
        );
        assert_eq!(
            page("live_chat", "t").as_deref(),
            Some("https://overlay.tipgg.co/chat?token=t")
        );
        assert_eq!(
            page("leaderboard", "t").as_deref(),
            Some("https://overlay.tipgg.co/leaderboard?token=t")
        );
        let local = Url::parse("http://localhost:5173/").unwrap();
        assert_eq!(
            overlay_page(&local, "tip_goal", "t")
                .map(String::from)
                .as_deref(),
            Some("http://localhost:5173/goal?token=t")
        );
        for kind in ["", "../x", "a/b", "A", "x?y", "%2e%2e"] {
            assert_eq!(page(kind, "t"), None, "{kind}");
        }
        assert_eq!(page("tip_alert", ""), None);
    }

    #[test]
    fn framed_pages_add_the_frame_mode_and_keep_the_token() {
        assert_eq!(
            framed_page("https://overlay.tipgg.co/alert?token=a%2Fb").as_deref(),
            Some("https://overlay.tipgg.co/alert?token=a%2Fb&frame=widget")
        );
        assert_eq!(framed_page("not a url"), None);
    }

    #[test]
    fn the_chat_connector_is_on_the_realtime_origin() {
        let on = |raw: &str| connector_on(&Url::parse(raw).unwrap()).map(String::from);
        assert_eq!(
            on("wss://overlay.tipgg.co/studio?x=1").as_deref(),
            Some("wss://overlay.tipgg.co/connector")
        );
        assert_eq!(
            on("https://overlay.tipgg.co").as_deref(),
            Some("wss://overlay.tipgg.co/connector")
        );
        assert_eq!(
            on("http://localhost:8081/studio").as_deref(),
            Some("ws://localhost:8081/connector")
        );
    }

    #[test]
    fn realtime_is_configured_local_or_studio_on_the_overlay_host() {
        let overlay = Url::parse("https://overlay.tipgg.co/").unwrap();
        let at = |configured, api| realtime_url_for(configured, api, &overlay).map(String::from);
        assert_eq!(
            at(None, "https://api.tipgg.co").as_deref(),
            Some("wss://overlay.tipgg.co/studio")
        );
        assert_eq!(
            at(None, "http://localhost:8080").as_deref(),
            Some(LOCAL_REALTIME_URL)
        );
        assert_eq!(
            at(Some("wss://rt.example.com/studio"), "https://api.tipgg.co").as_deref(),
            Some("wss://rt.example.com/studio")
        );
        assert_eq!(
            at(Some("ws://rt.example.com/studio"), "https://api.tipgg.co"),
            None
        );
    }
}
