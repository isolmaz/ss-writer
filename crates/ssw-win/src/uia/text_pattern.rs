//! The UIA Text pattern for the editor document.
//!
//! [`Document`] is a snapshot of the text and of the visual lines on screen; it implements unit
//! navigation (character, word, line, paragraph, document). [`TextRangeProvider`] wraps it as
//! `ITextRangeProvider`. A client never sees the offsets of a range, so they stay the UTF-8 byte
//! offsets of the editor. Rectangles, selection and scrolling come from the registered
//! [`TextSource`](super::TextSource).

// The `windows` crate names its UIA identifiers `TextUnit_Character` and so on; matching on them
// is the idiomatic way to dispatch.
#![allow(non_upper_case_globals)]

use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use windows::Win32::Foundation::{E_INVALIDARG, E_POINTER};
use windows::Win32::System::Com::SAFEARRAY;
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    IRawElementProviderSimple, ITextProvider_Impl, ITextRangeProvider, ITextRangeProvider_Impl,
    SupportedTextSelection, SupportedTextSelection_Single, TextPatternRangeEndpoint,
    TextPatternRangeEndpoint_Start, TextUnit, TextUnit_Character, TextUnit_Line,
    TextUnit_Paragraph, TextUnit_Word, UIA_IsReadOnlyAttributeId, UIA_TEXTATTRIBUTE_ID, UiaPoint,
};
use windows::core::{AsImpl, BOOL, BSTR, ComObject, Error, Ref, implement};

use ssw_core::text::Buffer;
use ssw_ui::widget::WidgetId;

use super::patterns::safe_array_of;
use super::provider::{ElementProvider_Impl, not_supported};
use super::{Shared, TextSource, none, safe_array_empty_unknown, safe_array_f64};

/// The unit a range is navigated by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Character,
    Word,
    Line,
    Paragraph,
    Document,
}

impl Unit {
    /// Maps a UIA unit; formats and pages are treated as the whole document.
    #[must_use]
    pub fn from_uia(unit: TextUnit) -> Self {
        match unit {
            TextUnit_Character => Unit::Character,
            TextUnit_Word => Unit::Word,
            TextUnit_Line => Unit::Line,
            TextUnit_Paragraph => Unit::Paragraph,
            _ => Unit::Document,
        }
    }
}

/// A document as assistive technology sees it: a snapshot of the text and of the visual lines on
/// screen, with unit navigation. Offsets are UTF-8 byte offsets; a client can hold a range of an
/// older snapshot, so an offset outside the text or inside a character counts as the character
/// boundary before it.
///
/// The text shares its storage with the document it was cloned from: neither making a snapshot
/// nor moving through it copies the document.
#[derive(Debug, Clone)]
pub struct Document {
    text: Buffer,
    /// Sorted and disjoint.
    lines: Vec<Range<usize>>,
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whether a word starts at `c` when `previous` is the character before it.
fn starts_word(previous: char, c: char) -> bool {
    !c.is_whitespace() && (previous.is_whitespace() || is_word_char(previous) != is_word_char(c))
}

impl Document {
    /// A snapshot of `text`; `lines` are the visual lines on screen with their line breaks, in
    /// order.
    #[must_use]
    pub fn new(text: Buffer, lines: Vec<Range<usize>>) -> Self {
        Self { text, lines }
    }

    /// The length of the text.
    #[must_use]
    pub fn len(&self) -> usize {
        self.text.len()
    }

    /// Whether there is no text.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// `range` inside this text; empty when it ends before it starts.
    #[must_use]
    pub fn clamp(&self, range: Range<usize>) -> Range<usize> {
        let start = self.text.floor_char_boundary(range.start);
        start..self.text.floor_char_boundary(range.end).max(start)
    }

    /// The text of `range`.
    #[must_use]
    pub fn slice(&self, range: Range<usize>) -> Cow<'_, str> {
        self.text.slice(self.clamp(range).into())
    }

    /// The text of `range` up to `limit` UTF-16 code units, without splitting a character.
    #[must_use]
    pub fn text_up_to(&self, range: Range<usize>, limit: usize) -> String {
        let mut units = 0;
        self.text
            .chunks_in(self.clamp(range).into())
            .flat_map(str::chars)
            .take_while(|c| {
                units += c.len_utf16();
                units <= limit
            })
            .collect()
    }

