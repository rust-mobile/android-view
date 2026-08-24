// Copyright 2026 the UI Events Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Value adapters between Android [`InputConnection`] and `ui-events`.
//!
//! This module owns Android-specific value translation at the existing native
//! input-connection boundary:
//!
//! - mutating `InputConnection` calls become [`TextInputEvent`] values;
//! - [`SurroundingTextProvider`] becomes Android UTF-16 surrounding text; and
//! - coherent host snapshots become selection/composition updates.
//!
//! The parent `ime` module continues to own the Java object, JNI callbacks,
//! connection validity, thread affinity, nested batch-edit lifetime, styled
//! `CharSequence` handling, and `InputMethodManager` notifications.
//!
//! Android calls Java UTF-16 code units “characters” in most `InputConnection`
//! methods. Its explicit code-point deletion method is kept separate here.
//!
//! [`InputConnection`]: super::InputConnection
//! [`SurroundingTextProvider`]: ui_text_input::SurroundingTextProvider
//! [`TextInputEvent`]: ui_events::text::TextInputEvent

use std::string::{String, ToString};

use ui_events::text::{
    CompositionState, TextCursorAnchor, TextCursorOffset, TextCursorPlacement, TextInputAction,
    TextInputEvent, TextInsertEvent, TextRangeEncoding, TextTargetRange,
};
use ui_text_input::{
    SurroundingTextProvider, SurroundingTextRequest, TextInputHost, TextRangeConverter,
};

/// Plain values accepted by Android's API-31 `SurroundingText` constructor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AndroidSurroundingText {
    revision: u64,
    text: String,
    selection_start: i32,
    selection_end: i32,
    offset: i32,
}

impl AndroidSurroundingText {
    /// Return the coherent host revision used for this response.
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Return the plain surrounding text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Return directional selection start relative to [`Self::text`].
    pub const fn selection_start(&self) -> i32 {
        self.selection_start
    }

    /// Return directional selection end relative to [`Self::text`].
    pub const fn selection_end(&self) -> i32 {
        self.selection_end
    }

    /// Return the absolute UTF-16 offset of the surrounding text's first unit.
    pub const fn offset(&self) -> i32 {
        self.offset
    }
}

/// Query plain surrounding text for Android `InputConnection`.
///
/// `before_length` and `after_length` are Java UTF-16 code units. The host must
/// return a UTF-16 snapshot containing the complete directional selection.
/// `max_utf8_bytes` lets the JNI layer impose a payload budget.
pub fn surrounding_text_from_host(
    host: &(impl SurroundingTextProvider + ?Sized),
    before_length: i32,
    after_length: i32,
    max_utf8_bytes: u32,
) -> Option<AndroidSurroundingText> {
    let before_length = u32::try_from(before_length).ok()?;
    let after_length = u32::try_from(after_length).ok()?;
    let surrounding = host.surrounding_text(SurroundingTextRequest::new(
        before_length,
        after_length,
        TextRangeEncoding::Utf16CodeUnits,
        max_utf8_bytes,
    ))?;
    let text = surrounding.text();
    if text.range().encoding != TextRangeEncoding::Utf16CodeUnits
        || text.text().len() > max_utf8_bytes as usize
    {
        return None;
    }
    Some(AndroidSurroundingText {
        revision: surrounding.revision(),
        text: text.text().to_string(),
        selection_start: i32::try_from(surrounding.relative_anchor()).ok()?,
        selection_end: i32::try_from(surrounding.relative_active()).ok()?,
        offset: i32::try_from(text.range().range.start).ok()?,
    })
}

/// Selection and composing offsets for `InputMethodManager.updateSelection`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AndroidSelectionUpdate {
    /// Directional selection start in absolute UTF-16 code units.
    pub selection_start: i32,
    /// Directional selection end in absolute UTF-16 code units.
    pub selection_end: i32,
    /// Composing-range start in UTF-16, or `-1` when there is no composition.
    pub composing_start: i32,
    /// Composing-range end in UTF-16, or `-1` when there is no composition.
    pub composing_end: i32,
}

