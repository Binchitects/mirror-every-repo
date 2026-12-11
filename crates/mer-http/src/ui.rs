//! The web panel: four static files compiled into the binary. It loads
//! nothing from anywhere else, so it works inside the air gap.
use crate::Reply;

const INDEX: &str = include_str!("ui/index.html");
const APP_JS: &str = include_str!("ui/app.js");
const APP_CSS: &str = include_str!("ui/app.css");
/// Also spares browsers a request for /favicon.ico that ends in 404.
const ICON: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 16 16\"><rect width=\"16\" height=\"16\" rx=\"3\" fill=\"#2563eb\"/><path d=\"M3 12V4l5 5 5-5v8\" fill=\"none\" stroke=\"#fff\" stroke-width=\"2\"/></svg>\n";

pub(crate) fn serve(path: &str) -> Reply {
    let (content_type, body) = match path {
        "" | "index.html" => ("text/html; charset=utf-8", INDEX),
        "app.js" => ("text/javascript; charset=utf-8", APP_JS),
        "app.css" => ("text/css; charset=utf-8", APP_CSS),
        "favicon.svg" => ("image/svg+xml", ICON),
        _ => return Reply::text(404, "not found\n"),
    };
    Reply::bytes(200, content_type, body.as_bytes().to_vec())
        // Scripts and styles only from this server, no inline script, no
        // framing by other sites.
        .with("Content-Security-Policy", "default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'")
        .with("X-Frame-Options", "DENY")
        .with("Referrer-Policy", "no-referrer")
        .with("Cache-Control", "no-cache")
}