    /// The text on screen: the visual lines, joined where one follows the other.
    #[must_use]
    pub fn visible(&self) -> Vec<Range<usize>> {
        let mut ranges: Vec<Range<usize>> = Vec::new();
        for line in &self.lines {
            match ranges.last_mut() {
                Some(last) if last.end == line.start => last.end = line.end,
                _ => ranges.push(line.clone()),
            }
        }
        ranges
    }

    /// The visual line `at` is in, with its line break. Text that is not on screen has no
    /// layout: there it is the line of the source, up to the visual lines around it.
    fn line(&self, at: usize) -> Range<usize> {
        let source: Range<usize> = self
            .text
            .line_range_with_terminator(self.text.line_of(at))
            .into();
        // The end of a text without a last line break belongs to its last line.
        let at = if at == source.end && at > source.start {
            at - 1
        } else {
            at
        };
        let (before, after) = self
            .lines
            .split_at(self.lines.partition_point(|line| line.end <= at));
        let previous = before.last().map_or(source.start, |line| line.end);
        match after.first() {
            Some(line) if line.start <= at => line.clone(),
            next => {
                let next = next.map_or(source.end, |line| line.start);
                source.start.max(previous)..source.end.min(next)
            }
        }
    }

    /// The first start of a unit after `at`; `None` in the last unit.
    fn next_start(&self, unit: Unit, at: usize) -> Option<usize> {
        let len = self.len();
        match unit {
            Unit::Document => None,
            Unit::Character => Some(self.text.next_grapheme_boundary(at)).filter(|end| *end < len),
            Unit::Word => {
                let mut previous = None;
                let mut offset = at;
                for c in self.text.chunks_in((at..len).into()).flat_map(str::chars) {
                    if previous.is_some_and(|previous| starts_word(previous, c)) {
                        return Some(offset);
                    }
                    previous = Some(c);
                    offset += c.len_utf8();
                }
                None
            }
            Unit::Line | Unit::Paragraph => {
                let end = if unit == Unit::Line {
                    self.line(at).end
                } else {
                    let line = self.text.line_of(at);
                    self.text.line_range_with_terminator(line).end
                };
                // The empty line after a last line break is a line too.
                let last = self.text.line_range(self.text.line_count() - 1);
                (at < end && (end < len || last.is_empty())).then_some(end)
            }
        }
    }

    /// The start of the unit `at` is in; at the end of the text, of the last one.
    fn unit_start(&self, unit: Unit, at: usize) -> usize {
        match unit {
            Unit::Document => 0,
            Unit::Character => {
                let end = self.text.next_grapheme_boundary(at);
                self.text.prev_grapheme_boundary(end)
            }
            Unit::Word => {
                let mut start = at;
                while start > 0 {
                    let before = self.text.floor_char_boundary(start - 1);
                    let pair = self.text.char_at(before).zip(self.text.char_at(start));
                    if pair.is_some_and(|(previous, c)| starts_word(previous, c)) {
                        break;
                    }
                    start = before;
                }
                start
            }
            Unit::Line => self.line(at).start,
            Unit::Paragraph => self.text.line_range(self.text.line_of(at)).start,
        }
    }

    /// The unit from its start to the next one.
    fn unit_at(&self, unit: Unit, start: usize) -> Range<usize> {
        start..self.next_start(unit, start).unwrap_or(self.len())
    }

    /// The unit the start of `range` is in: a shorter range grows to it, a longer one shrinks.
    #[must_use]
    pub fn enclosing(&self, unit: Unit, range: Range<usize>) -> Range<usize> {
        self.unit_at(unit, self.unit_start(unit, self.clamp(range).start))
    }

    /// `range` moved by `count` units, and the signed number of units it really moved. An empty
    /// range is an insertion point: it steps over the boundaries and stays empty. Any other
    /// range becomes the unit `count` units away from the one it starts in.
    #[must_use]
    pub fn moved(&self, unit: Unit, range: Range<usize>, count: i32) -> (Range<usize>, i32) {
        let range = self.clamp(range);
        if range.is_empty() {
            let (at, moved) = self.step(unit, range.start, count);
            return (at..at, moved);
        }
        let start = self.unit_start(unit, range.start);
        let (start, moved) = self.walk(unit, start, count, |at| self.next_start(unit, at));
        (self.unit_at(unit, start), moved)
    }

