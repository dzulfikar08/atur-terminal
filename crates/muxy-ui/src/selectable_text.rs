//! Read-only text the mouse selects: a drag selects, a double click selects
//! a word, a triple click the whole block. One [`Selection`] is shared by
//! all the blocks of a view and spans them: blocks are ordered by their key
//! (dotted numbers, `3.1.4` before `3.2`), a drag that moves over another
//! block, or above or below all of them, moves the free end there, and
//! everything between the two ends is selected.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    App, Bounds, CursorStyle, DispatchPhase, Element, ElementId, FocusHandle, GlobalElementId,
    HighlightStyle, Hitbox, HitboxBehavior, Hsla, InspectorElementId, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, SharedString, StyledText,
    TextLayout, Window, fill, point, size,
};

use crate::text_input::word_range_at;

/// Called after the selection changed, so the view draws it again.
type Changed = Rc<dyn Fn(&mut Window, &mut App)>;

/// Called with the target of a link that was clicked.
type Open = Rc<dyn Fn(&SharedString, &mut Window, &mut App)>;

/// Where a block stands among the others: its key read as dotted numbers
/// (a part that is no number sorts last), then the key itself.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Order {
    numbers: Vec<u64>,
    key: String,
}

impl Order {
    fn of(key: &str) -> Self {
        Self {
            numbers: key
                .split('.')
                .map(|part| part.parse().unwrap_or(u64::MAX))
                .collect(),
            key: key.to_owned(),
        }
    }
}

/// A place in the text: a byte of one block.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Caret {
    order: Order,
    offset: usize,
}

/// Where a block was drawn, so a drag finds it.
struct Geometry {
    bounds: Bounds<Pixels>,
    layout: TextLayout,
}

/// A block the selection knows of.
struct Block {
    key: SharedString,
    text: SharedString,
    /// Copied before the text when the block is covered from its start,
    /// such as the marker of a list item.
    prefix: SharedString,
    /// Copied instead of a line break when the block follows another, such
    /// as the tab between two cells of a table.
    join: Option<&'static str>,
    geometry: Option<Geometry>,
    /// The paint pass that drew it.
    frame: u64,
}

#[derive(Default)]
struct State {
    anchor: Option<Caret>,
    head: Option<Caret>,
    /// The blocks seen since the selection began, in document order. A
    /// list draws only the blocks in view, so a block never drawn is not
    /// here.
    blocks: BTreeMap<Order, Block>,
    /// Counts the paint passes of the blocks; a pass restarts when a block
    /// is not after the one drawn before it.
    frame: u64,
    last_painted: Option<Order>,
    /// Where the block drawn last starts, from the top of the window: blocks
    /// of one pass go down the screen, so a block starting higher up begins
    /// another pass.
    last_top: Pixels,
    /// The first block of the latest pass: it alone follows the pointer.
    leader: Option<Order>,
    dragging: bool,
    /// A block took the latest press, so the view around it keeps the
    /// selection.
    pressed: bool,
}

impl State {
    /// The two ends, the earlier first.
    fn ends(&self) -> Option<(&Caret, &Caret)> {
        let (anchor, head) = (self.anchor.as_ref()?, self.head.as_ref()?);
        Some(if anchor <= head {
            (anchor, head)
        } else {
            (head, anchor)
        })
    }

    /// The bytes of `block` that are selected.
    fn range_of(&self, order: &Order, block: &Block) -> Option<Range<usize>> {
        let (start, end) = self.ends()?;
        if order < &start.order || order > &end.order {
            return None;
        }
        let len = block.text.len();
        let from = if order == &start.order {
            start.offset.min(len)
        } else {
            0
        };
        let to = if order == &end.order {
            end.offset.min(len)
        } else {
            len
        };
        (from < to).then_some(from..to)
    }

    fn reset_blocks(&mut self) {
        self.blocks.clear();
        self.last_painted = None;
        self.last_top = Pixels::ZERO;
        self.leader = None;
    }
}

/// The pointer's business with links, which outlives any one selection.
#[derive(Default)]
struct Pointer {
    /// The link under the pointer: its block and target.
    hovered: Option<(SharedString, SharedString)>,
    /// The hovered link's block was painted since last asked.
    seen: bool,
    /// A single press on a link: its block, target and place.
    pressed: Option<(SharedString, SharedString, Point<Pixels>)>,
}

/// How far the pointer may move between press and release for a click.
const CLICK_SLOP: f32 = 4.0;

/// What is selected, shared by the blocks of one view.
#[derive(Clone, Default)]
pub struct Selection(Rc<RefCell<State>>, Rc<RefCell<Pointer>>);

impl std::fmt::Debug for Selection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Selection").finish_non_exhaustive()
    }
}

/// Where a pointer is, compared to a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edge {
    /// On the rows of the block.
    Inside,
    /// Nearer to the block's start than to the block before it.
    Before,
    /// Nearer to the block's end than to the block after it.
    After,
}

/// What a drag points at.
enum Target {
    /// A byte of a block.
    Offset(SharedString, usize),
    /// Somewhere in a block, which answers by its own layout.
    Inside(SharedString, TextLayout),
}