/// Convert a coherent host snapshot into Android selection notification values.
pub fn selection_update_from_host(
    host: &(impl TextInputHost + TextRangeConverter + ?Sized),
) -> Option<AndroidSelectionUpdate> {
    let snapshot = host.text_input_snapshot();
    let selection = snapshot.selection()?;
    let selection_start = convert_offset(
        host,
        selection.anchor(),
        selection.encoding(),
        TextRangeEncoding::Utf16CodeUnits,
    )?;
    let selection_end = convert_offset(
        host,
        selection.active(),
        selection.encoding(),
        TextRangeEncoding::Utf16CodeUnits,
    )?;
    let (composing_start, composing_end) =
        snapshot.composition().map_or(Some((-1, -1)), |state| {
            let range = convert_range(host, state.range(), TextRangeEncoding::Utf16CodeUnits)?;
            Some((
                i32::try_from(range.range.start).ok()?,
                i32::try_from(range.range.end).ok()?,
            ))
        })?;
    Some(AndroidSelectionUpdate {
        selection_start: i32::try_from(selection_start).ok()?,
        selection_end: i32::try_from(selection_end).ok()?,
        composing_start,
        composing_end,
    })
}

/// Convert Android `commitText` to a committed text event.
pub fn commit_text_event(text: impl Into<String>, new_cursor_position: i32) -> TextInputEvent {
    TextInputEvent::Insert(
        TextInsertEvent::new(text).with_cursor_placement(cursor_placement(new_cursor_position)),
    )
}

/// Convert Android `setComposingText` to a composition snapshot event.
pub fn set_composing_text_event(
    text: impl Into<String>,
    new_cursor_position: i32,
) -> TextInputEvent {
    TextInputEvent::CompositionUpdate(
        CompositionState::new(text).with_cursor_placement(cursor_placement(new_cursor_position)),
    )
}

/// Convert Android `replaceText` to a committed replacement event.
pub fn replace_text_event(
    start: i32,
    end: i32,
    text: impl Into<String>,
    new_cursor_position: i32,
) -> Option<TextInputEvent> {
    let range = ordered_utf16_range(start, end)?;
    Some(TextInputEvent::Insert(
        TextInsertEvent::new(text)
            .with_replacement_range(range)
            .with_cursor_placement(cursor_placement(new_cursor_position)),
    ))
}

/// Convert Android `deleteSurroundingText` lengths to a UTF-16 deletion event.
pub fn delete_surrounding_text_event(
    before_length: i32,
    after_length: i32,
) -> Option<TextInputEvent> {
    Some(TextInputEvent::delete_surrounding_utf16_code_units(
        u32::try_from(before_length).ok()?,
        u32::try_from(after_length).ok()?,
    ))
}

/// Convert Android `deleteSurroundingTextInCodePoints` lengths.
pub fn delete_surrounding_text_in_code_points_event(
    before_length: i32,
    after_length: i32,
) -> Option<TextInputEvent> {
    Some(TextInputEvent::delete_surrounding_unicode_code_points(
        u32::try_from(before_length).ok()?,
        u32::try_from(after_length).ok()?,
    ))
}

/// Convert Android `setSelection` to an ordered UTF-16 selection event.
pub fn set_selection_event(start: i32, end: i32) -> Option<TextInputEvent> {
    Some(TextInputEvent::set_selection(ordered_utf16_range(
        start, end,
    )?))
}

/// Convert Android `setComposingRegion` to an ordered UTF-16 region event.
///
/// Android defines a zero-sized clipped region as finishing composition, so a
/// zero-sized input maps to [`TextInputEvent::CompositionEnd`].
pub fn set_composing_region_event(start: i32, end: i32) -> Option<TextInputEvent> {
    let range = ordered_utf16_range(start, end)?;
    if range.range.start == range.range.end {
        Some(TextInputEvent::CompositionEnd)
    } else {
        Some(TextInputEvent::set_composing_region(range))
    }
}

/// Convert Android `finishComposingText` to a composition-end event.
pub const fn finish_composing_text_event() -> TextInputEvent {
    TextInputEvent::CompositionEnd
}

