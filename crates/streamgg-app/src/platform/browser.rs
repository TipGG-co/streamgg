//! Opening a web page in the system browser (TipGG's approval page, its Creator Page and widget
//! editors). The system opens whatever it is given, files and programs included, so only `https`
//! URLs go through, and `http` to this computer for a local TipGG in development.

use gpui::App;

/// Why a URL was not opened.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("not a web page that StreamGG opens: {0}")]
pub struct NotAWebPage(String);

/// Opens `url` in the system browser; anything that is not a web page is logged and not opened.
/// Every URL the app opens goes through here.
pub fn open(url: &str, cx: &App) {
    match check(url) {
        Ok(()) => cx.open_url(url),
        Err(refused) => log::warn!("{refused}"),
    }
}

fn check(url: &str) -> Result<(), NotAWebPage> {
    let refuse = || NotAWebPage(url.to_owned());
    let parsed = url::Url::parse(url).map_err(|_| refuse())?;
    let local = matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if local => Ok(()),
        _ => Err(refuse()),
    }
}

#[cfg(test)]
mod tests {
    use super::check;

    #[test]
    fn only_web_pages_are_opened() {
        assert!(check("https://tipgg.com/studio").is_ok());
        assert!(check("http://localhost:3000/device").is_ok());
        assert!(check("http://127.0.0.1:3000/device").is_ok());
        assert!(check("http://tipgg.com").is_err());
        assert!(check("file:///etc/passwd").is_err());
        assert!(check("C:\\Windows\\System32\\calc.exe").is_err());
        assert!(check("javascript:alert(1)").is_err());
        assert!(check("not a url").is_err());
    }
}