/// The block a pointer at height `y` belongs to, among blocks laid out top
/// to bottom, side by side blocks (the cells of a table row) left to right:
/// the one whose rows it is on, the rightmost starting left of it, else the nearer of the two it is
/// between, the first above all of them, the last below all of them.
fn pick(bounds: &[Bounds<Pixels>], position: Point<Pixels>) -> Option<(usize, Edge)> {
    let (first, last) = (bounds.first()?, bounds.last()?);
    let y = position.y;
    let on_rows = |block: &&(usize, &Bounds<Pixels>)| y >= block.1.top() && y < block.1.bottom();
    let numbered: Vec<_> = bounds.iter().enumerate().collect();
    let mut beside = numbered.iter().filter(on_rows).peekable();
    if let Some(&&(leftmost, _)) = beside.peek() {
        let at = beside
            .rfind(|(_, block)| block.left() <= position.x)
            .map_or(leftmost, |&(at, _)| at);
        return Some((at, Edge::Inside));
    }
    if y < first.top() {
        return Some((0, Edge::Before));
    }
    if y >= last.bottom() {
        return Some((bounds.len() - 1, Edge::After));
    }
    for (at, block) in bounds.iter().enumerate() {
        if let Some(next) = bounds.get(at + 1)
            && y >= block.bottom()
            && y < next.top()
        {
            let middle = (block.bottom() + next.top()) / 2.0;
            return Some(if y < middle {
                (at, Edge::After)
            } else {
                (at + 1, Edge::Before)
            });
        }
    }
    None
}

impl Selection {
    /// Starts a selection in `key`'s block at byte `offset` of `text`: a
    /// click puts the caret there (nothing selected), a double click
    /// selects the word, more clicks the whole text. A drag then extends it.
    pub fn begin(&self, key: &SharedString, text: &SharedString, offset: usize, clicks: usize) {
        let offset = floor_boundary(text, offset);
        let range = match clicks {
            0 | 1 => offset..offset,
            2 => word_range_at(text, offset),
            _ => 0..text.len(),
        };
        let order = Order::of(key);
        let mut state = self.0.borrow_mut();
        state.reset_blocks();
        let frame = state.frame;
        state.blocks.insert(
            order.clone(),
            Block {
                key: key.clone(),
                text: text.clone(),
                prefix: SharedString::default(),
                join: None,
                geometry: None,
                frame,
            },
        );
        state.anchor = Some(Caret {
            order: order.clone(),
            offset: range.start,
        });
        state.head = Some(Caret {
            order,
            offset: range.end,
        });
        state.dragging = true;
        state.pressed = true;
    }

    /// Makes the selection know a block of text, which a selection through
    /// it needs. Nothing happens while nothing is selected. Whether the
    /// selection was dropped because a block it covers shows other text now.
    pub fn add(&self, key: &SharedString, text: &SharedString) -> bool {
        self.register(key, text, &SharedString::default(), None, None)
    }

    fn register(
        &self,
        key: &SharedString,
        text: &SharedString,
        prefix: &SharedString,
        join: Option<&'static str>,
        geometry: Option<Geometry>,
    ) -> bool {
        let order = Order::of(key);
        let mut state = self.0.borrow_mut();
        if state.anchor.is_none() {
            return false;
        }
        let changed = state
            .blocks
            .get(&order)
            .is_some_and(|known| known.text != *text && state.range_of_covering(&order).is_some());
        if changed {
            *state = State::default();
            return true;
        }
        if let Some(geometry) = &geometry {
            let top = geometry.bounds.top();
            let restarted = state
                .last_painted
                .as_ref()
                .is_none_or(|last| &order <= last || top < state.last_top);
            if restarted {
                state.frame += 1;
                let frame = state.frame;
                // A block of an earlier pass is no longer on screen: its
                // text stays for copying, its layout goes.
                for block in state.blocks.values_mut() {
                    if block.frame < frame {
                        block.geometry = None;
                    }
                }
                state.leader = Some(order.clone());
            } else {
                // A scroll can jump past the blocks drawn so far, leaving the
                // leader off screen: the first block of this pass takes over.
                let frame = state.frame;
                let leader_drawn = state
                    .leader
                    .as_ref()
                    .and_then(|leader| state.blocks.get(leader))
                    .is_some_and(|block| block.frame == frame && block.geometry.is_some());
                if !leader_drawn {
                    state.leader = Some(order.clone());
                }
            }
            state.last_painted = Some(order.clone());
            state.last_top = top;
        }
        let frame = state.frame;
        let block = state.blocks.entry(order).or_insert_with(|| Block {
            key: key.clone(),
            text: text.clone(),
            prefix: prefix.clone(),
            join,
            geometry: None,
            frame,
        });
        block.text = text.clone();
        block.prefix = prefix.clone();
        block.join = join;
        if geometry.is_some() {
            block.geometry = geometry;
            block.frame = frame;
        }
        false
    }

    /// Moves the selection's free end to byte `offset` of `key`'s block
    /// while the button is held. Whether anything changed.
    pub fn extend(&self, key: &SharedString, offset: usize) -> bool {
        let mut state = self.0.borrow_mut();
        if !state.dragging {
            return false;
        }
        let order = Order::of(key);
        let Some(block) = state.blocks.get(&order) else {
            return false;
        };
        let head = Caret {
            offset: floor_boundary(&block.text, offset),
            order,
        };
        let changed = state.head.as_ref() != Some(&head);
        state.head = Some(head);
        changed
    }

    /// Ends a drag. Whether one was under way.
    pub fn finish(&self) -> bool {
        std::mem::take(&mut self.0.borrow_mut().dragging)
    }