    /// Steps `position` by `count` unit boundaries (positive forward). Returns the new position
    /// and the signed number of units moved. The end of the text counts as a boundary.
    #[must_use]
    pub fn step(&self, unit: Unit, position: usize, count: i32) -> (usize, i32) {
        let position = self.text.floor_char_boundary(position);
        self.walk(unit, position, count, |at| {
            (at < self.len()).then(|| self.unit_at(unit, at).end)
        })
    }

    /// Takes up to `count` steps from `from`: forward with `next`, backward to the starts of
    /// the units before.
    fn walk(
        &self,
        unit: Unit,
        from: usize,
        count: i32,
        next: impl Fn(usize) -> Option<usize>,
    ) -> (usize, i32) {
        let (mut at, mut moved) = (from, 0);
        while moved != count {
            let to = if count > 0 {
                next(at)
            } else {
                (at > 0).then(|| self.unit_start(unit, self.text.floor_char_boundary(at - 1)))
            };
            let Some(to) = to else {
                break;
            };
            at = to;
            moved += count.signum();
        }
        (at, moved)
    }
}

/// Lower case for a search that ignores it, char by char, so that every char of the result
/// belongs to one char of `text`.
fn lower_case(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}

/// The byte range of the chars of `text` that the bytes `found` of its [`lower_case`] come from
/// (a char and its lower case can differ in length).
fn lower_case_origin(text: &str, found: Range<usize>) -> Range<usize> {
    let mut origin = 0..0;
    let mut bytes = 0;
    for c in text.chars() {
        if bytes >= found.end {
            break;
        }
        if bytes <= found.start {
            origin.start = origin.end;
        }
        bytes += c.to_lowercase().map(char::len_utf8).sum::<usize>();
        origin.end += c.len_utf8();
    }
    origin
}

/// The byte range of the first (`backward`: the last) `needle` in `haystack`.
fn find_in(haystack: &str, needle: &str, backward: bool) -> Option<Range<usize>> {
    let at = if backward {
        haystack.rfind(needle)
    } else {
        haystack.find(needle)
    };
    at.map(|at| at..at + needle.len())
}

/// A UIA text range over a document node. UIA calls arrive on several threads, so the offsets
/// are atomics.
#[implement(ITextRangeProvider)]
pub(crate) struct TextRangeProvider {
    shared: Arc<Shared>,
    id: WidgetId,
    /// The text source of the document node, looked up once when the range is created.
    source: Arc<dyn TextSource>,
    start: AtomicUsize,
    end: AtomicUsize,
}

impl TextRangeProvider {
    fn create(
        shared: &Arc<Shared>,
        id: WidgetId,
        source: &Arc<dyn TextSource>,
        range: Range<usize>,
    ) -> ITextRangeProvider {
        ComObject::new(Self {
            shared: shared.clone(),
            id,
            source: source.clone(),
            start: AtomicUsize::new(range.start),
            end: AtomicUsize::new(range.end),
        })
        .to_interface()
    }

    fn range(&self) -> Range<usize> {
        self.start.load(Relaxed)..self.end.load(Relaxed)
    }

    fn set(&self, range: Range<usize>) {
        self.start.store(range.start, Relaxed);
        self.end.store(range.end, Relaxed);
    }
}

impl TextRangeProvider_Impl {
    /// The range inside the current text.
    fn current_range(&self) -> Range<usize> {
        self.source.document().clamp(self.range())
    }

    /// The range of another range object.
    fn peer(&self, other: &Ref<ITextRangeProvider>) -> windows::core::Result<Range<usize>> {
        let other = other.as_ref().ok_or_else(|| Error::from(E_POINTER))?;
        // SAFETY: UIA only passes back range objects this provider created, and
        // `TextRangeProvider` is the only type behind `ITextRangeProvider` here.
        let other: &TextRangeProvider = unsafe { AsImpl::<TextRangeProvider>::as_impl(other) };
        Ok(other.range())
    }
}

