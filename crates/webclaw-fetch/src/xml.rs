use quick_xml::escape::unescape;
use quick_xml::events::{BytesRef, BytesText};

pub(crate) fn decode_text(event: &BytesText<'_>) -> Option<String> {
    event.xml10_content().ok().map(|text| text.into_owned())
}

pub(crate) fn decode_reference(event: &BytesRef<'_>) -> Option<String> {
    let reference = event.decode().ok()?;
    unescape(&format!("&{reference};"))
        .ok()
        .map(|text| text.into_owned())
}

#[cfg(test)]
mod tests {
    use quick_xml::Reader;
    use quick_xml::events::Event;

    use super::*;

    #[test]
    fn decodes_text_with_entities() {
        let mut reader = Reader::from_str(r#"<item>C &lt; D</item>"#);
        let mut text = String::new();

        loop {
            match reader.read_event().unwrap() {
                Event::Text(value) => text.push_str(&decode_text(&value).unwrap()),
                Event::GeneralRef(value) => {
                    text.push_str(&decode_reference(&value).unwrap());
                }
                Event::Eof => break,
                _ => {}
            }
        }

        assert_eq!(text, "C < D");
    }
}