    /// Where a drag with the pointer at `position` points, asked by `key`'s
    /// block, which was drawn with `layout`. Only one block answers, the
    /// first one drawn; none when no drag is under way.
    fn drag_target(
        &self,
        key: &SharedString,
        layout: &TextLayout,
        position: Point<Pixels>,
    ) -> Option<Target> {
        let state = self.0.borrow();
        if !state.dragging {
            return None;
        }
        let live: Vec<(&Block, &Geometry)> = state
            .blocks
            .values()
            .filter(|block| block.frame == state.frame)
            .filter_map(|block| Some((block, block.geometry.as_ref()?)))
            .collect();
        if live.is_empty() {
            // Nothing has been drawn since the press: the pressed block
            // alone follows the pointer.
            let anchor = state.anchor.as_ref()?;
            return (anchor.order == Order::of(key))
                .then(|| Target::Inside(key.clone(), layout.clone()));
        }
        if state.leader != Some(Order::of(key)) {
            return None;
        }
        let bounds: Vec<_> = live.iter().map(|(_, geometry)| geometry.bounds).collect();
        let (at, edge) = pick(&bounds, position)?;
        let (block, geometry) = live[at];
        Some(match edge {
            Edge::Inside => Target::Inside(block.key.clone(), geometry.layout.clone()),
            Edge::Before => Target::Offset(block.key.clone(), 0),
            Edge::After => Target::Offset(block.key.clone(), block.text.len()),
        })
    }

    /// Where `key`'s block was last drawn; known only while something is
    /// selected, as blocks are not tracked before.
    pub fn bounds_of(&self, key: &SharedString) -> Option<Bounds<Pixels>> {
        let state = self.0.borrow();
        let block = state.blocks.get(&Order::of(key))?;
        Some(block.geometry.as_ref()?.bounds)
    }

    /// The target of the link under the pointer.
    pub fn hovered_link(&self) -> Option<SharedString> {
        self.1
            .borrow()
            .hovered
            .as_ref()
            .map(|(_, target)| target.clone())
    }

    /// Forgets the hovered link when its block was not painted since the
    /// last call: the block is gone and no pointer move will say so. Call it
    /// once a pass, after the blocks are painted. Whether it forgot one.
    pub fn drop_unseen_link(&self) -> bool {
        let seen = std::mem::take(&mut self.1.borrow_mut().seen);
        !seen && self.unhover()
    }

    fn painted(&self, key: &SharedString) {
        let mut pointer = self.1.borrow_mut();
        if pointer
            .hovered
            .as_ref()
            .is_some_and(|(known, _)| known == key)
        {
            pointer.seen = true;
        }
    }

    /// Forgets the hovered link. Whether there was one.
    pub fn unhover(&self) -> bool {
        self.1.borrow_mut().hovered.take().is_some()
    }

    /// Records the link of `key`'s block under the pointer, or none.
    /// Whether it changed.
    fn hover(&self, key: &SharedString, target: Option<&SharedString>) -> bool {
        let mut pointer = self.1.borrow_mut();
        match (target, &pointer.hovered) {
            (Some(target), Some((known_key, known))) if known_key == key && known == target => {
                false
            }
            (Some(target), _) => {
                pointer.hovered = Some((key.clone(), target.clone()));
                true
            }
            (None, Some((known_key, _))) if known_key == key => {
                pointer.hovered = None;
                true
            }
            (None, _) => false,
        }
    }

    /// Drops the selection.
    pub fn clear(&self) {
        *self.0.borrow_mut() = State::default();
    }

    /// Marks the latest press as handled by something that keeps the
    /// selection, such as the button that quotes it.
    pub fn hold(&self) {
        self.0.borrow_mut().pressed = true;
    }

    /// Whether a press left only a caret: nothing selected, no drag.
    pub fn is_caret(&self) -> bool {
        let state = self.0.borrow();
        state.anchor.is_some() && !state.dragging && state.anchor == state.head
    }

    /// Drops the selection when `key`'s block, which it covers, no longer
    /// shows the text it was made in, such as streaming output. Whether it
    /// did.
    pub fn forget_if_changed(&self, key: &SharedString, text: &str) -> bool {
        let order = Order::of(key);
        let changed = {
            let state = self.0.borrow();
            state.blocks.get(&order).is_some_and(|block| {
                block.text.as_ref() != text && state.range_of_covering(&order).is_some()
            })
        };
        if changed {
            self.clear();
        }
        changed
    }

    /// Whether anything is selected or being selected.
    pub fn is_active(&self) -> bool {
        self.0.borrow().anchor.is_some()
    }

    /// Whether a block took the latest press; asking resets it.
    pub fn take_pressed(&self) -> bool {
        std::mem::take(&mut self.0.borrow_mut().pressed)
    }

    /// The selected bytes of `key`'s block, when something there is selected.
    pub fn range_in(&self, key: &SharedString) -> Option<Range<usize>> {
        let state = self.0.borrow();
        let order = Order::of(key);
        state.range_of(&order, state.blocks.get(&order)?)
    }

    /// The selected text, when something is selected: the covered blocks in
    /// order, one per line, a block that is covered from its start with its
    /// prefix (the marker of a list item).
    pub fn selected(&self) -> Option<String> {
        let state = self.0.borrow();
        let (start, end) = state.ends()?;
        let several = start.order != end.order;
        let mut joined = String::new();
        let mut previous: Option<&Order> = None;
        for (order, block) in state.blocks.range(&start.order..=&end.order) {
            let len = block.text.len();
            let from = if order == &start.order {
                floor_boundary(&block.text, start.offset)
            } else {
                0
            };
            let to = if order == &end.order {
                floor_boundary(&block.text, end.offset.min(len))
            } else {
                len
            };
            let Some(text) = block.text.get(from..to.max(from)) else {
                continue;
            };
            // An empty table cell still keeps its place among the others.
            if text.trim().is_empty() && block.join.is_none() {
                continue;
            }
            let prefix = if several && from == 0 {
                block.prefix.as_ref()
            } else {
                ""
            };
            if let Some(previous) = previous {
                joined.push_str(match block.join {
                    Some(join) => join,
                    None if adjacent(previous, order) => "\n",
                    None => "\n\n",
                });
            }
            joined.push_str(prefix);
            joined.push_str(text);
            previous = Some(order);
        }
        (!joined.trim().is_empty()).then_some(joined)
    }

