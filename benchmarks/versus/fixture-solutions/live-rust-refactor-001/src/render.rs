//! The public entry point; presentation is in `style`.

use crate::Entry;
use crate::style::render_by_spec;

pub fn render(entry: &Entry) -> String {
    render_by_spec(entry)
}