/// Convert Android `EditorInfo.IME_ACTION_*` values to portable actions.
pub const fn editor_action_event(action_id: i32) -> Option<TextInputEvent> {
    let action = match action_id {
        2 => TextInputAction::Go,
        3 => TextInputAction::Search,
        4 => TextInputAction::Send,
        5 => TextInputAction::Next,
        6 => TextInputAction::Done,
        7 => TextInputAction::Previous,
        _ => return None,
    };
    Some(TextInputEvent::action(action))
}

fn cursor_placement(new_cursor_position: i32) -> TextCursorPlacement {
    let (value, relative_to) = if new_cursor_position > 0 {
        (new_cursor_position - 1, TextCursorAnchor::InsertedTextEnd)
    } else {
        (new_cursor_position, TextCursorAnchor::InsertedTextStart)
    };
    TextCursorPlacement::Offset(TextCursorOffset::utf16_code_units(value, relative_to))
}

fn ordered_utf16_range(start: i32, end: i32) -> Option<TextTargetRange> {
    let start = u32::try_from(start).ok()?;
    let end = u32::try_from(end).ok()?;
    Some(TextTargetRange::utf16_code_units(
        start.min(end),
        start.max(end),
    ))
}

fn convert_offset(
    host: &(impl TextRangeConverter + ?Sized),
    offset: u32,
    source: TextRangeEncoding,
    destination: TextRangeEncoding,
) -> Option<u32> {
    let range = target_range(offset, offset, source);
    Some(convert_range(host, range, destination)?.range.start)
}

fn convert_range(
    host: &(impl TextRangeConverter + ?Sized),
    range: TextTargetRange,
    destination: TextRangeEncoding,
) -> Option<TextTargetRange> {
    if range.encoding == destination {
        Some(range)
    } else {
        host.convert_range(range, destination)
    }
}