    /// Where a settled selection ends, in window coordinates: a box as high
    /// as the line, with no width, at the right of the last selected glyph.
    /// `None` while a drag is under way, when nothing or a caret is selected,
    /// or when the block it ends in is not on screen.
    pub fn end_bounds(&self) -> Option<Bounds<Pixels>> {
        let state = self.0.borrow();
        if state.dragging || state.anchor == state.head {
            return None;
        }
        let (start, end) = state.ends()?;
        // The last block with something selected: a selection that ends at
        // the very start of a block ends in the one before.
        let (_, block) = state
            .blocks
            .range(&start.order..=&end.order)
            .rev()
            .find(|(order, block)| state.range_of(order, block).is_some())?;
        let range = state.range_of(&Order::of(&block.key), block)?;
        let layout = &block.geometry.as_ref()?.layout;
        let at = layout.position_for_index(floor_boundary(&block.text, range.end))?;
        Some(Bounds::new(at, size(Pixels::ZERO, layout.line_height())))
    }

    /// Whether a settled selection (no drag under way) ends in a block whose
    /// key starts with `prefix`.
    pub fn settled_in(&self, prefix: &str) -> bool {
        let state = self.0.borrow();
        !state.dragging
            && state.anchor != state.head
            && state
                .head
                .as_ref()
                .is_some_and(|head| head.order.key.starts_with(prefix))
    }
}

impl State {
    /// Whether the block of `order` lies between the two ends.
    fn range_of_covering(&self, order: &Order) -> Option<()> {
        let (start, end) = self.ends()?;
        (order >= &start.order && order <= &end.order).then_some(())
    }
}

/// Whether `next` is the line right after `previous` in the same block of
/// the same entry (keys `entry.block.line`): nothing, such as a blank line,
/// lies between them. Other blocks are paragraphs apart.
fn adjacent(previous: &Order, next: &Order) -> bool {
    let (a, b) = (&previous.numbers, &next.numbers);
    let Some((last_a, rest_a)) = a.split_last() else {
        return false;
    };
    let Some((last_b, rest_b)) = b.split_last() else {
        return false;
    };
    rest_a == rest_b && *last_a != u64::MAX && last_a.checked_add(1) == Some(*last_b)
}

/// The target of the link whose text is at `position`.
fn link_at<'a>(
    links: &'a [(Range<usize>, SharedString)],
    layout: &TextLayout,
    position: Point<Pixels>,
) -> Option<&'a SharedString> {
    if links.is_empty() {
        return None;
    }
    let at = layout.index_for_position(position).ok()?;
    links
        .iter()
        .find(|(range, _)| range.contains(&at))
        .map(|(_, target)| target)
}

/// `offset` moved back to the nearest character boundary inside `text`.
fn floor_boundary(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// The boxes that highlight text running from `start` to `end`, one per
/// row: the first row from `start` to the right edge, the rows between
/// across the whole width, the last row from the left edge to `end`. The
/// points are the top left of the glyphs at both ends.
fn row_rects(
    start: Point<Pixels>,
    end: Point<Pixels>,
    line_height: Pixels,
    left: Pixels,
    right: Pixels,
) -> Vec<Bounds<Pixels>> {
    let row = |x: Pixels, y: Pixels, to: Pixels| {
        Bounds::new(point(x, y), size((to - x).max(Pixels::ZERO), line_height))
    };
    if end.y - start.y < line_height / 2.0 {
        return vec![row(start.x, start.y, end.x)];
    }
    let mut rects = vec![row(start.x, start.y, right)];
    let mut y = start.y + line_height;
    while end.y - y > line_height / 2.0 {
        rects.push(row(left, y, right));
        y += line_height;
    }
    rects.push(row(left, end.y, end.x));
    rects
}

/// What the selectable blocks of one view share: where the selection lives,
/// how it looks and what to do when it changes.
#[derive(Clone)]
pub struct Selector {
    selection: Selection,
    color: Hsla,
    focus: Option<FocusHandle>,
    changed: Changed,
    open: Option<Open>,
}

impl std::fmt::Debug for Selector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Selector")
            .field("selection", &self.selection)
            .finish_non_exhaustive()
    }
}

impl Selector {
    /// `color` paints the selection. A press in a block focuses `focus`, so
    /// the keys of its context (copy) work. `changed` runs after every
    /// change of the selection.
    pub fn new(
        selection: Selection,
        color: Hsla,
        focus: Option<FocusHandle>,
        changed: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            selection,
            color,
            focus,
            changed: Rc::new(changed),
            open: None,
        }
    }

    /// `open` runs when a link of a block is clicked: pressed and released
    /// in place, so a drag that starts on a link still selects.
    #[must_use]
    pub fn on_link(
        mut self,
        open: impl Fn(&SharedString, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.open = Some(Rc::new(open));
        self
    }

    /// A selectable block. `key` names it among the view's blocks.
    pub fn text(
        &self,
        key: impl Into<SharedString>,
        text: impl Into<SharedString>,
        highlights: Vec<(Range<usize>, HighlightStyle)>,
    ) -> SelectableText {
        let plain = text.into();
        SelectableText {
            key: key.into(),
            text: StyledText::new(plain.clone()).with_highlights(highlights),
            plain,
            prefix: SharedString::default(),
            join: None,
            links: Rc::default(),
            selector: self.clone(),
        }
    }

    /// The shared selection.
    pub fn selection(&self) -> &Selection {
        &self.selection
    }
}