fn endpoint_value(range: &Range<usize>, endpoint: TextPatternRangeEndpoint) -> usize {
    if endpoint == TextPatternRangeEndpoint_Start {
        range.start
    } else {
        range.end
    }
}

impl ITextRangeProvider_Impl for TextRangeProvider_Impl {
    fn Clone(&self) -> windows::core::Result<ITextRangeProvider> {
        Ok(TextRangeProvider::create(
            &self.shared,
            self.id,
            &self.source,
            self.range(),
        ))
    }

    fn Compare(&self, range: Ref<ITextRangeProvider>) -> windows::core::Result<BOOL> {
        Ok(BOOL::from(self.peer(&range)? == self.range()))
    }

    fn CompareEndpoints(
        &self,
        endpoint: TextPatternRangeEndpoint,
        target: Ref<ITextRangeProvider>,
        target_endpoint: TextPatternRangeEndpoint,
    ) -> windows::core::Result<i32> {
        let ours = endpoint_value(&self.range(), endpoint);
        let theirs = endpoint_value(&self.peer(&target)?, target_endpoint);
        Ok(match ours.cmp(&theirs) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        })
    }

    fn ExpandToEnclosingUnit(&self, unit: TextUnit) -> windows::core::Result<()> {
        let document = self.source.document();
        self.set(document.enclosing(Unit::from_uia(unit), self.range()));
        Ok(())
    }

    fn FindAttribute(
        &self,
        _attribute: UIA_TEXTATTRIBUTE_ID,
        _value: &VARIANT,
        _backward: BOOL,
    ) -> windows::core::Result<ITextRangeProvider> {
        Err(not_supported())
    }

    fn FindText(
        &self,
        text: &BSTR,
        backward: BOOL,
        ignore_case: BOOL,
    ) -> windows::core::Result<ITextRangeProvider> {
        let needle = text.to_string();
        if needle.is_empty() {
            return Err(Error::from(E_INVALIDARG));
        }
        let document = self.source.document();
        let range = document.clamp(self.range());
        let haystack = document.slice(range.clone());
        let found = if ignore_case.as_bool() {
            find_in(
                &lower_case(&haystack),
                &lower_case(&needle),
                backward.as_bool(),
            )
            .map(|found| lower_case_origin(&haystack, found))
        } else {
            find_in(&haystack, &needle, backward.as_bool())
        };
        let found = found.ok_or_else(none)?;
        Ok(TextRangeProvider::create(
            &self.shared,
            self.id,
            &self.source,
            range.start + found.start..range.start + found.end,
        ))
    }

    fn GetAttributeValue(&self, attribute: UIA_TEXTATTRIBUTE_ID) -> windows::core::Result<VARIANT> {
        match attribute {
            // The whole text of an editor can be changed or none of it.
            UIA_IsReadOnlyAttributeId => {
                Ok(VARIANT::from(self.shared.node(self.id)?.state.read_only))
            }
            _ => Err(not_supported()),
        }
    }

    fn GetBoundingRectangles(&self) -> windows::core::Result<*mut SAFEARRAY> {
        let mut values = Vec::new();
        for rect in self.source.bounding_rects(self.current_range()) {
            let (left, top, width, height) = self.shared.to_screen(rect);
            values.extend([left, top, width, height]);
        }
        safe_array_f64(&values)
    }

    fn GetEnclosingElement(&self) -> windows::core::Result<IRawElementProviderSimple> {
        self.shared.node(self.id)?;
        Ok(self.shared.provider(self.id))
    }

    fn GetText(&self, max_length: i32) -> windows::core::Result<BSTR> {
        let limit = match max_length {
            -1 => usize::MAX,
            n => usize::try_from(n).map_err(|_| Error::from(E_INVALIDARG))?,
        };
        let text = self.source.document().text_up_to(self.range(), limit);
        Ok(BSTR::from(text.as_str()))
    }

    fn Move(&self, unit: TextUnit, count: i32) -> windows::core::Result<i32> {
        let document = self.source.document();
        let (range, moved) = document.moved(Unit::from_uia(unit), self.range(), count);
        self.set(range);
        Ok(moved)
    }

    fn MoveEndpointByUnit(
        &self,
        endpoint: TextPatternRangeEndpoint,
        unit: TextUnit,
        count: i32,
    ) -> windows::core::Result<i32> {
        let document = self.source.document();
        let range = document.clamp(self.range());
        let from = endpoint_value(&range, endpoint);
        let (to, moved) = document.step(Unit::from_uia(unit), from, count);
        let moved_range = if endpoint == TextPatternRangeEndpoint_Start {
            to..range.end.max(to)
        } else {
            range.start.min(to)..to
        };
        self.set(moved_range);
        Ok(moved)
    }

    fn MoveEndpointByRange(
        &self,
        endpoint: TextPatternRangeEndpoint,
        target: Ref<ITextRangeProvider>,
        target_endpoint: TextPatternRangeEndpoint,
    ) -> windows::core::Result<()> {
        let to = endpoint_value(&self.peer(&target)?, target_endpoint);
        let range = self.range();
        let moved_range = if endpoint == TextPatternRangeEndpoint_Start {
            to..range.end.max(to)
        } else {
            range.start.min(to)..to
        };
        self.set(moved_range);
        Ok(())
    }

    fn Select(&self) -> windows::core::Result<()> {
        self.source.select(self.current_range());
        Ok(())
    }

    fn AddToSelection(&self) -> windows::core::Result<()> {
        Err(not_supported())
    }

    fn RemoveFromSelection(&self) -> windows::core::Result<()> {
        Err(not_supported())
    }

    fn ScrollIntoView(&self, align_to_top: BOOL) -> windows::core::Result<()> {
        self.source
            .scroll_into_view(self.current_range(), align_to_top.as_bool());
        Ok(())
    }

    fn GetChildren(&self) -> windows::core::Result<*mut SAFEARRAY> {
        safe_array_empty_unknown()
    }
}

