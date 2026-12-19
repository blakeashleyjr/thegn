//! Semantic fitting for a status bar's ordered right-hand items.
//!
//! The caller builds item identities, content and shedding policy. A frontend
//! supplies its text measurement and clipping rules, then uses the returned
//! items for painting and interaction so every path sees the same ordering.

/// Frontend operations needed to measure and clip an item's content.
pub trait TextMeasure<T> {
    /// Width of the content in the frontend's layout unit.
    fn measure(&self, content: &T) -> usize;

    /// Clip content to at most `max` layout units.
    fn truncate(&self, content: &T, max: usize) -> T;
}

/// Whether an item is separated from its predecessor as a widget or badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    /// Adjacent widgets are separated by ` │ `; a widget after a badge by one space.
    Widget,
    /// Badges are separated from preceding items by one space.
    Badge,
}

/// One semantic status bar item with frontend-owned content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item<I, T> {
    /// Stable identity consumed by paint and interaction paths.
    pub id: I,
    /// Frontend-specific content, such as a styled segment run.
    pub content: T,
    /// Controls separator width in the status bar layout.
    pub kind: ItemKind,
    /// Lower values are shed first; `None` means the item is retained.
    pub shed_priority: Option<u8>,
    /// Whether this item may be clipped before whole items are shed.
    pub clip_to_fit: bool,
}

/// Fit ordered status bar items into `available` layout units.
///
/// A clip-enabled item is reduced first, preserving at least
/// `min_content_width` units where possible. Whole optional items are then
/// shed by ascending priority until the cluster fits. Original order is
/// preserved for every surviving item.
pub fn fit<I, T, M>(
    mut items: Vec<Item<I, T>>,
    available: usize,
    min_content_width: usize,
    measure: &M,
) -> Vec<Item<I, T>>
where
    M: TextMeasure<T>,
{
    if cluster_width(&items, measure) <= available {
        return items;
    }

    let excess = cluster_width(&items, measure).saturating_sub(available);
    if excess > 0 {
        if let Some(item) = items.iter_mut().find(|item| item.clip_to_fit) {
            let current = measure.measure(&item.content);
            let target = current
                .saturating_sub(excess)
                .max(min_content_width.min(current));
            if target < current {
                item.content = measure.truncate(&item.content, target);
            }
        }
    }

    while cluster_width(&items, measure) > available {
        let Some((position, _)) = items
            .iter()
            .enumerate()
            .filter_map(|(position, item)| item.shed_priority.map(|p| (position, p)))
            .min_by_key(|(_, priority)| *priority)
        else {
            break;
        };
        items.remove(position);
    }
    items
}

fn cluster_width<I, T, M>(items: &[Item<I, T>], measure: &M) -> usize
where
    M: TextMeasure<T>,
{
    let mut width = 1; // trailing space, including for an empty cluster
    let mut previous_was_widget = false;
    for (index, item) in items.iter().enumerate() {
        width += match (item.kind, previous_was_widget) {
            (ItemKind::Widget, true) => 3,
            // A widget after a badge gets the badges' one-space gap.
            (ItemKind::Widget, false) => usize::from(index > 0),
            (ItemKind::Badge, _) => 1,
        };
        width += measure.measure(&item.content);
        previous_was_widget = item.kind == ItemKind::Widget;
    }
    width
}