/// A block of text the mouse selects.
pub struct SelectableText {
    key: SharedString,
    plain: SharedString,
    /// What copying puts before this block's text when it is copied with
    /// other blocks: the marker of a list item.
    prefix: SharedString,
    join: Option<&'static str>,
    links: Rc<[(Range<usize>, SharedString)]>,
    text: StyledText,
    selector: Selector,
}

impl std::fmt::Debug for SelectableText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SelectableText")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl SelectableText {
    /// Text copied before this block's own when a selection reaches over
    /// several blocks and covers this one from its start, such as `- ` for
    /// a list item whose marker is not part of the text.
    #[must_use]
    pub fn copy_prefix(mut self, prefix: impl Into<SharedString>) -> Self {
        self.prefix = prefix.into();
        self
    }

    /// What copying puts between this block and the one before it, instead
    /// of a line break.
    #[must_use]
    pub fn copy_join(mut self, join: &'static str) -> Self {
        self.join = Some(join);
        self
    }

    /// Stretches of the text drawn in another font family, such as inline
    /// code in the monospace one. Sorted, without overlaps, on character
    /// boundaries. Selection, copying and links go by byte offsets, which
    /// the family doesn't change.
    #[must_use]
    pub fn font_families(mut self, families: Vec<(Range<usize>, SharedString)>) -> Self {
        if !families.is_empty() {
            self.text = std::mem::replace(&mut self.text, StyledText::new(""))
                .with_font_family_overrides(families);
        }
        self
    }

    /// Stretches of the text that are links, each with what it points at.
    #[must_use]
    pub fn links(mut self, links: Vec<(Range<usize>, SharedString)>) -> Self {
        self.links = links.into();
        self
    }
}

impl Element for SelectableText {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.text.request_layout(id, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.text
            .prepaint(id, inspector_id, bounds, state, window, cx);
        window.insert_hitbox(bounds, HitboxBehavior::Normal)
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        hitbox: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let layout = self.text.layout().clone();
        let dropped = self.selector.selection.register(
            &self.key,
            &self.plain,
            &self.prefix,
            self.join,
            Some(Geometry {
                bounds,
                layout: layout.clone(),
            }),
        );
        // What is copied or quoted must be what is shown: a selection that
        // lost its text has nothing to highlight, the text still shows.
        if !dropped {
            self.paint_selection(&layout, bounds, window);
        }
        self.text
            .paint(id, inspector_id, bounds, state, &mut (), window, cx);
        let on_link = hitbox.is_hovered(window)
            && link_at(&self.links, &layout, window.mouse_position()).is_some();
        let cursor = if on_link {
            CursorStyle::PointingHand
        } else {
            CursorStyle::IBeam
        };
        window.set_cursor_style(cursor, hitbox);
        if !self.links.is_empty() {
            self.selector.selection.painted(&self.key);
            self.listen_links(&layout, hitbox.clone(), window);
        }
        self.listen(&layout, hitbox.clone(), window);
    }
}

impl SelectableText {
    fn paint_selection(&self, layout: &TextLayout, bounds: Bounds<Pixels>, window: &mut Window) {
        let Some(range) = self.selector.selection.range_in(&self.key) else {
            return;
        };
        // The text may have grown or shrunk since the selection began.
        let len = self.plain.len();
        let start = floor_boundary(&self.plain, range.start.min(len));
        let end = floor_boundary(&self.plain, range.end.min(len));
        let (Some(from), Some(to)) = (
            layout.position_for_index(start),
            layout.position_for_index(end),
        ) else {
            return;
        };
        for rect in row_rects(
            from,
            to,
            layout.line_height(),
            bounds.left(),
            bounds.right(),
        ) {
            window.paint_quad(fill(rect, self.selector.color));
        }
    }

    /// Hovering and clicking the block's links.
    fn listen_links(&self, layout: &TextLayout, hitbox: Hitbox, window: &mut Window) {
        let selection = self.selector.selection.clone();
        let (key, links, text_layout) = (self.key.clone(), self.links.clone(), layout.clone());
        let press = hitbox.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, _| {
            if phase != DispatchPhase::Bubble || !press.is_hovered(window) {
                return;
            }
            let target = (event.button == MouseButton::Left && event.click_count == 1)
                .then(|| link_at(&links, &text_layout, event.position))
                .flatten();
            selection.1.borrow_mut().pressed =
                target.map(|target| (key.clone(), target.clone(), event.position));
        });