impl ElementProvider_Impl {
    /// The text ranges of `ranges` over `source`.
    fn text_ranges(
        &self,
        source: &Arc<dyn TextSource>,
        ranges: Vec<Range<usize>>,
    ) -> windows::core::Result<*mut SAFEARRAY> {
        let providers: Vec<ITextRangeProvider> = ranges
            .into_iter()
            .map(|range| TextRangeProvider::create(&self.shared, self.id, source, range))
            .collect();
        safe_array_of(&providers)
    }
}

impl ITextProvider_Impl for ElementProvider_Impl {
    fn GetSelection(&self) -> windows::core::Result<*mut SAFEARRAY> {
        let node = self.shared.node(self.id)?;
        let info = node.patterns.text.ok_or_else(not_supported)?;
        let source = self.shared.text_source(self.id)?;
        let document = source.document();
        let selection = info.selection.into_iter();
        self.text_ranges(
            &source,
            selection.map(|range| document.clamp(range)).collect(),
        )
    }

    fn GetVisibleRanges(&self) -> windows::core::Result<*mut SAFEARRAY> {
        self.shared.node(self.id)?;
        let source = self.shared.text_source(self.id)?;
        self.text_ranges(&source, source.document().visible())
    }

    fn RangeFromChild(
        &self,
        _child: Ref<IRawElementProviderSimple>,
    ) -> windows::core::Result<ITextRangeProvider> {
        self.DocumentRange()
    }

    fn RangeFromPoint(&self, point: &UiaPoint) -> windows::core::Result<ITextRangeProvider> {
        let source = self.shared.text_source(self.id)?;
        let window = self.shared.screen_to_window(point.x, point.y);
        let at = source.offset_from_point(window).ok_or_else(none)?;
        Ok(TextRangeProvider::create(
            &self.shared,
            self.id,
            &source,
            source.document().clamp(at..at),
        ))
    }

    fn DocumentRange(&self) -> windows::core::Result<ITextRangeProvider> {
        let source = self.shared.text_source(self.id)?;
        Ok(TextRangeProvider::create(
            &self.shared,
            self.id,
            &source,
            0..source.document().len(),
        ))
    }

    fn SupportedTextSelection(&self) -> windows::core::Result<SupportedTextSelection> {
        Ok(SupportedTextSelection_Single)
    }
}
