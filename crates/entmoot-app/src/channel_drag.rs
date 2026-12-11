//! Reordering channels by dragging their rows in the sidebar.

/// Which half of a row the cursor is over while a channel is dragged: the dragged channel
/// would land on that side of the row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropEdge {
    Above,
    Below,
}

/// A channel being dragged in the sidebar to give it a new place among channels of its kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelDrag {
    /// The dragged channel.
    pub channel_id: String,
    /// The channel row the cursor was last over, and on which half; `None` until the cursor
    /// reaches a row of the same kind.
    pub over: Option<(String, DropEdge)>,
}

impl ChannelDrag {
    pub fn new(channel_id: String) -> Self {
        Self {
            channel_id,
            over: None,
        }
    }

    /// The index the dragged channel would move to if dropped now, among `siblings` (the
    /// IDs of the channels of its kind, in order, itself included): what
    /// `ChannelChanges::position` takes. `None` when it would stay where it is, or when the
    /// dragged or hovered channel is not among `siblings`.
    pub fn new_position<'a>(&self, siblings: impl IntoIterator<Item = &'a str>) -> Option<u32> {
        let (over_id, edge) = self.over.as_ref()?;
        let (mut from, mut over) = (None, None);
        for (index, id) in siblings.into_iter().enumerate() {
            if id == self.channel_id {
                from = Some(index);
            }
            if id == over_id {
                over = Some(index);
            }
        }
        let (from, over) = (from?, over?);
        // The gap the channel is dropped into, counted before it is taken out of the list.
        let gap = over + usize::from(*edge == DropEdge::Below);
        let to = if gap > from { gap - 1 } else { gap };
        (to != from).then_some(to as u32)
    }

    /// Where to draw the drop line: on this edge of the row of `channel_id`, if the drag is
    /// over that row and dropping would move the dragged channel.
    pub fn drop_edge<'a>(
        &self,
        channel_id: &str,
        siblings: impl IntoIterator<Item = &'a str>,
    ) -> Option<DropEdge> {
        match &self.over {
            Some((over_id, edge)) if over_id == channel_id => {
                self.new_position(siblings).map(|_| *edge)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: [&str; 4] = ["a", "b", "c", "d"];

    fn drop(dragged: &str, over: &str, edge: DropEdge) -> Option<u32> {
        ChannelDrag {
            channel_id: dragged.into(),
            over: Some((over.into(), edge)),
        }
        .new_position(LIST)
    }

    #[test]
    fn drops_land_on_the_hovered_side() {
        use DropEdge::{Above, Below};
        // Moving down.
        assert_eq!(drop("a", "c", Above), Some(1));
        assert_eq!(drop("a", "c", Below), Some(2));
        assert_eq!(drop("a", "d", Below), Some(3));
        // Moving up.
        assert_eq!(drop("d", "b", Below), Some(2));
        assert_eq!(drop("d", "a", Above), Some(0));
        assert_eq!(drop("c", "a", Below), Some(1));
    }

    #[test]
    fn drops_next_to_the_channel_itself_change_nothing() {
        use DropEdge::{Above, Below};
        assert_eq!(drop("b", "b", Above), None);
        assert_eq!(drop("b", "b", Below), None);
        assert_eq!(drop("b", "a", Below), None);
        assert_eq!(drop("b", "c", Above), None);
        // Not over any row yet, or over a channel of another kind.
        assert_eq!(ChannelDrag::new("a".into()).new_position(LIST), None);
        assert_eq!(drop("a", "voice", Above), None);
    }

    #[test]
    fn the_line_shows_only_where_a_drop_moves_the_channel() {
        let drag = ChannelDrag {
            channel_id: "b".into(),
            over: Some(("c".into(), DropEdge::Below)),
        };
        assert_eq!(drag.drop_edge("c", LIST), Some(DropEdge::Below));
        assert_eq!(drag.drop_edge("d", LIST), None);
        let drag = ChannelDrag {
            channel_id: "b".into(),
            over: Some(("c".into(), DropEdge::Above)),
        };
        assert_eq!(drag.drop_edge("c", LIST), None);
    }
}
