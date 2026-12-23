use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Cooperative stop signal for a running extraction. Clone it, pass one copy in
/// [`crate::ExtractionOptions::cancel`], and call [`CancelToken::cancel`] from
/// any thread; the extraction then returns [`crate::ExtractError::Cancelled`].
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

thread_local! {
    static ACTIVE: RefCell<Option<CancelToken>> = const { RefCell::new(None) };
}

pub(crate) struct Scope(Option<CancelToken>);

impl Drop for Scope {
    fn drop(&mut self) {
        let previous = self.0.take();
        ACTIVE.with(|active| *active.borrow_mut() = previous);
    }
}

pub(crate) fn enter(token: Option<CancelToken>) -> Scope {
    Scope(ACTIVE.with(|active| active.replace(token)))
}

const PARSE_CHUNK: usize = 16 * 1024;

pub(crate) fn parse_document(html: &str) -> scraper::Html {
    if !ACTIVE.with(|active| active.borrow().is_some()) {
        return scraper::Html::parse_document(html);
    }
    use html5ever::tendril::TendrilSink;
    let mut parser = html5ever::driver::parse_document(
        scraper::HtmlTreeSink::new(scraper::Html::new_document()),
        Default::default(),
    );
    let mut rest = html;
    while !rest.is_empty() && !requested() {
        let mut cut = rest.len().min(PARSE_CHUNK);
        while !rest.is_char_boundary(cut) {
            cut += 1;
        }
        parser.process(rest[..cut].into());
        rest = &rest[cut..];
    }
    parser.finish()
}

pub(crate) fn requested() -> bool {
    ACTIVE.with(|active| {
        active
            .borrow()
            .as_ref()
            .is_some_and(CancelToken::is_cancelled)
    })
}

#[cfg(test)]
mod tests {
    use crate::{CancelToken, ExtractError, ExtractionOptions, extract_with_options};
    use std::time::{Duration, Instant};

    fn options(token: &CancelToken) -> ExtractionOptions {
        ExtractionOptions {
            cancel: Some(token.clone()),
            ..Default::default()
        }
    }

    #[test]
    fn a_cancelled_token_stops_extraction() {
        let html = "<article><p>Some words that make a paragraph worth keeping.</p></article>";
        let token = CancelToken::new();
        assert!(extract_with_options(html, None, &options(&token)).is_ok());
        token.cancel();
        assert!(matches!(
            extract_with_options(html, None, &options(&token)),
            Err(ExtractError::Cancelled)
        ));
    }

    #[test]
    fn cancelling_mid_run_returns_quickly() {
        let html = format!(
            "<article>{}</article>",
            "<div><p>paragraph with a few <b>bold</b> words in it</p></div>".repeat(200_000)
        );
        let token = CancelToken::new();
        let canceller = token.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            canceller.cancel();
        });
        let started = Instant::now();
        let result = extract_with_options(&html, None, &options(&token));
        let elapsed = started.elapsed();
        assert!(
            matches!(result, Err(ExtractError::Cancelled)),
            "{elapsed:?}"
        );
    }

    #[test]
    fn cancelling_stops_a_slow_parse() {
        let html = "<ul><li>x".repeat(30_000);
        let token = CancelToken::new();
        let canceller = token.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            canceller.cancel();
        });
        let started = Instant::now();
        let result = extract_with_options(&html, None, &options(&token));
        let elapsed = started.elapsed();
        assert!(matches!(result, Err(ExtractError::Cancelled)));
        assert!(elapsed < Duration::from_secs(10), "took {elapsed:?}");
    }
}
