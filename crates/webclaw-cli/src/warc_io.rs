//! WARC archive I/O, cache directory resolution, and cookie file parsing.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::args::{Cli, RenderMode};
use crate::exit;

pub(crate) fn check_warc(cli: &Cli) -> Result<(), String> {
    let Some(path) = &cli.warc else {
        return Ok(());
    };
    if path == Path::new("-") {
        return Err(
            "--warc needs a file: an archive is appended to, so it cannot go to stdout".into(),
        );
    }
    if cli.command.is_some() {
        return Err(
            "--warc does not reach the subcommands; run the fetch, crawl or map without one".into(),
        );
    }
    if cli.render == RenderMode::Always || cli.actions.is_some() || cli.scroll.is_some() {
        return Err("--warc keeps the HTTP responses webclaw fetches, and --render always, --actions and --scroll load the page in the browser instead; save a rendered page with --save-mhtml".into());
    }
    Ok(())
}

pub(crate) fn open_warc(
    path: &Path,
) -> io::Result<webclaw_fetch::warc::Writer<io::BufWriter<std::fs::File>>> {
    let gzip = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("gz"));
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)?;
    if !webclaw_fetch::warc::ends_whole(&mut file, gzip)? {
        return Err(io::Error::other(if gzip {
            "it ends inside a record, or is not gzipped, so records added to it would be unreadable; a run that stopped while writing can leave it so. Give --warc a new file"
        } else {
            "it ends inside a record, or is not a WARC file, so records added to it would be unreadable; a run that stopped while writing can leave it so. Give --warc a new file"
        }));
    }
    webclaw_fetch::warc::Writer::new(
        io::BufWriter::new(file),
        gzip,
        concat!("webclaw/", env!("CARGO_PKG_VERSION")),
    )
}

pub(crate) fn warc_archive(path: &Path) -> webclaw_fetch::warc::Archive {
    static ARCHIVE: std::sync::OnceLock<webclaw_fetch::warc::Archive> = std::sync::OnceLock::new();
    ARCHIVE
        .get_or_init(|| {
            let fail = |e: io::Error| -> ! {
                eprintln!("error: cannot write {}: {e}", path.display());
                exit(1);
            };
            let writer = open_warc(path).unwrap_or_else(|e| fail(e));
            // ponytail: one lock, written on the fetching task; a writer thread if a wide crawl waits on it
            let writer = std::sync::Mutex::new(writer);
            let path = path.to_path_buf();
            webclaw_fetch::warc::Archive(Arc::new(move |exchange| {
                let written = match writer.lock() {
                    Ok(mut writer) => writer.write(exchange),
                    Err(e) => Err(io::Error::other(e.to_string())),
                };
                if let Err(e) = written {
                    eprintln!("error: cannot write {}: {e}", path.display());
                    exit(1);
                }
            }))
        })
        .clone()
}

pub(crate) fn cache_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("WEBCLAW_CACHE_DIR") {
        return dir.into();
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .unwrap_or_else(|| ".".into());
    PathBuf::from(home).join(".cache").join("webclaw")
}

/// Parse a JSON cookie file (Chrome extension format) into a Cookie header string.
/// Supports: [{name, value, domain, path, secure, httpOnly, expirationDate, ...}]
pub(crate) fn parse_cookie_file(path: &str) -> Result<String, String> {
    let content = std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    let cookies: Vec<serde_json::Value> =
        serde_json::from_str(&content).map_err(|e| format!("invalid JSON: {e}"))?;

    let pairs: Vec<String> = cookies
        .iter()
        .filter_map(|c| {
            let name = c.get("name")?.as_str()?;
            let value = c.get("value")?.as_str()?;
            Some(format!("{name}={value}"))
        })
        .collect();

    if pairs.is_empty() {
        return Err("no cookies found in file".to_string());
    }

    Ok(pairs.join("; "))
}