const fn target_range(start: u32, end: u32, encoding: TextRangeEncoding) -> TextTargetRange {
    match encoding {
        TextRangeEncoding::Utf8Bytes => TextTargetRange::utf8_bytes(start, end),
        TextRangeEncoding::Utf16CodeUnits => TextTargetRange::utf16_code_units(start, end),
        TextRangeEncoding::UnicodeCodePoints => TextTargetRange::unicode_code_points(start, end),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AndroidSelectionUpdate, commit_text_event, delete_surrounding_text_event,
        delete_surrounding_text_in_code_points_event, editor_action_event, replace_text_event,
        selection_update_from_host, set_composing_region_event, set_composing_text_event,
        set_selection_event, surrounding_text_from_host,
    };
    use ui_events::text::{
        TextCursorAnchor, TextCursorOffset, TextCursorPlacement, TextInputAction, TextInputEvent,
        TextRangeEncoding, TextTargetRange,
    };
    use ui_text_input::{
        CompositionSnapshot, SurroundingTextProvider, SurroundingTextRequest,
        SurroundingTextSnapshot, TextInputHost, TextInputSnapshot, TextRangeConverter,
        TextRangeSlice, TextSelection,
    };

    #[derive(Debug)]
    struct StubHost;

    impl TextInputHost for StubHost {
        fn text_input_snapshot(&self) -> TextInputSnapshot {
            TextInputSnapshot::new()
                .with_revision(3)
                .with_document_range(TextTargetRange::utf8_bytes(0, 6))
                .with_selection(TextSelection::utf8_bytes(5, 1))
                .with_composition(CompositionSnapshot::new(TextTargetRange::utf8_bytes(1, 5)))
        }
    }

    impl TextRangeConverter for StubHost {
        fn convert_range(
            &self,
            range: TextTargetRange,
            encoding: TextRangeEncoding,
        ) -> Option<TextTargetRange> {
            if encoding != TextRangeEncoding::Utf16CodeUnits
                || range.encoding != TextRangeEncoding::Utf8Bytes
            {
                return (range.encoding == encoding).then_some(range);
            }
            match (range.range.start, range.range.end) {
                (1, 1) => Some(TextTargetRange::utf16_code_units(1, 1)),
                (5, 5) => Some(TextTargetRange::utf16_code_units(3, 3)),
                (1, 5) => Some(TextTargetRange::utf16_code_units(1, 3)),
                _ => None,
            }
        }
    }

    impl SurroundingTextProvider for StubHost {
        fn surrounding_text(
            &self,
            request: SurroundingTextRequest,
        ) -> Option<SurroundingTextSnapshot> {
            assert_eq!(request.encoding, TextRangeEncoding::Utf16CodeUnits);
            SurroundingTextSnapshot::new(
                3,
                TextRangeSlice::new("a🙂b", TextTargetRange::utf16_code_units(10, 14))?,
                TextSelection::utf16_code_units(14, 11),
            )
        }
    }

    #[test]
    fn surrounding_text_preserves_reversed_utf16_selection_and_offset() {
        let text = surrounding_text_from_host(&StubHost, 20, 30, 1024).expect("surrounding text");
        assert_eq!(text.revision(), 3);
        assert_eq!(text.text(), "a🙂b");
        assert_eq!(text.selection_start(), 4);
        assert_eq!(text.selection_end(), 1);
        assert_eq!(text.offset(), 10);
    }

    #[test]
    fn selection_update_converts_direction_and_composition_to_utf16() {
        assert_eq!(
            selection_update_from_host(&StubHost),
            Some(AndroidSelectionUpdate {
                selection_start: 3,
                selection_end: 1,
                composing_start: 1,
                composing_end: 3,
            })
        );
    }

    #[test]
    fn cursor_placement_matches_android_relative_rules() {
        let TextInputEvent::Insert(after) = commit_text_event("🙂", 1) else {
            panic!("insert event");
        };
        assert_eq!(
            after.cursor_placement,
            TextCursorPlacement::Offset(TextCursorOffset::utf16_code_units(
                0,
                TextCursorAnchor::InsertedTextEnd
            ))
        );

        let TextInputEvent::CompositionUpdate(before) = set_composing_text_event("🙂", -2) else {
            panic!("composition event");
        };
        assert_eq!(
            before.cursor_placement,
            TextCursorPlacement::Offset(TextCursorOffset::utf16_code_units(
                -2,
                TextCursorAnchor::InsertedTextStart
            ))
        );
    }

    #[test]
    fn deletion_helpers_keep_code_units_and_code_points_distinct() {
        let TextInputEvent::DeleteSurrounding(units) =
            delete_surrounding_text_event(2, 3).expect("valid lengths")
        else {
            panic!("delete event");
        };
        assert_eq!(units.encoding, TextRangeEncoding::Utf16CodeUnits);
        let TextInputEvent::DeleteSurrounding(points) =
            delete_surrounding_text_in_code_points_event(2, 3).expect("valid lengths")
        else {
            panic!("delete event");
        };
        assert_eq!(points.encoding, TextRangeEncoding::UnicodeCodePoints);
        assert!(delete_surrounding_text_event(-1, 0).is_none());
    }

    #[test]
    fn explicit_ranges_are_nonnegative_and_normalized() {
        assert_eq!(
            set_selection_event(7, 3),
            Some(TextInputEvent::set_selection(
                TextTargetRange::utf16_code_units(3, 7)
            ))
        );
        assert_eq!(
            set_composing_region_event(5, 2),
            Some(TextInputEvent::set_composing_region(
                TextTargetRange::utf16_code_units(2, 5)
            ))
        );
        assert_eq!(
            set_composing_region_event(2, 2),
            Some(TextInputEvent::CompositionEnd)
        );
        assert!(set_selection_event(-1, 0).is_none());
        assert!(replace_text_event(-1, 0, "x", 1).is_none());
    }

    #[test]
    fn editor_actions_map_android_constants() {
        assert_eq!(
            editor_action_event(3),
            Some(TextInputEvent::action(TextInputAction::Search))
        );
        assert_eq!(editor_action_event(0), None);
        assert_eq!(editor_action_event(1), None);
        assert_eq!(editor_action_event(8), None);
    }
}