        let selector = self.selector.clone();
        let (key, links, text_layout) = (self.key.clone(), self.links.clone(), layout.clone());
        let over = hitbox.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble {
                return;
            }
            let target = over
                .is_hovered(window)
                .then(|| link_at(&links, &text_layout, event.position))
                .flatten();
            if selector.selection.hover(&key, target) {
                (selector.changed)(window, cx);
            }
        });

        let selector = self.selector.clone();
        let (key, links, text_layout) = (self.key.clone(), self.links.clone(), layout.clone());
        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                return;
            }
            let pressed = {
                let mut pointer = selector.selection.1.borrow_mut();
                if pointer.pressed.as_ref().is_none_or(|press| press.0 != key) {
                    return;
                }
                pointer.pressed.take()
            };
            let Some((_, target, from)) = pressed else {
                return;
            };
            let slop = gpui::px(CLICK_SLOP);
            let still = (event.position.x - from.x).abs() <= slop
                && (event.position.y - from.y).abs() <= slop;
            if still
                && hitbox.is_hovered(window)
                && link_at(&links, &text_layout, event.position) == Some(&target)
                && let Some(open) = &selector.open
            {
                open(&target, window, cx);
            }
        });
    }

    /// The mouse handlers of this block: press, drag and release.
    fn listen(&self, layout: &TextLayout, hitbox: Hitbox, window: &mut Window) {
        let offset_at = |layout: &TextLayout, position: Point<Pixels>| {
            layout
                .index_for_position(position)
                .unwrap_or_else(|nearest| nearest)
        };
        let (key, plain) = (self.key.clone(), self.plain.clone());
        let selector = self.selector.clone();
        let text_layout = layout.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble
                || event.button != MouseButton::Left
                || !hitbox.is_hovered(window)
            {
                return;
            }
            let offset = offset_at(&text_layout, event.position);
            selector
                .selection
                .begin(&key, &plain, offset, event.click_count);
            if let Some(focus) = &selector.focus {
                focus.focus(window, cx);
            }
            (selector.changed)(window, cx);
        });

        let (key, selector, text_layout) =
            (self.key.clone(), self.selector.clone(), layout.clone());
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble {
                return;
            }
            let Some(target) = selector
                .selection
                .drag_target(&key, &text_layout, event.position)
            else {
                return;
            };
            let (block, offset) = match target {
                Target::Offset(block, offset) => (block, offset),
                Target::Inside(block, layout) => {
                    let offset = offset_at(&layout, event.position);
                    (block, offset)
                }
            };
            if selector.selection.extend(&block, offset) {
                (selector.changed)(window, cx);
            }
        });

        let selector = self.selector.clone();
        window.on_mouse_event(move |_: &MouseUpEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && selector.selection.finish() {
                (selector.changed)(window, cx);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str) -> SharedString {
        SharedString::from(name.to_owned())
    }

    #[test]
    fn a_click_leaves_a_caret_and_changed_text_drops_the_selection() {
        let selection = Selection::default();
        let (block, text) = (key("a"), SharedString::from("hello world"));
        selection.begin(&block, &text, 3, 1);
        assert!(!selection.is_caret());
        selection.finish();
        assert!(selection.is_caret());
        selection.begin(&block, &text, 0, 2);
        selection.finish();
        assert!(!selection.is_caret());
        assert!(!selection.forget_if_changed(&key("b"), "other"));
        assert!(!selection.forget_if_changed(&block, "hello world"));
        assert!(selection.forget_if_changed(&block, "hello world, more"));
        assert!(!selection.is_active());
    }

    #[test]
    fn dragging_selects_the_bytes_between_press_and_pointer_either_way() {
        let selection = Selection::default();
        let (block, text) = (key("a"), SharedString::from("hello world"));
        selection.begin(&block, &text, 6, 1);
        assert_eq!(selection.range_in(&block), None);
        assert!(selection.extend(&block, 11));
        assert_eq!(selection.range_in(&block), Some(6..11));
        assert_eq!(selection.selected().as_deref(), Some("world"));
        assert!(selection.extend(&block, 0));
        assert_eq!(selection.range_in(&block), Some(0..6));
    }

    #[test]
    fn a_double_click_selects_the_word_and_a_triple_click_everything() {
        let selection = Selection::default();
        let (block, text) = (key("a"), SharedString::from("hello big world"));
        selection.begin(&block, &text, 7, 2);
        assert_eq!(selection.selected().as_deref(), Some("big"));
        selection.begin(&block, &text, 7, 3);
        assert_eq!(selection.selected().as_deref(), Some("hello big world"));
    }

    #[test]
    fn a_selection_belongs_to_one_block_and_a_new_press_moves_it() {
        let selection = Selection::default();
        let (first, second) = (key("1.0.0"), key("1.0.1"));
        let text = SharedString::from("some words");
        selection.begin(&first, &text, 0, 2);
        assert_eq!(selection.range_in(&second), None);
        assert!(!selection.extend(&second, 5));
        selection.begin(&second, &text, 5, 1);
        assert_eq!(selection.range_in(&first), None);
        assert!(selection.take_pressed());
        assert!(!selection.take_pressed());
    }

    #[test]
    fn offsets_inside_a_character_fall_back_to_its_start() {
        let selection = Selection::default();
        let (block, text) = (key("a"), SharedString::from("né ok"));
        selection.begin(&block, &text, 0, 1);
        // Byte 2 is inside the two-byte "é".
        assert!(selection.extend(&block, 2));
        assert_eq!(selection.selected().as_deref(), Some("n"));
        assert!(selection.extend(&block, 99));
        assert_eq!(selection.selected().as_deref(), Some("né ok"));
    }

    #[test]
    fn a_blank_selection_copies_nothing() {
        let selection = Selection::default();
        let (block, text) = (key("a"), SharedString::from("a   b"));
        selection.begin(&block, &text, 1, 1);
        selection.extend(&block, 3);
        assert_eq!(selection.selected(), None);
    }

    #[test]
    fn a_settled_selection_is_found_by_the_prefix_of_its_block() {
        let selection = Selection::default();
        let text = SharedString::from("abc def");
        selection.begin(&key("12.0.3"), &text, 0, 2);
        assert!(!selection.settled_in("12."), "still dragging");
        selection.finish();
        assert!(selection.settled_in("12."));
        assert!(!selection.settled_in("1."));
        selection.clear();
        assert!(!selection.settled_in("12."));
    }

    #[test]
    fn a_selection_on_one_row_is_one_box_and_on_several_rows_one_per_row() {
        let height = gpui::px(10.0);
        let (left, right) = (gpui::px(0.0), gpui::px(100.0));
        let one = row_rects(
            point(gpui::px(20.0), gpui::px(0.0)),
            point(gpui::px(50.0), gpui::px(0.0)),
            height,
            left,
            right,
        );
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].size.width, gpui::px(30.0));

        let four = row_rects(
            point(gpui::px(20.0), gpui::px(0.0)),
            point(gpui::px(40.0), gpui::px(30.0)),
            height,
            left,
            right,
        );
        assert_eq!(four.len(), 4);
        assert_eq!(four[0].size.width, gpui::px(80.0));
        assert_eq!(four[1].size.width, gpui::px(100.0));
        assert_eq!(four[2].origin.y, gpui::px(20.0));
        assert_eq!(four[3].size.width, gpui::px(40.0));
        assert_eq!(four[3].origin.y, gpui::px(30.0));
    }

    /// Three blocks of one reply: a paragraph and two list items.
    fn reply(selection: &Selection) -> [SharedString; 3] {
        let keys = [key("4.0.0"), key("4.0.1"), key("4.0.2")];
        let texts = ["First paragraph.", "Tree placement: one", "Second item"];
        selection.begin(&keys[0], &SharedString::from(texts[0]), 0, 1);
        selection.add(&keys[1], &SharedString::from(texts[1]));
        selection.add(&keys[2], &SharedString::from(texts[2]));
        keys
    }

    #[test]
    fn a_drag_into_other_blocks_selects_the_rest_of_each_between() {
        let selection = Selection::default();
        let keys = reply(&selection);
        // Press inside the paragraph, drag into the last item.
        selection.begin(&keys[0], &SharedString::from("First paragraph."), 6, 1);
        selection.add(&keys[1], &SharedString::from("Tree placement: one"));
        selection.add(&keys[2], &SharedString::from("Second item"));
        assert!(selection.extend(&keys[2], 6));
        assert_eq!(selection.range_in(&keys[0]), Some(6..16));
        assert_eq!(selection.range_in(&keys[1]), Some(0..19));
        assert_eq!(selection.range_in(&keys[2]), Some(0..6));
        assert_eq!(
            selection.selected().as_deref(),
            Some("paragraph.\nTree placement: one\nSecond")
        );
        // Dragging back up reverses the ends, not the text.
        assert!(selection.extend(&keys[1], 4));
        assert_eq!(selection.range_in(&keys[2]), None);
        assert_eq!(selection.range_in(&keys[1]), Some(0..4));
        assert_eq!(selection.selected().as_deref(), Some("paragraph.\nTree"));
    }

    #[test]
    fn selecting_upwards_gives_the_same_text_as_downwards() {
        let selection = Selection::default();
        let keys = reply(&selection);
        selection.begin(&keys[2], &SharedString::from("Second item"), 6, 1);
        selection.add(&keys[0], &SharedString::from("First paragraph."));
        selection.add(&keys[1], &SharedString::from("Tree placement: one"));
        assert!(selection.extend(&keys[0], 6));
        assert_eq!(
            selection.selected().as_deref(),
            Some("paragraph.\nTree placement: one\nSecond")
        );
    }

    #[test]
    fn list_items_covered_from_their_start_copy_with_their_marker() {
        let selection = Selection::default();
        let (para, item, item2) = (key("1.0.0"), key("1.0.1"), key("1.0.2"));
        selection.begin(&para, &SharedString::from("Intro"), 0, 1);
        selection.register(&item, &SharedString::from("alpha"), &key("- "), None, None);
        selection.register(&item2, &SharedString::from("beta"), &key("2. "), None, None);
        assert!(selection.extend(&item2, 2));
        assert_eq!(
            selection.selected().as_deref(),
            Some("Intro\n- alpha\n2. be")
        );
        // A selection that starts inside an item leaves its marker out.
        selection.begin(&item, &SharedString::from("alpha"), 2, 1);
        selection.register(&item2, &SharedString::from("beta"), &key("2. "), None, None);
        assert!(selection.extend(&item2, 4));
        assert_eq!(selection.selected().as_deref(), Some("pha\n2. beta"));
        // Inside one block there is no marker.
        selection.begin(&item, &SharedString::from("alpha"), 0, 3);
        assert_eq!(selection.selected().as_deref(), Some("alpha"));
    }

    #[test]
    fn blocks_are_ordered_by_their_numbers_not_their_letters() {
        let selection = Selection::default();
        let (nine, ten) = (key("9.0.0"), key("10.0.0"));
        selection.begin(&nine, &SharedString::from("nine"), 0, 1);
        selection.add(&ten, &SharedString::from("ten"));
        assert!(selection.extend(&ten, 3));
        assert_eq!(selection.selected().as_deref(), Some("nine\n\nten"));
    }

    #[test]
    fn changed_text_in_any_covered_block_drops_the_selection() {
        let selection = Selection::default();
        let keys = reply(&selection);
        assert!(selection.extend(&keys[2], 3));
        assert!(!selection.forget_if_changed(&keys[1], "Tree placement: one"));
        assert!(selection.forget_if_changed(&keys[1], "Tree placement: one two"));
        assert!(!selection.is_active());
        // A block outside the selection changing leaves it alone.
        let keys = reply(&selection);
        assert!(selection.extend(&keys[1], 3));
        assert!(!selection.add(&keys[2], &SharedString::from("Second item, more")));
        assert!(selection.is_active());
        assert!(selection.add(&keys[1], &SharedString::from("rewritten")));
    }

    #[test]
    fn the_quote_button_sits_in_the_entry_where_the_selection_ends() {
        let selection = Selection::default();
        let (first, second) = (key("2.0.0"), key("3.0.0"));
        selection.begin(&first, &SharedString::from("one"), 0, 1);
        selection.add(&second, &SharedString::from("two"));
        selection.extend(&second, 2);
        selection.finish();
        assert!(selection.settled_in("3."));
        assert!(!selection.settled_in("2."));
    }

    #[test]
    fn the_end_of_a_selection_is_known_only_when_settled_and_on_screen() {
        let selection = Selection::default();
        assert!(selection.end_bounds().is_none());
        let (first, second) = (key("2.0.0"), key("3.0.0"));
        selection.begin(&first, &SharedString::from("one"), 0, 1);
        selection.add(&second, &SharedString::from("two"));
        selection.extend(&second, 2);
        // Still dragging.
        assert!(selection.end_bounds().is_none());
        selection.finish();
        // Settled, but no block was drawn, so there is nowhere to point at.
        assert!(selection.end_bounds().is_none());
        selection.clear();
        selection.begin(&first, &SharedString::from("one"), 1, 1);
        selection.finish();
        assert!(selection.end_bounds().is_none());
    }

    #[test]
    fn a_pointer_picks_the_block_on_its_rows_or_the_nearer_one_in_a_gap() {
        let block = |top: f32, height: f32| {
            Bounds::new(
                point(gpui::px(0.0), gpui::px(top)),
                size(gpui::px(100.0), gpui::px(height)),
            )
        };
        let blocks = [block(10.0, 20.0), block(40.0, 20.0), block(80.0, 20.0)];
        let at = |y: f32| pick(&blocks, point(gpui::px(0.0), gpui::px(y)));
        assert_eq!(at(0.0), Some((0, Edge::Before)), "above all");
        assert_eq!(at(15.0), Some((0, Edge::Inside)));
        assert_eq!(at(34.0), Some((0, Edge::After)), "gap, nearer the first");
        assert_eq!(at(36.0), Some((1, Edge::Before)), "gap, nearer the second");
        assert_eq!(at(59.9), Some((1, Edge::Inside)));
        assert_eq!(at(120.0), Some((2, Edge::After)), "below all");
        assert_eq!(pick(&[], point(gpui::px(0.0), gpui::px(5.0))), None);
    }

    #[test]
    fn blocks_that_are_not_neighbouring_lines_copy_a_blank_line_apart() {
        let selection = Selection::default();
        let keys = [
            key("4.0.0"),
            key("4.0.2"),
            key("4.0.3"),
            key("4.1.0"),
            key("5.0.0"),
        ];
        selection.begin(&keys[0], &SharedString::from("one"), 0, 1);
        for (at, text) in ["two", "three", "four", "five"].into_iter().enumerate() {
            selection.add(&keys[at + 1], &SharedString::from(text));
        }
        assert!(selection.extend(&keys[4], 4));
        assert_eq!(
            selection.selected().as_deref(),
            Some("one\n\ntwo\nthree\n\nfour\n\nfive")
        );
    }

    fn geometry(top: f32) -> Geometry {
        Geometry {
            bounds: Bounds::new(
                point(gpui::px(0.0), gpui::px(top)),
                size(gpui::px(100.0), gpui::px(10.0)),
            ),
            layout: TextLayout::default(),
        }
    }

    fn paint(selection: &Selection, name: &str, top: f32) {
        selection.register(
            &key(name),
            &SharedString::from(name.to_owned()),
            &SharedString::default(),
            None,
            Some(geometry(top)),
        );
    }

    #[test]
    fn a_scroll_past_the_drawn_blocks_hands_the_drag_to_the_first_block_now_drawn() {
        let selection = Selection::default();
        selection.begin(&key("1.0.0"), &SharedString::from("1.0.0"), 0, 1);
        paint(&selection, "1.0.0", 0.0);
        paint(&selection, "1.0.1", 20.0);
        paint(&selection, "1.0.2", 40.0);
        assert_eq!(selection.0.borrow().leader, Some(Order::of("1.0.0")));
        // The list jumped down: the next pass starts further on in the
        // document, yet at the top of the screen.
        paint(&selection, "7.0.0", 0.0);
        paint(&selection, "7.0.1", 20.0);
        let state = selection.0.borrow();
        assert_eq!(state.leader, Some(Order::of("7.0.0")));
        assert!(state.blocks[&Order::of("1.0.1")].geometry.is_none());
        assert!(state.blocks[&Order::of("7.0.1")].geometry.is_some());
        assert_eq!(state.blocks[&Order::of("1.0.1")].text.as_ref(), "1.0.1");
    }

    #[test]
    fn a_leader_that_was_not_drawn_this_pass_is_replaced() {
        let selection = Selection::default();
        selection.begin(&key("1.0.0"), &SharedString::from("1.0.0"), 0, 1);
        // The pressed block is the leader but is not drawn again.
        {
            let mut state = selection.0.borrow_mut();
            state.last_painted = Some(Order::of("0.0.0"));
            state.leader = Some(Order::of("1.0.0"));
        }
        paint(&selection, "3.0.0", 100.0);
        assert_eq!(selection.0.borrow().leader, Some(Order::of("3.0.0")));
    }
}
