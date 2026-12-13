use gtk4::prelude::*;

#[derive(Clone)]
pub struct HoverUrlPill {
    label: gtk4::Label,
}

impl HoverUrlPill {
    pub fn new() -> Self {
        let label = gtk4::Label::builder()
            .halign(gtk4::Align::Start)
            .valign(gtk4::Align::End)
            .ellipsize(gtk4::pango::EllipsizeMode::Middle)
            .max_width_chars(76)
            .single_line_mode(true)
            .can_target(false)
            .focusable(false)
            .visible(false)
            .build();
        label.add_css_class("cavatina-hover-pill");
        Self { label }
    }

    pub fn widget(&self) -> &gtk4::Label {
        &self.label
    }

    pub fn set_url(&self, uri: Option<&str>) {
        if let Some(u) = uri {
            let cleaned = format_hover_uri(u);
            if !cleaned.is_empty() {
                self.label.set_text(&cleaned);
                self.label.set_visible(true);
                return;
            }
        }
        self.label.set_visible(false);
    }
}

impl Default for HoverUrlPill {
    fn default() -> Self {
        Self::new()
    }
}

fn is_unsafe_hover_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{061C}'
                | '\u{FEFF}'
        )
}

pub fn format_hover_uri(raw: &str) -> String {
    let filtered: String = raw
        .chars()
        .filter(|ch| !is_unsafe_hover_char(*ch))
        .collect();
    filtered.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_hover_uri() -> Result<(), Box<dyn std::error::Error>> {
        let normal = "https://example.com/path?query=1";
        assert_eq!(format_hover_uri(normal), "https://example.com/path?query=1");

        let with_controls = "  https://example.com/foo\r\n\t ";
        assert_eq!(format_hover_uri(with_controls), "https://example.com/foo");

        let with_bidi = "https://example.com/\u{202E}moc.elgoog";
        assert_eq!(
            format_hover_uri(with_bidi),
            "https://example.com/moc.elgoog"
        );

        let empty_str = "   \r\n\t   ";
        assert_eq!(format_hover_uri(empty_str), "");

        Ok(())
    }
}
