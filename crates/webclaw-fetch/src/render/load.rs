use std::sync::Arc;
use std::time::{Duration, Instant};

use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::network::{
    EventDataReceived, EventRequestWillBeSent, EventResponseReceived, RequestId, ResourceType,
};
use chromiumoxide::cdp::browser_protocol::page::FrameId;
use chromiumoxide::error::CdpError;
use futures_util::{Stream, StreamExt};

use super::parsed_text;

pub(super) const MIN_WORDS: usize = 50;
const STILL: Duration = Duration::from_secs(4);
const STARTS_WITHIN: Duration = Duration::from_secs(2);
const SAMPLE_EVERY: Duration = Duration::from_millis(500);

pub(super) struct LoadWatch {
    settled_words: Option<usize>,
    least_words: usize,
    timeout: Duration,
    deadline: Instant,
    moved: Instant,
    chars: Option<usize>,
    navigation: Option<RequestId>,
}

impl LoadWatch {
    pub(super) fn new(
        settled_words: Option<usize>,
        least_words: usize,
        timeout: Duration,
        deadline: Instant,
    ) -> Self {
        Self {
            settled_words,
            least_words,
            timeout,
            deadline,
            moved: Instant::now(),
            chars: None,
            navigation: None,
        }
    }

    fn navigates(&mut self, request: &RequestId) {
        self.navigation = Some(request.clone());
    }

    fn answered(&mut self, request: &RequestId, now: Instant) {
        if self.navigation.as_ref() == Some(request) {
            self.navigation = None;
        }
        self.moved = now;
    }

    fn gives_up(&mut self, text: Option<(usize, usize)>, now: Instant) -> bool {
        let chars = text.map(|(chars, _)| chars);
        if chars != self.chars {
            self.moved = now;
        }
        self.chars = chars;
        let Some((_, words)) = text.filter(|_| self.navigation.is_none()) else {
            return false;
        };
        if now >= self.deadline && words >= self.least_words {
            return true;
        }
        let patience = match self.settled_words {
            Some(settled) if words >= settled => STILL.min(self.timeout / 3),
            Some(_) if words >= MIN_WORDS => self.timeout / 3,
            _ => return false,
        };
        now.duration_since(self.moved) >= patience
    }
}

pub(super) async fn load_stalled(
    page: &Page,
    mut watch: LoadWatch,
    main_frame: Option<FrameId>,
    mut sent: impl Stream<Item = Arc<EventRequestWillBeSent>> + Unpin,
    mut received: impl Stream<Item = Arc<EventResponseReceived>> + Unpin,
    mut data: impl Stream<Item = Arc<EventDataReceived>> + Unpin,
) -> usize {
    let mut samples =
        tokio::time::interval_at(tokio::time::Instant::now() + SAMPLE_EVERY, SAMPLE_EVERY);
    samples.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            Some(event) = sent.next() => {
                if event.r#type == Some(ResourceType::Document)
                    && (main_frame.is_none() || event.frame_id == main_frame)
                {
                    watch.navigates(&event.request_id);
                }
            }
            Some(event) = received.next() => watch.answered(&event.request_id, Instant::now()),
            Some(_) = data.next() => watch.moved = Instant::now(),
            _ = samples.tick() => {
                let text = parsed_text(page).await;
                if watch.gives_up(text, Instant::now()) {
                    return text.map_or(0, |(_, words)| words);
                }
            }
        }
    }
}

pub(super) async fn started_html(page: &Page) -> Result<String, CdpError> {
    const HTML: &str = "(() => { \
        if (document.readyState === 'loading' && !document.body?.textContent.trim()) return null; \
        const type = document.doctype; const root = document.documentElement; \
        return (type ? new XMLSerializer().serializeToString(type) : '') \
        + (root ? root.outerHTML : ''); })()";
    let start = Instant::now();
    while start.elapsed() < STARTS_WITHIN {
        let html = page.evaluate_expression(HTML).await.ok();
        if let Some(html) = html.and_then(|r| r.into_value().ok()) {
            return Ok(html);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    page.content().await
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(30);

    fn watch(settled_words: Option<usize>, least_words: usize) -> (LoadWatch, Instant) {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(22_500);
        let mut watch = LoadWatch::new(settled_words, least_words, TIMEOUT, deadline);
        watch.moved = start;
        (watch, start)
    }

    fn gives_up_after(
        watch: &mut LoadWatch,
        start: Instant,
        text: impl Fn(u64) -> Option<(usize, usize)>,
    ) -> Option<u64> {
        (1..60)
            .map(|half| half * 500)
            .find(|&ms| watch.gives_up(text(ms), start + Duration::from_millis(ms)))
    }

    #[test]
    fn text_past_the_floor_is_read_after_four_still_seconds() {
        let (mut page, start) = watch(Some(50), 1);
        assert_eq!(
            gives_up_after(&mut page, start, |_| Some((3000, 600))),
            Some(4500)
        );
    }

    #[test]
    fn text_that_comes_three_seconds_late_starts_the_wait_again() {
        let (mut page, start) = watch(Some(50), 1);
        let late = |ms| Some(if ms < 3500 { (400, 60) } else { (3000, 600) });
        assert_eq!(gives_up_after(&mut page, start, late), Some(7500));
    }

    #[test]
    fn a_page_with_no_more_text_than_its_http_copy_waits_a_third_of_the_timeout() {
        let (mut page, start) = watch(Some(650), 650);
        assert_eq!(
            gives_up_after(&mut page, start, |_| Some((3000, 600))),
            Some(10_500)
        );
    }

    #[test]
    fn a_page_with_almost_no_text_is_only_read_at_the_deadline() {
        let (mut short, start) = watch(Some(50), 1);
        assert_eq!(
            gives_up_after(&mut short, start, |_| Some((90, 20))),
            Some(22_500)
        );
        let (mut empty, start) = watch(Some(50), 1);
        assert_eq!(gives_up_after(&mut empty, start, |_| Some((0, 0))), None);
    }

    #[test]
    fn an_export_only_stops_at_the_deadline() {
        let (mut page, start) = watch(None, 0);
        assert_eq!(
            gives_up_after(&mut page, start, |_| Some((3000, 600))),
            Some(22_500)
        );
    }

    #[test]
    fn a_document_that_is_still_parsed_is_never_read() {
        let (mut page, start) = watch(Some(50), 1);
        assert_eq!(gives_up_after(&mut page, start, |_| None), None);
    }

    #[test]
    fn a_page_on_its_way_to_another_one_is_never_read() {
        let (mut page, start) = watch(Some(50), 1);
        let next = RequestId::from("next".to_string());
        page.navigates(&next);
        page.answered(&RequestId::from("image".to_string()), start);
        assert_eq!(
            gives_up_after(&mut page, start, |_| Some((3000, 600))),
            None
        );
        page.answered(&next, start + Duration::from_secs(30));
        assert!(!page.gives_up(Some((3000, 600)), start + Duration::from_secs(20)));
        assert!(page.gives_up(Some((3000, 600)), start + Duration::from_secs(34)));
    }

    #[test]
    fn a_page_that_still_receives_data_is_not_stalled() {
        let (mut page, start) = watch(Some(50), 1);
        let gave_up = (1..40).any(|half| {
            let now = start + Duration::from_millis(half * 500);
            page.answered(&RequestId::from("chunk".to_string()), now);
            page.gives_up(Some((3000, 600)), now)
        });
        assert!(!gave_up);
    }
}
