//! The web interface, compiled into the program.

pub fn file(path: &str) -> Option<(&'static str, &'static [u8])> {
    Some(match path {
        "" | "index.html" => ("text/html; charset=utf-8", include_bytes!("../ui/index.html")),
        "app.js" => ("text/javascript; charset=utf-8", include_bytes!("../ui/app.js")),
        "lib.js" => ("text/javascript; charset=utf-8", include_bytes!("../ui/lib.js")),
        "panels.js" => ("text/javascript; charset=utf-8", include_bytes!("../ui/panels.js")),
        "alerts.js" => ("text/javascript; charset=utf-8", include_bytes!("../ui/alerts.js")),
        "access.js" => ("text/javascript; charset=utf-8", include_bytes!("../ui/access.js")),
        "backups.js" => ("text/javascript; charset=utf-8", include_bytes!("../ui/backups.js")),
        "charts.js" => ("text/javascript; charset=utf-8", include_bytes!("../ui/charts.js")),
        "style.css" => ("text/css; charset=utf-8", include_bytes!("../ui/style.css")),
        "logo.svg" => ("image/svg+xml", include_bytes!("../ui/logo.svg")),
        _ => return None,
    })
}
